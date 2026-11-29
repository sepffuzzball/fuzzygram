//! Streamer-mode display helpers.
//!
//! When [`crate::telegram::privacy_prefs::PrivacyPrefs::streamer_mode`] is on the
//! session redacts what appears on screen: phone numbers are masked, active-session
//! and proxy details are blurred, and locally hidden chats disappear from every list.
//! These helpers are pure and side-effect free; they only decide *what* to display,
//! never touch the stored model.
//!
//! The redaction is deliberately display-time only: the underlying chat titles,
//! message text and proxy/session records are left untouched so searching and the
//! model stay exact, and the moment streamer mode is toggled off every original
//! value is shown again.
//!
//! # Unicode safety
//!
//! [`mask_phone`] and [`mask_phones_in_text`] must never split a multi-byte character
//! and must preserve the character count of their input. That matters for rich text:
//! the session masks a message's text before laying it out, so the entity offsets
//! (which are measured in characters/UTF-16 units) stay valid. Every public function
//! here is deterministic and does not read the clock, so it can be unit-tested
//! headlessly.

/// The bullet character used to replace a masked digit.
const BULLET: char = '•';

/// Mask a phone number string: keep a leading `+` and the last 2 digits, and replace
/// every other digit with a bullet char (`•`). Non-digits like spaces, dashes, parens
/// and the leading `+` are kept as-is, so the character count is unchanged (and no
/// multi-byte scalar is ever split).
///
/// Inputs with fewer than 4 digits become all bullets (none of the digits are
/// preserved).
///
/// # Examples
///
/// * `"+1 555 123 4567"` -> `"+• ••• ••• ••67"`
/// * `"12"` -> `"••"`
pub fn mask_phone(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let digit_positions: Vec<usize> = chars
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_ascii_digit())
        .map(|(i, _)| i)
        .collect();
    let total_digits = digit_positions.len();
    // Only preserve the last two digits when there are at least four; anything
    // below that is fully masked.
    let keep_last_two = total_digits >= 4;
    let mut out = String::with_capacity(chars.len());
    for (i, c) in chars.iter().enumerate() {
        if c.is_ascii_digit() {
            let digit_index = digit_positions.iter().position(|&p| p == i).unwrap_or(0);
            let keep = keep_last_two && digit_index >= total_digits - 2;
            if keep {
                out.push(*c);
            } else {
                out.push(BULLET);
            }
        } else {
            // Non-digits (including a leading `+`) are preserved exactly.
            out.push(*c);
        }
    }
    out
}

/// Mask every run that looks like a phone number in `s`.
///
/// A run is an optional leading `+`, then a mixture of digits and the separator
/// characters space, `-`, `.`, `(` and `)`, containing 7 to 15 digits in total, and
/// not adjacent to a letter or digit outside the run. Only qualifying runs are masked
/// (via [`mask_phone`]); everything else is left exactly as-is. The character count of
/// the whole string is preserved.
///
/// # Examples
///
/// * `"2026"`, `"v1.2.3"` and `"12:30"` are unchanged (too few digits, or a colon
///   breaks the run).
/// * `"call +44 20 7946 0958 now"` has its phone run masked.
pub fn mask_phones_in_text(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out: Vec<char> = chars.clone();
    let mut i = 0;
    while i < n {
        let starts_digit = chars[i].is_ascii_digit();
        let starts_plus_digit = chars[i] == '+' && i + 1 < n && chars[i + 1].is_ascii_digit();
        if !starts_digit && !starts_plus_digit {
            i += 1;
            continue;
        }
        // A run must not be adjacent to a letter or digit to its left.
        if i > 0 && chars[i - 1].is_alphanumeric() {
            i += 1;
            continue;
        }
        // Extend the maximal run over the allowed separator characters.
        let mut j = i;
        while j < n && is_run_char(chars[j]) {
            j += 1;
        }
        // Trim trailing separators so a trailing space before a word does not make
        // the run adjacent to a letter on the right.
        let mut end = j;
        while end > i && matches!(chars[end - 1], ' ' | '-' | '.' | '(' | ')') {
            end -= 1;
        }
        // A run must not be adjacent to a letter or digit to its right.
        if end < n && chars[end].is_alphanumeric() {
            i = j;
            continue;
        }
        let digits = chars[i..end].iter().filter(|c| c.is_ascii_digit()).count();
        if (7..=15).contains(&digits) {
            let run: String = chars[i..end].iter().collect();
            let masked = mask_phone(&run);
            // `mask_phone` preserves the character count, so the replacement can be
            // copied in place without shifting later positions.
            let masked_chars: Vec<char> = masked.chars().collect();
            debug_assert_eq!(masked_chars.len(), end - i);
            for (k, mc) in masked_chars.into_iter().enumerate() {
                out[i + k] = mc;
            }
        }
        i = j;
    }
    out.into_iter().collect()
}

