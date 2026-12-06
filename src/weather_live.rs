//! Worker-owned Open-Meteo transport using the Windows WinHTTP API.
//!
//! The default dashboard does not enable this feature. When enabled, all
//! forecast and geocoding I/O stays on the worker thread. Results arrive as
//! bounded typed events.

use crate::weather::{
    self, WeatherCache, WeatherLocation, WeatherLocationCandidate, WeatherSnapshot,
};
use crate::win_http::{Handle, wide};
use std::{
    fmt::Write as FmtWrite,
    io,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};

const HOST: &str = "api.open-meteo.com";
const GEOCODING_HOST: &str = "geocoding-api.open-meteo.com";
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_CHARS: usize = 80;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug)]
enum Command {
    Fetch(WeatherLocation, u64),
    Search(String, u64),
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum WeatherWorkerEvent {
    Snapshot(WeatherSnapshot),
    Locations(Vec<WeatherLocationCandidate>),
    SearchError {
        query: String,
        message: String,
    },
    Error {
        location: String,
        message: String,
        fallback: WeatherSnapshot,
    },
}

#[derive(Debug)]
pub enum WeatherRequestError {
    Busy,
    Invalid,
    Closed,
}

pub struct WeatherWorker {
    cache_path: PathBuf,
    command_tx: SyncSender<Command>,
    state: Arc<Mutex<WorkerState>>,
    join: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct WorkerState {
    location: Option<WeatherLocation>,
    generation: u64,
    in_flight: bool,
    forecast_event: Option<WeatherWorkerEvent>,
    search_event: Option<WeatherWorkerEvent>,
}

impl WorkerState {
    fn select_location(&mut self, path: &Path, location: &WeatherLocation) -> io::Result<()> {
        // Serialize selection saves with forecast commits so the persisted
        // location and its payload always describe the same selection.
        weather::save_location(path, location)?;
        self.location = Some(location.clone());
        self.generation = self.generation.wrapping_add(1);
        self.forecast_event = None;
        self.search_event = None;
        Ok(())
    }

    fn finish_fetch(
        &mut self,
        path: &Path,
        location: &WeatherLocation,
        generation: u64,
        result: Result<WeatherCache, String>,
    ) {
        self.in_flight = false;
        if self.generation != generation || self.location.as_ref() != Some(location) {
            return;
        }
        let now_ms = weather::now_ms();
        let snapshot = result.and_then(|cache| {
            if cache.location != *location {
                return Err("weather response does not match the selected location".to_string());
            }
            let snapshot = cache.snapshot(now_ms, weather::REFRESH_INTERVAL_MS)?;
            if let Err(error) = weather::save_cache_atomic(path, &cache) {
                crate::warn!("could not save weather cache: {error}");
            }
            Ok(snapshot)
        });
        self.forecast_event = Some(match snapshot {
            Ok(snapshot) => WeatherWorkerEvent::Snapshot(snapshot),
            Err(message) => WeatherWorkerEvent::Error {
                location: location.name.clone(),
                message,
                fallback: weather::load_offline(path, location, now_ms),
            },
        });
    }

    fn finish_search(&mut self, generation: u64, event: WeatherWorkerEvent) {
        self.in_flight = false;
        if self.generation == generation {
            self.search_event = Some(event);
        }
    }
}

fn lock_state(state: &Mutex<WorkerState>) -> MutexGuard<'_, WorkerState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn try_lock_state(
    state: &Mutex<WorkerState>,
) -> Result<MutexGuard<'_, WorkerState>, WeatherRequestError> {
    match state.try_lock() {
        Ok(state) => Ok(state),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        Err(TryLockError::WouldBlock) => Err(WeatherRequestError::Busy),
    }
}

