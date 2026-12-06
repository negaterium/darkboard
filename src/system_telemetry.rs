#![cfg(windows)]

//! Windows system telemetry collected outside the UI thread.

use std::{
    mem::{MaybeUninit, size_of},
    ptr::{null, null_mut},
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{FILETIME, GetLastError},
    Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    },
    System::{
        Performance::{
            PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
            PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_INSUFFICIENT_BUFFER, PDH_MORE_DATA,
            PDH_NO_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
            PdhGetFormattedCounterArrayW, PdhOpenQueryW,
        },
        Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
        },
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
        WindowsProgramming::{
            DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
        },
    },
};

#[cfg(feature = "gpu-adapters-live")]
use crate::gpu_adapter::{GpuAdapterSampler, GpuAdapterSnapshot};
use crate::scheduling::{CompletionDisposition, ProviderScheduler, StartDecision};
use crate::temperature;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetrySource {
    Cpu,
    Memory,
    Disk,
    Drive,
    Gpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryError {
    Win32 { source: TelemetrySource, code: u32 },
    CounterReset(TelemetrySource),
    InvalidCounter(TelemetrySource),
    InvalidCapacity(TelemetrySource),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingStatus {
    Fresh,
    Priming,
    Reset,
    Unavailable,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    pub idle_100ns: u64,
    pub kernel_100ns: u64,
    pub user_100ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CpuReading {
    pub status: ReadingStatus,
    pub percent: Option<f32>,
    pub error: Option<TelemetryError>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemoryReading {
    pub status: ReadingStatus,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub used_percent: Option<f32>,
    pub windows_load_percent: Option<f32>,
    pub error: Option<TelemetryError>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskReading {
    pub status: ReadingStatus,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub used_percent: Option<f32>,
    pub error: Option<TelemetryError>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuReading {
    pub status: ReadingStatus,
    pub percent: Option<f32>,
    pub error: Option<TelemetryError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Remote,
    CdRom,
    RamDisk,
    Unknown(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DriveSnapshot {
    pub root: Arc<str>,
    pub kind: DriveKind,
    pub label: Option<Arc<str>>,
    pub disk: DiskReading,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SystemTelemetrySnapshot {
    pub generation: u64,
    pub cpu_name: Arc<str>,
    pub cpu_frequency_mhz: Option<u32>,
    pub disk_root: Arc<str>,
    pub cpu: CpuReading,
    pub memory: MemoryReading,
    pub gpu: GpuReading,
    #[cfg(feature = "gpu-adapters-live")]
    pub gpu_adapters: GpuAdapterSnapshot,
    #[cfg(feature = "gpu-adapters-live")]
    pub nvidia_gpu_memory: Option<crate::nvidia_temperature::NvidiaGpuMemoryReading>,
    pub disk: DiskReading,
    pub cpu_temperature_c: Option<f32>,
    pub gpu_temperature_c: Option<f32>,
}

impl SystemTelemetrySnapshot {
    /// Convert the platform reading into the UI-facing state contract.
    ///
    /// Missing samples remain explicit; the state layer never turns a failed Win32 read into
    /// a fabricated zero or into a stale-looking fresh value.
    pub fn into_runtime_snapshot(self) -> crate::state::RuntimeTelemetrySnapshot {
        let mut snapshot = crate::state::RuntimeTelemetrySnapshot {
            generation: self.generation,
            disk_root: self.disk_root.to_string(),
            cpu: runtime_metric(self.cpu.status, self.cpu.percent),
            memory: runtime_metric(self.memory.status, self.memory.used_percent),
            gpu: runtime_metric(self.gpu.status, self.gpu.percent),
            disk: runtime_metric(self.disk.status, self.disk.used_percent),
            status: crate::state::SnapshotStatus::Fresh,
        };
        snapshot.status = snapshot.computed_status();
        snapshot
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerCommandError {
    QueueFull,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TelemetryWorkerEvent {
    Snapshot {
        request_id: u64,
        scheduler_generation: u64,
        snapshot: Box<SystemTelemetrySnapshot>,
    },
    Skipped(StartDecision),
    TimedOut {
        request_id: u64,
        scheduler_generation: u64,
        provider_generation: u64,
    },
    Discarded {
        request_id: u64,
        scheduler_generation: u64,
        provider_generation: u64,
        disposition: CompletionDisposition,
    },
}

enum WorkerCommand {
    Poll { visible: bool },
    ReplaceDiskRoot(String),
    Shutdown,
}

#[derive(Debug)]
pub struct SystemTelemetryWorker {
    commands: SyncSender<WorkerCommand>,
    events: Receiver<TelemetryWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SystemTelemetryWorker {
    pub fn start(
        disk_root: impl Into<String>,
        interval_ms: u64,
        deadline_ms: u64,
    ) -> Result<Self, String> {
        let (command_tx, command_rx) = sync_channel(4);
        let (event_tx, event_rx) = sync_channel(4);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let worker_dropped_events = Arc::clone(&dropped_events);
        let root = disk_root.into();
        let thread = thread::Builder::new()
            .name("darkboard-telemetry".to_string())
            .spawn(move || {
                worker_loop(
                    root,
                    interval_ms,
                    deadline_ms,
                    command_rx,
                    event_tx,
                    worker_dropped_events,
                )
            })
            .map_err(|error| format!("telemetry worker spawn failed: {error}"))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            dropped_events,
            thread: Some(thread),
        })
    }

    /// Queue a non-blocking poll request. The UI can drop a redundant request rather than wait.
    pub fn request_poll(&self, visible: bool) -> Result<(), WorkerCommandError> {
        self.commands
            .try_send(WorkerCommand::Poll { visible })
            .map_err(|error| match error {
                TrySendError::Full(_) => WorkerCommandError::QueueFull,
                TrySendError::Disconnected(_) => WorkerCommandError::Disconnected,
            })
    }

    pub fn replace_disk_root(
        &self,
        disk_root: impl Into<String>,
    ) -> Result<(), WorkerCommandError> {
        self.commands
            .try_send(WorkerCommand::ReplaceDiskRoot(disk_root.into()))
            .map_err(|error| match error {
                TrySendError::Full(_) => WorkerCommandError::QueueFull,
                TrySendError::Disconnected(_) => WorkerCommandError::Disconnected,
            })
    }

    pub fn try_recv(&self) -> Option<TelemetryWorkerEvent> {
        self.events.try_recv().ok()
    }

    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events.load(Ordering::Acquire)
    }
}

impl Drop for SystemTelemetryWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(WorkerCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct SystemTelemetryProvider {
    generation: u64,
    cpu_name: Arc<str>,
    disk_root: Arc<str>,
    cpu: CpuSampler,
    gpu: GpuSampler,
    temperature: TemperatureSampler,
    #[cfg(feature = "gpu-adapters-live")]
    gpu_adapters: GpuAdapterSampler,
}

impl SystemTelemetryProvider {
    pub fn new(disk_root: impl Into<String>) -> Self {
        Self {
            generation: 1,
            cpu_name: read_processor_name(),
            disk_root: Arc::from(disk_root.into()),
            cpu: CpuSampler::default(),
            gpu: GpuSampler::new(),
            temperature: TemperatureSampler::default(),
            #[cfg(feature = "gpu-adapters-live")]
            gpu_adapters: GpuAdapterSampler::default(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn disk_root(&self) -> &str {
        self.disk_root.as_ref()
    }

    pub fn replace_source(&mut self, disk_root: impl Into<String>) {
        self.disk_root = Arc::from(disk_root.into());
        self.generation = self.generation.saturating_add(1);
        self.cpu.reset();
        self.gpu.reset();
        self.temperature.reset();
        #[cfg(feature = "gpu-adapters-live")]
        self.gpu_adapters.reset();
    }

    pub fn enumerate_drives(&self) -> Result<Vec<DriveSnapshot>, TelemetryError> {
        enumerate_drives()
    }

    pub fn collect(&mut self) -> SystemTelemetrySnapshot {
        let cpu = self.cpu.sample().unwrap_or_else(|error| CpuReading {
            status: status_for_error(error),
            percent: None,
            error: Some(error),
        });
        let memory = read_memory().unwrap_or_else(|error| MemoryReading {
            status: status_for_error(error),
            total_bytes: None,
            available_bytes: None,
            used_bytes: None,
            used_percent: None,
            windows_load_percent: None,
            error: Some(error),
        });
        let gpu = self.gpu.sample().unwrap_or_else(|error| GpuReading {
            status: status_for_error(error),
            percent: None,
            error: Some(error),
        });
        #[cfg(feature = "gpu-adapters-live")]
        let gpu_adapters = self.gpu_adapters.sample();
        let disk = read_disk(&self.disk_root).unwrap_or_else(|error| DiskReading {
            status: status_for_error(error),
            total_bytes: None,
            available_bytes: None,
            free_bytes: None,
            used_bytes: None,
            used_percent: None,
            error: Some(error),
        });
        #[cfg(feature = "gpu-adapters-live")]
        let preferred_gpu_name = gpu_adapters
            .adapters
            .iter()
            .find(|adapter| !adapter.is_software && !adapter.is_remote)
            .map(|adapter| adapter.name.as_ref());
        #[cfg(not(feature = "gpu-adapters-live"))]
        let preferred_gpu_name: Option<&str> = None;
        #[cfg(feature = "gpu-adapters-live")]
        let preferred_gpu_luid = gpu_adapters.adapters.iter()
            .find(|adapter| !adapter.is_software && !adapter.is_remote)
            .map(|adapter| adapter.id.luid);
        #[cfg(not(feature = "gpu-adapters-live"))]
        let preferred_gpu_luid: Option<u64> = None;
        let temperatures = self.temperature.sample(preferred_gpu_name, preferred_gpu_luid);
        let cpu_frequency_mhz = read_cpu_frequency_mhz();
        #[cfg(feature = "gpu-adapters-live")]
        let nvidia_gpu_memory = self.temperature.nvidia_gpu_memory.clone();
        SystemTelemetrySnapshot {
            generation: self.generation,
            cpu_name: Arc::clone(&self.cpu_name),
            cpu_frequency_mhz,
            disk_root: Arc::clone(&self.disk_root),
            cpu,
            memory,
            gpu,
            #[cfg(feature = "gpu-adapters-live")]
            gpu_adapters,
            #[cfg(feature = "gpu-adapters-live")]
            nvidia_gpu_memory,
            disk,
            cpu_temperature_c: temperatures.cpu_package_c,
            gpu_temperature_c: temperatures.gpu_core_c,
        }
    }
}

#[derive(Default)]
struct TemperatureSampler {
    last_read: Option<Instant>,
    values: temperature::TemperatureReadings,
    #[cfg(feature = "gpu-adapters-live")]
    nvidia: Option<Option<crate::nvidia_temperature::NvidiaTemperatureReader>>,
    #[cfg(feature = "gpu-adapters-live")]
    nvidia_gpu_memory: Option<crate::nvidia_temperature::NvidiaGpuMemoryReading>,
}

impl TemperatureSampler {
    fn reset(&mut self) {
        self.last_read = None;
        self.values = temperature::TemperatureReadings::default();
        #[cfg(feature = "gpu-adapters-live")]
        {
            self.nvidia = None;
            self.nvidia_gpu_memory = None;
        }
    }

    fn sample(&mut self, preferred_gpu_name: Option<&str>, _preferred_gpu_luid: Option<u64>) -> temperature::TemperatureReadings {
        if self
            .last_read
            .is_some_and(|last_read| last_read.elapsed() < Duration::from_secs(5))
        {
            return self.values;
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or_default();
        self.values = temperature::read_temperature_readings(now_secs, preferred_gpu_name)
            .unwrap_or_default();
        if self.values.cpu_package_c.is_none() {
            self.values.cpu_package_c =
                crate::afterburner_temperature::read_cpu_temperature(now_secs);
        }
        #[cfg(feature = "gpu-adapters-live")]
        {
            let reader = self
                .nvidia
                .get_or_insert_with(crate::nvidia_temperature::NvidiaTemperatureReader::open);
            self.nvidia_gpu_memory = reader
                .as_ref()
                .and_then(|reader| reader.read_gpu_memory(preferred_gpu_name));
            if self.values.gpu_core_c.is_none() {
                self.values.gpu_core_c = reader
                    .as_ref()
                    .and_then(|reader| reader.read_gpu_temperature(preferred_gpu_name));
            }
        }
        #[cfg(feature = "gpu-adapters-live")]
        if self.values.gpu_core_c.is_none() {
            self.values.gpu_core_c = _preferred_gpu_luid
                .and_then(crate::gpu_adapter::native_gpu_temperature);
        }
        self.last_read = Some(Instant::now());
        self.values
    }
}

#[derive(Default)]
pub struct CpuSampler {
    previous: Option<CpuTimes>,
}

impl CpuSampler {
    pub fn reset(&mut self) {
        self.previous = None;
    }

    pub fn sample(&mut self) -> Result<CpuReading, TelemetryError> {
        let current = read_cpu_times()?;
        let Some(previous) = self.previous.replace(current) else {
            return Ok(CpuReading {
                status: ReadingStatus::Priming,
                percent: None,
                error: None,
            });
        };
        match cpu_usage_percent(previous, current) {
            Ok(percent) => Ok(CpuReading {
                status: ReadingStatus::Fresh,
                percent: Some(percent),
                error: None,
            }),
            Err(error @ TelemetryError::CounterReset(_)) => Ok(CpuReading {
                status: ReadingStatus::Reset,
                percent: None,
                error: Some(error),
            }),
            Err(error) => Err(error),
        }
    }
}

struct GpuSampler {
    query: Option<GpuPdhQuery>,
    primed: bool,
    init_error: Option<u32>,
    polls_since_collect: u8,
    last_reading: Option<GpuReading>,
}

impl GpuSampler {
    fn new() -> Self {
        match GpuPdhQuery::new() {
            Ok(query) => Self {
                query: Some(query),
                primed: false,
                init_error: None,
                polls_since_collect: 0,
                last_reading: None,
            },
            Err(error) => Self {
                query: None,
                primed: false,
                init_error: Some(error),
                polls_since_collect: 0,
                last_reading: None,
            },
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    fn sample(&mut self) -> Result<GpuReading, TelemetryError> {
        if let Some(last_reading) = self.last_reading
            && self.polls_since_collect < 1
        {
            self.polls_since_collect += 1;
            return Ok(last_reading);
        }
        self.polls_since_collect = 0;

        let Some(query) = self.query.as_ref() else {
            return Err(TelemetryError::Win32 {
                source: TelemetrySource::Gpu,
                code: self.init_error.unwrap_or(PDH_NO_DATA),
            });
        };

        let status = unsafe { PdhCollectQueryData(query.handle) };
        if status != 0 {
            self.last_reading = None;
            return Err(TelemetryError::Win32 {
                source: TelemetrySource::Gpu,
                code: status,
            });
        }
        if !self.primed {
            self.primed = true;
            let reading = GpuReading {
                status: ReadingStatus::Priming,
                percent: None,
                error: None,
            };
            self.last_reading = Some(reading);
            return Ok(reading);
        }

        let percent = match read_gpu_engine_max(query.counter) {
            Ok(percent) => percent,
            Err(error) => {
                self.last_reading = None;
                return Err(error);
            }
        };
        let reading = GpuReading {
            status: ReadingStatus::Fresh,
            percent: Some(percent),
            error: None,
        };
        self.last_reading = Some(reading);
        Ok(reading)
    }
}

struct GpuPdhQuery {
    handle: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl GpuPdhQuery {
    fn new() -> Result<Self, u32> {
        let mut handle: PDH_HQUERY = null_mut();
        let status = unsafe { PdhOpenQueryW(null(), 0, &mut handle) };
        if status != 0 || handle.is_null() {
            return Err(if status == 0 { PDH_NO_DATA } else { status });
        }

        let path = wide_path(r"\GPU Engine(*)\Utilization Percentage");
        let mut counter: PDH_HCOUNTER = null_mut();
        let status = unsafe { PdhAddEnglishCounterW(handle, path.as_ptr(), 0, &mut counter) };
        if status != 0 || counter.is_null() {
            unsafe {
                let _ = PdhCloseQuery(handle);
            }
            return Err(if status == 0 { PDH_NO_DATA } else { status });
        }

        Ok(Self { handle, counter })
    }
}

impl Drop for GpuPdhQuery {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = PdhCloseQuery(self.handle);
            }
        }
    }
}

fn read_gpu_engine_max(counter: PDH_HCOUNTER) -> Result<f32, TelemetryError> {
    const MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ITEMS: usize = 4_096;
    let mut required_bytes = 0u32;
    let mut item_count = 0u32;
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &mut required_bytes,
            &mut item_count,
            null_mut(),
        )
    };
    if status != PDH_MORE_DATA && status != PDH_INSUFFICIENT_BUFFER {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Gpu,
            code: status,
        });
    }
    if required_bytes == 0 || item_count == 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Gpu,
            code: PDH_NO_DATA,
        });
    }

    if required_bytes as usize > MAX_BUFFER_BYTES || item_count as usize > MAX_ITEMS {
        return Err(TelemetryError::InvalidCounter(TelemetrySource::Gpu));
    }
    let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let item_capacity =
        (required_bytes as usize).saturating_add(item_size.saturating_sub(1)) / item_size;
    if item_capacity == 0 {
        return Err(TelemetryError::InvalidCounter(TelemetrySource::Gpu));
    }

    let mut items: Vec<MaybeUninit<PDH_FMT_COUNTERVALUE_ITEM_W>> =
        Vec::with_capacity(item_capacity);
    items.resize_with(item_capacity, MaybeUninit::uninit);
    let mut buffer_bytes = (items.len() * item_size) as u32;
    let mut output_count = item_count;
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &mut buffer_bytes,
            &mut output_count,
            items.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Gpu,
            code: status,
        });
    }
    if output_count as usize > items.len() {
        return Err(TelemetryError::InvalidCounter(TelemetrySource::Gpu));
    }

    let mut values = Vec::with_capacity(output_count as usize);
    for item in items.iter().take(output_count as usize) {
        let item = unsafe { item.assume_init_ref() };
        if !matches!(
            item.FmtValue.CStatus,
            PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
        ) {
            continue;
        }
        let value = unsafe { item.FmtValue.Anonymous.doubleValue };
        values.push(value);
    }
    busiest_gpu_engine(&values)
}

fn busiest_gpu_engine(values: &[f64]) -> Result<f32, TelemetryError> {
    if values.is_empty() {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Gpu,
            code: PDH_NO_DATA,
        });
    }
    let mut busiest = 0.0f64;
    for value in values {
        if !value.is_finite() || !(0.0..=100.0).contains(value) {
            return Err(TelemetryError::InvalidCounter(TelemetrySource::Gpu));
        }
        busiest = busiest.max(*value);
    }
    Ok(busiest as f32)
}

pub fn cpu_usage_percent(previous: CpuTimes, current: CpuTimes) -> Result<f32, TelemetryError> {
    let idle = current
        .idle_100ns
        .checked_sub(previous.idle_100ns)
        .ok_or(TelemetryError::CounterReset(TelemetrySource::Cpu))?;
    let kernel = current
        .kernel_100ns
        .checked_sub(previous.kernel_100ns)
        .ok_or(TelemetryError::CounterReset(TelemetrySource::Cpu))?;
    let user = current
        .user_100ns
        .checked_sub(previous.user_100ns)
        .ok_or(TelemetryError::CounterReset(TelemetrySource::Cpu))?;
    let total = kernel
        .checked_add(user)
        .ok_or(TelemetryError::InvalidCounter(TelemetrySource::Cpu))?;
    if total == 0 || idle > total {
        return Err(TelemetryError::InvalidCounter(TelemetrySource::Cpu));
    }
    let busy = total - idle;
    Ok(((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32)
}

fn read_cpu_times() -> Result<CpuTimes, TelemetryError> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Cpu,
            code: unsafe { GetLastError() },
        });
    }
    Ok(CpuTimes {
        idle_100ns: filetime_value(idle),
        kernel_100ns: filetime_value(kernel),
        user_100ns: filetime_value(user),
    })
}

fn read_memory() -> Result<MemoryReading, TelemetryError> {
    let mut raw = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..MEMORYSTATUSEX::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut raw) } == 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Memory,
            code: unsafe { GetLastError() },
        });
    }
    if raw.ullTotalPhys == 0 || raw.ullAvailPhys > raw.ullTotalPhys {
        return Err(TelemetryError::InvalidCapacity(TelemetrySource::Memory));
    }
    let used = raw.ullTotalPhys - raw.ullAvailPhys;
    Ok(MemoryReading {
        status: ReadingStatus::Fresh,
        total_bytes: Some(raw.ullTotalPhys),
        available_bytes: Some(raw.ullAvailPhys),
        used_bytes: Some(used),
        used_percent: Some((used as f64 / raw.ullTotalPhys as f64 * 100.0) as f32),
        windows_load_percent: Some(raw.dwMemoryLoad as f32),
        error: None,
    })
}

