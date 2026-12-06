#![cfg(windows)]

//! Bounded Windows process sampling kept outside the UI thread.

use std::{
    cmp::Ordering,
    collections::HashMap,
    mem::size_of,
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    thread,
    time::Instant,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        SystemInformation::{GetSystemInfo, SYSTEM_INFO},
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
        },
    },
};

use crate::scheduling::{CompletionDisposition, ProviderScheduler, StartDecision};
use crate::state::{ProcessRow, RuntimeMetric, RuntimeProcessSnapshot, SnapshotStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessSampleStatus {
    Fresh,
    Priming,
    Reset,
    Unavailable,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessCpuReading {
    pub status: ProcessSampleStatus,
    pub percent: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcessReading {
    pub pid: u32,
    pub name: Arc<str>,
    pub cpu: ProcessCpuReading,
    pub working_set_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcessSnapshot {
    pub generation: u64,
    pub status: ProcessSampleStatus,
    pub processes: Vec<ProcessReading>,
    pub memory_processes: Vec<ProcessReading>,
    pub inaccessible_count: u32,
    pub truncated: bool,
}

impl ProcessSnapshot {
    fn from_readings(
        generation: u64,
        status: ProcessSampleStatus,
        mut processes: Vec<ProcessReading>,
        inaccessible_count: u32,
        max_processes: usize,
    ) -> Self {
        let memory_processes = top_memory_processes(&processes);
        processes.sort_by(|left, right| {
            right
                .cpu
                .percent
                .partial_cmp(&left.cpu.percent)
                .unwrap_or(Ordering::Equal)
        });
        let truncated = processes.len() > max_processes;
        processes.truncate(max_processes);
        Self {
            generation,
            status,
            processes,
            memory_processes,
            inaccessible_count,
            truncated,
        }
    }

    pub fn into_runtime_snapshot(self, max_rows: usize) -> RuntimeProcessSnapshot {
        let process_count = self.processes.len();
        let truncated = self.truncated || process_count > max_rows.max(1);
        let rows = self
            .processes
            .into_iter()
            .take(max_rows.max(1))
            .map(runtime_row)
            .collect();
        RuntimeProcessSnapshot {
            generation: self.generation,
            status: runtime_status(self.status),
            rows,
            memory_rows: self.memory_processes.into_iter().map(runtime_row).collect(),
            inaccessible_count: self.inaccessible_count,
            truncated,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessWorkerCommandError {
    QueueFull,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProcessWorkerEvent {
    Snapshot {
        request_id: u64,
        scheduler_generation: u64,
        snapshot: Box<ProcessSnapshot>,
    },
    Skipped(StartDecision),
    TimedOut {
        request_id: u64,
        scheduler_generation: u64,
        process_generation: u64,
    },
    Discarded {
        request_id: u64,
        scheduler_generation: u64,
        process_generation: u64,
        disposition: CompletionDisposition,
    },
}

pub struct ProcessSampler {
    max_processes: usize,
    logical_cpu_count: usize,
    generation: u64,
    previous: HashMap<u32, ProcessBaseline>,
    last_sample_ms: Option<u64>,
}

impl ProcessSampler {
    pub fn new(max_processes: usize) -> Self {
        let mut system_info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        unsafe { GetSystemInfo(&mut system_info) };
        Self {
            max_processes: max_processes.max(1),
            logical_cpu_count: (system_info.dwNumberOfProcessors as usize).max(1),
            generation: 1,
            previous: HashMap::new(),
            last_sample_ms: None,
        }
    }

    pub fn max_processes(&self) -> usize {
        self.max_processes
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn replace_source(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.previous.clear();
        self.last_sample_ms = None;
    }

    pub fn sample(&mut self, now_ms: u64) -> ProcessSnapshot {
        let elapsed_ms = self
            .last_sample_ms
            .map(|previous| now_ms.saturating_sub(previous));

        let enumeration = enumerate_processes();
        let (records, inaccessible_count) = match enumeration {
            Ok(result) => (result.records, result.inaccessible_count),
            Err(_) => {
                self.previous.clear();
                self.last_sample_ms = None;
                return ProcessSnapshot {
                    generation: self.generation,
                    status: ProcessSampleStatus::Unavailable,
                    processes: Vec::new(),
                    memory_processes: Vec::new(),
                    inaccessible_count: 0,
                    truncated: false,
                };
            }
        };
        self.last_sample_ms = Some(now_ms);

        let mut next = HashMap::with_capacity(records.len());
        let mut processes = Vec::with_capacity(records.len());
        for record in records {
            let cpu = process_cpu_reading(
                self.previous.get(&record.pid),
                &record,
                elapsed_ms,
                self.logical_cpu_count,
            );
            next.insert(
                record.pid,
                ProcessBaseline {
                    creation_100ns: record.creation_100ns,
                    kernel_100ns: record.kernel_100ns,
                    user_100ns: record.user_100ns,
                },
            );
            processes.push(ProcessReading {
                pid: record.pid,
                name: record.name,
                cpu,
                working_set_bytes: record.working_set_bytes,
                private_bytes: record.private_bytes,
            });
        }
        self.previous = next;
        ProcessSnapshot::from_readings(
            self.generation,
            if elapsed_ms.is_some() {
                ProcessSampleStatus::Fresh
            } else {
                ProcessSampleStatus::Priming
            },
            processes,
            inaccessible_count,
            self.max_processes,
        )
    }
}

#[derive(Debug)]
pub struct ProcessTelemetryWorker {
    commands: SyncSender<ProcessWorkerCommand>,
    events: Receiver<ProcessWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ProcessTelemetryWorker {
    pub fn start(max_processes: usize, interval_ms: u64, deadline_ms: u64) -> Result<Self, String> {
        let (command_tx, command_rx) = sync_channel(4);
        let (event_tx, event_rx) = sync_channel(4);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let worker_dropped_events = Arc::clone(&dropped_events);
        let thread = thread::Builder::new()
            .name("darkboard-processes".to_string())
            .spawn(move || {
                worker_loop(
                    max_processes,
                    interval_ms,
                    deadline_ms,
                    command_rx,
                    event_tx,
                    worker_dropped_events,
                )
            })
            .map_err(|error| format!("process worker spawn failed: {error}"))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            dropped_events,
            thread: Some(thread),
        })
    }

    pub fn request_poll(&self, visible: bool) -> Result<(), ProcessWorkerCommandError> {
        self.send_poll(visible, false)
    }

    pub fn request_poll_with_fresh_baseline(&self) -> Result<(), ProcessWorkerCommandError> {
        self.send_poll(true, true)
    }

    fn send_poll(
        &self,
        visible: bool,
        fresh_baseline: bool,
    ) -> Result<(), ProcessWorkerCommandError> {
        self.commands
            .try_send(ProcessWorkerCommand::Poll {
                visible,
                fresh_baseline,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => ProcessWorkerCommandError::QueueFull,
                TrySendError::Disconnected(_) => ProcessWorkerCommandError::Disconnected,
            })
    }

    pub fn try_recv(&self) -> Option<ProcessWorkerEvent> {
        self.events.try_recv().ok()
    }

    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events.load(AtomicOrdering::Acquire)
    }
}

impl Drop for ProcessTelemetryWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(ProcessWorkerCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum ProcessWorkerCommand {
    Poll { visible: bool, fresh_baseline: bool },
    Shutdown,
}

#[derive(Clone, Copy)]
struct ProcessBaseline {
    creation_100ns: u64,
    kernel_100ns: u64,
    user_100ns: u64,
}

struct RawProcess {
    pid: u32,
    name: Arc<str>,
    creation_100ns: u64,
    kernel_100ns: u64,
    user_100ns: u64,
    working_set_bytes: Option<u64>,
    private_bytes: Option<u64>,
}

struct Enumeration {
    records: Vec<RawProcess>,
    inaccessible_count: u32,
}

fn process_cpu_reading(
    previous: Option<&ProcessBaseline>,
    current: &RawProcess,
    elapsed_ms: Option<u64>,
    logical_cpu_count: usize,
) -> ProcessCpuReading {
    let Some(elapsed_ms) = elapsed_ms else {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Priming,
            percent: None,
        };
    };
    let Some(previous) = previous else {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Priming,
            percent: None,
        };
    };
    if previous.creation_100ns != current.creation_100ns {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Priming,
            percent: None,
        };
    }
    if elapsed_ms == 0 {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Malformed,
            percent: None,
        };
    }
    let Some(kernel_delta) = current.kernel_100ns.checked_sub(previous.kernel_100ns) else {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Reset,
            percent: None,
        };
    };
    let Some(user_delta) = current.user_100ns.checked_sub(previous.user_100ns) else {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Reset,
            percent: None,
        };
    };
    let Some(total_delta) = kernel_delta.checked_add(user_delta) else {
        return ProcessCpuReading {
            status: ProcessSampleStatus::Malformed,
            percent: None,
        };
    };
    // Per-core convention: 100% is one core fully busy, so a multi-threaded process can
    // exceed 100% up to cores * 100. Dividing by the core count squeezed every process into
    // single digits on a 16-thread machine and made the ranking unreadable.
    let elapsed_100ns = elapsed_ms as f64 * 10_000.0;
    let ceiling = 100.0 * (logical_cpu_count.max(1) as f64);
    let percent = ((total_delta as f64 / elapsed_100ns) * 100.0).clamp(0.0, ceiling) as f32;
    ProcessCpuReading {
        status: ProcessSampleStatus::Fresh,
        percent: Some(percent),
    }
}

fn top_memory_processes(processes: &[ProcessReading]) -> Vec<ProcessReading> {
    let mut leaders: [Option<&ProcessReading>; 3] = [None; 3];
    for process in processes {
        if process.working_set_bytes.is_none() {
            continue;
        }
        if let Some(index) = leaders.iter().position(|leader| {
            leader.is_none_or(|leader| leader.working_set_bytes < process.working_set_bytes)
        }) {
            leaders[index..].rotate_right(1);
            leaders[index] = Some(process);
        }
    }
    leaders.into_iter().flatten().cloned().collect()
}

fn runtime_row(process: ProcessReading) -> ProcessRow {
    ProcessRow {
        pid: process.pid,
        name: process.name.to_string(),
        cpu: runtime_metric(process.cpu),
        working_set_bytes: process.working_set_bytes,
    }
}

fn runtime_metric(reading: ProcessCpuReading) -> RuntimeMetric {
    match reading.status {
        ProcessSampleStatus::Fresh => reading
            .percent
            .map_or(RuntimeMetric::Unavailable, RuntimeMetric::Value),
        ProcessSampleStatus::Priming => RuntimeMetric::Priming,
        ProcessSampleStatus::Reset => RuntimeMetric::Reset,
        ProcessSampleStatus::Unavailable => RuntimeMetric::Unavailable,
        ProcessSampleStatus::Malformed => RuntimeMetric::Malformed,
    }
}

fn runtime_status(status: ProcessSampleStatus) -> SnapshotStatus {
    match status {
        ProcessSampleStatus::Fresh => SnapshotStatus::Fresh,
        ProcessSampleStatus::Priming | ProcessSampleStatus::Reset => SnapshotStatus::Stale,
        ProcessSampleStatus::Unavailable => SnapshotStatus::Unavailable,
        ProcessSampleStatus::Malformed => SnapshotStatus::Malformed,
    }
}

fn enumerate_processes() -> Result<Enumeration, u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    let snapshot = OwnedHandle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return Err(unsafe { GetLastError() });
    }

    let mut records = Vec::new();
    let mut inaccessible_count: u32 = 0;
    loop {
        match read_process(&entry) {
            Some(record) => records.push(record),
            None => inaccessible_count = inaccessible_count.saturating_add(1),
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    Ok(Enumeration {
        records,
        inaccessible_count,
    })
}

fn read_process(entry: &PROCESSENTRY32W) -> Option<RawProcess> {
    // Protected processes answer query-limited opens but not VM_READ, so drop that right
    // before giving up on the sample: CPU time is the more useful half of the row.
    let handle = open_process(
        entry.th32ProcessID,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
    )
    .or_else(|| open_process(entry.th32ProcessID, PROCESS_QUERY_LIMITED_INFORMATION))?;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }

    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..PROCESS_MEMORY_COUNTERS_EX::default()
    };
    // Fails on the query-limited-only handle; the row then keeps CPU and reports memory as
    // unavailable instead of the process disappearing from the ranking.
    let memory_ok = unsafe {
        GetProcessMemoryInfo(
            handle.0,
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
    } != 0;
    let name_length = entry
        .szExeFile
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(entry.szExeFile.len());
    Some(RawProcess {
        pid: entry.th32ProcessID,
        name: Arc::from(String::from_utf16_lossy(&entry.szExeFile[..name_length])),
        creation_100ns: filetime_value(creation),
        kernel_100ns: filetime_value(kernel),
        user_100ns: filetime_value(user),
        working_set_bytes: memory_ok.then_some(counters.WorkingSetSize as u64),
        private_bytes: memory_ok.then_some(counters.PrivateUsage as u64),
    })
}

fn open_process(pid: u32, access: u32) -> Option<OwnedHandle> {
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    Some(OwnedHandle(handle))
}

fn filetime_value(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn worker_loop(
    max_processes: usize,
    interval_ms: u64,
    deadline_ms: u64,
    commands: Receiver<ProcessWorkerCommand>,
    events: SyncSender<ProcessWorkerEvent>,
    dropped_events: Arc<AtomicU64>,
) {
    let started_at = Instant::now();
    let mut sampler = ProcessSampler::new(max_processes);
    let mut scheduler = ProviderScheduler::new(interval_ms, deadline_ms);
    while let Ok(command) = commands.recv() {
        let now_ms = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match command {
            ProcessWorkerCommand::Poll {
                visible,
                fresh_baseline,
            } => {
                scheduler.set_visible(now_ms, visible);
                if fresh_baseline {
                    sampler.replace_source();
                    scheduler.replace_source(now_ms);
                }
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
                        ProcessWorkerEvent::Skipped(decision),
                    );
                    continue;
                };
                let snapshot = sampler.sample(now_ms);
                let completion_now = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                match scheduler.complete(generation, request_id, completion_now) {
                    CompletionDisposition::Applied => emit_event(
                        &events,
                        &dropped_events,
                        ProcessWorkerEvent::Snapshot {
                            request_id,
                            scheduler_generation: generation,
                            snapshot: Box::new(snapshot),
                        },
                    ),
                    CompletionDisposition::TimedOut => emit_event(
                        &events,
                        &dropped_events,
                        ProcessWorkerEvent::TimedOut {
                            request_id,
                            scheduler_generation: generation,
                            process_generation: sampler.generation(),
                        },
                    ),
                    disposition => emit_event(
                        &events,
                        &dropped_events,
                        ProcessWorkerEvent::Discarded {
                            request_id,
                            scheduler_generation: generation,
                            process_generation: sampler.generation(),
                            disposition,
                        },
                    ),
                }
            }
            ProcessWorkerCommand::Shutdown => {
                scheduler.shutdown();
                break;
            }
        }
    }
}

