//! Worker-owned Home Lab probes using WinHTTP and bounded TCP connects.

use crate::lab::{LabService, LabServiceSnapshot, LabSnapshot, LabStatus, ProbeKind};
use crate::win_http::{Handle, wide};
use std::{
    io,
    net::{TcpStream, ToSocketAddrs},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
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

const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1_500);

#[derive(Debug)]
enum Command {
    Probe(Vec<LabService>),
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum LabWorkerEvent {
    Snapshot(LabSnapshot),
    Error(String),
}

#[derive(Debug)]
pub enum LabRequestError {
    Busy,
    Closed,
}

pub struct LabWorker {
    command_tx: SyncSender<Command>,
    event_rx: Receiver<LabWorkerEvent>,
    in_flight: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl LabWorker {
    pub fn start() -> io::Result<Self> {
        let (command_tx, command_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::sync_channel(2);
        let in_flight = Arc::new(AtomicBool::new(false));
        let in_flight_for_thread = Arc::clone(&in_flight);
        let join = thread::Builder::new()
            .name("darkboard-home-lab".to_string())
            .spawn(move || {
                while let Ok(command) = command_rx.recv() {
                    match command {
                        Command::Probe(services) => {
                            let event = if services.is_empty() {
                                LabWorkerEvent::Snapshot(LabSnapshot::unconfigured())
                            } else {
                                LabWorkerEvent::Snapshot(probe_all(services))
                            };
                            let _ = event_tx.try_send(event);
                            in_flight_for_thread.store(false, Ordering::Release);
                        }
                        Command::Shutdown => break,
                    }
                }
                in_flight_for_thread.store(false, Ordering::Release);
            })?;
        Ok(Self {
            command_tx,
            event_rx,
            in_flight,
            join: Some(join),
        })
    }

    pub fn request(&self, services: Vec<LabService>) -> Result<(), LabRequestError> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(LabRequestError::Busy);
        }
        match self.command_tx.try_send(Command::Probe(services)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.in_flight.store(false, Ordering::Release);
                Err(LabRequestError::Busy)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.in_flight.store(false, Ordering::Release);
                Err(LabRequestError::Closed)
            }
        }
    }

