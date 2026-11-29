//! Safe-for-work (SFW) display helpers.
//!
//! When [`crate::telegram::privacy_prefs::PrivacyPrefs::sfw_mode`] is enabled the
//! session renders a redacted view: chat titles are reduced to initials, avatars
//! fall back to initials (no photos), and every photo/GIF/video is hidden behind a
//! click-to-reveal spoiler tile. These helpers are pure and side-effect free; they
//! only decide *what* to display, never touch the stored model. The session keeps
//! the only mutable piece of state ([`crate::telegram::session::TelegramSession`]'s
//! per-message reveal set).
//!
//! Nothing here reads the clock, downloads a file, or talks to TDLib; all three
//! functions are deterministic string/bool transforms so they can be unit-tested
//! headlessly.
//!
//! # Out of scope
//!
//! Stickers and custom emoji are deliberately left unchanged. A spoiler tile never
//! overrides a real server spoiler: the two layers are independent (see
//! [`conceal_media`]).

/// The maximum number of characters [`sfw_title`] returns.
pub const SFW_TITLE_CAP: usize = 8;

/// Reduce a chat/user title to its SFW initials: the first `char` of every
/// whitespace-separated word, joined with no separator and capped at
/// [`SFW_TITLE_CAP`] characters.
///
/// The first character's original case is preserved (never uppercased or folded).
/// Emoji and other symbols count as a word's first character and are taken as-is.
/// An empty or whitespace-only `title` yields `"?"`. This is a *display-time* only
/// transform: the stored model is never mutated, so sidebar/chat searching still
/// matches the real, untransformed title.
///
/// # Examples
///
/// * `"Rust Lovers Club"` -> `"RLC"`
/// * `"  hello   world "` -> `"hw"`
/// * `"Привет мир"` -> `"Пм"`
/// * `""` -> `"?"`
pub fn sfw_title(title: &str) -> String {
    let mut out = String::new();
    for word in title.split_whitespace() {
        if let Some(ch) = word.chars().next() {
            out.push(ch);
            if out.chars().count() >= SFW_TITLE_CAP {
                break;
            }
        }
    }
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// The SFW avatar placeholder text: the first two characters of [`sfw_title`].
///
/// Used instead of the real name's initials when SFW mode is on, so an avatar
/// never discloses a chat or user name. A single-character result is returned
/// as a single char (no padding).
pub fn sfw_avatar_letters(title: &str) -> String {
    sfw_title(title).chars().take(2).collect()
}

/// Whether a media item must be covered by an SFW spoiler tile.
///
/// `sfw_mode` is the SFW flag (usually [`crate::telegram::privacy_prefs::PrivacyPrefs::sfw_mode`])
/// and `revealed` is whether this exact item was clicked to reveal during this
/// session. An item is concealed only when SFW is on *and* it has not been
/// revealed. This never consults server spoiler state: a real spoiler/self-destruct
/// flag is handled entirely separately, and an SFW reveal never un-blurs a genuine
/// server spoiler.
pub fn conceal_media(sfw_mode: bool, revealed: bool) -> bool {
    sfw_mode && !revealed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sfw_title_examples_from_the_spec() {
        assert_eq!(sfw_title("Rust Lovers Club"), "RLC");
        assert_eq!(sfw_title("  hello   world "), "hw");
        assert_eq!(sfw_title("Привет мир"), "Пм");
        assert_eq!(sfw_title(""), "?");
    }

    #[test]
    fn sfw_title_whitespace_only_is_question_mark() {
        assert_eq!(sfw_title("   "), "?");
        assert_eq!(sfw_title("\t\n"), "?");
    }

    #[test]
    fn sfw_title_preserves_case() {
        // Case is never normalized.
        assert_eq!(sfw_title("rust LOVERS club"), "rLc");
        assert_eq!(sfw_title("HELLO world"), "Hw");
    }

    #[test]
    fn sfw_title_emoji_and_symbols_count_as_words() {
        // An emoji or symbol word first char is taken as-is.
        assert_eq!(sfw_title("🎉 Party Time"), "🎉PT");
        assert_eq!(sfw_title("® Coder"), "®C");
    }

    #[test]
    fn sfw_title_caps_at_eight_chars() {
        assert_eq!(sfw_title("a b c d e f g h i j"), "abcdefgh");
        // Exactly eight words stay at eight chars; a ninth word is dropped.
        assert_eq!(sfw_title("a b c d e f g h"), "abcdefgh");
        assert_eq!(sfw_title("a b c d e f g h i"), "abcdefgh");
    }

    #[test]
    fn sfw_title_single_word_keeps_only_first_char() {
        assert_eq!(sfw_title("Supercalifragilistic"), "S");
        assert_eq!(sfw_title("abcdefghij"), "a");
    }

    #[test]
    fn sfw_avatar_letters_takes_two_chars() {
        assert_eq!(sfw_avatar_letters("Rust Lovers Club"), "RL");
        assert_eq!(sfw_avatar_letters("  hello   world "), "hw");
        assert_eq!(sfw_avatar_letters("Привет мир"), "Пм");
        assert_eq!(sfw_avatar_letters(""), "?");
        assert_eq!(sfw_avatar_letters("a b c d"), "ab");
        // A single-result title yields a single char, never padded.
        assert_eq!(sfw_avatar_letters("Solo"), "S");
    }

    #[test]
    fn sfw_avatar_letters_respects_the_cap() {
        // Only the first two chars of the (already capped) title are ever returned.
        assert_eq!(sfw_avatar_letters("a b c d e f g h i j"), "ab");
    }

    #[test]
    fn conceal_media_requires_sfw_and_unrevealed() {
        assert!(
            conceal_media(true, false),
            "sfw on, not revealed -> conceal"
        );
        assert!(!conceal_media(true, true), "revealed -> show");
        assert!(!conceal_media(false, false), "sfw off -> show");
        assert!(!conceal_media(false, true), "sfw off -> show");
    }
}
