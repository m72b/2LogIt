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

/// How long this PC has slept or hibernated since it was started. Unlike the
/// wall clock, this does not change when the user sets the time.
pub fn slept_ms() -> u64 {
    use windows::Win32::System::WindowsProgramming::{
        QueryInterruptTime, QueryUnbiasedInterruptTime,
    };
    let mut awake = 0u64;
    // SAFETY: `awake` is a valid, writable u64. It is read first, so the
    // difference cannot be negative.
    let total = unsafe {
        if !QueryUnbiasedInterruptTime(&mut awake).as_bool() {
            return 0;
        }
        QueryInterruptTime()
    };
    total.saturating_sub(awake) / 10_000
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

/// Local time minus UTC in minutes at the instant `utc_ms` (historic DST
/// rules of the current time zone), for imported times. Falls back to the
/// current offset if Windows cannot convert.
pub fn tz_offset_at(utc_ms: UtcMillis) -> TzOffsetMin {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
    };
    const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;
    let Some(ticks) = utc_ms
        .checked_mul(10_000)
        .and_then(|t| t.checked_add(EPOCH_DIFF_100NS))
        .filter(|t| *t >= 0)
    else {
        return local_tz_offset_min();
    };
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut local_ft = FILETIME::default();
    // SAFETY: valid in/out structures; a null time zone means the current
    // dynamic time zone.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc).is_ok()
            && SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).is_ok()
            && SystemTimeToFileTime(&local, &mut local_ft).is_ok()
    };
    if !ok {
        return local_tz_offset_min();
    }
    let local_ticks =
        (i64::from(local_ft.dwHighDateTime) << 32) | i64::from(local_ft.dwLowDateTime);
    let minutes = (local_ticks - ticks) / 600_000_000;
    let (lo, hi) = (*TZ_OFFSET_RANGE.start(), *TZ_OFFSET_RANGE.end());
    minutes.clamp(i64::from(lo), i64::from(hi)) as TzOffsetMin
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_at_now_matches_the_current_offset() {
        let now = SystemClock.now_ms();
        assert_eq!(tz_offset_at(now), local_tz_offset_min());
        // Half a year away the offset may differ by DST, by at most 2 h.
        let other = tz_offset_at(now - 182 * 86_400_000);
        assert!((other - local_tz_offset_min()).abs() <= 120);
        assert_eq!(tz_offset_at(-1_000_000_000_000_000), local_tz_offset_min());
    }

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
