//! Wall-clock times and durations of Mach host clock (`mach_absolute_time`) readings.

use std::time::Duration;

use time::OffsetDateTime;

use crate::ffi::host_time;

/// The wall-clock time of a host clock reading; a reading from the future is now.
#[must_use]
pub fn wall_clock(ticks: u64) -> OffsetDateTime {
    let ago = host_time::nanos(host_time::now().saturating_sub(ticks));
    OffsetDateTime::now_utc() - Duration::from_nanos(ago)
}

/// The time between two host clock readings; zero when `end` precedes `start`.
#[must_use]
pub fn between(start: u64, end: u64) -> Duration {
    Duration::from_nanos(host_time::nanos(end.saturating_sub(start)))
}
