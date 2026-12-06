//! Toolkit-free lifecycle scheduling for bounded provider work.
//!
//! The scheduler only decides when a provider may start and whether a completion is still
//! current. It does not spawn threads, sleep, or pretend that a timeout cancels native work.
//! A provider owns the actual operation and must release its resources independently.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Flight {
    request_id: u64,
    generation: u64,
    deadline_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartDecision {
    Hidden,
    NotDue {
        next_due_ms: u64,
    },
    InFlight {
        request_id: u64,
        generation: u64,
        deadline_ms: u64,
    },
    Expired {
        request_id: u64,
        generation: u64,
    },
    Started {
        request_id: u64,
        generation: u64,
        deadline_ms: u64,
    },
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionDisposition {
    Applied,
    Stale,
    TimedOut,
    NoFlight,
    Stopped,
}

/// A visibility-aware, one-flight scheduler with source generations and real deadlines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderScheduler {
    interval_ms: u64,
    deadline_ms: u64,
    visible: bool,
    next_due_ms: u64,
    generation: u64,
    next_request_id: u64,
    in_flight: Option<Flight>,
    stopped: bool,
}

impl ProviderScheduler {
    /// Create a scheduler that is visible and due immediately at virtual time zero.
    ///
    /// Zero intervals/deadlines are clamped to one millisecond so a caller cannot accidentally
    /// create a busy loop or an operation that is already expired at launch.
    pub fn new(interval_ms: u64, deadline_ms: u64) -> Self {
        Self {
            interval_ms: interval_ms.max(1),
            deadline_ms: deadline_ms.max(1),
            visible: true,
            next_due_ms: 0,
            generation: 1,
            next_request_id: 1,
            in_flight: None,
            stopped: false,
        }
    }

    pub fn interval_ms(self) -> u64 {
        self.interval_ms
    }

    pub fn deadline_ms(self) -> u64 {
        self.deadline_ms
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn visible(self) -> bool {
        self.visible
    }

    pub fn next_due_ms(self) -> u64 {
        self.next_due_ms
    }

    pub fn in_flight(self) -> bool {
        self.in_flight.is_some()
    }

    pub fn stopped(self) -> bool {
        self.stopped
    }

    /// Change visibility. Hiding invalidates in-flight completions and pauses future starts.
    /// Showing makes the provider due immediately without sleeping on the UI thread.
    pub fn set_visible(&mut self, now_ms: u64, visible: bool) {
        if self.visible == visible {
            return;
        }

        self.visible = visible;
        self.in_flight = None;
        self.generation = self.generation.saturating_add(1);
        self.next_due_ms = now_ms;
    }

    /// Replace the provider source (for example a selected media session or location).
    /// Late results from the previous source are rejected by generation.
    pub fn replace_source(&mut self, now_ms: u64) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.in_flight = None;
        self.next_due_ms = now_ms;
        self.generation
    }

    pub fn try_start(&mut self, now_ms: u64) -> StartDecision {
        if self.stopped {
            return StartDecision::Stopped;
        }
        if !self.visible {
            return StartDecision::Hidden;
        }
        if let Some(flight) = self.in_flight {
            if now_ms > flight.deadline_ms {
                self.in_flight = None;
                self.next_due_ms = now_ms.saturating_add(self.interval_ms);
                return StartDecision::Expired {
                    request_id: flight.request_id,
                    generation: flight.generation,
                };
            }
            return StartDecision::InFlight {
                request_id: flight.request_id,
                generation: flight.generation,
                deadline_ms: flight.deadline_ms,
            };
        }
        if now_ms < self.next_due_ms {
            return StartDecision::NotDue {
                next_due_ms: self.next_due_ms,
            };
        }

        let deadline_ms = now_ms.saturating_add(self.deadline_ms);
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        self.in_flight = Some(Flight {
            request_id,
            generation: self.generation,
            deadline_ms,
        });
        StartDecision::Started {
            request_id,
            generation: self.generation,
            deadline_ms,
        }
    }

    /// Record a provider completion. This does not cancel a native operation; callers must own
    /// and release the actual resource even when this method returns `TimedOut` or `Stale`.
    pub fn complete(
        &mut self,
        completion_generation: u64,
        completion_request_id: u64,
        now_ms: u64,
    ) -> CompletionDisposition {
        if self.stopped {
            return CompletionDisposition::Stopped;
        }
        if completion_generation != self.generation {
            return CompletionDisposition::Stale;
        }
        let Some(flight) = self.in_flight else {
            return CompletionDisposition::NoFlight;
        };
        if completion_request_id != flight.request_id {
            return CompletionDisposition::Stale;
        }
        self.in_flight = None;
        self.next_due_ms = now_ms.saturating_add(self.interval_ms);
        if now_ms > flight.deadline_ms {
            CompletionDisposition::TimedOut
        } else {
            CompletionDisposition::Applied
        }
    }

