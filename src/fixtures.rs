//! Deterministic provider fixtures used before live Windows/network integrations exist.

use crate::rates::{ByteRates, RateStatus};
use crate::state::{DemoMetrics, SnapshotStatus, TelemetrySnapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureKind {
    Healthy,
    Stale,
    Missing,
    Slow,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FixtureResponse {
    Snapshot(TelemetrySnapshot),
    Missing,
    Slow {
        ready_at_ms: u64,
        snapshot: TelemetrySnapshot,
    },
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateSource {
    DiskIo,
    NetworkIo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateFixtureKind {
    Healthy,
    Priming,
    Reset,
    Missing,
    Slow,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateSnapshot {
    pub source: RateSource,
    pub generation: u64,
    pub rates: ByteRates,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RateFixtureResponse {
    Snapshot(RateSnapshot),
    Missing,
    Slow {
        ready_at_ms: u64,
        snapshot: RateSnapshot,
    },
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateFixtureProvider {
    source: RateSource,
    kind: RateFixtureKind,
    rates: ByteRates,
    generation: u64,
    slow_delay_ms: u64,
}

impl RateFixtureProvider {
    pub fn new(source: RateSource, kind: RateFixtureKind, rates: ByteRates) -> Self {
        Self {
            source,
            kind,
            rates,
            generation: 1,
            slow_delay_ms: 500,
        }
    }

    pub fn with_slow_delay(mut self, slow_delay_ms: u64) -> Self {
        self.slow_delay_ms = slow_delay_ms.max(1);
        self
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn replace_source(&mut self, rates: ByteRates) {
        self.rates = rates;
        self.generation = self.generation.saturating_add(1);
    }

    pub fn response(self, started_at_ms: u64) -> RateFixtureResponse {
        let snapshot = |rates| RateSnapshot {
            source: self.source,
            generation: self.generation,
            rates,
        };
        match self.kind {
            RateFixtureKind::Healthy => RateFixtureResponse::Snapshot(snapshot(self.rates)),
            RateFixtureKind::Priming => RateFixtureResponse::Snapshot(snapshot(ByteRates {
                status: RateStatus::Priming,
                first_per_second: None,
                second_per_second: None,
            })),
            RateFixtureKind::Reset => RateFixtureResponse::Snapshot(snapshot(ByteRates {
                status: RateStatus::Reset,
                first_per_second: None,
                second_per_second: None,
            })),
            RateFixtureKind::Missing => RateFixtureResponse::Missing,
            RateFixtureKind::Slow => RateFixtureResponse::Slow {
                ready_at_ms: started_at_ms.saturating_add(self.slow_delay_ms),
                snapshot: snapshot(self.rates),
            },
            RateFixtureKind::Malformed => RateFixtureResponse::Malformed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixtureProvider {
    kind: FixtureKind,
    metrics: DemoMetrics,
    generation: u64,
    slow_delay_ms: u64,
}

impl FixtureProvider {
    pub fn new(kind: FixtureKind, metrics: DemoMetrics) -> Self {
        Self {
            kind,
            metrics,
            generation: 1,
            slow_delay_ms: 500,
        }
    }

    pub fn with_slow_delay(mut self, slow_delay_ms: u64) -> Self {
        self.slow_delay_ms = slow_delay_ms.max(1);
        self
    }

    pub fn kind(self) -> FixtureKind {
        self.kind
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn replace_source(&mut self, metrics: DemoMetrics) {
        self.metrics = metrics;
        self.generation = self.generation.saturating_add(1);
    }

    pub fn response(self, started_at_ms: u64) -> FixtureResponse {
        let fresh = || TelemetrySnapshot {
            generation: self.generation,
            metrics: self.metrics,
            status: SnapshotStatus::Fresh,
        };
        match self.kind {
            FixtureKind::Healthy => FixtureResponse::Snapshot(fresh()),
            FixtureKind::Stale => FixtureResponse::Snapshot(TelemetrySnapshot {
                status: SnapshotStatus::Stale,
                ..fresh()
            }),
            FixtureKind::Missing => FixtureResponse::Missing,
            FixtureKind::Slow => FixtureResponse::Slow {
                ready_at_ms: started_at_ms.saturating_add(self.slow_delay_ms),
                snapshot: fresh(),
            },
            FixtureKind::Malformed => FixtureResponse::Malformed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FixtureKind, FixtureProvider, FixtureResponse, RateFixtureKind, RateFixtureProvider,
        RateFixtureResponse, RateSource,
    };
    use crate::rates::{ByteRates, RateStatus};
    use crate::state::{DemoMetrics, SnapshotStatus};

    #[test]
    fn healthy_and_stale_fixtures_are_typed_snapshots() {
        let healthy = FixtureProvider::new(FixtureKind::Healthy, DemoMetrics::default());
        assert_eq!(
            healthy.response(0),
            FixtureResponse::Snapshot(crate::state::TelemetrySnapshot {
                generation: 1,
                metrics: DemoMetrics::default(),
                status: SnapshotStatus::Fresh,
            })
        );

        let stale = FixtureProvider::new(FixtureKind::Stale, DemoMetrics::default());
        assert!(matches!(
            stale.response(0),
            FixtureResponse::Snapshot(crate::state::TelemetrySnapshot {
                status: SnapshotStatus::Stale,
                ..
            })
        ));
    }

    #[test]
    fn missing_and_malformed_fixtures_never_fabricate_metrics() {
        let missing = FixtureProvider::new(FixtureKind::Missing, DemoMetrics::default());
        assert_eq!(missing.response(0), FixtureResponse::Missing);

        let malformed = FixtureProvider::new(FixtureKind::Malformed, DemoMetrics::default());
        assert_eq!(malformed.response(0), FixtureResponse::Malformed);
    }

    #[test]
    fn slow_fixture_is_virtual_time_only_and_does_not_sleep() {
        let slow =
            FixtureProvider::new(FixtureKind::Slow, DemoMetrics::default()).with_slow_delay(250);
        assert_eq!(
            slow.response(1_000),
            FixtureResponse::Slow {
                ready_at_ms: 1_250,
                snapshot: crate::state::TelemetrySnapshot {
                    generation: 1,
                    metrics: DemoMetrics::default(),
                    status: SnapshotStatus::Fresh,
                },
            }
        );
    }

    #[test]
    fn slow_fixture_expires_at_scheduler_deadline_without_blocking() {
        let slow =
            FixtureProvider::new(FixtureKind::Slow, DemoMetrics::default()).with_slow_delay(250);
        let mut scheduler = crate::scheduling::ProviderScheduler::new(1_000, 100);
        let crate::scheduling::StartDecision::Started {
            generation,
            request_id,
            ..
        } = scheduler.try_start(0)
        else {
            panic!("slow fixture should be due at virtual time zero");
        };
        let FixtureResponse::Slow {
            ready_at_ms: 250, ..
        } = slow.response(0)
        else {
            panic!("expected slow fixture response");
        };
        assert_eq!(
            scheduler.complete(generation, request_id, 250),
            crate::scheduling::CompletionDisposition::TimedOut
        );
    }

    #[test]
    fn replacing_a_fixture_source_increments_generation() {
        let mut provider = FixtureProvider::new(FixtureKind::Healthy, DemoMetrics::default());
        provider.replace_source(DemoMetrics {
            cpu_percent: 91.0,
            ..DemoMetrics::default()
        });
        assert_eq!(provider.generation(), 2);
        assert!(matches!(
            provider.response(0),
            FixtureResponse::Snapshot(crate::state::TelemetrySnapshot { generation: 2, .. })
        ));
    }

    #[test]
    fn disk_and_network_rate_fixtures_preserve_source_and_missing_states() {
        let rates = ByteRates {
            status: RateStatus::Fresh,
            first_per_second: Some(4_000),
            second_per_second: Some(1_000),
        };
        let disk = RateFixtureProvider::new(RateSource::DiskIo, RateFixtureKind::Healthy, rates);
        assert_eq!(
            disk.response(0),
            RateFixtureResponse::Snapshot(super::RateSnapshot {
                source: RateSource::DiskIo,
                generation: 1,
                rates,
            })
        );

        let network =
            RateFixtureProvider::new(RateSource::NetworkIo, RateFixtureKind::Missing, rates);
        assert_eq!(network.response(0), RateFixtureResponse::Missing);
    }

    #[test]
    fn rate_fixtures_keep_priming_and_slow_completion_explicit() {
        let priming = RateFixtureProvider::new(
            RateSource::NetworkIo,
            RateFixtureKind::Priming,
            ByteRates {
                status: RateStatus::Fresh,
                first_per_second: Some(1),
                second_per_second: Some(2),
            },
        );
        assert!(matches!(
            priming.response(0),
            RateFixtureResponse::Snapshot(super::RateSnapshot {
                rates: ByteRates {
                    status: RateStatus::Priming,
                    first_per_second: None,
                    second_per_second: None,
                },
                ..
            })
        ));

        let slow = RateFixtureProvider::new(
            RateSource::DiskIo,
            RateFixtureKind::Slow,
            ByteRates {
                status: RateStatus::Fresh,
                first_per_second: Some(9),
                second_per_second: Some(8),
            },
        )
        .with_slow_delay(250);
        assert!(matches!(
            slow.response(1_000),
            RateFixtureResponse::Slow {
                ready_at_ms: 1_250,
                ..
            }
        ));
    }
}
