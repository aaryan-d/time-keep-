//! Time helpers. Units are epoch **milliseconds** everywhere (pinned, §13).
//!
//! Local-day boundaries are computed without a timezone crate: on Windows the
//! UTC↔local offset is derived by comparing `GetLocalTime` with the current UTC
//! epoch (same trick v1 used); other platforms fall back to UTC with a one-time
//! console warning. An explicit override (§20.1 S15 — `--tz-offset-min` /
//! `ACTIVITY_TZ_OFFSET_MIN`, e.g. Docker's UTC default) replaces the derived
//! offset process-wide.
//!
//! Week/month boundaries follow the user's `day_start_hour` (§20.1 S14): a
//! "week" starts on the shifted-day boundary of its Monday, a "month" on the
//! shifted-day boundary of its 1st — so daily/weekly/monthly bucketing stays
//! consistent when the day doesn't start at local midnight.

pub const DAY_MS: i64 = 86_400_000;
pub const HOUR_MS: i64 = 3_600_000;

/// Current epoch time in milliseconds (UTC).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Process-wide UTC-offset override (minutes → ms), set once at startup from
/// `--tz-offset-min` / `ACTIVITY_TZ_OFFSET_MIN`. None → derive below.
static OFFSET_OVERRIDE_MIN: std::sync::OnceLock<i64> = std::sync::OnceLock::new();

/// Install the startup offset override (idempotent; first call wins).
pub fn set_offset_override_min(minutes: i64) {
    let _ = OFFSET_OVERRIDE_MIN.set(minutes);
}

/// UTC↔local offset in milliseconds (positive = east of UTC, e.g. IST = +19800000).
pub fn local_offset_ms() -> i64 {
    if let Some(m) = OFFSET_OVERRIDE_MIN.get() {
        return m * 60_000;
    }
    #[cfg(windows)]
    {
        windows_offset_ms()
    }
    #[cfg(not(windows))]
    {
        use std::sync::OnceLock;
        static WARNED: OnceLock<()> = OnceLock::new();
        if WARNED.set(()).is_err() {
            // warn once per process
            eprintln!("[time] non-Windows platform: using UTC for local-day boundaries (no tz crate)");
        }
        0
    }
}

#[cfg(windows)]
fn windows_offset_ms() -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut st = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        GetLocalTime(&mut st);
        if st.wYear == 0 {
            return 0;
        }
        let days = days_from_civil(st.wYear as i32, st.wMonth as u32, st.wDay as u32);
        let local_wall_s = days * 86_400 + st.wHour as i64 * 3600 + st.wMinute as i64 * 60 + st.wSecond as i64;
        let utc_now_s = now_ms() / 1000;
        (local_wall_s - utc_now_s) * 1000
    }
}

/// Days since the Unix epoch for a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64;
    let m = m as i64;
    let d = d as i64;
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400; // [0, 399]
    let mp = (m + 9) % 12; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: civil date for a day index since the epoch.
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 - doe / 36524 + doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    ((y + i64::from(m <= 2)) as i32, m as u32, d as u32)
}

fn floor_div(a: i64, b: i64) -> i64 {
    let q = a / b;
    let r = a % b;
    if r != 0 && (r < 0) != (b < 0) {
        q - 1
    } else {
        q
    }
}

fn floor_mod(a: i64, b: i64) -> i64 {
    let r = a % b;
    if r < 0 {
        r + b
    } else {
        r
    }
}

/// Local day index (days since epoch in LOCAL time) for an instant.
pub fn local_day_index(ms: i64, offset_ms: i64) -> i64 {
    floor_div(ms + offset_ms, DAY_MS)
}

/// Epoch ms of the most recent local day boundary ≤ `ms`, shifted by
/// `day_start_hour` hours (0 = local midnight; 4 = "day" starts at 04:00).
/// Boundaries are at epoch `k*DAY + h*HOUR - offset`; pick the largest ≤ ms.
pub fn day_start_ms(ms: i64, offset_ms: i64, day_start_hour: u32) -> i64 {
    let h = i64::from(day_start_hour) * HOUR_MS;
    let k = floor_div(ms + offset_ms - h, DAY_MS);
    k * DAY_MS + h - offset_ms
}

/// Day index whose boundaries are shifted by `day_start_hour` (same partition
/// as [`day_start_ms`]: day `k` starts at `k*DAY + h*HOUR - offset`).
pub fn shifted_day_index(ms: i64, offset_ms: i64, day_start_hour: u32) -> i64 {
    let h = i64::from(day_start_hour) * HOUR_MS;
    floor_div(ms + offset_ms - h, DAY_MS)
}

/// Epoch ms of the start of shifted-day `idx` (inverse of [`shifted_day_index`]).
pub fn shifted_day_start(idx: i64, offset_ms: i64, day_start_hour: u32) -> i64 {
    let h = i64::from(day_start_hour) * HOUR_MS;
    idx * DAY_MS + h - offset_ms
}

/// Start of the local Monday-based week containing `ms`, aligned to the
/// shifted-day grid (§20.1 S14): the week starts on the `day_start_hour`
/// boundary of its Monday (day_start_hour=0 → plain local midnight, the old
/// behavior). 1970-01-01 was a Thursday; Monday = 0.
pub fn week_start_ms(ms: i64, offset_ms: i64, day_start_hour: u32) -> i64 {
    let day_start = day_start_ms(ms, offset_ms, day_start_hour);
    let idx = local_day_index(day_start, offset_ms);
    let dow_mon0 = floor_mod(idx + 3, 7);
    day_start - dow_mon0 * DAY_MS
}

