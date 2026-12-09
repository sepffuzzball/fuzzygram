//! Pure formatting of message send/edit times.
//!
//! The local UTC offset for each instant is resolved by the caller through an
//! [`OffsetResolver`] so these helpers stay side-effect free and deterministic.
//! The production resolver ([`LocalOffsetResolver`]) reads the computer's local
//! timezone at each timestamp via chrono `Local`, so historical and DST offsets
//! are honoured, and falls back on the caller's TDLib-reported `utc_time_offset`
//! option (or 0) only when an instant cannot be resolved. The underlying calendar
//! arithmetic is shared with the scheduled-queue helpers (see
//! [`crate::telegram::civil_date`]); their output and tests are unchanged.
//!
//! All rendered strings are ASCII-only.
use crate::telegram::civil_date::{civil_from_days, weekday_from_days};
use crate::telegram::message_prefs::TimeFormat;
use crate::telegram::model::Message;
use chrono::{Local, TimeZone};

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Resolves the UTC offset (seconds east of UTC) that applied at a given UTC
/// epoch.
///
/// `offset_at` returns `None` when an instant cannot be resolved; callers then
/// fall back on the session's TDLib-reported offset (or 0). Injecting a custom
/// resolver in tests lets assertions be independent of the host timezone and of
/// the process `TZ`.
pub(crate) trait OffsetResolver {
    /// The UTC offset (seconds east of UTC) in force at `unix`, or `None` when
    /// the instant cannot be resolved.
    fn offset_at(&self, unix: i64) -> Option<i64>;
}

/// The production [`OffsetResolver`]: reads the computer's local timezone at
/// each instant via chrono `Local`, so DST and historical offsets are applied
/// per timestamp rather than always using the session's current offset.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalOffsetResolver;

impl OffsetResolver for LocalOffsetResolver {
    fn offset_at(&self, unix: i64) -> Option<i64> {
        Local
            .timestamp_opt(unix, 0)
            .single()
            .map(|dt| dt.offset().local_minus_utc() as i64)
    }
}

/// The short send-time label for a bubble (e.g. `14:05` or `2:05 PM`), with an
/// optional `edited ` prefix. Returns the empty string when the message has no
/// usable timestamp (`date <= 0`), so a pending local send shows no time at all.
///
/// The send and edit instant are resolved independently via `offsets`; where an
/// instant is unavailable the `fallback` offset (the session's TDLib-reported
/// offset, or 0) is used.
#[must_use]
pub(crate) fn bubble_time_label(
    m: &Message,
    offsets: &dyn OffsetResolver,
    fallback: i64,
    fmt: TimeFormat,
) -> String {
    if m.date <= 0 {
        return String::new();
    }
    let send_offset = offsets.offset_at(m.date).unwrap_or(fallback);
    let t = short_time(m.date, send_offset, fmt);
    if m.edit_date > 0 {
        format!("edited {t}")
    } else {
        t
    }
}

