//! Bounded local activity history shared by the Dashboard and Performance tabs.
//!
//! The history stores provider samples, not render ticks. Missing or stale
//! values remain gaps instead of being converted to zero, and the ring is
//! capped so a visible session cannot grow memory without bound.

use std::collections::VecDeque;

use crate::state::{DemoState, RuntimeIoSnapshot, RuntimeTelemetrySnapshot, SnapshotStatus};

pub const MAX_SAMPLES: usize = 120;
pub const CHART_POINTS: usize = 48;
const BUCKET_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ActivitySample {
    pub timestamp_ms: u64,
    pub cpu_percent: Option<f32>,
    pub memory_percent: Option<f32>,
    pub gpu_percent: Option<f32>,
    pub disk_percent: Option<f32>,
    pub network_receive_bytes_per_second: Option<u64>,
    pub network_transmit_bytes_per_second: Option<u64>,
    pub disk_read_bytes_per_second: Option<u64>,
    pub disk_write_bytes_per_second: Option<u64>,
    io_observed: bool,
}

impl ActivitySample {
    pub fn from_state(state: &DemoState, timestamp_ms: u64) -> Self {
        let mut sample = Self {
            timestamp_ms,
            ..Self::default()
        };
        if state.runtime_telemetry.is_none() && state.telemetry_status == SnapshotStatus::Fresh {
            sample.cpu_percent = Some(state.metrics.cpu_percent);
            sample.memory_percent = Some(state.metrics.memory_percent);
            sample.gpu_percent = Some(state.metrics.gpu_percent);
            sample.disk_percent = Some(state.metrics.disk_percent);
        } else {
            sample.update_telemetry(
                state
                    .runtime_telemetry
                    .as_ref()
                    .filter(|s| s.status != SnapshotStatus::Stale),
            );
        }
        sample.update_io(
            state
                .runtime_io
                .as_ref()
                .filter(|s| s.status != SnapshotStatus::Stale),
        );
        sample
    }

    fn update_telemetry(&mut self, snapshot: Option<&RuntimeTelemetrySnapshot>) {
        [
            self.cpu_percent,
            self.memory_percent,
            self.gpu_percent,
            self.disk_percent,
        ] = snapshot.map_or([None; 4], |snapshot| {
            [
                snapshot.cpu.value(),
                snapshot.memory.value(),
                snapshot.gpu.value(),
                snapshot.disk.value(),
            ]
        });
    }

    fn update_io(&mut self, snapshot: Option<&RuntimeIoSnapshot>) {
        self.io_observed = true;
        [
            self.network_receive_bytes_per_second,
            self.network_transmit_bytes_per_second,
            self.disk_read_bytes_per_second,
            self.disk_write_bytes_per_second,
        ] = snapshot.map_or([None; 4], |snapshot| {
            [
                snapshot.network_receive.value(),
                snapshot.network_transmit.value(),
                snapshot.disk_read.value(),
                snapshot.disk_write.value(),
            ]
        });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivitySummary {
    pub summary_text: String,
    pub network_text: String,
    pub network_download_text: String,
    pub network_upload_text: String,
    pub disk_io_text: String,
    pub cpu_levels: Vec<f32>,
    pub memory_levels: Vec<f32>,
    pub gpu_levels: Vec<f32>,
    pub disk_levels: Vec<f32>,
    pub network_levels: Vec<f32>,
    pub network_download_levels: Vec<f32>,
    pub network_upload_levels: Vec<f32>,
    pub disk_io_levels: Vec<f32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityHistory {
    samples: VecDeque<ActivitySample>,
}

impl ActivityHistory {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_SAMPLES),
        }
    }

    pub fn record(&mut self, sample: ActivitySample) {
        if let Some(bucket) = self.bucket(sample.timestamp_ms) {
            *bucket = ActivitySample {
                timestamp_ms: bucket.timestamp_ms,
                io_observed: true,
                ..sample
            };
        }
    }

    pub fn record_telemetry(
        &mut self,
        snapshot: Option<&RuntimeTelemetrySnapshot>,
        timestamp_ms: u64,
    ) {
        if let Some(bucket) = self.bucket(timestamp_ms) {
            bucket.update_telemetry(snapshot);
        }
    }

    pub fn record_io(&mut self, snapshot: Option<&RuntimeIoSnapshot>, timestamp_ms: u64) {
        if let Some(bucket) = self.bucket(timestamp_ms) {
            bucket.update_io(snapshot);
        }
    }