fn read_disk(root: &str) -> Result<DiskReading, TelemetryError> {
    let path = wide_path(root);
    let mut available = 0;
    let mut total = 0;
    let mut free = 0;
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, &mut total, &mut free) } == 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Disk,
            code: unsafe { GetLastError() },
        });
    }
    if total == 0 || free > total {
        return Err(TelemetryError::InvalidCapacity(TelemetrySource::Disk));
    }
    let used = total - free;
    Ok(DiskReading {
        status: ReadingStatus::Fresh,
        total_bytes: Some(total),
        available_bytes: Some(available),
        free_bytes: Some(free),
        used_bytes: Some(used),
        used_percent: Some((used as f64 / total as f64 * 100.0) as f32),
        error: None,
    })
}

fn enumerate_drives() -> Result<Vec<DriveSnapshot>, TelemetryError> {
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(TelemetryError::Win32 {
            source: TelemetrySource::Drive,
            code: unsafe { GetLastError() },
        });
    }

    let mut drives = Vec::with_capacity(mask.count_ones() as usize);
    for index in 0..26u32 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + index as u8) as char);
        let path = wide_path(&root);
        let kind = drive_kind(unsafe { GetDriveTypeW(path.as_ptr()) });
        let disk = read_disk(&root).unwrap_or_else(disk_error);
        let label = read_volume_label(path.as_ptr());
        drives.push(DriveSnapshot {
            root: Arc::from(root),
            kind,
            label,
            disk,
        });
    }
    Ok(drives)
}

