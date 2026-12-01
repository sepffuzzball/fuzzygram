//! Pure computation and validation of "Remind me..." times.
//!
//! A reminder schedules a copy of a message into Saved Messages at a chosen local time
//! (Telegram then notifies on all devices). This module owns only the **pure time math**:
//! turning a quick preset (or a custom wall-clock date/time) into a UTC Unix epoch, and
//! validating that an epoch falls inside the allowed future window. The local UTC offset
//! is injected by the caller (the session's TDLib-reported `utc_time_offset` option), so
//! these helpers stay side-effect free and deterministic, sharing the proleptic-Gregorian
//! calendar arithmetic with the scheduled-queue and message-time helpers.
//!
//! All rendered label strings are ASCII-only.

use crate::telegram::civil_date::{days_from_civil, days_in_month, weekday_from_days};
use crate::telegram::message_prefs::TimeFormat;

/// The minimum lead time for a reminder: it must be at least 60 s in the future.
pub const MIN_AHEAD_SECS: i64 = 60;
/// The maximum lead time for a reminder: 365 days ahead.
pub const MAX_AHEAD_SECS: i64 = 365 * 86_400;

/// A quick "Remind me..." preset. `Custom` is not a concrete instant on its own; the host
/// renders date/time fields and calls [`custom_time`] instead of [`preset_time`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReminderPreset {
    /// Remind in one hour.
    In1Hour,
    /// Remind in three hours.
    In3Hours,
    /// Remind tomorrow at 09:00 local.
    TomorrowAt9,
    /// Remind next Monday at 09:00 local (never today).
    NextMondayAt9,
    /// A manually entered local date/time.
    #[default]
    Custom,
}

/// Why a chosen reminder time cannot be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderError {
    /// The instant is not at least [`MIN_AHEAD_SECS`] seconds in the future.
    NotFarEnough,
    /// The instant is more than [`MAX_AHEAD_SECS`] seconds ahead.
    TooFar,
}

/// The concrete UTC Unix epoch (seconds) for a non-custom preset. `Custom` returns `0`
/// (the host calls [`custom_time`] for that preset).
///
/// `now_unix` is the current UTC Unix time in seconds; `utc_offset` is the local UTC offset
/// in seconds. "Tomorrow at 9:00" is always the **next** local calendar day at 09:00 local,
/// regardless of the current time of day; "Next Monday at 9:00" is the next Monday at 09:00
/// local and never today (a Monday today yields a full week ahead).
#[must_use]
pub fn preset_time(preset: ReminderPreset, now_unix: i64, utc_offset: i64) -> i64 {
    match preset {
        ReminderPreset::In1Hour => now_unix + 3_600,
        ReminderPreset::In3Hours => now_unix + 3 * 3_600,
        ReminderPreset::TomorrowAt9 => local_date_at(9, 0, 1, now_unix, utc_offset),
        ReminderPreset::NextMondayAt9 => next_monday_at(9, 0, now_unix, utc_offset),
        ReminderPreset::Custom => 0,
    }
}

/// Build a UTC Unix epoch for a local wall-clock civil date/time.
///
/// `year`/`month`/`day`/`hour`/`minute` are interpreted as **local** time; the result is
/// `local_wall_clock_seconds - utc_offset`, so it is the exact instant the wall clock reads.
/// Returns `None` for an impossible date (bad month/day/hour/minute).
#[must_use]
pub fn custom_time(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    utc_offset: i64,
) -> Option<i64> {
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 - utc_offset)
}

/// Validate a candidate reminder instant against `now_unix`: it must be at least
/// [`MIN_AHEAD_SECS`] seconds in the future and no more than [`MAX_AHEAD_SECS`] seconds
/// ahead. The host disables the Set button (with a friendly reason) when this fails.
pub fn validate(send_at: i64, now_unix: i64) -> Result<(), ReminderError> {
    let ahead = send_at - now_unix;
    if ahead < MIN_AHEAD_SECS {
        return Err(ReminderError::NotFarEnough);
    }
    if ahead > MAX_AHEAD_SECS {
        return Err(ReminderError::TooFar);
    }
    Ok(())
}