    pub fn shutdown(&mut self) {
        self.stopped = true;
        self.in_flight = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{CompletionDisposition, ProviderScheduler, StartDecision};

    #[test]
    fn hidden_mode_does_not_start_and_reopens_immediately() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        scheduler.set_visible(25, false);
        assert_eq!(scheduler.try_start(25), StartDecision::Hidden);

        scheduler.set_visible(900, true);
        assert_eq!(
            scheduler.try_start(900),
            StartDecision::Started {
                request_id: 1,
                generation: 3,
                deadline_ms: 1_000,
            }
        );
    }

    #[test]
    fn only_one_collection_is_in_flight_and_interval_is_enforced() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        let started = scheduler.try_start(0);
        assert_eq!(
            started,
            StartDecision::Started {
                request_id: 1,
                generation: 1,
                deadline_ms: 100,
            }
        );
        assert_eq!(
            scheduler.try_start(50),
            StartDecision::InFlight {
                request_id: 1,
                generation: 1,
                deadline_ms: 100,
            }
        );
        assert_eq!(scheduler.complete(1, 1, 60), CompletionDisposition::Applied);
        assert_eq!(
            scheduler.try_start(500),
            StartDecision::NotDue { next_due_ms: 1_060 }
        );
        assert_eq!(
            scheduler.try_start(1_060),
            StartDecision::Started {
                request_id: 2,
                generation: 1,
                deadline_ms: 1_160,
            }
        );
    }

    #[test]
    fn request_token_rejects_late_completion_from_an_older_flight() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        assert!(matches!(
            scheduler.try_start(0),
            StartDecision::Started {
                request_id: 1,
                generation: 1,
                ..
            }
        ));
        assert_eq!(scheduler.complete(1, 1, 60), CompletionDisposition::Applied);
        assert!(matches!(
            scheduler.try_start(1_060),
            StartDecision::Started {
                request_id: 2,
                generation: 1,
                ..
            }
        ));
        assert_eq!(
            scheduler.complete(1, 1, 1_061),
            CompletionDisposition::Stale
        );
        assert_eq!(
            scheduler.complete(1, 2, 1_062),
            CompletionDisposition::Applied
        );
    }

    #[test]
    fn deadline_expires_without_allowing_a_busy_retry() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        assert!(matches!(
            scheduler.try_start(0),
            StartDecision::Started { .. }
        ));
        assert_eq!(
            scheduler.try_start(101),
            StartDecision::Expired {
                request_id: 1,
                generation: 1,
            }
        );
        assert_eq!(
            scheduler.complete(1, 1, 102),
            CompletionDisposition::NoFlight
        );
        assert_eq!(
            scheduler.try_start(500),
            StartDecision::NotDue { next_due_ms: 1_101 }
        );
    }

    #[test]
    fn replacing_a_source_rejects_a_late_completion() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        assert!(matches!(
            scheduler.try_start(0),
            StartDecision::Started { .. }
        ));
        assert_eq!(scheduler.replace_source(10), 2);
        assert_eq!(scheduler.complete(1, 1, 20), CompletionDisposition::Stale);
        assert_eq!(
            scheduler.try_start(10),
            StartDecision::Started {
                request_id: 2,
                generation: 2,
                deadline_ms: 110,
            }
        );
    }

    #[test]
    fn hiding_invalidates_a_flight_and_shutdown_rejects_work() {
        let mut scheduler = ProviderScheduler::new(1_000, 100);
        assert!(matches!(
            scheduler.try_start(0),
            StartDecision::Started { .. }
        ));
        scheduler.set_visible(5, false);
        assert_eq!(scheduler.complete(1, 1, 10), CompletionDisposition::Stale);
        scheduler.shutdown();
        assert_eq!(scheduler.try_start(2_000), StartDecision::Stopped);
        assert_eq!(
            scheduler.complete(scheduler.generation(), 1, 2_000),
            CompletionDisposition::Stopped
        );
    }

    #[test]
    fn zero_limits_are_clamped_to_prevent_busy_loops() {
        let scheduler = ProviderScheduler::new(0, 0);
        assert_eq!(scheduler.interval_ms(), 1);
        assert_eq!(scheduler.deadline_ms(), 1);
    }
}