impl WeatherWorker {
    pub fn start(cache_path: impl Into<PathBuf>) -> io::Result<Self> {
        let cache_path = cache_path.into();
        let state = Arc::new(Mutex::new(WorkerState {
            location: weather::load_location(&cache_path),
            ..WorkerState::default()
        }));
        let (command_tx, command_rx) = mpsc::sync_channel(1);
        let worker_state = Arc::clone(&state);
        let worker_cache_path = cache_path.clone();
        let join = thread::Builder::new()
            .name("darkboard-weather".to_string())
            .spawn(move || {
                while let Ok(command) = command_rx.recv() {
                    match command {
                        Command::Fetch(location, generation) => {
                            let result = fetch_once(&location, DEFAULT_TIMEOUT);
                            lock_state(&worker_state).finish_fetch(
                                &worker_cache_path,
                                &location,
                                generation,
                                result,
                            );
                        }
                        Command::Search(query, generation) => {
                            let event = match fetch_geocoding(&query, DEFAULT_TIMEOUT) {
                                Ok(candidates) => WeatherWorkerEvent::Locations(candidates),
                                Err(message) => WeatherWorkerEvent::SearchError { query, message },
                            };
                            lock_state(&worker_state).finish_search(generation, event);
                        }
                        Command::Shutdown => break,
                    }
                }
            })?;
        Ok(Self {
            cache_path,
            command_tx,
            state,
            join: Some(join),
        })
    }

    pub fn select_location(&self, location: &WeatherLocation) -> io::Result<()> {
        lock_state(&self.state).select_location(&self.cache_path, location)
    }

    pub fn request(&self, location: WeatherLocation) -> Result<(), WeatherRequestError> {
        let mut state = try_lock_state(&self.state)?;
        if state.location.as_ref() != Some(&location) {
            return Err(WeatherRequestError::Invalid);
        }
        let command = Command::Fetch(location, state.generation);
        self.request_command(&mut state, command)
    }

    pub fn request_search(&self, query: &str) -> Result<(), WeatherRequestError> {
        let query = query.trim();
        if query.is_empty() || query.chars().count() > MAX_SEARCH_CHARS {
            return Err(WeatherRequestError::Invalid);
        }
        let mut state = try_lock_state(&self.state)?;
        let command = Command::Search(query.to_string(), state.generation);
        self.request_command(&mut state, command)?;
        state.search_event = None;
        Ok(())
    }

    fn request_command(
        &self,
        state: &mut WorkerState,
        command: Command,
    ) -> Result<(), WeatherRequestError> {
        if state.in_flight {
            return Err(WeatherRequestError::Busy);
        }
        match self.command_tx.try_send(command) {
            Ok(()) => {
                state.in_flight = true;
                Ok(())
            }
            Err(TrySendError::Full(_)) => Err(WeatherRequestError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(WeatherRequestError::Closed),
        }
    }

    pub fn try_recv(&self) -> Option<WeatherWorkerEvent> {
        let mut state = try_lock_state(&self.state).ok()?;
        state
            .forecast_event
            .take()
            .or_else(|| state.search_event.take())
    }
}

pub struct WeatherRefresh {
    next_refresh: Instant,
}

impl WeatherRefresh {
    pub fn new(now: Instant) -> Self {
        Self { next_refresh: now }
    }

    pub fn request_now(&mut self, now: Instant) {
        self.next_refresh = now;
    }

