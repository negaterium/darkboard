#![cfg(windows)]

//! Worker-owned Windows network and disk-I/O counters.
//!
//! Network counters are cumulative interface octets and are converted to bytes per second in
//! this worker. Disk counters use the English PDH `PhysicalDisk(_Total)` bytes/sec counters. No
//! native call in this module runs on the UI thread.

use std::{
    ptr::{null, null_mut},
    slice,
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

use windows_sys::Win32::{
    NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2},
    System::Performance::{
        PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE, PDH_FMT_LARGE,
        PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
        PdhGetFormattedCounterValue, PdhOpenQueryW,
    },
};

use crate::{
    rates::{ByteCounters, ByteRates, RateError, RateStatus, rates_from_counters},
    scheduling::{CompletionDisposition, ProviderScheduler, StartDecision},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoSource {
    Network,
    Disk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    Win32 { source: IoSource, code: u32 },
    CounterReset(IoSource),
    InvalidCounter(IoSource),
    InvalidInterval(IoSource),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IoSnapshot {
    pub generation: u64,
    pub network: ByteRates,
    pub disk: ByteRates,
}

impl IoSnapshot {
    /// Convert the platform reading into the bounded, platform-neutral state surface.
    pub fn into_runtime_snapshot(self) -> crate::state::RuntimeIoSnapshot {
        let network_receive = runtime_rate(self.network.status, self.network.first_per_second);
        let network_transmit = runtime_rate(self.network.status, self.network.second_per_second);
        let disk_read = runtime_rate(self.disk.status, self.disk.first_per_second);
        let disk_write = runtime_rate(self.disk.status, self.disk.second_per_second);
        crate::state::RuntimeIoSnapshot {
            generation: self.generation,
            network_receive,
            network_transmit,
            disk_read,
            disk_write,
            status: runtime_status([network_receive, network_transmit, disk_read, disk_write]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoWorkerCommandError {
    QueueFull,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq)]
pub enum IoWorkerEvent {
    Snapshot {
        request_id: u64,
        scheduler_generation: u64,
        snapshot: Box<IoSnapshot>,
    },
    Skipped(StartDecision),
    TimedOut {
        request_id: u64,
        scheduler_generation: u64,
        io_generation: u64,
    },
    Discarded {
        request_id: u64,
        scheduler_generation: u64,
        io_generation: u64,
        disposition: CompletionDisposition,
    },
}

enum IoWorkerCommand {
    Poll { visible: bool },
    Reset,
    Shutdown,
}

/// Bounded, visibility-aware I/O worker. The worker owns all PDH and IP Helper state.
#[derive(Debug)]
pub struct IoTelemetryWorker {
    commands: SyncSender<IoWorkerCommand>,
    events: Receiver<IoWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<()>>,
}

impl IoTelemetryWorker {
    pub fn start(interval_ms: u64, deadline_ms: u64) -> Result<Self, String> {
        let (command_tx, command_rx) = sync_channel(4);
        let (event_tx, event_rx) = sync_channel(4);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let worker_dropped_events = Arc::clone(&dropped_events);
        let thread = thread::Builder::new()
            .name("darkboard-io".to_string())
            .spawn(move || {
                worker_loop(
                    interval_ms,
                    deadline_ms,
                    command_rx,
                    event_tx,
                    worker_dropped_events,
                )
            })
            .map_err(|error| format!("I/O worker spawn failed: {error}"))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            dropped_events,
            thread: Some(thread),
        })
    }

    /// Queue a non-blocking poll request. Redundant requests are safely dropped.
    pub fn request_poll(&self, visible: bool) -> Result<(), IoWorkerCommandError> {
        self.commands
            .try_send(IoWorkerCommand::Poll { visible })
            .map_err(|error| match error {
                TrySendError::Full(_) => IoWorkerCommandError::QueueFull,
                TrySendError::Disconnected(_) => IoWorkerCommandError::Disconnected,
            })
    }

    pub fn reset(&self) -> Result<(), IoWorkerCommandError> {
        self.commands
            .try_send(IoWorkerCommand::Reset)
            .map_err(|error| match error {
                TrySendError::Full(_) => IoWorkerCommandError::QueueFull,
                TrySendError::Disconnected(_) => IoWorkerCommandError::Disconnected,
            })
    }

    pub fn try_recv(&self) -> Option<IoWorkerEvent> {
        self.events.try_recv().ok()
    }

    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events.load(Ordering::Acquire)
    }
}

impl Drop for IoTelemetryWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(IoWorkerCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Provider state is deliberately kept separate from the worker transport so it can be tested
/// and replaced without coupling the UI to native handles.
pub struct IoTelemetryProvider {
    generation: u64,
    network_previous: Option<ByteCounters>,
    last_sample_ms: Option<u64>,
    disk: DiskIoSampler,
}

impl IoTelemetryProvider {
    pub fn new() -> Self {
        Self {
            generation: 1,
            network_previous: None,
            last_sample_ms: None,
            disk: DiskIoSampler::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn reset_source(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.network_previous = None;
        self.last_sample_ms = None;
        self.disk = DiskIoSampler::new();
    }

    pub fn collect(&mut self, now_ms: u64) -> IoSnapshot {
        let elapsed_ms = self
            .last_sample_ms
            .map(|previous| now_ms.saturating_sub(previous));
        self.last_sample_ms = Some(now_ms);

        let network = match read_network_counters() {
            Ok(current) => {
                let previous = self.network_previous.replace(current);
                match (previous, elapsed_ms) {
                    (None, _) => priming_rates(),
                    (Some(previous), Some(elapsed_ms)) => {
                        rates_from_counters(Some(previous), current, elapsed_ms)
                            .unwrap_or_else(|error| error_rates(IoSource::Network, error))
                    }
                    (Some(_), None) => priming_rates(),
                }
            }
            Err(_) => {
                self.network_previous = None;
                unavailable_rates()
            }
        };

        IoSnapshot {
            generation: self.generation,
            network,
            disk: self.disk.sample(),
        }
    }
}

impl Default for IoTelemetryProvider {
    fn default() -> Self {
        Self::new()
    }
}

struct DiskIoSampler {
    query: Option<PdhQuery>,
    primed: bool,
}

impl DiskIoSampler {
    fn new() -> Self {
        Self {
            query: PdhQuery::new().ok(),
            primed: false,
        }
    }

    fn sample(&mut self) -> ByteRates {
        let Some(query) = self.query.as_ref() else {
            return unavailable_rates();
        };

        let collect_status = unsafe { PdhCollectQueryData(query.handle) };
        if collect_status != 0 {
            return unavailable_rates();
        }
        if !self.primed {
            self.primed = true;
            return priming_rates();
        }

        let read = formatted_counter_value(query.read);
        let write = formatted_counter_value(query.write);
        match (read, write) {
            (Ok(read), Ok(write)) => ByteRates {
                status: RateStatus::Fresh,
                first_per_second: Some(read),
                second_per_second: Some(write),
            },
            (read, write) => {
                let status = if [read, write]
                    .into_iter()
                    .any(|value| matches!(value, Err(RateStatus::Malformed)))
                {
                    RateStatus::Malformed
                } else {
                    RateStatus::Unavailable
                };
                status_rates(status)
            }
        }
    }
}

struct PdhQuery {
    handle: PDH_HQUERY,
    read: PDH_HCOUNTER,
    write: PDH_HCOUNTER,
}

impl PdhQuery {
    fn new() -> Result<Self, u32> {
        let mut handle: PDH_HQUERY = null_mut();
        let status = unsafe { PdhOpenQueryW(null(), 0, &mut handle) };
        if status != 0 || handle.is_null() {
            return Err(status);
        }

        let read_path = wide_path(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec");
        let write_path = wide_path(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec");
        let mut read: PDH_HCOUNTER = null_mut();
        let mut write: PDH_HCOUNTER = null_mut();
        let read_status =
            unsafe { PdhAddEnglishCounterW(handle, read_path.as_ptr(), 0, &mut read) };
        let write_status =
            unsafe { PdhAddEnglishCounterW(handle, write_path.as_ptr(), 0, &mut write) };
        if read_status != 0 || write_status != 0 || read.is_null() || write.is_null() {
            unsafe {
                let _ = PdhCloseQuery(handle);
            }
            return Err(if read_status != 0 {
                read_status
            } else {
                write_status
            });
        }

        Ok(Self {
            handle,
            read,
            write,
        })
    }
}

impl Drop for PdhQuery {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = PdhCloseQuery(self.handle);
            }
        }
    }
}

fn read_network_counters() -> Result<ByteCounters, IoError> {
    let mut table: *mut MIB_IF_TABLE2 = null_mut();
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 || table.is_null() {
        return Err(IoError::Win32 {
            source: IoSource::Network,
            code: status,
        });
    }

    let result = unsafe {
        let count = (*table).NumEntries as usize;
        let rows = slice::from_raw_parts((*table).Table.as_ptr(), count);
        let mut receive = 0u64;
        let mut transmit = 0u64;
        for row in rows {
            receive = receive
                .checked_add(row.InOctets)
                .ok_or(IoError::InvalidCounter(IoSource::Network))?;
            transmit = transmit
                .checked_add(row.OutOctets)
                .ok_or(IoError::InvalidCounter(IoSource::Network))?;
        }
        Ok(ByteCounters {
            first: receive,
            second: transmit,
        })
    };
    unsafe {
        FreeMibTable(table.cast());
    }
    result
}

fn formatted_counter_value(counter: PDH_HCOUNTER) -> Result<u64, RateStatus> {
    let mut counter_type = 0u32;
    let mut value = PDH_FMT_COUNTERVALUE::default();
    let status = unsafe {
        PdhGetFormattedCounterValue(counter, PDH_FMT_LARGE, &mut counter_type, &mut value)
    };
    if status != 0 || !matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA) {
        return Err(RateStatus::Unavailable);
    }
    let large = unsafe { value.Anonymous.largeValue };
    if large < 0 {
        return Err(RateStatus::Malformed);
    }
    Ok(large as u64)
}

fn priming_rates() -> ByteRates {
    ByteRates {
        status: RateStatus::Priming,
        first_per_second: None,
        second_per_second: None,
    }
}

fn unavailable_rates() -> ByteRates {
    status_rates(RateStatus::Unavailable)
}

fn status_rates(status: RateStatus) -> ByteRates {
    ByteRates {
        status,
        first_per_second: None,
        second_per_second: None,
    }
}

fn error_rates(_source: IoSource, error: RateError) -> ByteRates {
    let status = match error {
        RateError::CounterReset => RateStatus::Reset,
        RateError::InvalidInterval => RateStatus::Malformed,
    };
    ByteRates {
        status,
        first_per_second: None,
        second_per_second: None,
    }
}

fn runtime_rate(status: RateStatus, value: Option<u64>) -> crate::state::RuntimeRate {
    use crate::state::RuntimeRate;

    match status {
        RateStatus::Fresh => value.map_or(RuntimeRate::Unavailable, RuntimeRate::Value),
        RateStatus::Priming => RuntimeRate::Priming,
        RateStatus::Reset => RuntimeRate::Reset,
        RateStatus::Unavailable => RuntimeRate::Unavailable,
        RateStatus::Malformed => RuntimeRate::Malformed,
    }
}

fn runtime_status(values: [crate::state::RuntimeRate; 4]) -> crate::state::SnapshotStatus {
    use crate::state::{RuntimeRate, SnapshotStatus};

    if values
        .iter()
        .any(|value| matches!(value, RuntimeRate::Malformed))
    {
        SnapshotStatus::Malformed
    } else if values
        .iter()
        .any(|value| matches!(value, RuntimeRate::Unavailable))
    {
        SnapshotStatus::Unavailable
    } else if values
        .iter()
        .any(|value| matches!(value, RuntimeRate::Priming | RuntimeRate::Reset))
    {
        SnapshotStatus::Stale
    } else {
        SnapshotStatus::Fresh
    }
}

fn wide_path(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn worker_loop(
    interval_ms: u64,
    deadline_ms: u64,
    commands: Receiver<IoWorkerCommand>,
    events: SyncSender<IoWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
) {
    let started_at = Instant::now();
    let mut provider = IoTelemetryProvider::new();
    let mut scheduler = ProviderScheduler::new(interval_ms, deadline_ms);
    while let Ok(command) = commands.recv() {
        let now_ms = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match command {
            IoWorkerCommand::Poll { visible } => {
                scheduler.set_visible(now_ms, visible);
                let decision = scheduler.try_start(now_ms);
                let StartDecision::Started {
                    request_id,
                    generation,
                    ..
                } = decision
                else {
                    emit_event(&events, &dropped_events, IoWorkerEvent::Skipped(decision));
                    continue;
                };
                let snapshot = provider.collect(now_ms);
                let completion_now = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match scheduler.complete(generation, request_id, completion_now) {
                    CompletionDisposition::Applied => emit_event(
                        &events,
                        &dropped_events,
                        IoWorkerEvent::Snapshot {
                            request_id,
                            scheduler_generation: generation,
                            snapshot: Box::new(snapshot),
                        },
                    ),
                    CompletionDisposition::TimedOut => emit_event(
                        &events,
                        &dropped_events,
                        IoWorkerEvent::TimedOut {
                            request_id,
                            scheduler_generation: generation,
                            io_generation: provider.generation(),
                        },
                    ),
                    disposition => emit_event(
                        &events,
                        &dropped_events,
                        IoWorkerEvent::Discarded {
                            request_id,
                            scheduler_generation: generation,
                            io_generation: provider.generation(),
                            disposition,
                        },
                    ),
                }
            }
            IoWorkerCommand::Reset => {
                provider.reset_source();
                scheduler.replace_source(now_ms);
            }
            IoWorkerCommand::Shutdown => {
                scheduler.shutdown();
                break;
            }
        }
    }
}

fn emit_event(
    events: &SyncSender<IoWorkerEvent>,
    dropped_events: &AtomicU64,
    event: IoWorkerEvent,
) {
    if matches!(events.try_send(event), Err(TrySendError::Full(_))) {
        dropped_events.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::{IoSource, IoTelemetryProvider, error_rates, priming_rates};
    use crate::rates::RateStatus;

    #[test]
    fn provider_generation_resets_when_source_is_replaced() {
        let mut provider = IoTelemetryProvider::new();
        assert_eq!(provider.generation(), 1);
        provider.reset_source();
        assert_eq!(provider.generation(), 2);
    }

    #[test]
    fn helper_states_keep_missing_rates_explicit() {
        assert_eq!(priming_rates().status, RateStatus::Priming);
        assert_eq!(
            error_rates(IoSource::Network, crate::rates::RateError::CounterReset).status,
            RateStatus::Reset
        );
        assert_eq!(
            error_rates(IoSource::Disk, crate::rates::RateError::InvalidInterval).status,
            RateStatus::Malformed
        );
    }
}

#[cfg(not(windows))]
compile_error!("I/O sampling is Windows-only");