fn drive_kind(raw: u32) -> DriveKind {
    match raw {
        DRIVE_FIXED => DriveKind::Fixed,
        DRIVE_REMOVABLE => DriveKind::Removable,
        DRIVE_REMOTE => DriveKind::Remote,
        DRIVE_CDROM => DriveKind::CdRom,
        DRIVE_RAMDISK => DriveKind::RamDisk,
        other => DriveKind::Unknown(other),
    }
}

fn read_volume_label(path: *const u16) -> Option<Arc<str>> {
    let mut volume_name = [0u16; 256];
    let mut serial_number = 0u32;
    let mut maximum_component_length = 0u32;
    let mut filesystem_flags = 0u32;
    let mut filesystem_name = [0u16; 32];
    let success = unsafe {
        GetVolumeInformationW(
            path,
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
            &mut serial_number,
            &mut maximum_component_length,
            &mut filesystem_flags,
            filesystem_name.as_mut_ptr(),
            filesystem_name.len() as u32,
        )
    };
    if success == 0 {
        return None;
    }
    let length = volume_name
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(volume_name.len());
    Some(Arc::from(String::from_utf16_lossy(&volume_name[..length])))
}

fn disk_error(error: TelemetryError) -> DiskReading {
    DiskReading {
        status: status_for_error(error),
        total_bytes: None,
        available_bytes: None,
        free_bytes: None,
        used_bytes: None,
        used_percent: None,
        error: Some(error),
    }
}