/// Format a short local wall-clock time for `unix` (UTC seconds) at the given
/// `utc_offset_secs`. `H24` yields `14:05`; `H12` yields `2:05 PM` (midnight
/// `12:00 AM`, noon `12:00 PM`). Returns the empty string for `unix <= 0` or
/// when the offset addition would overflow.
#[must_use]
pub(crate) fn short_time(unix: i64, utc_offset_secs: i64, fmt: TimeFormat) -> String {
    if unix <= 0 {
        return String::new();
    }
    let Some(local) = unix.checked_add(utc_offset_secs) else {
        return String::new();
    };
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
/// `Tue, 1 Dec 2026, 2:05:33 PM`). Returns the empty string for `unix <= 0`, an
/// out-of-range epoch, or when the offset addition would overflow.
#[must_use]
pub(crate) fn full_datetime(unix: i64, utc_offset_secs: i64, fmt: TimeFormat) -> String {
    if unix <= 0 {
        return String::new();
    }
    let Some(local) = unix.checked_add(utc_offset_secs) else {
        return String::new();
    };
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
///
/// The send and edit instants are resolved independently via `offsets`, so a
/// message edited across a DST transition shows each line in the offset that
/// applied at that instant. Where an instant is unavailable the `fallback`
/// offset (the session's TDLib-reported offset, or 0) is used.
#[must_use]
pub(crate) fn time_tooltip(
    m: &Message,
    offsets: &dyn OffsetResolver,
    fallback: i64,
    fmt: TimeFormat,
) -> String {
    let send_offset = offsets.offset_at(m.date).unwrap_or(fallback);
    let mut tip = full_datetime(m.date, send_offset, fmt);
    if m.edit_date > 0 {
        let edit_offset = offsets.offset_at(m.edit_date).unwrap_or(fallback);
        let edited = full_datetime(m.edit_date, edit_offset, fmt);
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
    use crate::telegram::model::{ContentKind, Message, UnreadReactionState};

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
            unread_reaction_state: UnreadReactionState::Unknown,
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

    /// A resolver that always reports a fixed offset (seconds). Host-timezone and
    /// `TZ` independent.
    struct FixedOffset(i64);
    impl OffsetResolver for FixedOffset {
        fn offset_at(&self, _unix: i64) -> Option<i64> {
            Some(self.0)
        }
    }

    /// A resolver mapping specific epochs to specific offsets, simulating a DST
    /// change between instants. Epochs not listed are unresolved (`None`), so the
    /// caller's fallback offset applies.
    struct EpochOffsets {
        map: std::collections::HashMap<i64, i64>,
    }
    impl OffsetResolver for EpochOffsets {
        fn offset_at(&self, unix: i64) -> Option<i64> {
            self.map.get(&unix).copied()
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
        assert_eq!(
            bubble_time_label(&m, &FixedOffset(0), 0, TimeFormat::H24),
            "edited 00:01"
        );
        // Un-edited message has no prefix.
        let m2 = msg(1, 100, 0);
        assert_eq!(
            bubble_time_label(&m2, &FixedOffset(0), 0, TimeFormat::H24),
            "00:01"
        );
        // A pending (date <= 0) message shows nothing even when edited.
        let m3 = msg(1, 0, 200);
        assert_eq!(
            bubble_time_label(&m3, &FixedOffset(0), 0, TimeFormat::H24),
            ""
        );
    }

    #[test]
    fn time_tooltip_includes_edit_line() {
        let m = msg(1, 100, 200);
        let tip = time_tooltip(&m, &FixedOffset(0), 0, TimeFormat::H24);
        assert!(tip.contains('\n'));
        assert!(tip.contains("Edited "));
        // Un-edited message has a single line.
        let m2 = msg(1, 100, 0);
        assert!(!time_tooltip(&m2, &FixedOffset(0), 0, TimeFormat::H24).contains('\n'));
    }

    #[test]
    fn tooltip_uses_independent_send_and_edit_offsets() {
        // Simulate a DST fall-back between the send and edit instants: send is at
        // +2h, edit is at +1h. Each line must use the offset in force at its own
        // instant, never a single session-wide offset.
        let send = 86_400; // 1970-01-02 00:00:00 UTC
        let edit = 172_800; // 1970-01-03 00:00:00 UTC
        let offsets = EpochOffsets {
            map: [(send, 7_200), (edit, 3_600)].into_iter().collect(),
        };
        let m = msg(1, send, edit);
        assert_eq!(
            time_tooltip(&m, &offsets, 0, TimeFormat::H24),
            "Fri, 2 Jan 1970, 02:00:00\nEdited Sat, 3 Jan 1970, 01:00:00"
        );
        // The bubble label derives only from the send instant; it uses the send
        // offset and keeps the `edited ` prefix.
        assert_eq!(
            bubble_time_label(&m, &offsets, 0, TimeFormat::H24),
            "edited 02:00"
        );
    }

    #[test]
    fn unresolved_instant_falls_back_to_caller_offset() {
        // A resolver that cannot resolve an epoch must not silently drop the time;
        // the caller-supplied offset (the session's TDLib offset, or 0) is used.
        let offsets = EpochOffsets {
            map: Default::default(),
        };
        let m = msg(1, 86_400, 0);
        assert_eq!(
            bubble_time_label(&m, &offsets, 7_200, TimeFormat::H24),
            "02:00"
        );
        assert_eq!(
            time_tooltip(&m, &offsets, 7_200, TimeFormat::H24),
            "Fri, 2 Jan 1970, 02:00:00"
        );
    }

    #[test]
    fn invalid_timestamp_bounds_do_not_panic() {
        // A huge positive offset overflows `unix + offset`; the helpers must return
        // the empty string rather than panic on the addition.
        assert_eq!(full_datetime(i64::MAX, 86_400, TimeFormat::H24), "");
        assert_eq!(short_time(i64::MAX, 86_400, TimeFormat::H24), "");
        // An extreme negative offset cannot push a positive `unix` below `i64::MIN`
        // (the sum is at worst -1), so it must still render, never panic.
        assert!(full_datetime(i64::MAX, i64::MIN, TimeFormat::H24).contains(':'));
        assert!(short_time(i64::MAX, i64::MIN, TimeFormat::H24).contains(':'));
        // A valid epoch whose shifted local day is outside the supported calendar
        // range is rejected as empty rather than panicking.
        assert_eq!(full_datetime(i64::MAX, 0, TimeFormat::H24), "");
        assert!(short_time(i64::MAX, 0, TimeFormat::H24).contains(':'));
    }
}
