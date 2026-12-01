//! Pure conversion of a message's rich text into standard Markdown, for clipboard copy.
//!
//! [`to_markdown`] reads a `&str` plus the same [`TextEntity`] list the renderer
//! uses (UTF-16 offsets, exactly as TDLib reports them) and produces a Markdown
//! string. It never touches TDLib, never logs, and never panics: out-of-range or
//! zero-length entities are dropped, offsets are converted through the repo's own
//! UTF-16 helper, and entity crossings are emitted as balanced (close/reopen)
//! markers. It is the inverse surface of the composer's local
//! [`rich_text::to_markup`](crate::telegram::rich_text::to_markup)
//! (which the renderer uses for editing), but targets standard Markdown instead
//! of the local markup.

use crate::telegram::rich_text::{EntityKind, TextEntity};

/// Convert a message's text and entities into standard Markdown.
///
/// The output applies the agreed rules: bold `**x**`, italic `_x_`,
/// strikethrough `~~x~~`, spoiler `||x||`, inline code `` `x` `` (with a longer
/// backtick run and padding when the content itself contains a backtick), fenced
/// pre blocks ```` ```lang ````, `[x](url)` links (URL `)` and spaces escaped),
/// and blockquotes prefixing every line with `> `. Underline, mentions, hashtags,
/// plain URLs, emails, phones, bot commands, custom emoji and unknown kinds emit
/// no markers. Outside code and pre the text is backslash-escaped, including
/// line-start `#`, `>` and `-`. Markers never wrap leading or trailing whitespace.
pub(crate) fn to_markdown(text: &str, entities: &[TextEntity]) -> String {
    if text.is_empty() {
        return String::new();
    }
    let ents = build_marked(text, entities);
    let mut out = String::new();
    let mut at_line_start = true;
    if ents.is_empty() {
        append_segment(&mut out, text, false, false, &mut at_line_start);
        return out;
    }

    // Every content boundary in the text (entity cores plus the two ends). The
    // union of the resulting segments covers the whole source exactly once, so
    // each char is emitted once; markers are only inserted at boundaries.
    let mut bounds = vec![0usize, text.len()];
    for e in &ents {
        bounds.push(e.cs);
        bounds.push(e.ce);
    }
    bounds.sort_unstable();
    bounds.dedup();

    // `prev` is the previous segment's active entity stack (indices into `ents`,
    // outer-to-inner). Crossing entities are handled by the close/reopen diff:
    // at a boundary the common prefix is kept and everything else is closed in
    // reverse and reopened in order, which keeps the markers balanced.
    let mut prev: Vec<usize> = Vec::new();
    for w in bounds.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b <= a {
            continue;
        }
        let mut cover: Vec<usize> = Vec::new();
        for (i, e) in ents.iter().enumerate() {
            if e.cs <= a && b <= e.ce {
                cover.push(i);
            }
        }
        cover.sort_by(|&x, &y| {
            let (ex, ey) = (&ents[x], &ents[y]);
            ex.cs.cmp(&ey.cs).then(ey.ce.cmp(&ex.ce)).then(x.cmp(&y))
        });

        let mut pre = 0;
        while pre < prev.len() && pre < cover.len() && prev[pre] == cover[pre] {
            pre += 1;
        }
        for &idx in prev[pre..].iter().rev() {
            close_entity(&mut out, &ents[idx]);
        }
        for &idx in &cover[pre..] {
            open_entity(&mut out, &ents[idx]);
        }

        let in_code = cover
            .last()
            .is_some_and(|&i| matches!(ents[i].kind, EntityKind::Code | EntityKind::Pre { .. }));
        let in_blockquote = cover.iter().any(|&i| {
            matches!(
                ents[i].kind,
                EntityKind::BlockQuote | EntityKind::ExpandableBlockQuote
            )
        });
        append_segment(
            &mut out,
            &text[a..b],
            in_code,
            in_blockquote,
            &mut at_line_start,
        );
        prev = cover;
    }
    // Close any entity still open at the end of the text.
    for &idx in prev.iter().rev() {
        close_entity(&mut out, &ents[idx]);
    }
    out
}

/// A fully-prepared entity: an adjusted content core (whitespace moved outside
/// the markers) plus the exact markers to open/close around it.
struct MEnt {
    cs: usize,
    ce: usize,
    kind: EntityKind,
    open: String,
    close: String,
    pad_start: bool,
    pad_end: bool,
}