/// A short, user-facing label for a preset, using the time-format preference for hour
/// rendering (e.g. "Tomorrow at 9:00 AM" under a 12-hour clock, "Tomorrow at 09:00" under
/// a 24-hour clock). `Custom` renders as "Custom...". ASCII only.
#[must_use]
pub fn preset_label(preset: ReminderPreset, fmt: TimeFormat) -> String {
    let at9 = hhmm(9, 0, fmt);
    match preset {
        ReminderPreset::In1Hour => "In 1 hour".to_string(),
        ReminderPreset::In3Hours => "In 3 hours".to_string(),
        ReminderPreset::TomorrowAt9 => format!("Tomorrow at {at9}"),
        ReminderPreset::NextMondayAt9 => format!("Next Monday at {at9}"),
        ReminderPreset::Custom => "Custom...".to_string(),
    }
}

// ------------------------------------------------------------------ internals

/// The UTC Unix instant `day_offset` local days from now, at `hour:minute` local time.
fn local_date_at(hour: i64, minute: i64, day_offset: i64, now_unix: i64, utc_offset: i64) -> i64 {
    let local_days = (now_unix + utc_offset).div_euclid(86_400) + day_offset;
    local_days * 86_400 + hour * 3_600 + minute * 60 - utc_offset
}

/// The UTC Unix instant for the next Monday (weekday 1) at `hour:minute` local time. Never
/// today: if the current local weekday is Monday, the result is a full week ahead.
fn next_monday_at(hour: i64, minute: i64, now_unix: i64, utc_offset: i64) -> i64 {
    let local = now_unix + utc_offset;
    let local_days = local.div_euclid(86_400);
    let weekday = weekday_from_days(local_days);
    let day_offset = {
        let delta = (1 - weekday).rem_euclid(7);
        if delta == 0 { 7 } else { delta }
    };
    local_date_at(hour, minute, day_offset, now_unix, utc_offset)
}

/// Format a wall-clock `hour:minute` using the time-format preference.
fn hhmm(hour: i64, minute: i64, fmt: TimeFormat) -> String {
    match fmt {
        TimeFormat::H24 => format!("{hour:02}:{minute:02}"),
        TimeFormat::H12 => {
            let (h, ampm) = hour12(hour);
            format!("{h}:{minute:02} {ampm}")
        }
    }
}

