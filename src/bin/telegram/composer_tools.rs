//! Pure composer tools: text replacement on space and template filtering.
//!
//! This module is deliberately side-effect free and never touches egui, TDLib
//! or logging. It provides the text-replacement matcher used by the composer
//! hook and the template-name filter used by the template picker. The data
//! types (`Template`, `Replacement`) live in [`crate::telegram::message_prefs`];
//! this module only reads them.
use std::ops::Range;

use crate::telegram::message_prefs::{Replacement, Template};

/// The result of a real time text replacement: the byte range in the text that
/// was replaced, the original word and its replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Byte range (in the *original* text) that is to be replaced. Deliberately
    /// excludes the trailing space, which is kept as is.
    pub range: Range<usize>,
    /// The original word (as it appeared before the space).
    pub original: String,
    /// The replacement text.
    pub replacement: String,
}

/// Attempt to apply a text replacement when a space has just been typed.
///
/// `caret_byte` is the byte offset immediately after the newly typed character.
/// It must be a space, and the word before it must exactly (case-sensitively)
/// match a rule's `from` field. The match does not fire when the word lies
/// inside inline-code or fenced code-block markup. Returns the matched rule's
/// [`Applied`], or `None` when nothing matches.
pub fn replacement_on_space(
    text: &str,
    caret_byte: usize,
    rules: &[Replacement],
) -> Option<Applied> {
    if caret_byte == 0 || caret_byte > text.len() {
        return None;
    }
    if text.as_bytes()[caret_byte - 1] != b' ' {
        return None;
    }
    let space_pos = caret_byte - 1;
    let bytes = text.as_bytes();
    // The word is the run of non-whitespace immediately before the space.
    let mut word_start = space_pos;
    while word_start > 0 && !bytes[word_start - 1].is_ascii_whitespace() {
        word_start -= 1;
    }
    // The decrement may stop inside a multi-byte character; snap down to a
    // character boundary so slicing never panics.
    while word_start > 0 && !text.is_char_boundary(word_start) {
        word_start -= 1;
    }
    if word_start >= space_pos {
        return None;
    }
    // A replacement must never fire inside inline-code or code-block markup.
    if in_code_markup(text, word_start) {
        return None;
    }
    let word = &text[word_start..space_pos];
    let rule = rules.iter().find(|r| r.from == word)?;
    Some(Applied {
        range: word_start..space_pos,
        original: word.to_string(),
        replacement: rule.to.clone(),
    })
}

/// Filter saved templates by a case-insensitive substring match on the name or
/// the text. An empty query returns every template unchanged.
pub fn template_filter<'a>(templates: &'a [Template], query: &str) -> Vec<&'a Template> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return templates.iter().collect();
    }
    templates
        .iter()
        .filter(|t| t.name.to_lowercase().contains(&q) || t.text.to_lowercase().contains(&q))
        .collect()
}

/// Whether a byte offset lies inside inline-code (`` `...` ``) or fenced
/// code-block (```` ``` ``` ````) markup in the raw composer text. Mirrors the
/// [`crate::telegram::rich_text::parse_markup`] rules for backticks and fences.
fn in_code_markup(text: &str, byte: usize) -> bool {
    let len = text.len();
    let mut i = 0usize;
    while i < len {
        if at_line_start(text, i) && text[i..].starts_with("```") {
            let fence_start = i;
            let opening_end = text[i..].find('\n').map(|x| i + x).unwrap_or(len);
            let mut search = if opening_end < len {
                opening_end + 1
            } else {
                len
            };
            let mut region_end = len;
            while search <= len {
                let next = text[search..].find('\n').map(|x| search + x).unwrap_or(len);
                let line = &text[search..next];
                if line.trim_start().trim_end().starts_with("```") {
                    region_end = next;
                    break;
                }
                if next >= len {
                    break;
                }
                search = next + 1;
            }
            if byte >= fence_start && byte < region_end {
                return true;
            }
            i = region_end;
            continue;
        }
        if text[i..].starts_with('`') {
            let after = i + 1;
            if let Some(ci) = find_unescaped_backtick(text, after) {
                if byte >= i && byte <= ci {
                    return true;
                }
                i = ci + 1;
                continue;
            }
            i += 1;
            continue;
        }
        if text.as_bytes()[i] == b'\\' && i + 1 < len {
            i += 1 + char_len(text, i + 1);
            continue;
        }
        i += char_len(text, i);
    }
    false
}