    fn bucket(&mut self, timestamp_ms: u64) -> Option<&mut ActivitySample> {
        let index = timestamp_ms / BUCKET_MS;
        let first_retained = index.saturating_sub(MAX_SAMPLES as u64 - 1);
        let first_new = if let Some(previous) = self.samples.back() {
            let previous_index = previous.timestamp_ms / BUCKET_MS;
            if index < previous_index {
                return None;
            }
            (previous_index + 1).max(first_retained)
        } else {
            index
        };
        for bucket_index in first_new..=index {
            if self.samples.len() == MAX_SAMPLES {
                self.samples.pop_front();
            }
            self.samples.push_back(ActivitySample {
                timestamp_ms: bucket_index * BUCKET_MS,
                ..ActivitySample::default()
            });
        }
        self.samples.back_mut()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn first(&self) -> Option<ActivitySample> {
        self.samples.front().copied()
    }

    pub fn latest(&self) -> Option<ActivitySample> {
        self.samples.back().copied()
    }

    pub fn summary(&self) -> ActivitySummary {
        let cpu = self.samples.iter().map(|sample| sample.cpu_percent);
        let memory = self.samples.iter().map(|sample| sample.memory_percent);
        let gpu = self.samples.iter().map(|sample| sample.gpu_percent);
        let disk = self.samples.iter().map(|sample| sample.disk_percent);
        let network_rates = self.samples.iter().map(|sample| {
            sample
                .network_receive_bytes_per_second
                .zip(sample.network_transmit_bytes_per_second)
                .map(|(receive, transmit)| receive.saturating_add(transmit))
        });
        let disk_io_rates = self.samples.iter().map(|sample| {
            sample
                .disk_read_bytes_per_second
                .zip(sample.disk_write_bytes_per_second)
                .map(|(read, write)| read.saturating_add(write))
        });
        // Keep current I/O labels through short differences in provider completion times.
        // Chart buckets still show gaps for intervals without I/O data.
        let latest_io = self
            .samples
            .iter()
            .rev()
            .take(3)
            .find(|sample| sample.io_observed)
            .copied();
        let (network_download_levels, network_upload_levels) = paired_rate_chart_levels(
            self.samples
                .iter()
                .map(|sample| sample.network_receive_bytes_per_second),
            self.samples
                .iter()
                .map(|sample| sample.network_transmit_bytes_per_second),
        );
        let summary_text = format!(
            "Samples {}/{} · {} · {} · {} · {}",
            self.samples.len(),
            MAX_SAMPLES,
            percent_summary("CPU", cpu.clone()),
            percent_summary("Memory", memory.clone()),
            percent_summary("GPU", gpu.clone()),
            percent_summary("Disk", disk.clone()),
        );
        ActivitySummary {
            summary_text,
            cpu_levels: chart_levels(self.samples.iter().map(|sample| sample.cpu_percent)),
            memory_levels: chart_levels(self.samples.iter().map(|sample| sample.memory_percent)),
            gpu_levels: chart_levels(self.samples.iter().map(|sample| sample.gpu_percent)),
            disk_levels: chart_levels(self.samples.iter().map(|sample| sample.disk_percent)),
            network_text: network_rate_label(latest_io),
            network_levels: network_chart_levels(network_rates),
            network_download_text: network_direction_label(
                "↓",
                latest_io.and_then(|sample| sample.network_receive_bytes_per_second),
            ),
            network_upload_text: network_direction_label(
                "↑",
                latest_io.and_then(|sample| sample.network_transmit_bytes_per_second),
            ),
            disk_io_text: disk_io_label(latest_io),
            network_download_levels,
            network_upload_levels,
            disk_io_levels: network_chart_levels(disk_io_rates),
        }
    }
}

fn network_rate_label(sample: Option<ActivitySample>) -> String {
    let Some(sample) = sample else {
        return "Net n/a".to_string();
    };
    match (
        sample.network_receive_bytes_per_second,
        sample.network_transmit_bytes_per_second,
    ) {
        (Some(receive), Some(transmit)) => {
            format!("Net {}", format_rate(receive.saturating_add(transmit)))
        }
        _ => "Net n/a".to_string(),
    }
}

fn network_direction_label(direction: &str, bytes_per_second: Option<u64>) -> String {
    bytes_per_second.map_or_else(
        || format!("{direction} — Mbps"),
        |bytes| format!("{direction} {:.1} Mbps", bytes as f64 * 8.0 / 1_000_000.0),
    )
}

fn disk_io_label(sample: Option<ActivitySample>) -> String {
    let Some(sample) = sample else {
        return "Read — · Write —".to_string();
    };
    format!(
        "Read {} · Write {}",
        sample
            .disk_read_bytes_per_second
            .map_or_else(|| "—".to_string(), format_rate),
        sample
            .disk_write_bytes_per_second
            .map_or_else(|| "—".to_string(), format_rate),
    )
}

fn percent_summary<'a>(name: &str, values: impl Iterator<Item = Option<f32>> + 'a) -> String {
    let values = values.flatten().filter(|value| value.is_finite());
    let (sum, count, peak) = values.fold((0.0_f32, 0_u32, 0.0_f32), |(sum, count, peak), value| {
        (sum + value, count + 1, peak.max(value))
    });
    if count == 0 {
        return format!("{name} n/a");
    }
    format!("{name} avg {:.0}% · peak {:.0}%", sum / count as f32, peak)
}