/// Convert the raw entity list into marker-ready entities, dropping anything
/// invalid, contained inside code/pre, or that is only whitespace.
fn build_marked(text: &str, entities: &[TextEntity]) -> Vec<MEnt> {
    let total_u16 = utf16_len(text);
    let mut raw: Vec<(usize, usize, EntityKind)> = Vec::new();
    for e in entities {
        if e.length_utf16 == 0 || e.offset_utf16 + e.length_utf16 > total_u16 {
            continue;
        }
        let s = super::rich_text::u16_to_byte(text, e.offset_utf16, false);
        let en = super::rich_text::u16_to_byte(text, e.offset_utf16 + e.length_utf16, true);
        if en <= s {
            continue;
        }
        raw.push((s, en, e.kind.clone()));
    }

    // Entities strictly inside a code/pre span are literal content, so their own
    // markers would corrupt it. Drop them using the (untrimmed) span.
    let mut kept: Vec<(usize, usize, EntityKind)> = Vec::new();
    for (s, en, kind) in &raw {
        let inside = raw.iter().any(|(cs, ce, ck)| {
            matches!(ck, EntityKind::Code | EntityKind::Pre { .. })
                && !(cs == s && ce == en)
                && *cs <= *s
                && *en <= *ce
                && (*cs < *s || *en < *ce)
        });
        if !inside {
            kept.push((*s, *en, kind.clone()));
        }
    }

    let mut marked = Vec::new();
    for (s, en, kind) in kept {
        let (cs, ce) = trim_core(text, s, en);
        if cs >= ce {
            continue;
        }
        let content = &text[cs..ce];
        let (open, close, pad_start, pad_end) = markers_for(&kind, content);
        marked.push(MEnt {
            cs,
            ce,
            kind,
            open,
            close,
            pad_start,
            pad_end,
        });
    }
    marked
}

/// Clip a byte range to its non-whitespace core. Returns an empty range
/// (`en`, `en`) when the content is entirely whitespace.
fn trim_core(text: &str, s: usize, en: usize) -> (usize, usize) {
    let slice = &text[s..en];
    let mut start = en;
    let mut end = s;
    for (i, ch) in slice.char_indices() {
        if !ch.is_whitespace() {
            if start == en {
                start = s + i;
            }
            end = s + i + ch.len_utf8();
        }
    }
    (start, end)
}

/// The open/close marker pair and any code-padding flag for an entity kind.
fn markers_for(kind: &EntityKind, content: &str) -> (String, String, bool, bool) {
    match kind {
        EntityKind::Bold => ("**".to_string(), "**".to_string(), false, false),
        EntityKind::Italic => ("_".to_string(), "_".to_string(), false, false),
        EntityKind::Strikethrough => ("~~".to_string(), "~~".to_string(), false, false),
        EntityKind::Spoiler => ("||".to_string(), "||".to_string(), false, false),
        EntityKind::Underline => (String::new(), String::new(), false, false),
        EntityKind::Code => code_markers(content),
        EntityKind::Pre { language } => (
            format!("```{}\n", language.clone().unwrap_or_default()),
            "\n```".to_string(),
            false,
            false,
        ),
        EntityKind::TextUrl { url } => (
            "[".to_string(),
            format!("]({})", escape_url(url)),
            false,
            false,
        ),
        // No markers; plain text.
        EntityKind::Url
        | EntityKind::EmailAddress
        | EntityKind::PhoneNumber
        | EntityKind::Mention
        | EntityKind::MentionName { .. }
        | EntityKind::Hashtag
        | EntityKind::Cashtag
        | EntityKind::BotCommand
        | EntityKind::BlockQuote
        | EntityKind::ExpandableBlockQuote
        | EntityKind::CustomEmoji { .. }
        | EntityKind::Other => (String::new(), String::new(), false, false),
    }
}

/// CommonMark code-span delimiters: a backtick run one longer than the longest
/// run of backticks in the content, with padding spaces when the content starts
/// or ends with a backtick.
fn code_markers(content: &str) -> (String, String, bool, bool) {
    let run = "`".repeat(longest_run(content, '`').saturating_add(1).max(1));
    let pad_start = content.starts_with('`');
    let pad_end = content.ends_with('`');
    (run.clone(), run, pad_start, pad_end)
}

