//! Shared, pure proleptic-Gregorian calendar arithmetic (no external deps).
//!
//! The date conversions are Hinnant's public-domain `civil_from_days` /
//! `days_from_civil` algorithms. They were originally private helpers inside
//! `scheduled_queue`; they are factored out here so the message-time helpers
//! (`msg_time`) can reuse exactly the same math instead of duplicating it. The
//! behavior and the output of [`crate::telegram::scheduled_queue::format_utc`]
//! and [`crate::telegram::scheduled_queue::format_local`] are unchanged.
//!
//! All functions are side-effect free and operate on epoch-day counts (days since
//! the Unix epoch) or civil calendar fields.

/// Inverse of the civil-from-days conversion. Hinnant's public-domain algorithm.
/// Returns the `(year, month, day)` for an epoch-day count `z` (days since the
/// Unix epoch). Month is 1-based.
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// Inverse of [`civil_from_days`]: days since the Unix epoch for a proleptic-Gregorian civil date.
/// Hinnant's public-domain algorithm.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The number of days in `month` of `year`; `0` for an out-of-range month.
pub(crate) fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Whether `year` is a leap year in the proleptic Gregorian calendar.
pub(crate) fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// The weekday index for an epoch-day count `z` (days since the Unix epoch),
/// where `0 == Sunday` through `6 == Saturday`. The Unix epoch (day 0) was a
/// Thursday.
pub(crate) fn weekday_from_days(z: i64) -> i64 {
    (z + 4).rem_euclid(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The epoch day 0 (1970-01-01) was a Thursday.
    #[test]
    fn weekday_matches_known_epoch() {
        assert_eq!(weekday_from_days(0), 4); // Thursday
        assert_eq!(weekday_from_days(1), 5); // Friday
        assert_eq!(weekday_from_days(4), 1); // Monday
        // 2026-12-01 is a Tuesday. Days from epoch to 2026-12-01:
        let days = days_from_civil(2026, 12, 1);
        assert_eq!(weekday_from_days(days), 2); // Tuesday
    }

    #[test]
    fn civil_round_trips() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2026, 12, 1),
            (2000, 2, 29),
            (1900, 2, 28),
            (2030, 6, 15),
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }

    #[test]
    fn days_in_month_is_correct() {
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2023, 2), 28);
        assert_eq!(days_in_month(2024, 4), 30);
        assert_eq!(days_in_month(2024, 13), 0);
    }
}