/// Whether `c` may appear inside a phone-number run.
fn is_run_char(c: char) -> bool {
    c.is_ascii_digit() || c == '+' || c == ' ' || c == '-' || c == '.' || c == '(' || c == ')'
}

/// A fixed, constant secret mask used to blur a value (an IP address, a device
/// model, a proxy address, a password) in streamer mode. Always the same length,
/// whatever the input, so it never leaks the length of the secret.
#[must_use]
pub fn mask_secret(_s: &str) -> String {
    "••••••".to_string()
}

/// Resolve the name to display for a user: the alias when it is `Some` and holds a
/// non-whitespace value, otherwise the real name. This is a display-time transform; it
/// never mutates the model. A whitespace-only alias is treated as unset (the stored
/// alias is always trimmed by [`crate::telegram::privacy_prefs::PrivacyPrefs::set_alias`],
/// so this only guards unsanitized callers).
#[must_use]
pub fn display_name<'a>(real: &'a str, alias: Option<&'a str>) -> &'a str {
    match alias {
        Some(a) if !a.trim().is_empty() => a,
        _ => real,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_phone_examples_from_the_spec() {
        assert_eq!(mask_phone("+1 555 123 4567"), "+• ••• ••• ••67");
        assert_eq!(mask_phone("12"), "••");
    }

    #[test]
    fn mask_phone_fewer_than_four_digits_becomes_all_bullets() {
        assert_eq!(mask_phone("1"), "•");
        assert_eq!(mask_phone("12"), "••");
        assert_eq!(mask_phone("123"), "•••");
        assert_eq!(mask_phone("+12"), "+••");
        // Exactly four digits keeps the last two.
        assert_eq!(mask_phone("1234"), "••34");
    }

    #[test]
    fn mask_phone_preserves_non_digits_and_leading_plus() {
        assert_eq!(mask_phone("+1 (555) 000-1234"), "+• (•••) •••-••34");
        assert_eq!(mask_phone("5550001234"), "••••••••34");
    }

    #[test]
    fn mask_phone_is_unicode_safe_and_char_count_preserving() {
        // A non-ASCII label around digits: only digits are masked, other scalars kept.
        let input = "Привет 555 1234";
        let masked = mask_phone(input);
        assert_eq!(masked.chars().count(), input.chars().count());
        assert_eq!(masked, "Привет ••• ••34");
    }

    #[test]
    fn mask_phones_in_text_leaves_ordinary_numbers_alone() {
        assert_eq!(mask_phones_in_text("2026"), "2026");
        assert_eq!(mask_phones_in_text("v1.2.3"), "v1.2.3");
        assert_eq!(mask_phones_in_text("12:30"), "12:30");
        assert_eq!(mask_phones_in_text(""), "");
        assert_eq!(mask_phones_in_text("no digits here"), "no digits here");
    }

    #[test]
    fn mask_phones_in_text_masks_a_phone_run() {
        assert_eq!(
            mask_phones_in_text("call +44 20 7946 0958 now"),
            "call +•• •• •••• ••58 now"
        );
    }

    #[test]
    fn mask_phones_in_text_masks_a_digit_run_without_plus() {
        assert_eq!(
            mask_phones_in_text("dial 555 123 4567"),
            "dial ••• ••• ••67"
        );
    }

    #[test]
    fn mask_phones_in_text_applies_to_a_phone_entity_score() {
        // A run adjacent to a letter is not a phone (part of a word).
        assert_eq!(mask_phones_in_text("abc1234567890def"), "abc1234567890def");
        // A run delimited by a space is masked even when it follows a word.
        assert_eq!(
            mask_phones_in_text("abc 1234567890 def"),
            "abc ••••••••90 def"
        );
    }

    #[test]
    fn mask_phones_in_text_preserves_char_count() {
        let input = "call +44 20 7946 0958 now";
        assert_eq!(
            mask_phones_in_text(input).chars().count(),
            input.chars().count()
        );
    }

    #[test]
    fn mask_secret_is_constant_length() {
        assert_eq!(mask_secret(""), "••••••");
        assert_eq!(mask_secret("short"), "••••••");
        assert_eq!(mask_secret("a very long device name here"), "••••••");
    }

    #[test]
    fn display_name_prefers_non_empty_alias() {
        assert_eq!(display_name("Sam", Some("Alice")), "Alice");
        assert_eq!(display_name("Sam", Some("  ")), "Sam");
        assert_eq!(display_name("Sam", None), "Sam");
        assert_eq!(display_name("Sam", Some("")), "Sam");
    }
}
