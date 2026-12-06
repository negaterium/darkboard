//! Toolkit-free byte-counter to rate conversion shared by disk and network providers.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateStatus {
    Fresh,
    Priming,
    Reset,
    Unavailable,
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteCounters {
    pub first: u64,
    pub second: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRates {
    pub status: RateStatus,
    pub first_per_second: Option<u64>,
    pub second_per_second: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateError {
    CounterReset,
    InvalidInterval,
}

pub fn rates_from_counters(
    previous: Option<ByteCounters>,
    current: ByteCounters,
    elapsed_ms: u64,
) -> Result<ByteRates, RateError> {
    let Some(previous) = previous else {
        return Ok(ByteRates {
            status: RateStatus::Priming,
            first_per_second: None,
            second_per_second: None,
        });
    };
    if elapsed_ms == 0 {
        return Err(RateError::InvalidInterval);
    }
    let first_delta = current
        .first
        .checked_sub(previous.first)
        .ok_or(RateError::CounterReset)?;
    let second_delta = current
        .second
        .checked_sub(previous.second)
        .ok_or(RateError::CounterReset)?;
    Ok(ByteRates {
        status: RateStatus::Fresh,
        first_per_second: Some(per_second(first_delta, elapsed_ms)),
        second_per_second: Some(per_second(second_delta, elapsed_ms)),
    })
}

fn per_second(delta: u64, elapsed_ms: u64) -> u64 {
    ((delta as u128 * 1_000) / elapsed_ms as u128).min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::{ByteCounters, RateError, RateStatus, rates_from_counters};

    #[test]
    fn first_sample_is_explicitly_priming() {
        let sample = rates_from_counters(
            None,
            ByteCounters {
                first: 100,
                second: 200,
            },
            1_000,
        )
        .unwrap();
        assert_eq!(sample.status, RateStatus::Priming);
        assert_eq!(sample.first_per_second, None);
        assert_eq!(sample.second_per_second, None);
    }

    #[test]
    fn deltas_are_normalized_to_bytes_per_second_without_overflow() {
        let sample = rates_from_counters(
            Some(ByteCounters {
                first: 1_000,
                second: 10,
            }),
            ByteCounters {
                first: 3_000,
                second: 510,
            },
            500,
        )
        .unwrap();
        assert_eq!(sample.status, RateStatus::Fresh);
        assert_eq!(sample.first_per_second, Some(4_000));
        assert_eq!(sample.second_per_second, Some(1_000));
    }

    #[test]
    fn counter_reset_is_not_reported_as_a_large_rate() {
        assert_eq!(
            rates_from_counters(
                Some(ByteCounters {
                    first: 100,
                    second: 100,
                }),
                ByteCounters {
                    first: 90,
                    second: 110,
                },
                1_000,
            ),
            Err(RateError::CounterReset)
        );
    }

    #[test]
    fn zero_elapsed_time_is_rejected() {
        assert_eq!(
            rates_from_counters(
                Some(ByteCounters {
                    first: 100,
                    second: 100,
                }),
                ByteCounters {
                    first: 110,
                    second: 120,
                },
                0,
            ),
            Err(RateError::InvalidInterval)
        );
    }
}
