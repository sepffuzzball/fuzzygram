//! Pure state and helpers for the "Select text" per-message popup.
//!
//! The popup shows the plain message body in a read-only, selectable text box, plus
//! "Translate" (which ships the selected substring, or the whole text, to TDLib
//! `translateText`) and "Copy" (which copies the same range to the clipboard). This
//! module owns the popup state and the pure char-index -> byte-slice helpers; the
//! session wires it into the UI, the send path and the reply handling.

/// The outcome of a select-text `translateText` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectResult {
    /// No request has been made yet.
    None,
    /// A request is in flight.
    Pending,
    /// A successful translation of the requested substring.
    Done(String),
    /// The request failed (e.g. non-Premium); Retry re-requests it.
    Failed,
}

/// The per-session select-text popup state.
///
/// Only one popup may be open at a time (one per session). `text` is a plain snapshot
/// of the source message body (no entities). `seq` correlates a reply to the exact
/// request, so a stale reply (from a superseded request) is dropped instead of
/// mutating a newer result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectTextState {
    pub chat_id: i64,
    pub message_id: i64,
    pub text: String,
    pub result: SelectResult,
    pub seq: u64,
}

/// Slice `text` by a character index range `a..b`, in any order, clamped to the
/// string's character count. Never panics on multi-byte text because both endpoints
/// are snapped to UTF-8 char boundaries derived from `char_indices`.
#[must_use]
pub fn slice_char_range(text: &str, a: usize, b: usize) -> &str {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let char_count = text.chars().count();
    let lo = lo.min(char_count);
    let hi = hi.min(char_count);
    if lo >= hi {
        return "";
    }
    let byte_lo = byte_at_char_index(text, lo);
    let byte_hi = byte_at_char_index(text, hi);
    &text[byte_lo..byte_hi]
}

/// The byte offset of the `index`-th character (0-based) in `text`. `index` must be
/// in `0..=char_count`; the `char_count` endpoint maps to `text.len()`.
fn byte_at_char_index(text: &str, index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    text.char_indices()
        .nth(index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

/// The substring to act on for a given selection: the selected character range when it
/// is non-empty and not whitespace-only, otherwise the whole `text`.
#[must_use]
pub fn selection_or_whole(text: &str, a: usize, b: usize) -> &str {
    let slice = slice_char_range(text, a, b);
    if slice.trim().is_empty() { text } else { slice }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_char_range_handles_multibyte_and_reversed() {
        // "a" + emoji (U+1F600, 4 UTF-8 bytes) + "b" => 3 chars, 6 bytes.
        let text = "a\u{1F600}b";
        assert_eq!(slice_char_range(text, 0, 3), text);
        // Selecting the middle (emoji) char by both orders.
        assert_eq!(slice_char_range(text, 1, 2), "\u{1F600}");
        assert_eq!(slice_char_range(text, 2, 1), "\u{1F600}");
        // A reversed multi-char range still returns the same characters.
        assert_eq!(slice_char_range(text, 2, 0), "a\u{1F600}");
        // An empty range yields nothing.
        assert_eq!(slice_char_range(text, 1, 1), "");
        // Multi-byte combined with a later ASCII char.
        let combined = "h\u{00E9}llo";
        assert_eq!(slice_char_range(combined, 0, 3), "h\u{00E9}l");
        assert_eq!(slice_char_range(combined, 5, 0), combined);
    }

    #[test]
    fn slice_char_range_clamps_out_of_bounds() {
        let text = "abc";
        assert_eq!(slice_char_range(text, 0, 100), "abc");
        assert_eq!(slice_char_range(text, 100, 0), "abc");
        assert_eq!(slice_char_range(text, 1, 100), "bc");
        assert_eq!(slice_char_range(text, 100, 100), "");
        assert_eq!(slice_char_range(text, 50, 51), "");
        // Multibyte clamping never panics or splits a code point.
        let emoji = "x\u{1F600}y";
        assert_eq!(slice_char_range(emoji, 0, 99), emoji);
        assert_eq!(slice_char_range(emoji, 2, 99), "y");
    }
}