    pub fn try_recv(&self) -> Option<LabWorkerEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for LabWorker {
    fn drop(&mut self) {
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn probe_all(services: Vec<LabService>) -> LabSnapshot {
    let total = services.len();
    let (result_tx, result_rx) = mpsc::channel();
    for (index, service) in services.into_iter().enumerate() {
        let result_tx = result_tx.clone();
        let _ = thread::Builder::new()
            .name(format!("darkboard-lab-probe-{index}"))
            .spawn(move || {
                let result = probe_service(service);
                let _ = result_tx.send((index, result));
            });
    }
    drop(result_tx);
    let mut indexed_results = Vec::with_capacity(total);
    for _ in 0..total {
        if let Ok((index, result)) = result_rx.recv() {
            indexed_results.push((index, result));
        }
    }
    indexed_results.sort_by_key(|(index, _)| *index);
    let results = indexed_results
        .into_iter()
        .map(|(_, result)| result)
        .collect();
    LabSnapshot::from_results(results, "Updated just now")
}

fn probe_service(service: LabService) -> LabServiceSnapshot {
    if service.kind == ProbeKind::Manual {
        return LabServiceSnapshot {
            service,
            status: LabStatus::Unconfigured,
            detail: "Internal-only or loopback-bound · no remote probe".to_string(),
            latency_ms: None,
            checked_at_ms: None,
        };
    }
    let checked_at_ms = Some(crate::weather::now_ms());
    let started = Instant::now();
    let result = match service.kind {
        ProbeKind::Tcp => probe_tcp(&service),
        ProbeKind::Http | ProbeKind::Ollama => probe_http(&service),
        ProbeKind::Manual => unreachable!("manual services return before probing"),
    };
    match result {
        Ok(detail) => LabServiceSnapshot {
            service,
            status: LabStatus::Online,
            detail,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            checked_at_ms,
        },
        Err((status, detail)) => LabServiceSnapshot {
            service,
            status,
            detail,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            checked_at_ms,
        },
    }
}

fn probe_tcp(service: &LabService) -> Result<String, (LabStatus, String)> {
    let target = service.target().trim();
    let endpoint = target.strip_prefix("tcp://").ok_or_else(|| {
        (
            LabStatus::Malformed,
            "Invalid TCP endpoint; expected tcp://host:port".to_string(),
        )
    })?;
    let mut addresses = endpoint.to_socket_addrs().map_err(|_| {
        (
            LabStatus::Offline,
            "TCP host could not be resolved".to_string(),
        )
    })?;
    let address = addresses.next().ok_or_else(|| {
        (
            LabStatus::Malformed,
            "TCP endpoint has no address".to_string(),
        )
    })?;
    TcpStream::connect_timeout(&address, DEFAULT_TIMEOUT).map_err(|_| {
        (
            LabStatus::Offline,
            format!("TCP {} · no response", address.port()),
        )
    })?;
    Ok(format!("TCP {} · reachable", address.port()))
}

fn probe_http(service: &LabService) -> Result<String, (LabStatus, String)> {
    let target = service.target().trim();
    let response = fetch_http(target).map_err(|error| (LabStatus::Offline, error))?;
    if response.status >= 500 {
        return Err((LabStatus::Degraded, format!("HTTP {}", response.status)));
    }
    if service.kind == ProbeKind::Ollama {
        let payload: serde_json::Value = serde_json::from_slice(&response.body).map_err(|_| {
            (
                LabStatus::Malformed,
                "Ollama returned invalid JSON".to_string(),
            )
        })?;
        let names: Vec<&str> = payload
            .get("models")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| model.get("name").and_then(serde_json::Value::as_str))
            .filter(|name| !name.is_empty())
            .collect();
        return Ok(if names.is_empty() {
            format!("HTTP {} · API responding · no models", response.status)
        } else {
            let shown = names.iter().take(2).copied().collect::<Vec<_>>().join(", ");
            let suffix = (names.len() > 2).then(|| format!(" +{}", names.len() - 2));
            format!(
                "{} model(s) · {shown}{}",
                names.len(),
                suffix.unwrap_or_default()
            )
        });
    }
    Ok(format!("HTTP {} · reachable", response.status))
}

struct HttpResponse {
    status: u32,
    body: Vec<u8>,
}

fn fetch_http(url: &str) -> Result<HttpResponse, String> {
    let endpoint = ParsedUrl::parse(url)?;
    let agent = wide("Darkboard-Rust/0.1");
    let host = wide(&endpoint.host);
    let path = wide(&endpoint.path);
    let verb = wide("GET");
    let headers = wide("Accept: application/json\r\nCache-Control: no-cache\r\n");
    let timeout_ms = DEFAULT_TIMEOUT.as_millis() as i32;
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
        let connection = Handle(WinHttpConnect(session.0, host.as_ptr(), endpoint.port, 0));
        if connection.is_null() {
            return Err(last_error("WinHttpConnect"));
        }
        let flags = if endpoint.secure {
            WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH
        } else {
            WINHTTP_FLAG_REFRESH
        };
        let request = Handle(WinHttpOpenRequest(
            connection.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            flags,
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
                return Err("HTTP response exceeded 512 KiB".to_string());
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
        Ok(HttpResponse { status, body })
    }
}

struct ParsedUrl {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

impl ParsedUrl {
    fn parse(value: &str) -> Result<Self, String> {
        let (secure, rest) = if let Some(rest) = value.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = value.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err("HTTP endpoint must start with http:// or https://".to_string());
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() {
            return Err("HTTP endpoint has no host".to_string());
        }
        let (host, port) = authority
            .rsplit_once(':')
            .and_then(|(host, port)| port.parse::<u16>().ok().map(|port| (host, port)))
            .unwrap_or((authority, if secure { 443 } else { 80 }));
        if host.is_empty() {
            return Err("HTTP endpoint has no host".to_string());
        }
        Ok(Self {
            secure,
            host: host.to_string(),
            port,
            path: format!("/{}", path),
        })
    }
}

fn last_error(operation: &str) -> String {
    format!("{operation} failed: {}", io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::ParsedUrl;

    #[test]
    fn url_parser_defaults_ports_and_preserves_paths() {
        let https = ParsedUrl::parse("https://example.test/api/tags").unwrap();
        assert!(https.secure);
        assert_eq!(https.port, 443);
        assert_eq!(https.path, "/api/tags");
        let http = ParsedUrl::parse("http://example.test:8080/").unwrap();
        assert!(!http.secure);
        assert_eq!(http.port, 8080);
        assert!(ParsedUrl::parse("tcp://example.test:1").is_err());
    }
}
