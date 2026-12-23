//! The bounded retry schedule shared by renewal and outstanding revocations.

use std::time::Duration;

use sidekicks_std::retry::jitter::{draw_jitter_sample, spread_either_way};

/// The wait before retry number `retry` (zero based), or no more retries this run.
pub(super) fn retry_wait(retry: usize) -> Option<Duration> {
    const WAITS: [Duration; 6] = [
        Duration::from_mins(1),
        Duration::from_mins(5),
        Duration::from_mins(15),
        Duration::from_hours(1),
        Duration::from_hours(3),
        Duration::from_hours(6),
    ];
    WAITS
        .get(retry)
        .map(|wait| wait.mul_f64(spread_either_way(0.1, draw_jitter_sample())))
}