    pub fn refresh_if_due(
        &mut self,
        now: Instant,
        visible: bool,
        request: impl FnOnce() -> Result<(), WeatherRequestError>,
    ) {
        if !visible || now < self.next_refresh {
            return;
        }
        if !matches!(request(), Err(WeatherRequestError::Busy)) {
            self.next_refresh = now + Duration::from_millis(weather::REFRESH_INTERVAL_MS);
        }
    }
}

impl Drop for WeatherWorker {
    fn drop(&mut self) {
        // A blocking send is intentional here: if a fetch is queued, wait for
        // the worker to take it so Shutdown cannot be lost and leave join()
        // waiting forever. The native request itself has a bounded deadline.
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub fn fetch_once(location: &WeatherLocation, timeout: Duration) -> Result<WeatherCache, String> {
    let payload = fetch_json(location, timeout)?;
    Ok(WeatherCache::new(
        location.clone(),
        weather::now_ms(),
        payload,
    ))
}

pub fn search_once(
    query: &str,
    timeout: Duration,
) -> Result<Vec<WeatherLocationCandidate>, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_SEARCH_CHARS {
        return Err("weather search query is empty or too long".to_string());
    }
    fetch_geocoding(query, timeout)
}

fn fetch_geocoding(
    query: &str,
    timeout: Duration,
) -> Result<Vec<WeatherLocationCandidate>, String> {
    let path = format!(
        "/v1/search?name={}&count={}&language=en&format=json",
        query_component(query),
        weather::MAX_GEOCODING_RESULTS
    );
    let payload = fetch_json_path(GEOCODING_HOST, &path, timeout)?;
    weather::parse_geocoding_payload(&payload)
}

fn request_path(location: &WeatherLocation) -> String {
    let (temperature_unit, wind_speed_unit) = match location.units {
        weather::WeatherUnits::Metric => ("celsius", "kmh"),
        weather::WeatherUnits::Imperial => ("fahrenheit", "mph"),
    };
    format!(
        "/v1/forecast?latitude={:.6}&longitude={:.6}&hourly=temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m,precipitation_probability,rain,snowfall&daily=weather_code,temperature_2m_max,temperature_2m_min,apparent_temperature_max,apparent_temperature_min,precipitation_sum,precipitation_probability_max,wind_speed_10m_max,wind_direction_10m_dominant,sunrise,sunset,uv_index_max&current=temperature_2m,relative_humidity_2m,apparent_temperature,weather_code,wind_speed_10m,wind_direction_10m,is_day,precipitation,pressure_msl,cloud_cover&timezone={}&forecast_days=7&temperature_unit={temperature_unit}&wind_speed_unit={wind_speed_unit}",
        location.latitude,
        location.longitude,
        query_component(&weather::normalize_timezone(&location.timezone)),
    )
}

fn query_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn fetch_json(location: &WeatherLocation, timeout: Duration) -> Result<serde_json::Value, String> {
    fetch_json_path(HOST, &request_path(location), timeout)
}

fn fetch_json_path(
    host_name: &str,
    request_path: &str,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let agent = wide("Darkboard-Rust/0.1");
    let host = wide(host_name);
    let path = wide(request_path);
    let verb = wide("GET");
    let headers = wide("Accept: application/json\r\nCache-Control: no-cache\r\n");
    let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;

    // SAFETY: all pointers below reference NUL-terminated UTF-16 buffers that
    // remain alive for the duration of their respective WinHTTP calls.
    unsafe {
        let session = Handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ));
        if session.is_null() {
            return Err(last_error("WinHttpOpen"));
        }
        let connection = Handle(WinHttpConnect(session.0, host.as_ptr(), 443, 0));
        if connection.is_null() {
            return Err(last_error("WinHttpConnect"));
        }
        let request = Handle(WinHttpOpenRequest(
            connection.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
        ));
        if request.is_null() {
            return Err(last_error("WinHttpOpenRequest"));
        }
        if WinHttpSetTimeouts(request.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms) == 0 {
            return Err(last_error("WinHttpSetTimeouts"));
        }
        if WinHttpSendRequest(
            request.0,
            headers.as_ptr(),
            (headers.len() - 1) as u32,
            null(),
            0,
            0,
            0,
        ) == 0
        {
            return Err(last_error("WinHttpSendRequest"));
        }
        if WinHttpReceiveResponse(request.0, null_mut()) == 0 {
            return Err(last_error("WinHttpReceiveResponse"));
        }
        let mut status = 0u32;
        let mut status_bytes = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status as *mut u32).cast(),
            &mut status_bytes,
            null_mut(),
        ) == 0
        {
            return Err(last_error("WinHttpQueryHeaders"));
        }
        if status != 200 {
            return Err(format!("Open-Meteo returned HTTP {status}"));
        }

        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            if WinHttpQueryDataAvailable(request.0, &mut available) == 0 {
                return Err(last_error("WinHttpQueryDataAvailable"));
            }
            if available == 0 {
                break;
            }
            let available = available as usize;
            if body.len().saturating_add(available) > MAX_RESPONSE_BYTES {
                return Err("Open-Meteo response exceeded 2 MiB".to_string());
            }
            let start = body.len();
            body.resize(start + available, 0);
            let mut read = 0u32;
            if WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr().cast(),
                available as u32,
                &mut read,
            ) == 0
            {
                return Err(last_error("WinHttpReadData"));
            }
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }
        let text =
            String::from_utf8(body).map_err(|_| "Open-Meteo response was not UTF-8".to_string())?;
        serde_json::from_str(&text)
            .map_err(|error| format!("Open-Meteo returned invalid JSON: {error}"))
    }
}