fn status_for_error(error: TelemetryError) -> ReadingStatus {
    match error {
        TelemetryError::Win32 { .. } => ReadingStatus::Unavailable,
        TelemetryError::CounterReset(_) => ReadingStatus::Reset,
        TelemetryError::InvalidCounter(_) | TelemetryError::InvalidCapacity(_) => {
            ReadingStatus::Malformed
        }
    }
}

fn runtime_metric(status: ReadingStatus, percent: Option<f32>) -> crate::state::RuntimeMetric {
    use crate::state::RuntimeMetric;

    match status {
        ReadingStatus::Fresh => percent.map_or(RuntimeMetric::Unavailable, RuntimeMetric::Value),
        ReadingStatus::Priming => RuntimeMetric::Priming,
        ReadingStatus::Reset => RuntimeMetric::Reset,
        ReadingStatus::Unavailable => RuntimeMetric::Unavailable,
        ReadingStatus::Malformed => RuntimeMetric::Malformed,
    }
}

fn filetime_value(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

fn wide_path(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Turn a raw `ProcessorNameString` into a compact family-model name,
/// e.g. "AMD Ryzen 7 5700X3D 8-Core Processor" becomes "AMD Ryzen 7 5700X3D".
fn simplify_processor_name(raw: &str) -> Arc<str> {
    const FALLBACK: &str = "Processor";
    let mut cleaned = raw.trim().to_string();
    for marker in ["(R)", "(r)", "(TM)", "(tm)", "\u{00ae}", "\u{2122}"] {
        cleaned = cleaned.replace(marker, "");
    }
    let mut tokens: Vec<&str> = cleaned.split_whitespace().collect();

    // Drop trailing "Processor"/"CPU" words; the family-model prefix remains.
    loop {
        let Some(last) = tokens.last() else { break };
        let lower = last.to_lowercase();
        if lower == "processor" || lower == "cpu" {
            tokens.pop();
        } else {
            break;
        }
    }

    // Drop a trailing core-count suffix ("8-Core"/"8-Cores"). The core count
    // always follows the model number, never the reverse.
    loop {
        let Some(last) = tokens.last() else { break };
        let lower = last.to_lowercase();
        let is_core_suffix = lower.ends_with("-core") || lower.ends_with("-cores");
        let has_leading_digits = lower
            .split('-')
            .next()
            .is_some_and(|first| !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()));
        if is_core_suffix && has_leading_digits {
            tokens.pop();
        } else {
            break;
        }
    }

    let name = tokens.join(" ").trim().to_string();
    if name.is_empty() {
        Arc::from(FALLBACK)
    } else {
        Arc::from(name)
    }
}

/// Shorten a processor name to a compact brand + model label,
/// e.g. "AMD Ryzen 7 5700X3D 8-Core Processor" becomes "AMD 5700X3D".
pub fn display_processor_name(raw: &str) -> Arc<str> {
    const FALLBACK: &str = "Processor";
    let raw = simplify_processor_name(raw);
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let token = tokens[i];
        if token.eq_ignore_ascii_case("Ryzen") {
            // Drop "Ryzen <variant>" (e.g. "Ryzen 7"); keep the model.
            i += if i + 1 < tokens.len() { 2 } else { 1 };
            continue;
        }
        if token.eq_ignore_ascii_case("Ultra") {
            // Drop "Ultra <variant>" and its stand-alone number.
            i += 1;
            if i < tokens.len() && tokens[i].chars().all(|c| c.is_ascii_digit()) {
                i += 1;
            }
            continue;
        }
        if token.eq_ignore_ascii_case("Core") {
            i += 1;
            continue;
        }
        out.push(token);
        i += 1;
    }
    let name = out.join(" ").trim().to_string();
    if name.is_empty() {
        Arc::from(FALLBACK)
    } else {
        Arc::from(name)
    }
}

