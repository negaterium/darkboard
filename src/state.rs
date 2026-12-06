use std::collections::VecDeque;

use crate::settings::{
    sanitize_temp_limit_c, DEFAULT_CPU_TEMP_LIMIT_C, DEFAULT_GPU_TEMP_LIMIT_C,
    DEFAULT_SEARCH_BROWSER, DEFAULT_SEARCH_URL,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DemoMetrics {
    pub cpu_percent: f32,
    pub memory_percent: f32,
    pub gpu_percent: f32,
    pub disk_percent: f32,
}

impl Default for DemoMetrics {
    fn default() -> Self {
        Self {
            cpu_percent: 12.0,
            memory_percent: 48.0,
            gpu_percent: 7.0,
            disk_percent: 62.0,
        }
    }
}

impl DemoMetrics {
    pub fn cpu_label(self) -> String {
        format!("CPU  {:.0}%", self.cpu_percent)
    }

    pub fn memory_label(self) -> String {
        format!("Memory  {:.0}%", self.memory_percent)
    }

    pub fn gpu_label(self) -> String {
        format!("GPU  {:.0}%", self.gpu_percent)
    }

    pub fn disk_label(self) -> String {
        format!("Disk C:  {:.0}%", self.disk_percent)
    }
}

/// A single live-provider percentage without pretending that a missing sample is zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RuntimeMetric {
    Value(f32),
    Priming,
    Reset,
    Unavailable,
    Malformed,
}

impl RuntimeMetric {
    pub fn value(self) -> Option<f32> {
        match self {
            Self::Value(value) => Some(value),
            Self::Priming | Self::Reset | Self::Unavailable | Self::Malformed => None,
        }
    }

    fn label(self, name: &str) -> String {
        match self {
            Self::Value(value) => format!("{name}  {value:.0}%"),
            Self::Priming => format!("{name}  ..."),
            Self::Reset => format!("{name}  --"),
            Self::Unavailable => format!("{name}  n/a"),
            Self::Malformed => format!("{name}  err"),
        }
    }
}

/// Platform-neutral state produced by a worker-owned live telemetry provider.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeTelemetrySnapshot {
    pub generation: u64,
    pub disk_root: String,
    pub cpu: RuntimeMetric,
    pub memory: RuntimeMetric,
    pub gpu: RuntimeMetric,
    pub disk: RuntimeMetric,
    pub status: SnapshotStatus,
}

impl RuntimeTelemetrySnapshot {
    pub fn metric_labels(&self) -> [String; 4] {
        [
            self.cpu.label("CPU"),
            self.memory.label("Memory"),
            self.gpu.label("GPU"),
            self.disk.label(&format!(
                "Disk {}",
                self.disk_root.trim_end_matches(['\\', '/'])
            )),
        ]
    }

    pub fn status_label(&self) -> String {
        let status = match self.status {
            SnapshotStatus::Fresh => "fresh",
            SnapshotStatus::Stale => "stale",
            SnapshotStatus::Unavailable => "unavailable",
            SnapshotStatus::Malformed => "malformed",
        };
        format!("Live telemetry · {status} · generation {}", self.generation)
    }