fn format_rate(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB/s", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB/s", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B/s")
    }
}

fn chart_levels(values: impl Iterator<Item = Option<f32>>) -> Vec<f32> {
    let values = values.collect::<Vec<_>>();
    let start = values.len().saturating_sub(CHART_POINTS);
    let mut levels = values[start..]
        .iter()
        .map(|value| {
            value
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 100.0) / 100.0)
                .unwrap_or(-1.0)
        })
        .collect::<Vec<_>>();
    if levels.is_empty() {
        levels.push(-1.0);
    }
    levels
}

fn network_chart_levels(values: impl Iterator<Item = Option<u64>>) -> Vec<f32> {
    const MIN_REFERENCE_BYTES_PER_SECOND: u64 = 1024 * 1024;
    let values = values.collect::<Vec<_>>();
    let start = values.len().saturating_sub(CHART_POINTS);
    let values = &values[start..];
    let peak = values
        .iter()
        .flatten()
        .copied()
        .max()
        .unwrap_or(0)
        .max(MIN_REFERENCE_BYTES_PER_SECOND);
    let mut levels = values
        .iter()
        .map(|value| {
            value
                .map(|rate| (rate as f64 / peak as f64).clamp(0.0, 1.0) as f32)
                .unwrap_or(-1.0)
        })
        .collect::<Vec<_>>();
    if levels.is_empty() {
        levels.push(-1.0);
    }
    levels
}

fn paired_rate_chart_levels(
    receive_values: impl Iterator<Item = Option<u64>>,
    transmit_values: impl Iterator<Item = Option<u64>>,
) -> (Vec<f32>, Vec<f32>) {
    const MIN_REFERENCE_BYTES_PER_SECOND: u64 = 1024 * 1024;
    let receive_values = receive_values.collect::<Vec<_>>();
    let transmit_values = transmit_values.collect::<Vec<_>>();
    let start = receive_values
        .len()
        .min(transmit_values.len())
        .saturating_sub(CHART_POINTS);
    let receive_values = &receive_values[start..];
    let transmit_values = &transmit_values[start..];
    let peak = receive_values
        .iter()
        .chain(transmit_values.iter())
        .flatten()
        .copied()
        .max()
        .unwrap_or(0)
        .max(MIN_REFERENCE_BYTES_PER_SECOND);
    let levels = |values: &[Option<u64>]| {
        let mut levels = values
            .iter()
            .map(|value| {
                value
                    .map(|rate| (rate as f64 / peak as f64).clamp(0.0, 1.0) as f32)
                    .unwrap_or(-1.0)
            })
            .collect::<Vec<_>>();
        if levels.is_empty() {
            levels.push(-1.0);
        }
        levels
    };
    (levels(receive_values), levels(transmit_values))
}

#[cfg(test)]
mod tests {
    use super::{ActivityHistory, ActivitySample, BUCKET_MS, MAX_SAMPLES};
    use crate::state::{
        DemoState, RuntimeIoSnapshot, RuntimeMetric, RuntimeRate, RuntimeTelemetrySnapshot,
        SnapshotStatus,
    };