/// The longest run of consecutive `needle` chars in `s`.
fn longest_run(s: &str, needle: char) -> usize {
    let mut best = 0;
    let mut cur = 0;
    for ch in s.chars() {
        if ch == needle {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

/// Escape `)` and spaces in a link URL for a Markdown destination.
fn escape_url(url: &str) -> String {
    url.replace(')', "%29").replace(' ', "%20")
}

/// Emit an entity's opening marker, plus any code padding.
fn open_entity(out: &mut String, e: &MEnt) {
    if matches!(e.kind, EntityKind::Code) && e.pad_start {
        out.push_str(&e.open);
        out.push(' ');
    } else {
        out.push_str(&e.open);
    }
}

/// Emit an entity's closing marker, plus any code padding.
fn close_entity(out: &mut String, e: &MEnt) {
    if matches!(e.kind, EntityKind::Code) && e.pad_end {
        out.push(' ');
        out.push_str(&e.close);
    } else {
        out.push_str(&e.close);
    }
}

/// Append a source fragment, escaping it unless inside code/pre, prefixing
/// every quoted line with `> ` on blockquote lines, and tracking line starts so
/// a leading `#`, `>` or `-` is escaped only at the start of a line.
fn append_segment(
    out: &mut String,
    seg: &str,
    in_code: bool,
    blockquote: bool,
    at_line_start: &mut bool,
) {
    for ch in seg.chars() {
        if blockquote && *at_line_start {
            out.push_str("> ");
        }
        if in_code {
            out.push(ch);
        } else {
            let needs_escape = matches!(ch, '\\' | '*' | '_' | '~' | '|' | '[' | ']' | '`')
                || (*at_line_start && matches!(ch, '#' | '>' | '-'));
            if needs_escape {
                out.push('\\');
            }
            out.push(ch);
        }
        *at_line_start = ch == '\n';
    }
}

/// Number of UTF-16 code units in `s` (mirror of the rich_text helper).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::to_markdown;
    use crate::telegram::rich_text::{EntityKind, TextEntity};

    fn ent(kind: EntityKind, offset: usize, length: usize) -> TextEntity {
        TextEntity {
            offset_utf16: offset,
            length_utf16: length,
            kind,
        }
    }

    fn md(text: &str) -> String {
        to_markdown(text, &[])
    }

    #[test]
    fn no_entities_escapes_every_special_char() {
        assert_eq!(md("a*b"), "a\\*b");
        assert_eq!(md("a_b"), "a\\_b");
        assert_eq!(md("a~b"), "a\\~b");
        assert_eq!(md("a|b"), "a\\|b");
        assert_eq!(md("a[b]"), "a\\[b\\]");
        assert_eq!(md("a`b"), "a\\`b");
        assert_eq!(md("a\\b"), "a\\\\b");
    }

    #[test]
    fn escapes_line_start_hashes_gt_and_dash() {
        assert_eq!(md("# title"), "\\# title");
        assert_eq!(md("> quote"), "\\> quote");
        assert_eq!(md("- item"), "\\- item");
        // Mid-line specials are not line-start escapes.
        assert_eq!(md("a#b"), "a#b");
        assert_eq!(md("x > y"), "x > y");
    }

    #[test]
    fn empty_input_is_empty() {
        assert_eq!(to_markdown("", &[ent(EntityKind::Bold, 0, 0)]), "");
    }

    #[test]
    fn bold_italic_strike_spoiler_underline() {
        let bold = ent(EntityKind::Bold, 0, 6);
        assert_eq!(to_markdown("simple", &[bold]), "**simple**");
        let ital = ent(EntityKind::Italic, 0, 6);
        assert_eq!(to_markdown("simple", &[ital]), "_simple_");
        let strike = ent(EntityKind::Strikethrough, 0, 6);
        assert_eq!(to_markdown("simple", &[strike]), "~~simple~~");
        let spoiler = ent(EntityKind::Spoiler, 0, 6);
        assert_eq!(to_markdown("simple", &[spoiler]), "||simple||");
        // Underline is dropped (text kept, no markers).
        let under = ent(EntityKind::Underline, 0, 6);
        assert_eq!(to_markdown("simple", &[under]), "simple");
    }

    #[test]
    fn nested_bold_italic_outer_first() {
        let bold = ent(EntityKind::Bold, 0, 10);
        let ital = ent(EntityKind::Italic, 2, 6);
        assert_eq!(to_markdown("abcdefghij", &[bold, ital]), "**ab_cdefgh_ij**");
    }

    #[test]
    fn crossing_entities_stay_balanced() {
        // Both are length 8/10 but cross; markers must close and reopen.
        let a = ent(EntityKind::Bold, 0, 8);
        let b = ent(EntityKind::Italic, 5, 10);
        let out = to_markdown("abcdefghijklmno", &[a, b]);
        assert_eq!(out, "**abcde_fgh_**_ijklmno_");
    }

    #[test]
    fn whitespace_trim_rule() {
        let bold = ent(EntityKind::Bold, 0, 3);
        // " x " with bold covering all -> spaces move outside the markers.
        assert_eq!(to_markdown(" x ", &[bold]), " **x** ");
    }

    #[test]
    fn entity_covering_only_whitespace_emits_no_markers() {
        let bold = ent(EntityKind::Bold, 0, 3);
        assert_eq!(to_markdown("   ", &[bold]), "   ");
    }

    #[test]
    fn inline_code_and_backtick_inside() {
        assert_eq!(
            to_markdown("`a`", &[ent(EntityKind::Code, 0, 3)]),
            "`` `a` ``"
        );
        assert_eq!(
            to_markdown("a`b", &[ent(EntityKind::Code, 0, 3)]),
            "``a`b``"
        );
    }

    #[test]
    fn no_escaping_inside_code_or_pre() {
        let code = ent(EntityKind::Code, 0, 3);
        assert_eq!(to_markdown("*x*", &[code]), "`*x*`");
        let pre = ent(EntityKind::Pre { language: None }, 0, 3);
        assert_eq!(to_markdown("*x*", &[pre]), "```\n*x*\n```");
    }

    #[test]
    fn pre_with_and_without_language() {
        let pre = ent(EntityKind::Pre { language: None }, 0, 4);
        assert_eq!(to_markdown("code", &[pre]), "```\ncode\n```");
        let lint = ent(
            EntityKind::Pre {
                language: Some("rust".into()),
            },
            0,
            4,
        );
        assert_eq!(to_markdown("code", &[lint]), "```rust\ncode\n```");
    }

    #[test]
    fn link_url_escapes_close_paren_and_spaces() {
        let link = ent(
            EntityKind::TextUrl {
                url: "https://a.b/c d)".into(),
            },
            0,
            4,
        );
        assert_eq!(to_markdown("text", &[link]), "[text](https://a.b/c%20d%29)");
    }

    #[test]
    fn multi_line_blockquote_prefixes_every_line() {
        let quote = ent(EntityKind::BlockQuote, 0, 3);
        assert_eq!(to_markdown("a\nb", &[quote]), "> a\n> b");
        let expand = ent(EntityKind::ExpandableBlockQuote, 0, 3);
        assert_eq!(to_markdown("a\nb", &[expand]), "> a\n> b");
    }

    #[test]
    fn non_ascii_and_emoji_after_entities_uses_utf16_conversion() {
        // "a" then an emoji then entities after it: offsets are UTF-16, so a
        // length of 2 (the emoji's surrogate pair) must still map to 4 UTF-8 bytes.
        let text = "a😀b";
        let bold = ent(EntityKind::Bold, 3, 1); // "b"
        assert_eq!(to_markdown(text, &[bold]), "a😀**b**");
        // An entity whose offset is inside the surrogate pair snaps correctly.
        let broken = ent(EntityKind::Italic, 1, 2); // the emoji
        assert_eq!(to_markdown(text, &[broken]), "a_😀_b");
    }

    #[test]
    fn out_of_range_and_zero_length_ignored() {
        let out_of_range = ent(EntityKind::Bold, 0, 99);
        assert_eq!(to_markdown("hi", &[out_of_range]), "hi");
        let zero = ent(EntityKind::Italic, 0, 0);
        assert_eq!(to_markdown("hi", &[zero]), "hi");
    }

    #[test]
    fn mention_hashtag_url_emoji_plain_text() {
        let mention = ent(EntityKind::Mention, 0, 5);
        assert_eq!(to_markdown("@alex", &[mention]), "@alex");
        let hash = ent(EntityKind::Hashtag, 0, 4);
        assert_eq!(to_markdown("#tag", &[hash]), "\\#tag");
        let url = ent(EntityKind::Url, 0, 8);
        assert_eq!(to_markdown("https://x", &[url]), "https://x");
        let emoji = ent(EntityKind::CustomEmoji { id: 7 }, 0, 2);
        assert_eq!(to_markdown("😀", &[emoji]), "😀");
    }
}