    #[cfg(feature = "telemetry-platform")]
    pub(crate) fn computed_status(&self) -> SnapshotStatus {
        if [self.cpu, self.memory, self.gpu, self.disk]
            .into_iter()
            .any(|metric| matches!(metric, RuntimeMetric::Malformed))
        {
            SnapshotStatus::Malformed
        } else if [self.cpu, self.memory, self.gpu, self.disk]
            .into_iter()
            .any(|metric| matches!(metric, RuntimeMetric::Unavailable))
        {
            SnapshotStatus::Unavailable
        } else if [self.cpu, self.memory, self.gpu, self.disk]
            .into_iter()
            .any(|metric| matches!(metric, RuntimeMetric::Priming | RuntimeMetric::Reset))
        {
            SnapshotStatus::Stale
        } else {
            SnapshotStatus::Fresh
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: String,
    pub cpu: RuntimeMetric,
    pub working_set_bytes: Option<u64>,
}

impl ProcessRow {
    pub fn label(&self) -> String {
        let cpu = match self.cpu {
            RuntimeMetric::Value(value) => format!("{value:.1}%"),
            RuntimeMetric::Priming => "...".to_string(),
            RuntimeMetric::Reset => "--".to_string(),
            RuntimeMetric::Unavailable => "n/a".to_string(),
            RuntimeMetric::Malformed => "err".to_string(),
        };
        let working_set = self.working_set_bytes.map_or_else(
            || "n/a".to_string(),
            |bytes| format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)),
        );
        format!(
            "{} (PID {}) · CPU {} · WS {}",
            self.name, self.pid, cpu, working_set
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeProcessSnapshot {
    pub generation: u64,
    pub status: SnapshotStatus,
    /// CPU-ranked rows, limited by the worker and display caps.
    pub rows: Vec<ProcessRow>,
    /// The three largest available working sets across the full sample.
    pub memory_rows: Vec<ProcessRow>,
    pub inaccessible_count: u32,
    pub truncated: bool,
}

impl RuntimeProcessSnapshot {
    pub fn row_labels(&self) -> Vec<String> {
        self.rows.iter().map(ProcessRow::label).collect()
    }

    pub fn status_label(&self) -> String {
        let status = match self.status {
            SnapshotStatus::Fresh => "fresh",
            SnapshotStatus::Stale => "stale",
            SnapshotStatus::Unavailable => "unavailable",
            SnapshotStatus::Malformed => "malformed",
        };
        let truncation = if self.truncated { " · capped" } else { "" };
        format!(
            "Process telemetry · {status} · {} rows · {} inaccessible{truncation}",
            self.rows.len(),
            self.inaccessible_count
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeRate {
    Value(u64),
    Priming,
    Reset,
    Unavailable,
    Malformed,
}

impl RuntimeRate {
    pub fn value(self) -> Option<u64> {
        match self {
            Self::Value(value) => Some(value),
            Self::Priming | Self::Reset | Self::Unavailable | Self::Malformed => None,
        }
    }

    fn label(self, name: &str) -> String {
        match self {
            Self::Value(value) => format!("{name} {}", format_bytes_per_second(value)),
            Self::Priming => format!("{name} ..."),
            Self::Reset => format!("{name} --"),
            Self::Unavailable => format!("{name} n/a"),
            Self::Malformed => format!("{name} err"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeIoSnapshot {
    pub generation: u64,
    pub network_receive: RuntimeRate,
    pub network_transmit: RuntimeRate,
    pub disk_read: RuntimeRate,
    pub disk_write: RuntimeRate,
    pub status: SnapshotStatus,
}

impl RuntimeIoSnapshot {
    pub fn row_labels(&self) -> Vec<String> {
        [
            self.network_receive.label("Net ↓"),
            self.network_transmit.label("Net ↑"),
            self.disk_read.label("Disk read"),
            self.disk_write.label("Disk write"),
        ]
        .into_iter()
        .collect()
    }

    pub fn status_label(&self) -> String {
        let status = match self.status {
            SnapshotStatus::Fresh => "fresh",
            SnapshotStatus::Stale => "stale",
            SnapshotStatus::Unavailable => "unavailable",
            SnapshotStatus::Malformed => "malformed",
        };
        format!("I/O telemetry · {status} · generation {}", self.generation)
    }
}

fn format_bytes_per_second(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1} GiB/s", bytes / GIB)
    } else if bytes >= MIB {
        format!("{:.1} MiB/s", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.1} KiB/s", bytes / KIB)
    } else {
        format!("{bytes:.0} B/s")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotStatus {
    Fresh,
    Stale,
    Unavailable,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TelemetrySnapshot {
    pub generation: u64,
    pub metrics: DemoMetrics,
    pub status: SnapshotStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppEvent {
    Telemetry(TelemetrySnapshot),
    RuntimeTelemetry(RuntimeTelemetrySnapshot),
    RuntimeTelemetryStatus {
        generation: u64,
        status: SnapshotStatus,
    },
    ProcessTelemetry(RuntimeProcessSnapshot),
    ProcessTelemetryStatus {
        generation: u64,
        status: SnapshotStatus,
    },
    IoTelemetry(RuntimeIoSnapshot),
    IoTelemetryStatus {
        generation: u64,
        status: SnapshotStatus,
    },
    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    GpuAdapters(crate::gpu_surface::RuntimeGpuAdapterSnapshot),
    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    GpuAdapterStatus {
        generation: u64,
        status: SnapshotStatus,
    },
    TabSelected(String),
    TextSizeChanged(bool),
    TemperatureLimitsChanged { cpu: f32, gpu: f32 },
    ThemeChanged(bool),
    AccentThemeChanged(String),
    RememberLastTabChanged(bool),
    UmbraVisibilityChanged(bool),
}

impl AppEvent {
    fn telemetry_domain(&self) -> Option<TelemetryDomain> {
        Some(match self {
            Self::Telemetry(_) => TelemetryDomain::Legacy,
            Self::RuntimeTelemetry(_) | Self::RuntimeTelemetryStatus { .. } => {
                TelemetryDomain::Runtime
            }
            Self::ProcessTelemetry(_) | Self::ProcessTelemetryStatus { .. } => {
                TelemetryDomain::Process
            }
            Self::IoTelemetry(_) | Self::IoTelemetryStatus { .. } => TelemetryDomain::Io,
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            Self::GpuAdapters(_) => TelemetryDomain::GpuAdapters,
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            Self::GpuAdapterStatus { .. } => TelemetryDomain::GpuAdapters,
            Self::TabSelected(_)
            | Self::TextSizeChanged(_)
            | Self::ThemeChanged(_)
            | Self::AccentThemeChanged(_)
            | Self::RememberLastTabChanged(_)
            | Self::UmbraVisibilityChanged(_)
            | Self::TemperatureLimitsChanged { .. } => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TelemetryDomain {
    Legacy,
    Runtime,
    Process,
    Io,
    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    GpuAdapters,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    Full,
}

#[derive(Debug)]
pub struct EventQueue<const CAPACITY: usize> {
    events: VecDeque<AppEvent>,
}

impl<const CAPACITY: usize> Default for EventQueue<CAPACITY> {
    fn default() -> Self {
        Self {
            events: VecDeque::with_capacity(CAPACITY),
        }
    }
}

impl<const CAPACITY: usize> EventQueue<CAPACITY> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn push(&mut self, event: AppEvent) -> Result<(), QueueError> {
        if let Some(domain) = event.telemetry_domain()
            && let Some(existing) = self
                .events
                .iter_mut()
                .find(|queued| queued.telemetry_domain() == Some(domain))
        {
            *existing = event;
            return Ok(());
        }

        if self.events.len() >= CAPACITY {
            return Err(QueueError::Full);
        }

        self.events.push_back(event);
        Ok(())
    }

    pub fn pop_front(&mut self) -> Option<AppEvent> {
        self.events.pop_front()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FakeClock {
    now_ms: u64,
}

impl FakeClock {
    pub fn now_ms(self) -> u64 {
        self.now_ms
    }

    pub fn advance_ms(&mut self, amount: u64) {
        self.now_ms = self.now_ms.saturating_add(amount);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FakeTelemetryProvider {
    metrics: DemoMetrics,
    generation: u64,
    interval_ms: u64,
    last_emit_ms: Option<u64>,
}

impl FakeTelemetryProvider {
    pub fn new(metrics: DemoMetrics, interval_ms: u64) -> Self {
        Self {
            metrics,
            generation: 1,
            interval_ms,
            last_emit_ms: None,
        }
    }

    pub fn replace_source(&mut self, metrics: DemoMetrics) {
        self.metrics = metrics;
        self.generation = self.generation.saturating_add(1);
        self.last_emit_ms = None;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn unavailable_snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            generation: self.generation,
            metrics: self.metrics,
            status: SnapshotStatus::Unavailable,
        }
    }

    pub fn poll<const CAPACITY: usize>(
        &mut self,
        now_ms: u64,
        visible: bool,
        queue: &mut EventQueue<CAPACITY>,
    ) -> Result<bool, QueueError> {
        if !visible
            || self
                .last_emit_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < self.interval_ms)
        {
            return Ok(false);
        }

        queue.push(AppEvent::Telemetry(TelemetrySnapshot {
            generation: self.generation,
            metrics: self.metrics,
            status: SnapshotStatus::Fresh,
        }))?;
        self.last_emit_ms = Some(now_ms);
        Ok(true)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DemoState {
    pub metrics: DemoMetrics,
    pub selected_tab: String,
    pub larger_text: bool,
    pub light_theme: bool,
    pub accent_theme: String,
    pub remember_last_tab: bool,
    pub umbra_open: bool,
    /// Upper temperature limits used for badges and the system-alert thresholds.
    pub cpu_temp_limit_c: f32,
    pub gpu_temp_limit_c: f32,
    pub search_browser: String,
    pub search_url: String,
    pub telemetry_generation: u64,
    pub telemetry_status: SnapshotStatus,
    pub runtime_telemetry: Option<RuntimeTelemetrySnapshot>,
    pub process_generation: u64,
    pub process_status: SnapshotStatus,
    pub runtime_processes: Option<RuntimeProcessSnapshot>,
    pub io_generation: u64,
    pub io_status: SnapshotStatus,
    pub runtime_io: Option<RuntimeIoSnapshot>,
    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    pub runtime_gpu_adapters: Option<crate::gpu_surface::RuntimeGpuAdapterSnapshot>,
}

impl Default for DemoState {
    fn default() -> Self {
        Self {
            metrics: DemoMetrics::default(),
            selected_tab: "Dashboard".to_string(),
            larger_text: false,
            light_theme: false,
            accent_theme: "cyan".to_string(),
            remember_last_tab: true,
            umbra_open: false,
            cpu_temp_limit_c: DEFAULT_CPU_TEMP_LIMIT_C,
            gpu_temp_limit_c: DEFAULT_GPU_TEMP_LIMIT_C,
            search_browser: DEFAULT_SEARCH_BROWSER.to_string(),
            search_url: DEFAULT_SEARCH_URL.to_string(),
            telemetry_generation: 0,
            telemetry_status: SnapshotStatus::Fresh,
            runtime_telemetry: None,
            process_generation: 0,
            process_status: SnapshotStatus::Fresh,
            runtime_processes: None,
            io_generation: 0,
            io_status: SnapshotStatus::Fresh,
            runtime_io: None,
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            runtime_gpu_adapters: None,
        }
    }
}

impl DemoState {
    pub fn apply(&mut self, event: AppEvent) {
        match event {
            AppEvent::Telemetry(snapshot) if snapshot.generation >= self.telemetry_generation => {
                self.metrics = snapshot.metrics;
                self.telemetry_generation = snapshot.generation;
                self.telemetry_status = snapshot.status;
                self.runtime_telemetry = None;
            }
            AppEvent::Telemetry(_) => {}
            AppEvent::RuntimeTelemetry(snapshot)
                if snapshot.generation >= self.telemetry_generation =>
            {
                if let Some(value) = snapshot.cpu.value() {
                    self.metrics.cpu_percent = value;
                }
                if let Some(value) = snapshot.memory.value() {
                    self.metrics.memory_percent = value;
                }
                if let Some(value) = snapshot.gpu.value() {
                    self.metrics.gpu_percent = value;
                }
                if let Some(value) = snapshot.disk.value() {
                    self.metrics.disk_percent = value;
                }
                self.telemetry_generation = snapshot.generation;
                self.telemetry_status = snapshot.status;
                self.runtime_telemetry = Some(snapshot);
            }
            AppEvent::RuntimeTelemetry(_) => {}
            AppEvent::RuntimeTelemetryStatus { generation, status }
                if self
                    .runtime_telemetry
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.generation == generation) =>
            {
                self.telemetry_status = status;
                if let Some(snapshot) = self.runtime_telemetry.as_mut() {
                    snapshot.status = status;
                }
            }
            AppEvent::RuntimeTelemetryStatus { .. } => {}
            AppEvent::ProcessTelemetry(snapshot)
                if snapshot.generation >= self.process_generation =>
            {
                self.process_generation = snapshot.generation;
                self.process_status = snapshot.status;
                self.runtime_processes = Some(snapshot);
            }
            AppEvent::ProcessTelemetry(_) => {}
            AppEvent::ProcessTelemetryStatus { generation, status }
                if self
                    .runtime_processes
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.generation == generation) =>
            {
                self.process_status = status;
                if let Some(snapshot) = self.runtime_processes.as_mut() {
                    snapshot.status = status;
                }
            }
            AppEvent::ProcessTelemetryStatus { .. } => {}
            AppEvent::IoTelemetry(snapshot) if snapshot.generation >= self.io_generation => {
                self.io_generation = snapshot.generation;
                self.io_status = snapshot.status;
                self.runtime_io = Some(snapshot);
            }
            AppEvent::IoTelemetry(_) => {}
            AppEvent::IoTelemetryStatus { generation, status }
                if self
                    .runtime_io
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.generation == generation) =>
            {
                self.io_status = status;
                if let Some(snapshot) = self.runtime_io.as_mut() {
                    snapshot.status = status;
                }
            }
            AppEvent::IoTelemetryStatus { .. } => {}
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            AppEvent::GpuAdapters(snapshot)
                if self
                    .runtime_gpu_adapters
                    .as_ref()
                    .is_none_or(|current| snapshot.generation >= current.generation) =>
            {
                self.runtime_gpu_adapters = Some(snapshot);
            }
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            AppEvent::GpuAdapters(_) => {}
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            AppEvent::GpuAdapterStatus { generation, status }
                if self
                    .runtime_gpu_adapters
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.generation == generation) =>
            {
                if let Some(snapshot) = self.runtime_gpu_adapters.as_mut() {
                    snapshot.set_snapshot_status(status);
                }
            }
            #[cfg(all(windows, feature = "gpu-adapters-live"))]
            AppEvent::GpuAdapterStatus { .. } => {}
            AppEvent::TabSelected(tab) => self.selected_tab = tab,
            AppEvent::TextSizeChanged(larger) => self.larger_text = larger,
            AppEvent::ThemeChanged(light) => self.light_theme = light,
            AppEvent::AccentThemeChanged(accent) => self.accent_theme = accent,
            AppEvent::RememberLastTabChanged(remember) => self.remember_last_tab = remember,
            AppEvent::UmbraVisibilityChanged(open) => self.umbra_open = open,
            AppEvent::TemperatureLimitsChanged { cpu, gpu } => {
                self.cpu_temp_limit_c = sanitize_temp_limit_c(cpu, DEFAULT_CPU_TEMP_LIMIT_C);
                self.gpu_temp_limit_c = sanitize_temp_limit_c(gpu, DEFAULT_GPU_TEMP_LIMIT_C);
            }
        }
    }

    pub fn metric_labels(&self) -> [String; 4] {
        self.runtime_telemetry.as_ref().map_or_else(
            || {
                [
                    self.metrics.cpu_label(),
                    self.metrics.memory_label(),
                    self.metrics.gpu_label(),
                    self.metrics.disk_label(),
                ]
            },
            RuntimeTelemetrySnapshot::metric_labels,
        )
    }

    pub fn telemetry_status_label(&self) -> String {
        self.runtime_telemetry.as_ref().map_or_else(
            || "Deterministic fixture telemetry".to_string(),
            RuntimeTelemetrySnapshot::status_label,
        )
    }

    pub fn process_rows(&self) -> Vec<String> {
        self.runtime_processes.as_ref().map_or_else(
            || vec!["Process sampling is opt-in".to_string()],
            RuntimeProcessSnapshot::row_labels,
        )
    }

    pub fn process_status_label(&self) -> String {
        self.runtime_processes.as_ref().map_or_else(
            || "Process sampling is opt-in".to_string(),
            RuntimeProcessSnapshot::status_label,
        )
    }

    pub fn io_rows(&self) -> Vec<String> {
        self.runtime_io.as_ref().map_or_else(
            || vec!["I/O sampling is opt-in".to_string()],
            |snapshot| snapshot.row_labels(),
        )
    }

    pub fn io_status_label(&self) -> String {
        self.runtime_io.as_ref().map_or_else(
            || "I/O sampling is opt-in".to_string(),
            RuntimeIoSnapshot::status_label,
        )
    }

    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    pub fn gpu_adapter_rows(&self) -> Vec<String> {
        self.runtime_gpu_adapters.as_ref().map_or_else(
            || vec!["GPU adapter sampling is opt-in".to_string()],
            crate::gpu_surface::RuntimeGpuAdapterSnapshot::row_labels,
        )
    }

    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    pub fn gpu_adapter_status_label(&self) -> String {
        self.runtime_gpu_adapters.as_ref().map_or_else(
            || "GPU adapter sampling is opt-in".to_string(),
            crate::gpu_surface::RuntimeGpuAdapterSnapshot::status_label,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AppEvent, DemoMetrics, DemoState, EventQueue, FakeClock, FakeTelemetryProvider, ProcessRow,
        RuntimeIoSnapshot, RuntimeMetric, RuntimeProcessSnapshot, RuntimeRate,
        RuntimeTelemetrySnapshot, SnapshotStatus, TelemetrySnapshot,
    };

    #[test]
    fn default_state_is_deterministic_and_ui_ready() {
        let state = DemoState::default();

        assert_eq!(state.selected_tab, "Dashboard");
        assert!(!state.larger_text);
        assert!(!state.umbra_open);
        assert_eq!(state.telemetry_generation, 0);
        assert_eq!(state.telemetry_status, SnapshotStatus::Fresh);
        assert!(state.runtime_telemetry.is_none());
        assert!(state.runtime_processes.is_none());
        assert!(state.runtime_io.is_none());
        assert_eq!(
            state.metric_labels(),
            ["CPU  12%", "Memory  48%", "GPU  7%", "Disk C:  62%",].map(String::from)
        );
    }

    #[test]
    fn metric_formatting_rounds_without_changing_units() {
        let metrics = DemoMetrics {
            cpu_percent: 12.49,
            memory_percent: 48.51,
            gpu_percent: 7.5,
            disk_percent: 62.01,
        };

        assert_eq!(metrics.cpu_label(), "CPU  12%");
        assert_eq!(metrics.memory_label(), "Memory  49%");
        assert_eq!(metrics.gpu_label(), "GPU  8%");
        assert_eq!(metrics.disk_label(), "Disk C:  62%");
    }

    #[test]
    fn queue_coalesces_telemetry_but_preserves_control_events() {
        let mut queue = EventQueue::<3>::new();
        queue
            .push(AppEvent::TabSelected("Media".to_string()))
            .unwrap();
        queue
            .push(AppEvent::Telemetry(TelemetrySnapshot {
                generation: 1,
                metrics: DemoMetrics::default(),
                status: SnapshotStatus::Fresh,
            }))
            .unwrap();
        queue
            .push(AppEvent::Telemetry(TelemetrySnapshot {
                generation: 1,
                metrics: DemoMetrics {
                    cpu_percent: 33.0,
                    ..DemoMetrics::default()
                },
                status: SnapshotStatus::Fresh,
            }))
            .unwrap();
        queue.push(AppEvent::UmbraVisibilityChanged(true)).unwrap();

        assert_eq!(queue.len(), 3);
        assert_eq!(
            queue.pop_front(),
            Some(AppEvent::TabSelected("Media".to_string()))
        );
        assert_eq!(
            queue.pop_front(),
            Some(AppEvent::Telemetry(TelemetrySnapshot {
                generation: 1,
                metrics: DemoMetrics {
                    cpu_percent: 33.0,
                    ..DemoMetrics::default()
                },
                status: SnapshotStatus::Fresh,
            }))
        );
        assert_eq!(
            queue.pop_front(),
            Some(AppEvent::UmbraVisibilityChanged(true))
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn queue_coalesces_each_telemetry_domain_independently() {
        let mut queue = EventQueue::<3>::new();
        queue
            .push(AppEvent::RuntimeTelemetryStatus {
                generation: 1,
                status: SnapshotStatus::Stale,
            })
            .unwrap();
        queue
            .push(AppEvent::ProcessTelemetryStatus {
                generation: 2,
                status: SnapshotStatus::Stale,
            })
            .unwrap();
        queue
            .push(AppEvent::IoTelemetryStatus {
                generation: 3,
                status: SnapshotStatus::Stale,
            })
            .unwrap();
        assert_eq!(queue.len(), 3);
        queue
            .push(AppEvent::RuntimeTelemetryStatus {
                generation: 4,
                status: SnapshotStatus::Fresh,
            })
            .unwrap();
        assert_eq!(queue.len(), 3);
        assert_eq!(
            queue.pop_front(),
            Some(AppEvent::RuntimeTelemetryStatus {
                generation: 4,
                status: SnapshotStatus::Fresh,
            })
        );
    }

    #[test]
    fn full_queue_rejects_control_event_instead_of_dropping_old_work() {
        let mut queue = EventQueue::<1>::new();
        queue
            .push(AppEvent::TabSelected("Media".to_string()))
            .unwrap();

        assert_eq!(
            queue.push(AppEvent::UmbraVisibilityChanged(true)),
            Err(super::QueueError::Full)
        );
        assert_eq!(
            queue.pop_front(),
            Some(AppEvent::TabSelected("Media".to_string()))
        );
    }

    #[test]
    fn fake_provider_pauses_when_hidden_and_restarts_after_source_change() {
        let mut provider = FakeTelemetryProvider::new(DemoMetrics::default(), 1_000);
        let mut queue = EventQueue::<4>::new();
        let mut clock = FakeClock::default();

        assert!(!provider.poll(clock.now_ms(), false, &mut queue).unwrap());
        assert!(provider.poll(clock.now_ms(), true, &mut queue).unwrap());
        assert!(!provider.poll(clock.now_ms(), true, &mut queue).unwrap());
        clock.advance_ms(1_000);
        assert!(provider.poll(clock.now_ms(), true, &mut queue).unwrap());

        provider.replace_source(DemoMetrics {
            cpu_percent: 91.0,
            ..DemoMetrics::default()
        });
        assert_eq!(provider.generation(), 2);
        assert!(provider.poll(clock.now_ms(), true, &mut queue).unwrap());
        assert_eq!(queue.len(), 1);
        let event = queue.pop_front().unwrap();
        let mut state = DemoState::default();
        state.apply(event);
        assert_eq!(state.metrics.cpu_percent, 91.0);
        assert_eq!(state.telemetry_generation, 2);
    }

    #[test]
    fn stale_generation_cannot_replace_newer_snapshot() {
        let mut state = DemoState::default();
        state.apply(AppEvent::Telemetry(TelemetrySnapshot {
            generation: 2,
            metrics: DemoMetrics {
                cpu_percent: 80.0,
                ..DemoMetrics::default()
            },
            status: SnapshotStatus::Fresh,
        }));
        state.apply(AppEvent::Telemetry(TelemetrySnapshot {
            generation: 1,
            metrics: DemoMetrics {
                cpu_percent: 5.0,
                ..DemoMetrics::default()
            },
            status: SnapshotStatus::Stale,
        }));

        assert_eq!(state.metrics.cpu_percent, 80.0);
        assert_eq!(state.telemetry_generation, 2);
        assert_eq!(state.telemetry_status, SnapshotStatus::Fresh);
    }

    #[test]
    fn runtime_snapshot_applies_live_gpu_percent_to_metrics_and_labels() {
        let mut state = DemoState::default();
        state.apply(AppEvent::RuntimeTelemetry(RuntimeTelemetrySnapshot {
            generation: 1,
            disk_root: "C:\\".to_string(),
            cpu: RuntimeMetric::Value(20.0),
            memory: RuntimeMetric::Value(40.0),
            gpu: RuntimeMetric::Value(0.0),
            disk: RuntimeMetric::Value(60.0),
            status: SnapshotStatus::Fresh,
        }));

        assert_eq!(state.metrics.gpu_percent, 0.0);
        assert_eq!(state.metric_labels()[2], "GPU  0%");
    }

    #[test]
    fn runtime_snapshot_missing_gpu_keeps_stale_metric_but_labels_unavailable() {
        let mut state = DemoState::default();
        state.apply(AppEvent::RuntimeTelemetry(RuntimeTelemetrySnapshot {
            generation: 1,
            disk_root: "C:\\".to_string(),
            cpu: RuntimeMetric::Value(20.0),
            memory: RuntimeMetric::Value(40.0),
            gpu: RuntimeMetric::Unavailable,
            disk: RuntimeMetric::Value(60.0),
            status: SnapshotStatus::Unavailable,
        }));

        assert_eq!(state.metrics.gpu_percent, 7.0);
        assert_eq!(state.metric_labels()[2], "GPU  n/a");
    }

    #[test]
    fn runtime_snapshot_keeps_missing_values_explicit() {
        let mut state = DemoState::default();
        state.apply(AppEvent::RuntimeTelemetry(RuntimeTelemetrySnapshot {
            generation: 1,
            disk_root: "C:\\".to_string(),
            cpu: RuntimeMetric::Priming,
            memory: RuntimeMetric::Value(23.5),
            gpu: RuntimeMetric::Unavailable,
            disk: RuntimeMetric::Unavailable,
            status: SnapshotStatus::Unavailable,
        }));

        assert_eq!(
            state.metric_labels(),
            ["CPU  ...", "Memory  24%", "GPU  n/a", "Disk C:  n/a"].map(String::from)
        );
        assert_eq!(state.telemetry_status, SnapshotStatus::Unavailable);
        assert_eq!(
            state.telemetry_status_label(),
            "Live telemetry · unavailable · generation 1"
        );
    }

    #[test]
    fn runtime_timeout_marks_the_current_generation_stale_without_advancing_it() {
        let mut state = DemoState::default();
        state.apply(AppEvent::RuntimeTelemetry(RuntimeTelemetrySnapshot {
            generation: 3,
            disk_root: "C:\\".to_string(),
            cpu: RuntimeMetric::Value(12.0),
            memory: RuntimeMetric::Value(48.0),
            gpu: RuntimeMetric::Value(7.0),
            disk: RuntimeMetric::Value(62.0),
            status: SnapshotStatus::Fresh,
        }));
        state.apply(AppEvent::RuntimeTelemetryStatus {
            generation: 3,
            status: SnapshotStatus::Stale,
        });

        assert_eq!(state.telemetry_generation, 3);
        assert_eq!(state.telemetry_status, SnapshotStatus::Stale);
        assert_eq!(state.metric_labels()[0], "CPU  12%");

        state.apply(AppEvent::RuntimeTelemetryStatus {
            generation: 4,
            status: SnapshotStatus::Unavailable,
        });
        assert_eq!(state.telemetry_generation, 3);
        assert_eq!(state.telemetry_status, SnapshotStatus::Stale);
    }

    #[test]
    fn process_surface_keeps_rows_bounded_and_generation_safe() {
        let mut state = DemoState::default();
        state.apply(AppEvent::ProcessTelemetry(RuntimeProcessSnapshot {
            generation: 2,
            status: SnapshotStatus::Fresh,
            rows: vec![ProcessRow {
                pid: 42,
                name: "demo.exe".to_string(),
                cpu: RuntimeMetric::Value(12.5),
                working_set_bytes: Some(2 * 1024 * 1024),
            }],
            memory_rows: Vec::new(),
            inaccessible_count: 3,
            truncated: true,
        }));
        state.apply(AppEvent::ProcessTelemetry(RuntimeProcessSnapshot {
            generation: 1,
            status: SnapshotStatus::Unavailable,
            rows: Vec::new(),
            memory_rows: Vec::new(),
            inaccessible_count: 0,
            truncated: false,
        }));

        assert_eq!(state.process_generation, 2);
        assert_eq!(
            state.process_rows(),
            vec!["demo.exe (PID 42) · CPU 12.5% · WS 2.0 MiB"]
        );
        assert_eq!(
            state.process_status_label(),
            "Process telemetry · fresh · 1 rows · 3 inaccessible · capped"
        );
    }

    #[test]
    fn io_surface_formats_rates_and_rejects_stale_generations() {
        let mut state = DemoState::default();
        state.apply(AppEvent::IoTelemetry(RuntimeIoSnapshot {
            generation: 2,
            network_receive: RuntimeRate::Value(1_500_000),
            network_transmit: RuntimeRate::Priming,
            disk_read: RuntimeRate::Value(0),
            disk_write: RuntimeRate::Unavailable,
            status: SnapshotStatus::Unavailable,
        }));
        assert_eq!(state.io_generation, 2);
        assert_eq!(
            state.io_rows(),
            [
                "Net ↓ 1.4 MiB/s",
                "Net ↑ ...",
                "Disk read 0 B/s",
                "Disk write n/a",
            ]
            .map(String::from)
            .to_vec()
        );
        state.apply(AppEvent::IoTelemetry(RuntimeIoSnapshot {
            generation: 1,
            network_receive: RuntimeRate::Value(1),
            network_transmit: RuntimeRate::Value(1),
            disk_read: RuntimeRate::Value(1),
            disk_write: RuntimeRate::Value(1),
            status: SnapshotStatus::Fresh,
        }));
        assert_eq!(state.io_generation, 2);
        assert_eq!(state.io_status, SnapshotStatus::Unavailable);
    }

    #[cfg(all(windows, feature = "gpu-adapters-live"))]
    #[test]
    fn gpu_adapter_surface_rejects_stale_generations() {
        let mut state = DemoState::default();
        state.apply(AppEvent::GpuAdapters(
            crate::gpu_surface::RuntimeGpuAdapterSnapshot {
                generation: 2,
                status: crate::gpu_surface::RuntimeGpuAdapterStatus::Fresh,
                adapter_count: 1,
                rows: Vec::new(),
                truncated: false,
                local_current_bytes: Some(2),
                local_budget_bytes: Some(4),
            },
        ));
        state.apply(AppEvent::GpuAdapters(
            crate::gpu_surface::RuntimeGpuAdapterSnapshot {
                generation: 1,
                status: crate::gpu_surface::RuntimeGpuAdapterStatus::Unavailable,
                adapter_count: 0,
                rows: Vec::new(),
                truncated: false,
                local_current_bytes: None,
                local_budget_bytes: None,
            },
        ));

        let snapshot = state.runtime_gpu_adapters.as_ref().unwrap();
        assert_eq!(snapshot.generation, 2);
        assert_eq!(snapshot.local_budget_bytes, Some(4));
        state.apply(AppEvent::GpuAdapterStatus {
            generation: 2,
            status: SnapshotStatus::Stale,
        });
        assert_eq!(
            state.runtime_gpu_adapters.as_ref().unwrap().status,
            crate::gpu_surface::RuntimeGpuAdapterStatus::Stale
        );
    }
    #[test]
    fn temperature_limit_changes_are_sanitized() {
        let mut state = DemoState::default();
        state.apply(AppEvent::TemperatureLimitsChanged {
            cpu: 65.0,
            gpu: 90.5,
        });
        assert_eq!(state.cpu_temp_limit_c, 65.0);
        assert_eq!(state.gpu_temp_limit_c, 90.5);

        state.apply(AppEvent::TemperatureLimitsChanged {
            cpu: 999.0,
            gpu: f32::NAN,
        });
        assert_eq!(state.cpu_temp_limit_c, crate::settings::MAX_TEMP_LIMIT_C);
        assert_eq!(state.gpu_temp_limit_c, crate::settings::DEFAULT_GPU_TEMP_LIMIT_C);
    }
}