fn last_error(operation: &str) -> String {
    format!("{operation} failed: {}", io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::{
        Command, WeatherRefresh, WeatherWorker, WeatherWorkerEvent, WorkerState, lock_state,
        request_path, search_once,
    };
    use crate::weather::{self, WeatherCache, WeatherLocation, WeatherUnits};
    use serde_json::json;
    use std::{
        fs,
        path::PathBuf,
        sync::{Arc, Mutex, mpsc},
        time::{Duration, Instant},
    };

    fn temp_cache(test: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "darkboard-weather-{test}-{}.json",
            std::process::id()
        ))
    }

    #[test]
    fn old_response_cannot_replace_a_new_selection_or_its_cache() {
        let path = temp_cache("slow-response");
        let _ = fs::remove_file(&path);
        let mut state = WorkerState::default();
        let old = WeatherLocation::new(1.0, 2.0, "Old");
        let mut new = WeatherLocation::new(3.0, 4.0, "New");
        new.units = WeatherUnits::Imperial;
        state.select_location(&path, &old).unwrap();
        let old_generation = state.generation;
        state.in_flight = true;
        state.select_location(&path, &new).unwrap();

        let response = WeatherCache::new(
            old.clone(),
            weather::now_ms(),
            json!({
                "current": {"temperature_2m": 12.0},
                "daily": {
                    "time": ["2026-11-16"],
                    "temperature_2m_max": [15.0],
                    "temperature_2m_min": [5.0]
                }
            }),
        );
        state.finish_fetch(&path, &old, old_generation, Ok(response.clone()));
        assert!(!state.in_flight);
        assert!(state.forecast_event.is_none());
        let saved = weather::load_cache(&path).unwrap();
        assert_eq!(saved.location, new);
        assert!(saved.payload.is_null());

        state.select_location(&path, &old).unwrap();
        state.finish_fetch(&path, &old, old_generation, Ok(response));
        assert!(state.forecast_event.is_none());
        assert!(weather::load_cache(&path).unwrap().payload.is_null());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn busy_search_leaves_latest_selection_due_until_visible() {
        let path = temp_cache("busy-refresh");
        let _ = fs::remove_file(&path);
        let (command_tx, command_rx) = mpsc::sync_channel(1);
        let worker = WeatherWorker {
            cache_path: path.clone(),
            command_tx,
            state: Arc::new(Mutex::new(WorkerState::default())),
            join: None,
        };
        let commands = command_rx;
        let now = Instant::now();
        let mut refresh = WeatherRefresh::new(now);
        let old = WeatherLocation::new(1.0, 2.0, "Old");
        let new = WeatherLocation::new(3.0, 4.0, "New");
        worker.request_search("City").unwrap();
        let Command::Search(query, generation) = commands.try_recv().unwrap() else {
            panic!("expected geocoding command");
        };

        worker.select_location(&old).unwrap();
        refresh.request_now(now);
        refresh.refresh_if_due(now, true, || worker.request(old));
        assert!(commands.try_recv().is_err());
        worker.select_location(&new).unwrap();
        refresh.request_now(now);
        lock_state(&worker.state).finish_search(
            generation,
            WeatherWorkerEvent::SearchError {
                query,
                message: "outdated search".into(),
            },
        );
        assert!(worker.try_recv().is_none());
        refresh.refresh_if_due(now, false, || panic!("hidden weather started a request"));
        refresh.refresh_if_due(now, true, || worker.request(new.clone()));
        let Command::Fetch(location, generation) = commands.try_recv().unwrap() else {
            panic!("expected forecast command");
        };
        assert_eq!(location, new);
        assert_eq!(generation, lock_state(&worker.state).generation);
        refresh.refresh_if_due(now, true, || panic!("duplicate refresh"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn request_path_preserves_coordinates_and_units() {
        let mut location = WeatherLocation::new(44.4268, 26.1025, "Bucharest");
        let metric = request_path(&location);
        assert!(metric.contains("latitude=44.426800"));
        assert!(metric.contains("longitude=26.102500"));
        assert!(metric.contains("temperature_unit=celsius"));
        location.timezone = "Europe/Bucharest".to_string();
        assert!(request_path(&location).contains("timezone=Europe%2FBucharest"));
        location.units = WeatherUnits::Imperial;
        assert!(request_path(&location).contains("wind_speed_unit=mph"));
    }

    #[test]
    fn geocoding_query_is_bounded_before_network_use() {
        assert!(search_once("", Duration::from_secs(1)).is_err());
        assert!(search_once(&"x".repeat(81), Duration::from_secs(1)).is_err());
    }
}