fn at_line_start(text: &str, i: usize) -> bool {
    i == 0 || text.as_bytes()[i - 1] == b'\n'
}

/// The byte length of the character at byte `i`, clamped to at least 1.
fn char_len(text: &str, i: usize) -> usize {
    text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1)
}

/// The next unescaped backtick at or after `from`, skipping `\`` escapes.
fn find_unescaped_backtick(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < text.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i < text.len() {
                i += char_len(text, i);
            }
            continue;
        }
        if bytes[i] == b'`' {
            return Some(i);
        }
        i += char_len(text, i);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::message_prefs::{Replacement, Template};

    fn rep(from: &str, to: &str) -> Replacement {
        Replacement {
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    fn tpl(name: &str, text: &str) -> Template {
        Template {
            name: name.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn replacement_matches_exact_word_before_space() {
        let rules = vec![rep("brb", "be right back")];
        let applied = replacement_on_space("brb ", 4, &rules);
        let a = applied.expect("should match");
        assert_eq!(a.range, 0..3);
        assert_eq!(a.original, "brb");
        assert_eq!(a.replacement, "be right back");
    }

    #[test]
    fn replacement_is_case_sensitive() {
        let rules = vec![rep("brb", "be right back")];
        assert!(replacement_on_space("Brb ", 5, &rules).is_none());
        assert!(replacement_on_space("brb ", 4, &rules).is_some());
    }

    #[test]
    fn replacement_only_fires_on_a_space() {
        let rules = vec![rep("brb", "x")];
        // No space: the word is followed by a letter, so no match.
        assert!(replacement_on_space("brb", 3, &rules).is_none());
        // A space was not the just-typed char (position points to a word char).
        assert!(replacement_on_space(" brb", 1, &rules).is_none());
        // Empty caret / out of bounds is safe.
        assert!(replacement_on_space("", 0, &rules).is_none());
        assert!(replacement_on_space("brb ", 99, &rules).is_none());
    }

    #[test]
    fn replacement_skips_inside_inline_code() {
        let rules = vec![rep("brb", "x")];
        let text = "`brb` ";
        // The word "brb" sits between two backticks -> no replacement.
        assert!(replacement_on_space(text, text.len(), &rules).is_none());
        // The word "brb" is outside code -> replacement fires.
        assert!(replacement_on_space("brb ", 4, &rules).is_some());
    }

    #[test]
    fn replacement_skips_inside_fenced_code_block() {
        let rules = vec![rep("brb", "x")];
        let text = "```\nbrb\n``` ";
        assert!(replacement_on_space(text, text.len(), &rules).is_none());
    }

    #[test]
    fn replacement_handles_non_ascii_words() {
        let rules = vec![rep("héllo", "hi")];
        let mut text = String::from("héllo ");
        let applied = replacement_on_space(&text, text.len(), &rules);
        let a = applied.expect("should match non-ascii word");
        // "héllo" is 6 bytes (h=1, é=2, l=1, l=1, o=1); the caret is at 7.
        assert_eq!(a.range, 0..6);
        assert_eq!(a.original, "héllo");
        // Run the actual replacement to ensure the caret math holds.
        text.replace_range(a.range.clone(), &a.replacement);
        assert_eq!(text, "hi ");
    }

    #[test]
    fn replacement_uses_the_first_matching_rule() {
        let rules = vec![rep("brb", "one"), rep("brb", "two")];
        let a = replacement_on_space("brb ", 4, &rules).expect("match");
        assert_eq!(a.replacement, "one");
    }

    #[test]
    fn replacement_no_match_returns_none() {
        let rules = vec![rep("brb", "x")];
        assert!(replacement_on_space("bye ", 4, &rules).is_none());
    }

    #[test]
    fn template_filter_matches_name_or_text_case_insensitively() {
        let templates = vec![
            tpl("Greeting", "Hello **there**"),
            tpl("Signoff", "Thanks!"),
        ];
        assert_eq!(template_filter(&templates, "").len(), 2);
        assert_eq!(template_filter(&templates, "GREETING").len(), 1);
        assert_eq!(template_filter(&templates, "there").len(), 1);
        assert_eq!(template_filter(&templates, "th").len(), 2);
        assert_eq!(template_filter(&templates, "zzz").len(), 0);
    }
}