/// Start of the local calendar month containing `ms`, aligned to the
/// shifted-day grid (§20.1 S14): the month starts on the `day_start_hour`
/// boundary of its 1st (day_start_hour=0 → plain local midnight).
pub fn month_start_ms(ms: i64, offset_ms: i64, day_start_hour: u32) -> i64 {
    let day_start = day_start_ms(ms, offset_ms, day_start_hour);
    let idx = local_day_index(day_start, offset_ms);
    let (y, m, _) = civil_from_days(idx);
    days_from_civil(y, m, 1) * DAY_MS + i64::from(day_start_hour) * HOUR_MS - offset_ms
}

/// Local `YYYY-MM-DD` for an instant.
pub fn local_date_str(ms: i64, offset_ms: i64) -> String {
    let (y, m, d) = civil_from_days(local_day_index(ms, offset_ms));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Local hour-of-day (0..=23) for an instant.
pub fn local_hour(ms: i64, offset_ms: i64) -> i64 {
    floor_mod(ms + offset_ms, DAY_MS) / HOUR_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip() {
        for days in [-1, 0, 1, 10957, 20802, 25000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "roundtrip failed for day {days}");
        }
    }

    #[test]
    fn known_day_indices() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 15), 20802);
        // UTC offset 0: day index is just ms/DAY.
        assert_eq!(local_day_index(3 * DAY_MS + 5, 0), 3);
        // Offset +2h: an instant 1h before UTC midnight belongs to the previous local day.
        assert_eq!(local_day_index(DAY_MS - 3_600_000, 7_200_000), 1);
    }

    #[test]
    fn day_start_with_offset_hour() {
        // offset 0, day_start_hour 0: exact UTC midnight.
        assert_eq!(day_start_ms(3 * DAY_MS + 123, 0, 0), 3 * DAY_MS);
        // day_start_hour 4 at 02:00 → boundary is yesterday 04:00.
        let t = 5 * DAY_MS + 2 * HOUR_MS;
        assert_eq!(day_start_ms(t, 0, 4), 4 * DAY_MS + 4 * HOUR_MS);
        // day_start_hour 4 at 06:00 → today 04:00.
        let t2 = 5 * DAY_MS + 6 * HOUR_MS;
        assert_eq!(day_start_ms(t2, 0, 4), 5 * DAY_MS + 4 * HOUR_MS);
    }

    #[test]
    fn week_starts_on_monday() {
        // 2026-12-15 is a Tuesday; its Monday is 2026-12-14 (day index 20801).
        let tue = days_from_civil(2026, 12, 15) as i64 * DAY_MS;
        assert_eq!(week_start_ms(tue, 0, 0), 20801 * DAY_MS);
        // A Monday stays on itself.
        let mon = days_from_civil(2026, 12, 14) as i64 * DAY_MS;
        assert_eq!(week_start_ms(mon, 0, 0), mon);
    }

    /// §20.1 S14: week/month boundaries follow day_start_hour — the week
    /// starts on the shifted boundary of its Monday, the month on the shifted
    /// boundary of its 1st.
    #[test]
    fn week_and_month_follow_day_start_hour() {
        // 2026-12-14 is a Monday. With day_start_hour=4 the week starts at
        // Mon 04:00, not Mon 00:00.
        let mon4 = days_from_civil(2026, 12, 14) as i64 * DAY_MS + 4 * HOUR_MS;
        assert_eq!(week_start_ms(mon4 + 6 * HOUR_MS, 0, 4), mon4);
        // A Tuesday 02:00 still belongs to Monday's 04:00-start week.
        let tue2 = days_from_civil(2026, 12, 15) as i64 * DAY_MS + 2 * HOUR_MS;
        assert_eq!(week_start_ms(tue2, 0, 4), mon4);
        // Month: 2026-03-01 00:00 with day_start_hour=4 → month starts Mar 1
        // 04:00; an instant at Mar 1 02:00 belongs to FEBRUARY's shifted month.
        let mar1_4 = days_from_civil(2026, 3, 1) as i64 * DAY_MS + 4 * HOUR_MS;
        assert_eq!(month_start_ms(mar1_4 + 10 * HOUR_MS, 0, 4), mar1_4);
        let feb28_23 = days_from_civil(2026, 2, 28) as i64 * DAY_MS + 23 * HOUR_MS;
        assert_eq!(month_start_ms(feb28_23, 0, 4), days_from_civil(2026, 2, 1) as i64 * DAY_MS + 4 * HOUR_MS);
    }

    #[test]
    fn month_and_date_strings() {
        let mar1 = days_from_civil(2026, 3, 1) as i64 * DAY_MS;
        assert_eq!(month_start_ms(mar1 + 15 * DAY_MS, 0, 0), mar1);
        assert_eq!(local_date_str(mar1, 0), "2026-03-01");
        assert_eq!(local_hour(mar1 + 13 * HOUR_MS + 60_000, 0), 13);
    }

    #[test]
    fn local_midnight_is_recent_on_this_machine() {
        let now = now_ms();
        let midnight = day_start_ms(now, local_offset_ms(), 0);
        assert!(midnight <= now, "midnight {midnight} in future vs now {now}");
        assert!(now - midnight < 25 * HOUR_MS, "midnight too far back: {midnight}");
    }
}