/// Shorten an adapter name to its family + model label,
/// e.g. "NVIDIA GeForce RTX 5090" becomes "RTX 5090".
pub fn display_gpu_name(raw: &str) -> String {
    const FALLBACK: &str = "Graphics";
    const FAMILY_TOKENS: [&str; 7] = ["RTX", "GTX", "RX", "Arc", "Vega", "FirePro", "Quadro"];
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    for (index, token) in tokens.iter().enumerate() {
        if FAMILY_TOKENS.iter().any(|family| token.eq_ignore_ascii_case(family)) {
            let kept = tokens[index..].join(" ").trim().to_string();
            if !kept.is_empty() {
                return kept;
            }
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        FALLBACK.to_string()
    } else {
        trimmed.to_string()
    }
}

fn read_processor_name() -> Arc<str> {
    const FALLBACK: &str = "Processor";
    const KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
    const VALUE: &str = "ProcessorNameString";
    let key = wide_path(KEY);
    let value = wide_path(VALUE);
    let mut byte_count = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut byte_count,
        )
    };
    if status != 0 || byte_count < 2 {
        return Arc::from(FALLBACK);
    }

    let mut buffer = vec![0u16; (byte_count as usize).div_ceil(size_of::<u16>())];
    let mut buffer_bytes = byte_count;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut buffer_bytes,
        )
    };
    if status != 0 {
        return Arc::from(FALLBACK);
    }

    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or_else(|| (buffer_bytes as usize / size_of::<u16>()).min(buffer.len()));
    let name = String::from_utf16_lossy(&buffer[..length]);
    let name = name.trim();
    if name.is_empty() {
        Arc::from(FALLBACK)
    } else {
        simplify_processor_name(name)
    }
}