fn emit_event(
    events: &SyncSender<ProcessWorkerEvent>,
    dropped_events: &AtomicU64,
    event: ProcessWorkerEvent,
) {
    if matches!(events.try_send(event), Err(TrySendError::Full(_))) {
        dropped_events.fetch_add(1, AtomicOrdering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ProcessBaseline, ProcessCpuReading, ProcessReading, ProcessSampleStatus, ProcessSnapshot,
        RawProcess, process_cpu_reading,
    };
    use std::sync::Arc;

    fn raw(creation_100ns: u64, kernel_100ns: u64, user_100ns: u64) -> RawProcess {
        RawProcess {
            pid: 1,
            name: Arc::from("test.exe"),
            creation_100ns,
            kernel_100ns,
            user_100ns,
            working_set_bytes: Some(1),
            private_bytes: Some(2),
        }
    }

    #[test]
    fn memory_leaders_are_selected_before_the_cpu_cap() {
        let reading = |pid, cpu, working_set_bytes| ProcessReading {
            pid,
            name: Arc::from("test.exe"),
            cpu: ProcessCpuReading {
                status: ProcessSampleStatus::Fresh,
                percent: Some(cpu),
            },
            working_set_bytes,
            private_bytes: None,
        };
        let snapshot = ProcessSnapshot::from_readings(
            1,
            ProcessSampleStatus::Fresh,
            vec![
                reading(1, 25.0, Some(100)),
                reading(2, 0.5, Some(5_000)),
                reading(3, 50.0, None),
                reading(4, 10.0, Some(300)),
                reading(5, 5.0, Some(200)),
            ],
            0,
            2,
        )
        .into_runtime_snapshot(2);

        assert_eq!(
            snapshot.rows.iter().map(|row| row.pid).collect::<Vec<_>>(),
            [3, 1]
        );
        assert_eq!(
            snapshot
                .memory_rows
                .iter()
                .map(|row| row.pid)
                .collect::<Vec<_>>(),
            [2, 4, 5]
        );
        assert!(snapshot.truncated);
    }

    #[test]
    fn process_cpu_is_priming_without_a_baseline() {
        let current = raw(1, 200, 100);
        let reading = process_cpu_reading(None, &current, Some(1_000), 1);
        assert_eq!(reading.status, ProcessSampleStatus::Priming);
        assert_eq!(reading.percent, None);
    }

    #[test]
    fn process_cpu_uses_wall_time_and_rejects_counter_reset() {
        let previous = ProcessBaseline {
            creation_100ns: 1,
            kernel_100ns: 100,
            user_100ns: 100,
        };
        let current = raw(1, 500_100, 500_100);
        let reading = process_cpu_reading(Some(&previous), &current, Some(1_000), 1);
        assert_eq!(reading.status, ProcessSampleStatus::Fresh);
        assert_eq!(reading.percent, Some(10.0));

        let reset = raw(1, 90, 1_100);
        let reading = process_cpu_reading(Some(&previous), &reset, Some(1_000), 1);
        assert_eq!(reading.status, ProcessSampleStatus::Reset);
        assert_eq!(reading.percent, None);
    }

    #[test]
    fn process_reuse_with_a_new_creation_time_reprimes() {
        let previous = ProcessBaseline {
            creation_100ns: 1,
            kernel_100ns: 100,
            user_100ns: 100,
        };
        let current = raw(2, 2_100, 1_100);
        let reading = process_cpu_reading(Some(&previous), &current, Some(1_000), 1);
        assert_eq!(reading.status, ProcessSampleStatus::Priming);
        assert_eq!(reading.percent, None);
    }

    #[test]
    fn process_cpu_is_reported_per_logical_core() {
        let previous = ProcessBaseline {
            creation_100ns: 1,
            kernel_100ns: 0,
            user_100ns: 0,
        };
        let one_core_full_for_one_second = raw(1, 10_000_000, 0);
        let reading = process_cpu_reading(
            Some(&previous),
            &one_core_full_for_one_second,
            Some(1_000),
            4,
        );
        assert_eq!(reading.status, ProcessSampleStatus::Fresh);
        assert_eq!(reading.percent, Some(100.0));
    }

    #[test]
    fn process_cpu_spans_cores_up_to_the_logical_ceiling() {
        let previous = ProcessBaseline {
            creation_100ns: 1,
            kernel_100ns: 0,
            user_100ns: 0,
        };
        let multiple_cores_over_one_second = raw(1, 30_000_000, 0);
        let reading = process_cpu_reading(
            Some(&previous),
            &multiple_cores_over_one_second,
            Some(1_000),
            2,
        );
        assert_eq!(reading.status, ProcessSampleStatus::Fresh);
        assert_eq!(reading.percent, Some(200.0));
    }
}

#[cfg(not(windows))]
compile_error!("process sampler is Windows-only");
