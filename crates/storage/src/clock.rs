//! Time source for the writer (injectable for tests).

use std::time::{SystemTime, UNIX_EPOCH};

use twologit_core::{TzOffsetMin, UtcMillis};

/// Wall-clock time and the current UTC offset.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> UtcMillis;
    /// Current local offset from UTC in minutes.
    fn tz_offset_min(&self) -> TzOffsetMin;
}

/// System time with a fixed UTC offset of 0. The engine supplies a clock
/// that reads the Windows time zone instead.
#[derive(Debug, Default, Clone, Copy)]
pub struct UtcClock;

impl Clock for UtcClock {
    fn now_ms(&self) -> UtcMillis {
        system_now_ms()
    }
    fn tz_offset_min(&self) -> TzOffsetMin {
        0
    }
}

/// Current system time as UTC epoch milliseconds (0 if the clock is before
/// 1970).
pub fn system_now_ms() -> UtcMillis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