/// Ask Win32 for the current processor frequency, in MHz.
fn read_cpu_frequency_mhz() -> Option<u32> {
    const KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
    const VALUE: &str = "~MHz";
    const MIN_PLAUSIBLE_MHZ: u32 = 100;
    const MAX_PLAUSIBLE_MHZ: u32 = 20_000;
    let key = wide_path(KEY);
    let value = wide_path(VALUE);
    let mut mhz = 0u32;
    let mut byte_count = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut mhz as *mut u32 as *mut std::ffi::c_void,
            &mut byte_count,
        )
    };
    if status != 0 || byte_count < size_of::<u32>() as u32 {
        return None;
    }
    (MIN_PLAUSIBLE_MHZ..=MAX_PLAUSIBLE_MHZ)
        .contains(&mhz)
        .then_some(mhz)
}

/// Compact label for a running frequency, e.g. "3.4 GHz" or "750 MHz".
pub fn cpu_frequency_label(mhz: Option<u32>) -> Option<String> {
    let mhz = mhz?;
    if mhz >= 1000 {
        Some(format!("{:.1} GHz", mhz as f64 / 1000.0))
    } else {
        Some(format!("{mhz} MHz"))
    }
}

fn worker_loop(
    disk_root: String,
    interval_ms: u64,
    deadline_ms: u64,
    commands: Receiver<WorkerCommand>,
    events: SyncSender<TelemetryWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
) {
    let started_at = Instant::now();
    let mut provider = SystemTelemetryProvider::new(disk_root);
    let mut scheduler = ProviderScheduler::new(interval_ms, deadline_ms);
    while let Ok(command) = commands.recv() {
        let now_ms = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match command {
            WorkerCommand::Poll { visible } => {
                scheduler.set_visible(now_ms, visible);
                let decision = scheduler.try_start(now_ms);
                let StartDecision::Started {
                    request_id,
                    generation,
                    ..
                } = decision
                else {
                    emit_event(
                        &events,
                        &dropped_events,
                        TelemetryWorkerEvent::Skipped(decision),
                    );
                    continue;
                };
                let snapshot = provider.collect();
                let completion_now = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match scheduler.complete(generation, request_id, completion_now) {
                    CompletionDisposition::Applied => {
                        emit_event(
                            &events,
                            &dropped_events,
                            TelemetryWorkerEvent::Snapshot {
                                request_id,
                                scheduler_generation: generation,
                                snapshot: Box::new(snapshot),
                            },
                        );
                    }
                    CompletionDisposition::TimedOut => {
                        emit_event(
                            &events,
                            &dropped_events,
                            TelemetryWorkerEvent::TimedOut {
                                request_id,
                                scheduler_generation: generation,
                                provider_generation: provider.generation(),
                            },
                        );
                    }
                    disposition => {
                        emit_event(
                            &events,
                            &dropped_events,
                            TelemetryWorkerEvent::Discarded {
                                request_id,
                                scheduler_generation: generation,
                                provider_generation: provider.generation(),
                                disposition,
                            },
                        );
                    }
                }
            }
            WorkerCommand::ReplaceDiskRoot(root) => {
                provider.replace_source(root);
                scheduler.replace_source(now_ms);
            }
            WorkerCommand::Shutdown => {
                scheduler.shutdown();
                break;
            }
        }
    }
}

