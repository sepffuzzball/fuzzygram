//! Pure formatting of message send/edit times.
//!
//! The UTC offset is injected by the caller (the session's TDLib-reported
//! `utc_time_offset` option) so these helpers stay side-effect free and
//! deterministic. The underlying calendar arithmetic is shared with the
//! scheduled-queue helpers (see [`crate::telegram::civil_date`]); their output
//! and tests are unchanged.
//!
//! All rendered strings are ASCII-only.
use crate::telegram::civil_date::{civil_from_days, weekday_from_days};
use crate::telegram::message_prefs::TimeFormat;
use crate::telegram::model::Message;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The short send-time label for a bubble (e.g. `14:05` or `2:05 PM`), with an
/// optional `edited ` prefix. Returns the empty string when the message has no
/// usable timestamp (`date <= 0`), so a pending local send shows no time at all.
#[must_use]
pub(crate) fn bubble_time_label(m: &Message, utc_offset: i64, fmt: TimeFormat) -> String {
    if m.date <= 0 {
        return String::new();
    }
    let t = short_time(m.date, utc_offset, fmt);
    if m.edit_date > 0 {
        format!("edited {t}")
    } else {
        t
    }
}

/// Format a short local wall-clock time for `unix` (UTC seconds) at the given
/// `utc_offset_secs`. `H24` yields `14:05`; `H12` yields `2:05 PM` (midnight
/// `12:00 AM`, noon `12:00 PM`). Returns the empty string for `unix <= 0`.
#[must_use]
pub(crate) fn short_time(unix: i64, utc_offset_secs: i64, fmt: TimeFormat) -> String {
    if unix <= 0 {
        return String::new();
    }
    let local = unix + utc_offset_secs;
    let rem = local.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    match fmt {
        TimeFormat::H24 => format!("{hour:02}:{minute:02}"),
        TimeFormat::H12 => {
            let (h, ampm) = hour12(hour);
            format!("{h}:{minute:02} {ampm}")
        }
    }
}

/// Format a full local wall-clock date-time (e.g. `Tue, 1 Dec 2026, 14:05:33` /
/// `Tue, 1 Dec 2026, 2:05:33 PM`). Returns the empty string for `unix <= 0` or an
/// out-of-range epoch.
#[must_use]
pub(crate) fn full_datetime(unix: i64, utc_offset_secs: i64, fmt: TimeFormat) -> String {
    if unix <= 0 {
        return String::new();
    }
    let local = unix + utc_offset_secs;
    let secs = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    if !((i64::MIN / 146_097)..=(i64::MAX / 146_097)).contains(&secs) {
        return String::new();
    }
    let (year, month, day) = civil_from_days(secs);
    if !(0..=9999).contains(&year) {
        return String::new();
    }
    let weekday = weekday_from_days(secs);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let time = format_full_time(hour, minute, second, fmt);
    format!(
        "{}, {} {} {}, {}",
        WEEKDAYS[weekday as usize],
        day,
        MONTHS[(month - 1) as usize],
        year,
        time
    )
}

/// The tooltip shown over a bubble time label: the full send datetime, plus a
/// second `Edited <full datetime>` line when the message was edited.
#[must_use]
pub(crate) fn time_tooltip(m: &Message, utc_offset: i64, fmt: TimeFormat) -> String {
    let mut tip = full_datetime(m.date, utc_offset, fmt);
    if m.edit_date > 0 {
        let edited = full_datetime(m.edit_date, utc_offset, fmt);
        if !edited.is_empty() {
            if !tip.is_empty() {
                tip.push('\n');
            }
            tip.push_str(&format!("Edited {edited}"));
        }
    }
    tip
}

/// Convert a 24-hour hour to the 12-hour representation and AM/PM suffix.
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

