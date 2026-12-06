#![cfg(all(windows, feature = "gpu-adapters-live"))]

//! Bounded, UI-facing projection of the adapter-wide GPU provider.
//!
//! DXGI local-memory budgets and per-process usage are retained as adapter diagnostics. DXGI
//! enumeration can expose multiple records for one physical card, so this aggregate must not be
//! presented as card-wide physical VRAM. Non-local/shared memory stays on each row because DXGI
//! can expose the same system pool through multiple adapters.

use crate::{
    gpu_adapter::{GpuAdapterReading, GpuAdapterSnapshot},
    state::SnapshotStatus,
    system_telemetry::ReadingStatus,
};

pub const MAX_GPU_ADAPTER_ROWS: usize = 4;
const MAX_DISPLAY_NAME_CHARS: usize = 42;

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeGpuAdapterRow {
    pub name: String,
    pub local_current_bytes: Option<u64>,
    pub local_budget_bytes: Option<u64>,
    pub non_local_current_bytes: Option<u64>,
    pub non_local_budget_bytes: Option<u64>,
    pub software: bool,
    pub remote: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeGpuAdapterSnapshot {
    pub generation: u64,
    pub status: RuntimeGpuAdapterStatus,
    pub adapter_count: usize,
    pub rows: Vec<RuntimeGpuAdapterRow>,
    pub truncated: bool,
    pub local_current_bytes: Option<u64>,
    pub local_budget_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeGpuAdapterStatus {
    Fresh,
    Stale,
    Unavailable,
    Malformed,
}

impl RuntimeGpuAdapterSnapshot {
    pub fn from_snapshot(generation: u64, snapshot: &GpuAdapterSnapshot) -> Self {
        let adapter_count = snapshot.adapters.len();
        let rows = snapshot
            .adapters
            .iter()
            .take(MAX_GPU_ADAPTER_ROWS)
            .map(RuntimeGpuAdapterRow::from_reading)
            .collect();
        let physical_adapters = snapshot
            .adapters
            .iter()
            .filter(|adapter| !adapter.is_software && !adapter.is_remote);
        let local_current_bytes = complete_sum(
            physical_adapters
                .clone()
                .map(|adapter| adapter.local_memory.current_usage_bytes),
        );
        let local_budget_bytes =
            complete_sum(physical_adapters.map(|adapter| adapter.local_memory.budget_bytes));

        Self {
            generation,
            status: RuntimeGpuAdapterStatus::from_reading_status(snapshot.status),
            adapter_count,
            rows,
            truncated: adapter_count > MAX_GPU_ADAPTER_ROWS,
            local_current_bytes,
            local_budget_bytes,
        }
    }

    pub fn set_snapshot_status(&mut self, status: SnapshotStatus) {
        self.status = RuntimeGpuAdapterStatus::from_snapshot_status(status);
    }

    pub fn row_labels(&self) -> Vec<String> {
        self.rows.iter().map(RuntimeGpuAdapterRow::label).collect()
    }

    pub fn status_label(&self) -> String {
        let status = match self.status {
            RuntimeGpuAdapterStatus::Fresh => "fresh",
            RuntimeGpuAdapterStatus::Stale => "stale",
            RuntimeGpuAdapterStatus::Unavailable => "unavailable",
            RuntimeGpuAdapterStatus::Malformed => "malformed",
        };
        let truncation = if self.truncated { " · capped" } else { "" };
        let local = match (self.local_current_bytes, self.local_budget_bytes) {
            (Some(current), Some(budget)) => {
                format!(
                    " · DXGI process-usage/budget sum {} / {}",
                    format_bytes(current),
                    format_bytes(budget)
                )
            }
            _ => " · DXGI process-usage/budget sum n/a".to_string(),
        };
        format!(
            "GPU adapters · {status} · {} DXGI records{truncation}{local} · shared per record",
            self.adapter_count
        )
    }
}

impl RuntimeGpuAdapterStatus {
    fn from_reading_status(status: ReadingStatus) -> Self {
        match status {
            ReadingStatus::Fresh => Self::Fresh,
            ReadingStatus::Priming | ReadingStatus::Reset => Self::Stale,
            ReadingStatus::Unavailable => Self::Unavailable,
            ReadingStatus::Malformed => Self::Malformed,
        }
    }

    pub(crate) fn from_snapshot_status(status: SnapshotStatus) -> Self {
        match status {
            SnapshotStatus::Fresh => Self::Fresh,
            SnapshotStatus::Stale => Self::Stale,
            SnapshotStatus::Unavailable => Self::Unavailable,
            SnapshotStatus::Malformed => Self::Malformed,
        }
    }
}

impl RuntimeGpuAdapterRow {
    fn from_reading(adapter: &GpuAdapterReading) -> Self {
        Self {
            name: display_name(&adapter.name),
            local_current_bytes: adapter.local_memory.current_usage_bytes,
            local_budget_bytes: adapter.local_memory.budget_bytes,
            non_local_current_bytes: adapter.non_local_memory.current_usage_bytes,
            non_local_budget_bytes: adapter.non_local_memory.budget_bytes,
            software: adapter.is_software,
            remote: adapter.is_remote,
        }
    }

    fn label(&self) -> String {
        let mut flags = String::new();
        if self.software {
            flags.push_str(" · software");
        }
        if self.remote {
            flags.push_str(" · remote");
        }
        format!(
            "{}{} · local {} / {} · shared {} / {}",
            self.name,
            flags,
            format_optional_bytes(self.local_current_bytes),
            format_optional_bytes(self.local_budget_bytes),
            format_optional_bytes(self.non_local_current_bytes),
            format_optional_bytes(self.non_local_budget_bytes),
        )
    }
}

fn complete_sum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut saw_value = false;
    let mut total = 0u64;
    for value in values {
        let value = value?;
        saw_value = true;
        total = total.saturating_add(value);
    }
    saw_value.then_some(total)
}

fn display_name(name: &str) -> String {
    let mut chars = name.chars();
    let truncated: String = chars.by_ref().take(MAX_DISPLAY_NAME_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn format_optional_bytes(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "n/a".to_string(), format_bytes)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes / GIB)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes / KIB)
    } else {
        format!("{bytes:.0} B")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{MAX_GPU_ADAPTER_ROWS, RuntimeGpuAdapterSnapshot, complete_sum, display_name};
    use crate::{
        gpu_adapter::{GpuAdapterId, GpuAdapterReading, GpuAdapterSnapshot, GpuMemoryReading},
        system_telemetry::ReadingStatus,
    };

    fn memory(current: u64, budget: u64) -> GpuMemoryReading {
        GpuMemoryReading {
            status: ReadingStatus::Fresh,
            budget_bytes: Some(budget),
            current_usage_bytes: Some(current),
            available_for_reservation_bytes: None,
            current_reservation_bytes: None,
            error: None,
        }
    }

    fn adapter(name: &str, current: u64, budget: u64) -> GpuAdapterReading {
        GpuAdapterReading {
            id: GpuAdapterId {
                luid: 1,
                vendor_id: 2,
                device_id: 3,
                subsystem_id: 4,
                revision: 5,
            },
            name: Arc::from(name),
            is_software: false,
            is_remote: false,
            dedicated_video_memory_bytes: budget,
            dedicated_system_memory_bytes: 0,
            shared_system_memory_bytes: budget,
            local_memory: memory(current, budget),
            non_local_memory: memory(current / 2, budget),
        }
    }

    #[test]
    fn local_memory_is_summed_but_shared_memory_stays_per_row() {
        let snapshot = GpuAdapterSnapshot {
            status: ReadingStatus::Fresh,
            adapters: Arc::from(vec![adapter("A", 10, 100), adapter("B", 20, 200)]),
            error: None,
        };

        let surface = RuntimeGpuAdapterSnapshot::from_snapshot(7, &snapshot);

        assert_eq!(surface.local_current_bytes, Some(30));
        assert_eq!(surface.local_budget_bytes, Some(300));
        assert_eq!(surface.rows.len(), 2);
        assert!(surface.status_label().contains("shared per record"));
        assert!(surface.row_labels()[0].contains("shared 5 B"));
    }

    #[test]
    fn software_adapter_local_budget_is_not_added_to_physical_total() {
        let mut software = adapter("Basic Render Driver", 0, 7_000);
        software.is_software = true;
        let snapshot = GpuAdapterSnapshot {
            status: ReadingStatus::Fresh,
            adapters: Arc::from(vec![adapter("Hardware", 10, 100), software]),
            error: None,
        };

        let surface = RuntimeGpuAdapterSnapshot::from_snapshot(7, &snapshot);

        assert_eq!(surface.local_current_bytes, Some(10));
        assert_eq!(surface.local_budget_bytes, Some(100));
        assert_eq!(surface.rows.len(), 2);
    }

    #[test]
    fn adapter_rows_are_capped_without_changing_totals() {
        let adapters = (0..MAX_GPU_ADAPTER_ROWS + 1)
            .map(|index| adapter(&format!("Adapter {index}"), 1, 2))
            .collect::<Vec<_>>();
        let snapshot = GpuAdapterSnapshot {
            status: ReadingStatus::Fresh,
            adapters: Arc::from(adapters),
            error: None,
        };

        let surface = RuntimeGpuAdapterSnapshot::from_snapshot(7, &snapshot);

        assert_eq!(surface.adapter_count, MAX_GPU_ADAPTER_ROWS + 1);
        assert_eq!(surface.rows.len(), MAX_GPU_ADAPTER_ROWS);
        assert!(surface.truncated);
        assert_eq!(surface.local_budget_bytes, Some(10));
    }

    #[test]
    fn incomplete_totals_remain_explicitly_missing() {
        assert_eq!(complete_sum([Some(1), None].into_iter()), None);
        assert_eq!(complete_sum([Some(1), Some(2)].into_iter()), Some(3));
        assert_eq!(complete_sum([].into_iter()), None);
    }

    #[test]
    fn long_names_are_bounded_by_characters() {
        let name = "界".repeat(100);
        let shortened = display_name(&name);
        assert_eq!(shortened.chars().count(), 43);
        assert!(shortened.ends_with('…'));
    }
}