fn emit_event(
    events: &SyncSender<TelemetryWorkerEvent>,
    dropped_events: &AtomicU64,
    event: TelemetryWorkerEvent,
) {
    if matches!(events.try_send(event), Err(TrySendError::Full(_))) {
        dropped_events.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CpuTimes, DriveKind, ReadingStatus, SystemTelemetryProvider, busiest_gpu_engine,
        cpu_frequency_label, cpu_usage_percent, display_gpu_name, display_processor_name,
        drive_kind, simplify_processor_name,
    };

    #[test]
    fn processor_name_strips_core_count_and_trademark_suffixes() {
        assert_eq!(
            &*simplify_processor_name("AMD Ryzen 7 5700X3D 8-Core Processor"),
            "AMD Ryzen 7 5700X3D"
        );
        assert_eq!(
            &*simplify_processor_name("Intel(R) Core(TM) i7-14700K"),
            "Intel Core i7-14700K"
        );
        assert_eq!(
            &*simplify_processor_name("Intel Xeon W-2155 6-Core Processor"),
            "Intel Xeon W-2155"
        );
        assert_eq!(
            &*simplify_processor_name("AMD Ryzen 9 5900X CPU"),
            "AMD Ryzen 9 5900X"
        );
        assert_eq!(
            &*simplify_processor_name("Intel Core Ultra 7 155H"),
            "Intel Core Ultra 7 155H"
        );
        assert_eq!(
            &*simplify_processor_name("  AMD   Ryzen  7   5700X3D  8-Core  Processor  "),
            "AMD Ryzen 7 5700X3D"
        );
        assert_eq!(&*simplify_processor_name(""), "Processor");
        assert_eq!(&*simplify_processor_name("   "), "Processor");
        assert_eq!(&*simplify_processor_name("Processor"), "Processor");
    }

    #[test]
    fn processor_name_shortens_to_brand_plus_model() {
        assert_eq!(&*display_processor_name("AMD Ryzen 7 5700X3D"), "AMD 5700X3D");
        assert_eq!(&*display_processor_name("AMD Ryzen 7 5700X3D 8-Core Processor"), "AMD 5700X3D");
        assert_eq!(&*display_processor_name("Intel Core i7-14700K"), "Intel i7-14700K");
        assert_eq!(&*display_processor_name("Intel Core Ultra 7 155H"), "Intel 155H");
        assert_eq!(&*display_processor_name("AMD EPYC 7543P"), "AMD EPYC 7543P");
        assert_eq!(&*display_processor_name("Processor"), "Processor");
        assert_eq!(&*display_processor_name(""), "Processor");
    }

    #[test]
    fn gpu_name_shortens_to_family_and_model() {
        assert_eq!(display_gpu_name("NVIDIA GeForce RTX 5090"), "RTX 5090");
        assert_eq!(display_gpu_name("NVIDIA GeForce RTX 4090 16GB"), "RTX 4090 16GB");
        assert_eq!(display_gpu_name("AMD Radeon RX 7900 XTX"), "RX 7900 XTX");
        assert_eq!(display_gpu_name("Intel Arc A770"), "Arc A770");
        assert_eq!(display_gpu_name("Generic GPU"), "Generic GPU");
        assert_eq!(display_gpu_name(""), "Graphics");
        assert_eq!(display_gpu_name("   "), "Graphics");
    }

    #[test]
    fn cpu_frequency_label_formats_hertz_and_megahertz() {
        assert_eq!(cpu_frequency_label(Some(3400)).as_deref(), Some("3.4 GHz"));
        assert_eq!(cpu_frequency_label(Some(750)).as_deref(), Some("750 MHz"));
        assert_eq!(cpu_frequency_label(None), None);
        assert_eq!(cpu_frequency_label(Some(0)).as_deref(), Some("0 MHz"));
    }

    #[test]
    fn cpu_usage_uses_kernel_plus_user_and_subtracts_idle() {
        let previous = CpuTimes {
            idle_100ns: 100,
            kernel_100ns: 400,
            user_100ns: 200,
        };
        let current = CpuTimes {
            idle_100ns: 175,
            kernel_100ns: 600,
            user_100ns: 300,
        };
        assert_eq!(cpu_usage_percent(previous, current).unwrap(), 75.0);
    }

    #[test]
    fn cpu_counter_reset_is_not_reported_as_zero() {
        let previous = CpuTimes {
            idle_100ns: 100,
            kernel_100ns: 400,
            user_100ns: 200,
        };
        let current = CpuTimes {
            idle_100ns: 90,
            kernel_100ns: 500,
            user_100ns: 250,
        };
        assert!(matches!(
            cpu_usage_percent(previous, current),
            Err(super::TelemetryError::CounterReset(
                super::TelemetrySource::Cpu
            ))
        ));
    }

    #[test]
    fn provider_first_cpu_sample_is_explicitly_priming() {
        let mut provider = SystemTelemetryProvider::new("C:\\");
        let first = provider.collect();
        assert_eq!(first.cpu.status, ReadingStatus::Priming);
        assert!(first.cpu.percent.is_none());
        assert_eq!(first.generation, 1);
    }

    #[test]
    fn drive_type_mapping_is_explicit() {
        assert_eq!(drive_kind(3), DriveKind::Fixed);
        assert_eq!(drive_kind(2), DriveKind::Removable);
        assert_eq!(drive_kind(4), DriveKind::Remote);
        assert_eq!(drive_kind(5), DriveKind::CdRom);
        assert_eq!(drive_kind(6), DriveKind::RamDisk);
        assert_eq!(drive_kind(99), DriveKind::Unknown(99));
    }

    #[test]
    fn gpu_usage_chooses_the_busiest_engine_without_summing_percentages() {
        assert_eq!(busiest_gpu_engine(&[12.5, 73.25, 41.0]).unwrap(), 73.25);
    }

    #[test]
    fn gpu_usage_rejects_non_finite_or_out_of_range_values() {
        assert!(matches!(
            busiest_gpu_engine(&[f64::NAN]),
            Err(super::TelemetryError::InvalidCounter(
                super::TelemetrySource::Gpu
            ))
        ));
        assert!(matches!(
            busiest_gpu_engine(&[101.0]),
            Err(super::TelemetryError::InvalidCounter(
                super::TelemetrySource::Gpu
            ))
        ));
    }
}

#[cfg(not(windows))]
compile_error!("system telemetry is Windows-only");