fn format_full_time(hour: i64, minute: i64, second: i64, fmt: TimeFormat) -> String {
    match fmt {
        TimeFormat::H24 => format!("{hour:02}:{minute:02}:{second:02}"),
        TimeFormat::H12 => {
            let (h, ampm) = hour12(hour);
            format!("{h}:{minute:02}:{second:02} {ampm}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::{ContentKind, Message};

    /// A minimal `Message` carrying only the fields under test; every other field
    /// holds its safe default.
    fn msg(id: i64, date: i64, edit_date: i64) -> Message {
        Message {
            id,
            chat_id: 5,
            is_outgoing: false,
            date,
            text: String::new(),
            plain_text: true,
            reply_to: None,
            sender: None,
            sender_chat: None,
            content_kind: ContentKind::Text,
            media: None,
            document: None,
            media_album_id: 0,
            content_file_id: None,
            media_gate: Default::default(),
            reactions: None,
            poll: None,
            custom_emoji: Vec::new(),
            service_notice: None,
            topic_id: None,
            entities: Vec::new(),
            edit_date,
            forward_origin: None,
            views: None,
            forwards: None,
            reply_count: None,
            author_signature: String::new(),
            via_bot_user_id: 0,
            story: None,
            speech: None,
        }
    }

    #[test]
    fn short_time_24h() {
        assert_eq!(short_time(1_796_136_000, 0, TimeFormat::H24), "14:40");
    }

    #[test]
    fn short_time_12h() {
        // 14:40 -> 2:40 PM
        assert_eq!(short_time(1_796_136_000, 0, TimeFormat::H12), "2:40 PM");
    }

    #[test]
    fn short_time_midnight_and_noon() {
        // Midnight local (hour 0) -> 12:00 AM. Use a positive unix on a UTC midnight.
        assert_eq!(short_time(86_400, 0, TimeFormat::H12), "12:00 AM");
        // Noon local (hour 12) -> 12:00 PM.
        assert_eq!(short_time(129_600, 0, TimeFormat::H12), "12:00 PM");
        // 24-hour: midnight -> 00:00, noon -> 12:00.
        assert_eq!(short_time(86_400, 0, TimeFormat::H24), "00:00");
        assert_eq!(short_time(129_600, 0, TimeFormat::H24), "12:00");
    }

    #[test]
    fn short_time_nonzero_offset_crosses_day() {
        // UTC midnight at +2h -> 02:00 local.
        assert_eq!(short_time(86_400, 7_200, TimeFormat::H24), "02:00");
        // Crossing a day boundary: UTC 23:30 at +2h -> 01:30 next day.
        assert_eq!(short_time(171_000, 7_200, TimeFormat::H24), "01:30");
    }

    #[test]
    fn short_time_negative_and_zero_are_empty() {
        assert_eq!(short_time(0, 0, TimeFormat::H24), "");
        assert_eq!(short_time(-5, 0, TimeFormat::H24), "");
        assert_eq!(short_time(-5, 0, TimeFormat::H12), "");
    }

    #[test]
    fn full_datetime_24h() {
        assert_eq!(
            full_datetime(1_796_136_000, 0, TimeFormat::H24),
            "Tue, 1 Dec 2026, 14:40:00"
        );
    }

    #[test]
    fn full_datetime_12h() {
        assert_eq!(
            full_datetime(1_796_136_000, 0, TimeFormat::H12),
            "Tue, 1 Dec 2026, 2:40:00 PM"
        );
    }

    #[test]
    fn full_datetime_nonzero_offset_crosses_day() {
        // 2026-12-01 23:30 UTC at +2h -> 2026-12-02 01:30 local.
        assert_eq!(
            full_datetime(1_796_167_800, 7_200, TimeFormat::H24),
            "Wed, 2 Dec 2026, 01:30:00"
        );
    }

    #[test]
    fn full_datetime_negative_and_zero_are_empty() {
        assert_eq!(full_datetime(0, 0, TimeFormat::H24), "");
        assert_eq!(full_datetime(-5, 0, TimeFormat::H24), "");
    }

    #[test]
    fn bubble_time_label_shows_edited_prefix() {
        let m = msg(1, 100, 200);
        assert_eq!(bubble_time_label(&m, 0, TimeFormat::H24), "edited 00:01");
        // Un-edited message has no prefix.
        let m2 = msg(1, 100, 0);
        assert_eq!(bubble_time_label(&m2, 0, TimeFormat::H24), "00:01");
        // A pending (date <= 0) message shows nothing even when edited.
        let m3 = msg(1, 0, 200);
        assert_eq!(bubble_time_label(&m3, 0, TimeFormat::H24), "");
    }

    #[test]
    fn time_tooltip_includes_edit_line() {
        let m = msg(1, 100, 200);
        let tip = time_tooltip(&m, 0, TimeFormat::H24);
        assert!(tip.contains('\n'));
        assert!(tip.contains("Edited "));
        // Un-edited message has a single line.
        let m2 = msg(1, 100, 0);
        assert!(!time_tooltip(&m2, 0, TimeFormat::H24).contains('\n'));
    }
}
