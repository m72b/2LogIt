//! The engine's wall clock: system UTC time plus the current Windows UTC
//! offset (DST-aware), read on demand so time zone changes take effect
//! immediately.

use twologit_core::activity::TZ_OFFSET_RANGE;
use twologit_core::{TzOffsetMin, UtcMillis};
use twologit_storage::Clock;
use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

const TIME_ZONE_ID_STANDARD: u32 = 1;
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
const TIME_ZONE_ID_INVALID: u32 = u32::MAX;

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> UtcMillis {
        twologit_storage::clock::system_now_ms()
    }

    fn tz_offset_min(&self) -> TzOffsetMin {
        local_tz_offset_min()
    }
}

/// Current local time minus UTC in minutes; 0 if Windows cannot say.
pub fn local_tz_offset_min() -> TzOffsetMin {
    let mut info = TIME_ZONE_INFORMATION::default();
    // SAFETY: `info` is a valid, writable TIME_ZONE_INFORMATION.
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    // UTC = local + bias, so local - UTC = -(bias).
    let bias = match id {
        TIME_ZONE_ID_INVALID => return 0,
        TIME_ZONE_ID_STANDARD => info.Bias + info.StandardBias,
        TIME_ZONE_ID_DAYLIGHT => info.Bias + info.DaylightBias,
        _ => info.Bias,
    };
    let offset = -i64::from(bias);
    let (lo, hi) = (*TZ_OFFSET_RANGE.start(), *TZ_OFFSET_RANGE.end());
    offset.clamp(i64::from(lo), i64::from(hi)) as TzOffsetMin
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_is_plausible() {
        let offset = local_tz_offset_min();
        assert!(TZ_OFFSET_RANGE.contains(&offset));
        // Offsets are whole quarter hours everywhere.
        assert_eq!(offset % 15, 0);
        let now = SystemClock.now_ms();
        assert!(now > 1_700_000_000_000, "after Nov 2023: {now}");
    }
}