    #[test]
    fn ring_is_bounded_and_rejects_out_of_order_samples() {
        let mut history = ActivityHistory::new();
        for timestamp in 0..(MAX_SAMPLES as u64 + 5) {
            history.record(ActivitySample {
                timestamp_ms: timestamp * BUCKET_MS,
                cpu_percent: Some(timestamp as f32),
                ..ActivitySample::default()
            });
        }
        assert_eq!(history.len(), MAX_SAMPLES);
        assert_eq!(history.first().unwrap().timestamp_ms, 5 * BUCKET_MS);
        history.record(ActivitySample {
            timestamp_ms: 4 * BUCKET_MS,
            cpu_percent: Some(99.0),
            ..ActivitySample::default()
        });
        assert_eq!(history.first().unwrap().timestamp_ms, 5 * BUCKET_MS);
    }

    #[test]
    fn missing_values_are_gaps_and_summary_preserves_unknown_state() {
        let mut history = ActivityHistory::new();
        history.record(ActivitySample {
            timestamp_ms: BUCKET_MS,
            cpu_percent: Some(20.0),
            ..ActivitySample::default()
        });
        history.record(ActivitySample {
            timestamp_ms: 2 * BUCKET_MS,
            ..ActivitySample::default()
        });
        let summary = history.summary();
        assert!(summary.summary_text.contains("CPU avg 20%"));
        assert!(summary.summary_text.contains("Memory n/a"));
        assert_eq!(summary.cpu_levels, vec![0.2, -1.0]);
        assert_eq!(summary.memory_levels, vec![-1.0, -1.0]);
    }

    #[test]
    fn providers_share_one_bucket_and_do_not_fill_missing_intervals() {
        let telemetry = RuntimeTelemetrySnapshot {
            generation: 1,
            disk_root: "C:".into(),
            cpu: RuntimeMetric::Value(20.0),
            memory: RuntimeMetric::Value(60.0),
            gpu: RuntimeMetric::Unavailable,
            disk: RuntimeMetric::Value(50.0),
            status: SnapshotStatus::Unavailable,
        };
        let io = RuntimeIoSnapshot {
            generation: 1,
            network_receive: RuntimeRate::Value(100),
            network_transmit: RuntimeRate::Value(0),
            disk_read: RuntimeRate::Unavailable,
            disk_write: RuntimeRate::Unavailable,
            status: SnapshotStatus::Unavailable,
        };
        let mut history = ActivityHistory::new();
        history.record_telemetry(None, 0);
        assert_eq!(history.latest().unwrap().cpu_percent, None);
        history.record_telemetry(Some(&telemetry), 100);
        history.record_io(Some(&io), 500);
        assert_eq!(history.len(), 1);
        assert_eq!(history.latest().unwrap().cpu_percent, Some(20.0));
        assert_eq!(history.latest().unwrap().gpu_percent, None);
        assert_eq!(
            history.latest().unwrap().network_receive_bytes_per_second,
            Some(100)
        );

        history.record_telemetry(None, 2 * BUCKET_MS);
        assert_eq!(history.len(), 3);
        assert_eq!(history.summary().cpu_levels, vec![0.2, -1.0, -1.0]);
        assert_eq!(history.summary().network_levels[1..], [-1.0, -1.0]);
        assert_eq!(history.summary().network_text, "Net 100 B/s");
        history.record_io(None, 2 * BUCKET_MS + 99);
        assert_eq!(
            history.latest().unwrap().network_receive_bytes_per_second,
            None
        );
        assert_eq!(history.len(), 3);
        assert_eq!(history.summary().network_text, "Net n/a");

        history.record_telemetry(Some(&telemetry), 1_000 * BUCKET_MS);
        assert_eq!(history.len(), MAX_SAMPLES);
        assert_eq!(
            history.first().unwrap().timestamp_ms,
            (1_001 - MAX_SAMPLES as u64) * BUCKET_MS
        );
    }

    #[test]
    fn state_projection_keeps_stale_telemetry_and_io_explicit() {
        let mut state = DemoState {
            telemetry_status: SnapshotStatus::Stale,
            io_status: SnapshotStatus::Stale,
            ..Default::default()
        };
        state.runtime_io = Some(RuntimeIoSnapshot {
            generation: 1,
            network_receive: RuntimeRate::Value(10),
            network_transmit: RuntimeRate::Value(20),
            disk_read: RuntimeRate::Value(30),
            disk_write: RuntimeRate::Value(40),
            status: SnapshotStatus::Stale,
        });
        let sample = ActivitySample::from_state(&state, 1);
        assert_eq!(sample.cpu_percent, None);
        assert_eq!(sample.network_receive_bytes_per_second, None);
    }
}
