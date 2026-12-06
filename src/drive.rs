//! Platform-neutral drive/capacity rows for the Performance surface.

use crate::state::SnapshotStatus;

#[derive(Clone, Debug, PartialEq)]
pub struct DriveInfo {
    pub root: String,
    pub kind: String,
    pub label: Option<String>,
    pub status: SnapshotStatus,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub used_percent: Option<f32>,
}

impl DriveInfo {
    pub fn row_label(&self) -> String {
        let label = self
            .label
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("unnamed");
        let status = match self.status {
            SnapshotStatus::Fresh => "fresh",
            SnapshotStatus::Stale => "stale",
            SnapshotStatus::Unavailable => "unavailable",
            SnapshotStatus::Malformed => "malformed",
        };
        let usage = match (self.used_percent, self.total_bytes, self.free_bytes) {
            (Some(used), Some(total), Some(free)) => format!(
                "{used:.0}% used · {} free / {}",
                format_bytes(free),
                format_bytes(total)
            ),
            _ => "capacity unavailable".to_string(),
        };
        format!(
            "{} · {} · {} · {} · {}",
            self.root, label, self.kind, usage, status
        )
    }
}

pub fn rows(drives: &[DriveInfo]) -> Vec<String> {
    if drives.is_empty() {
        return vec!["No drive capacity samples yet".to_string()];
    }
    drives.iter().map(DriveInfo::row_label).collect()
}

/// Returns a bounded 0..1 fill ratio for each row. A negative value means the
/// provider did not expose a trustworthy capacity sample, so the UI can keep
/// the row visible without rendering a fabricated zero-usage bar.
pub fn progress_ratios(drives: &[DriveInfo]) -> Vec<f32> {
    if drives.is_empty() {
        return vec![-1.0];
    }
    drives
        .iter()
        .map(|drive| {
            drive
                .used_percent
                .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
                .map(|value| value / 100.0)
                .unwrap_or(-1.0)
        })
        .collect()
}

pub fn status_label(drives: &[DriveInfo]) -> String {
    if drives.is_empty() {
        return "Drive telemetry · waiting for a Performance sample".to_string();
    }
    let fresh = drives
        .iter()
        .filter(|drive| drive.status == SnapshotStatus::Fresh)
        .count();
    format!("Drive telemetry · {fresh}/{} volumes fresh", drives.len())
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.1} TiB", value / TIB)
    } else if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::{DriveInfo, progress_ratios, rows, status_label};
    use crate::state::SnapshotStatus;

    fn drive() -> DriveInfo {
        DriveInfo {
            root: "C:\\".to_string(),
            kind: "Fixed".to_string(),
            label: Some("System".to_string()),
            status: SnapshotStatus::Fresh,
            total_bytes: Some(1_000 * 1024 * 1024 * 1024),
            available_bytes: Some(250 * 1024 * 1024 * 1024),
            free_bytes: Some(250 * 1024 * 1024 * 1024),
            used_percent: Some(75.0),
        }
    }

    #[test]
    fn rows_preserve_capacity_units_and_status() {
        let row = drive().row_label();
        assert!(row.contains("C:\\"));
        assert!(row.contains("75% used"));
        assert!(row.contains("250.0 GiB"));
        assert!(row.contains("fresh"));
    }

    #[test]
    fn empty_and_mixed_states_remain_explicit() {
        assert_eq!(rows(&[]), vec!["No drive capacity samples yet"]);
        assert!(status_label(&[]).contains("waiting"));
        let mut unavailable = drive();
        unavailable.status = SnapshotStatus::Unavailable;
        unavailable.used_percent = None;
        unavailable.total_bytes = None;
        unavailable.free_bytes = None;
        assert!(unavailable.row_label().contains("capacity unavailable"));
        assert_eq!(
            status_label(&[drive(), unavailable]),
            "Drive telemetry · 1/2 volumes fresh"
        );
    }

    #[test]
    fn progress_ratios_are_bounded_and_keep_unknown_explicit() {
        let mut invalid = drive();
        invalid.used_percent = Some(101.0);
        assert_eq!(progress_ratios(&[drive(), invalid]), vec![0.75, -1.0]);
        assert_eq!(progress_ratios(&[]), vec![-1.0]);
    }
}