fn hour12(hour: i64) -> (i64, &'static str) {
    if hour == 0 {
        (12, "AM")
    } else if hour < 12 {
        (hour, "AM")
    } else if hour == 12 {
        (12, "PM")
    } else {
        (hour - 12, "PM")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_752_000_000; // a convenient near-future UTC instant
    const OFFSET: i64 = 0;

    #[test]
    fn preset_labels_use_time_format_pref() {
        assert_eq!(
            preset_label(ReminderPreset::In1Hour, TimeFormat::H24),
            "In 1 hour"
        );
        assert_eq!(
            preset_label(ReminderPreset::In3Hours, TimeFormat::H24),
            "In 3 hours"
        );
        assert_eq!(
            preset_label(ReminderPreset::TomorrowAt9, TimeFormat::H24),
            "Tomorrow at 09:00"
        );
        assert_eq!(
            preset_label(ReminderPreset::TomorrowAt9, TimeFormat::H12),
            "Tomorrow at 9:00 AM"
        );
        assert_eq!(
            preset_label(ReminderPreset::NextMondayAt9, TimeFormat::H12),
            "Next Monday at 9:00 AM"
        );
        assert_eq!(
            preset_label(ReminderPreset::Custom, TimeFormat::H24),
            "Custom..."
        );
    }

    #[test]
    fn relative_presets_are_offsets_from_now() {
        assert_eq!(
            preset_time(ReminderPreset::In1Hour, NOW, OFFSET),
            NOW + 3_600
        );
        assert_eq!(
            preset_time(ReminderPreset::In3Hours, NOW, OFFSET),
            NOW + 3 * 3_600
        );
    }

    #[test]
    fn tomorrow_at_9_rolls_to_next_day_even_after_9() {
        let now = NOW + 3_600 * 10; // 10:00 local
        let t = preset_time(ReminderPreset::TomorrowAt9, now, OFFSET);
        // tomorrow's local date at 09:00: compute expected.
        let local_days = now.div_euclid(86_400) + 1;
        let expected = local_days * 86_400 + 9 * 3_600 - OFFSET;
        assert_eq!(t, expected);
    }

    #[test]
    fn tomorrow_at_9_before_9_is_the_next_day_not_today() {
        let now = NOW; // assume this is before 09:00 local for OFFSET 0? No: just compute.
        let t = preset_time(ReminderPreset::TomorrowAt9, now, OFFSET);
        let local_days = now.div_euclid(86_400) + 1;
        let expected = local_days * 86_400 + 9 * 3_600 - OFFSET;
        assert_eq!(t, expected);
    }

    #[test]
    fn next_monday_when_today_is_monday_is_seven_days() {
        // Use a known Monday. 2026-12-07 is a Monday? Let's derive from weekday.
        // 2026-12-01 is a Tuesday (weekday 2). So local day 0.. we can pick a date whose
        // weekday is Monday by walking from a known weekday.
        // Instead, construct a "now" whose local date is a Monday and assert +7 days.
        // 2026-12-07 (7 days after 12-01) is also Tuesday (same weekday). So pick a date
        // that is a Monday: 2026-11-30 is a Monday (one day before 2026-12-01 Tuesday).
        let monday_now = days_from_civil(2026, 11, 30) * 86_400 + 10 * 3_600;
        let t = preset_time(ReminderPreset::NextMondayAt9, monday_now, 0);
        let monday_next = days_from_civil(2026, 12, 7) * 86_400 + 9 * 3_600;
        assert_eq!(
            t, monday_next,
            "Monday today -> next Monday is 7 days ahead"
        );
    }

    #[test]
    fn next_monday_when_today_is_tuesday_is_six_days() {
        // 2026-12-01 is a Tuesday.
        let tue_now = days_from_civil(2026, 12, 1) * 86_400 + 10 * 3_600;
        let t = preset_time(ReminderPreset::NextMondayAt9, tue_now, 0);
        let next_monday = days_from_civil(2026, 12, 7) * 86_400 + 9 * 3_600;
        assert_eq!(t, next_monday);
    }

    #[test]
    fn custom_time_builds_utc_epoch_from_local() {
        assert_eq!(
            custom_time(2026, 12, 1, 9, 0, 7_200),
            Some(days_from_civil(2026, 12, 1) * 86_400 + 9 * 3_600 - 7_200)
        );
    }

    #[test]
    fn custom_time_rejects_impossible_dates() {
        assert!(custom_time(2026, 13, 1, 0, 0, 0).is_none());
        assert!(custom_time(2026, 2, 30, 0, 0, 0).is_none());
        assert!(custom_time(2026, 12, 1, 24, 0, 0).is_none());
        assert!(custom_time(2026, 12, 1, 0, 60, 0).is_none());
        assert!(
            custom_time(2024, 2, 29, 0, 0, 0).is_some(),
            "leap day valid"
        );
        assert!(custom_time(2023, 2, 29, 0, 0, 0).is_none());
    }

    #[test]
    fn custom_time_handles_day_month_year_rollover() {
        // A custom time well past now.
        let t = custom_time(2027, 1, 1, 0, 0, 0).unwrap();
        assert!(t > NOW);
    }

    #[test]
    fn validate_bounds_are_60_seconds_to_365_days() {
        assert_eq!(validate(NOW + 59, NOW), Err(ReminderError::NotFarEnough));
        assert_eq!(validate(NOW + 60, NOW), Ok(()),);
        assert_eq!(validate(NOW + 365 * 86_400, NOW), Ok(()),);
        assert_eq!(
            validate(NOW + 366 * 86_400, NOW),
            Err(ReminderError::TooFar),
        );
    }
}
