//! Self-contained rich-text composition and rendering for TDLib `formattedText`.
//!
//! This module never touches TDLib directly: it works purely on `serde_json::Value`
//! payloads and local `FormattedText` values. It covers four bounded capabilities:
//!
//! 1. **Inbound parsing** — [`parse_formatted_text`] reads a TDLib `formattedText`
//!    object into a typed [`FormattedText`]. Offsets and lengths are UTF-16 code
//!    units exactly as TDLib reports them; malformed, out-of-range or illegally
//!    overlapping entities are dropped rather than panicking, including bad UTF-16
//!    boundaries (surrogate pairs).
//! 2. **Outbound building** — [`to_formatted_text_json`] produces the TDLib
//!    `formattedText` JSON for sending. A `TextUrl` is only emitted when its URL
//!    uses the `http`, `https` or `tg` scheme; anything else degrades to plain text.
//! 3. **Composer markup** — [`parse_markup`]/[`to_markup`] are a local,
//!    deterministic markup pair: `**bold**`, `__italic__`, `++underline++`,
//!    `~~strike~~`, `||spoiler||`, `` `code` ``, ```` ```lang\npre``` ````,
//!    `[text](https://url)` and `> quote` lines, with backslash escapes and no
//!    rounding-trip through TDLib. [`wrap_selection`] and [`apply_shortcut`] are
//!    toolbar helpers of the same markup language.
//! 4. **Rendering** — [`layout_job`] turns a [`FormattedText`] into an egui
//!    [`egui::text::LayoutJob`] plus a list of [`LinkSpan`] interactive ranges so
//!    the host can open links, follow mentions, or reveal spoilers.
//!
//! Nothing is opened or fetched here, and no text or URL is ever logged.

use std::collections::HashSet;
use std::ops::Range;

use eframe::egui;
use serde_json::{Value, json};

/// Sentinel [`LinkSpan::spoiler_index`] meaning "this span is not inside a spoiler".
pub const NOT_A_SPOILER: usize = usize::MAX;

// ---------------------------------------------------------------- data model

/// The kind of a rich-text entity, mirroring the TDLib `TextEntityType` variants we
/// support. `Other` represents any unknown kind (it is ignored everywhere).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityKind {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Pre { language: Option<String> },
    TextUrl { url: String },
    Url,
    EmailAddress,
    PhoneNumber,
    Mention,
    MentionName { user_id: i64 },
    Hashtag,
    Cashtag,
    BotCommand,
    BlockQuote,
    ExpandableBlockQuote,
    CustomEmoji { id: i64 },
    Other,
}

/// A single rich-text entity. [`TextEntity::offset_utf16`] and
/// [`TextEntity::length_utf16`] are measured in **UTF-16 code units**, exactly as
/// TDLib defines them, and always land on a character boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEntity {
    pub offset_utf16: usize,
    pub length_utf16: usize,
    pub kind: EntityKind,
}

/// A text with optional entity markup (the in-memory form of TDLib `formattedText`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FormattedText {
    pub text: String,
    pub entities: Vec<TextEntity>,
}

/// The interactive target of a [`LinkSpan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    Url(String),
    Mention(String),
    MentionUser(i64),
    Hashtag(String),
    BotCommand(String),
    Email,
    Phone,
}

/// A clickable / revealable region, returned by [`layout_job`].
///
/// `spoiler_index` equals the zero-based index of the innermost enclosing spoiler,
/// or [`NOT_A_SPOILER`] when the span is not inside a spoiler. A spoiler *block*
/// itself is reported with the same `spoiler_index` and a placeholder target; use
/// [`LinkSpan::is_spoiler`] / [`LinkSpan::is_link`] to tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub byte_range: Range<usize>,
    pub target: LinkTarget,
    pub spoiler_index: usize,
}

impl LinkSpan {
    /// Whether this span is a spoiler block (as opposed to a real link).
    pub fn is_spoiler(&self) -> bool {
        self.spoiler_index != NOT_A_SPOILER
    }

    /// Whether this span is an interactive link (not a spoiler block).
    pub fn is_link(&self) -> bool {
        self.spoiler_index == NOT_A_SPOILER
    }
}

/// A markup style the composer toolbar can apply to a selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkupStyle {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Link,
}

impl MarkupStyle {
    /// All supported styles, in toolbar order.
    pub const ALL: [MarkupStyle; 7] = [
        MarkupStyle::Bold,
        MarkupStyle::Italic,
        MarkupStyle::Underline,
        MarkupStyle::Strikethrough,
        MarkupStyle::Spoiler,
        MarkupStyle::Code,
        MarkupStyle::Link,
    ];

    /// Human-readable label for the toolbar.
    pub fn label(self) -> &'static str {
        match self {
            MarkupStyle::Bold => "Bold",
            MarkupStyle::Italic => "Italic",
            MarkupStyle::Underline => "Underline",
            MarkupStyle::Strikethrough => "Strikethrough",
            MarkupStyle::Spoiler => "Spoiler",
            MarkupStyle::Code => "Code",
            MarkupStyle::Link => "Link",
        }
    }

    /// Human-readable shortcut hint, e.g. `"Ctrl+B"`.
    // Kept as the canonical default-format reference; the effective (possibly rebound)
    // binding text is resolved by [`crate::telegram::shortcuts::effective_text`].
    #[allow(dead_code)]
    pub fn shortcut(self) -> &'static str {
        match self {
            MarkupStyle::Bold => "Ctrl+B",
            MarkupStyle::Italic => "Ctrl+I",
            MarkupStyle::Underline => "Ctrl+U",
            MarkupStyle::Strikethrough => "Ctrl+Shift+X",
            MarkupStyle::Spoiler => "Ctrl+Shift+P",
            MarkupStyle::Code => "Ctrl+Shift+M",
            MarkupStyle::Link => "Ctrl+K",
        }
    }
}

// ---------------------------------------------------------------- utf-16 helpers

/// Number of UTF-16 code units in `s`.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Map a UTF-16 code-unit offset to a byte offset, snapping onto a `char` boundary.
///
/// When `target` falls in the middle of a surrogate pair, `prefer_after` decides the
/// direction: `false` snaps to the start of the code point, `true` to its end. This
/// guarantees the returned offset is a valid `&str` index (never a panic).
pub(crate) fn u16_to_byte(s: &str, target: usize, prefer_after: bool) -> usize {
    if target == 0 {
        return 0;
    }
    let mut byte = 0usize;
    let mut u16 = 0usize;
    for ch in s.chars() {
        let u = ch.len_utf16();
        if target >= u16 && target < u16 + u {
            if target == u16 {
                return byte;
            }
            return if prefer_after {
                byte + ch.len_utf8()
            } else {
                byte
            };
        }
        u16 += u;
        byte += ch.len_utf8();
    }
    s.len()
}

/// Snap a UTF-16 offset *down* to the start of the code point it lands in.
fn snap_u16_down(s: &str, target: usize) -> usize {
    let total = utf16_len(s);
    if target > total {
        return total;
    }
    let mut u16 = 0usize;
    for ch in s.chars() {
        let u = ch.len_utf16();
        if target < u16 + u {
            return u16;
        }
        u16 += u;
    }
    total
}

/// Snap a UTF-16 offset *up* to the end of the code point it lands in.
fn snap_u16_up(s: &str, target: usize) -> usize {
    let total = utf16_len(s);
    if target >= total {
        return total;
    }
    let mut u16 = 0usize;
    for ch in s.chars() {
        let u = ch.len_utf16();
        if target < u16 + u {
            if target == u16 {
                return u16;
            }
            return u16 + u;
        }
        u16 += u;
    }
    total
}

// ---------------------------------------------------------------- entity sanitize

/// Whether two spans partially intersect (mutually overlapping, neither containing
/// the other). Equal ranges are treated as valid nesting (each "contains" the other).
fn partially_overlaps(a: &TextEntity, b: &TextEntity) -> bool {
    let a_start = a.offset_utf16;
    let a_end = a.offset_utf16 + a.length_utf16;
    let b_start = b.offset_utf16;
    let b_end = b.offset_utf16 + b.length_utf16;
    let overlap = a_start < b_end && b_start < a_end;
    let a_contains_b = a_start <= b_start && b_end <= a_end;
    let b_contains_a = b_start <= a_start && a_end <= b_end;
    overlap && !a_contains_b && !b_contains_a
}

/// Whether `e` is strictly contained by a `Code` or `Pre` entity in `accepted`.
fn inside_code_or_pre(e: &TextEntity, accepted: &[TextEntity]) -> bool {
    let e_start = e.offset_utf16;
    let e_end = e.offset_utf16 + e.length_utf16;
    accepted.iter().any(|c| {
        matches!(c.kind, EntityKind::Code | EntityKind::Pre { .. })
            && c != e
            && c.offset_utf16 <= e_start
            && e_end <= c.offset_utf16 + c.length_utf16
            && (c.offset_utf16 < e_start || e_end < c.offset_utf16 + c.length_utf16)
    })
}

/// Sort, drop invalid/out-of-range, non-overlapping, and code/pre-contained entities.
fn normalize_entities(entities: &mut Vec<TextEntity>, total_u16: usize) {
    entities.sort_by(|a, b| {
        a.offset_utf16
            .cmp(&b.offset_utf16)
            .then(b.length_utf16.cmp(&a.length_utf16))
    });
    entities.retain(|e| e.length_utf16 > 0 && e.offset_utf16 + e.length_utf16 <= total_u16);

    // Drop entities that partially intersect an already-accepted one.
    let mut accepted: Vec<TextEntity> = Vec::new();
    for e in entities.drain(..) {
        if !accepted.iter().any(|a| partially_overlaps(a, &e)) {
            accepted.push(e);
        }
    }

    // Pre/Code entities may not contain other entities.
    let filtered: Vec<TextEntity> = accepted
        .iter()
        .filter(|e| !inside_code_or_pre(e, &accepted))
        .cloned()
        .collect();

    *entities = filtered;
}

// ---------------------------------------------------------------- inbound parsing

/// Parse a TDLib `formattedText` JSON object into a typed [`FormattedText`].
///
/// The `text` field must be a string and `entities`, when present, must be an array.
/// Individual entities that are out of range, malformed (zero-length, bad UTF-16
/// boundary) or that partially overlap an accepted entity are silently dropped.
/// Never panics, including on a non-character UTF-16 boundary.
pub fn parse_formatted_text(v: &Value) -> Option<FormattedText> {
    let text = v.get("text")?.as_str()?;
    let entities_arr = match v.get("entities") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return None,
    };

    let total_u16 = utf16_len(text);
    let mut out: Vec<TextEntity> = Vec::new();
    for ev in &entities_arr {
        if let Some(entity) = parse_entity_value(ev, text, total_u16) {
            out.push(entity);
        }
    }
    normalize_entities(&mut out, total_u16);
    Some(FormattedText {
        text: text.to_string(),
        entities: out,
    })
}

/// Parse one `textEntity` value, returning `None` for malformed / unknown entities.
fn parse_entity_value(v: &Value, text: &str, total_u16: usize) -> Option<TextEntity> {
    let offset = int_at(v, "offset")?;
    let length = int_at(v, "length")?;
    if offset < 0 || length <= 0 {
        return None;
    }
    let type_val = v.get("type")?;
    let kind = parse_entity_kind(type_val);
    if kind == EntityKind::Other {
        return None;
    }
    let offset = offset as usize;
    let length = length as usize;
    if offset + length > total_u16 {
        return None;
    }
    let start = snap_u16_down(text, offset);
    let end = snap_u16_up(text, offset + length);
    if end <= start {
        return None;
    }
    Some(TextEntity {
        offset_utf16: start,
        length_utf16: end - start,
        kind,
    })
}

/// Map a `TextEntityType` value to an [`EntityKind`]; unknown / `Other` kinds are ignored.
fn parse_entity_kind(tv: &Value) -> EntityKind {
    match type_str(tv) {
        Some("textEntityTypeBold") => EntityKind::Bold,
        Some("textEntityTypeItalic") => EntityKind::Italic,
        Some("textEntityTypeUnderline") => EntityKind::Underline,
        Some("textEntityTypeStrikethrough") => EntityKind::Strikethrough,
        Some("textEntityTypeSpoiler") => EntityKind::Spoiler,
        Some("textEntityTypeCode") => EntityKind::Code,
        Some("textEntityTypePre") => EntityKind::Pre { language: None },
        Some("textEntityTypePreCode") => EntityKind::Pre {
            language: restr_at(tv, "language"),
        },
        Some("textEntityTypeTextUrl") => EntityKind::TextUrl {
            url: field_at(tv, "url"),
        },
        Some("textEntityTypeUrl") => EntityKind::Url,
        Some("textEntityTypeEmailAddress") => EntityKind::EmailAddress,
        Some("textEntityTypePhoneNumber") => EntityKind::PhoneNumber,
        Some("textEntityTypeMention") => EntityKind::Mention,
        Some("textEntityTypeMentionName") => EntityKind::MentionName {
            user_id: int_at(tv, "user_id").unwrap_or(0),
        },
        Some("textEntityTypeHashtag") => EntityKind::Hashtag,
        Some("textEntityTypeCashtag") => EntityKind::Cashtag,
        Some("textEntityTypeBotCommand") => EntityKind::BotCommand,
        Some("textEntityTypeBlockQuote") => EntityKind::BlockQuote,
        Some("textEntityTypeExpandableBlockQuote") => EntityKind::ExpandableBlockQuote,
        Some("textEntityTypeCustomEmoji") => EntityKind::CustomEmoji {
            id: int_at(tv, "custom_emoji_id").unwrap_or(0),
        },
        _ => EntityKind::Other,
    }
}

/// Whether a `TextUrl` may be used: only `http`, `https` or `tg` schemes, or no
/// scheme at all (a relative / bare-domain URL).
fn text_url_allowed(url: &str) -> bool {
    match url.split_once(':') {
        Some((scheme, _)) => matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "tg"
        ),
        None => true,
    }
}

// ---------------------------------------------------------------- outbound building

/// Build a TDLib `formattedText` JSON object from [`FormattedText`].
///
/// A `TextUrl` whose URL does not use the `http`, `https` or `tg` scheme is dropped
/// (the text stays, but the link is not emitted). `Other` entities are skipped.
pub fn to_formatted_text_json(ft: &FormattedText) -> Value {
    let mut entities = Vec::new();
    for e in &ft.entities {
        if let Some(t) = entity_type_json(&e.kind) {
            entities.push(json!({
                "@type": "textEntity",
                "offset": e.offset_utf16 as i64,
                "length": e.length_utf16 as i64,
                "type": t,
            }));
        }
    }
    json!({
        "@type": "formattedText",
        "text": ft.text,
        "entities": entities,
    })
}

/// Map an [`EntityKind`] to the TDLib `type` object, or `None` when it must not be
/// emitted (unknown kinds, or a `TextUrl` with a disallowed scheme).
fn entity_type_json(kind: &EntityKind) -> Option<Value> {
    Some(match kind {
        EntityKind::Bold => json!({ "@type": "textEntityTypeBold" }),
        EntityKind::Italic => json!({ "@type": "textEntityTypeItalic" }),
        EntityKind::Underline => json!({ "@type": "textEntityTypeUnderline" }),
        EntityKind::Strikethrough => json!({ "@type": "textEntityTypeStrikethrough" }),
        EntityKind::Spoiler => json!({ "@type": "textEntityTypeSpoiler" }),
        EntityKind::Code => json!({ "@type": "textEntityTypeCode" }),
        EntityKind::Pre { language: Some(l) } => {
            json!({ "@type": "textEntityTypePreCode", "language": l })
        }
        EntityKind::Pre { language: None } => json!({ "@type": "textEntityTypePre" }),
        EntityKind::TextUrl { url } if text_url_allowed(url) => {
            json!({ "@type": "textEntityTypeTextUrl", "url": url })
        }
        EntityKind::TextUrl { .. } => return None,
        EntityKind::Url => json!({ "@type": "textEntityTypeUrl" }),
        EntityKind::EmailAddress => json!({ "@type": "textEntityTypeEmailAddress" }),
        EntityKind::PhoneNumber => json!({ "@type": "textEntityTypePhoneNumber" }),
        EntityKind::Mention => json!({ "@type": "textEntityTypeMention" }),
        EntityKind::MentionName { user_id } => {
            json!({ "@type": "textEntityTypeMentionName", "user_id": user_id })
        }
        EntityKind::Hashtag => json!({ "@type": "textEntityTypeHashtag" }),
        EntityKind::Cashtag => json!({ "@type": "textEntityTypeCashtag" }),
        EntityKind::BotCommand => json!({ "@type": "textEntityTypeBotCommand" }),
        EntityKind::BlockQuote => json!({ "@type": "textEntityTypeBlockQuote" }),
        EntityKind::ExpandableBlockQuote => {
            json!({ "@type": "textEntityTypeExpandableBlockQuote" })
        }
        EntityKind::CustomEmoji { id } => {
            json!({ "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": id })
        }
        EntityKind::Other => return None,
    })
}

// ---------------------------------------------------------------- emitter

/// Accumulates output text and entity ranges while parsing markup. Offsets are always
/// recorded in UTF-16 code units relative to the accumulated text.
#[derive(Default)]
struct Emitter {
    text: String,
    units: usize,
    entities: Vec<TextEntity>,
}

impl Emitter {
    fn push_text(&mut self, s: &str) {
        self.text.push_str(s);
        self.units += s.encode_utf16().count();
    }

    fn record_entity(&mut self, start: usize, end: usize, kind: EntityKind) {
        if end > start {
            self.entities.push(TextEntity {
                offset_utf16: start,
                length_utf16: end - start,
                kind,
            });
        }
    }

    /// Push a literal string, optionally detecting bare URLs as [`EntityKind::Url`].
    fn push_plain(&mut self, s: &str, detect_urls: bool) {
        if !detect_urls {
            self.push_text(s);
            return;
        }
        let mut rest = s;
        while let Some((a, b)) = find_url_bytes(rest) {
            if a > 0 {
                self.push_text(&rest[..a]);
            }
            let start = self.units;
            let url = &rest[a..b];
            self.push_text(url);
            self.record_entity(start, self.units, EntityKind::Url);
            rest = &rest[b..];
        }
        if !rest.is_empty() {
            self.push_text(rest);
        }
    }

    /// Finalize into a [`FormattedText`], normalizing the entity list.
    fn finish(mut self) -> FormattedText {
        let total = self.units;
        normalize_entities(&mut self.entities, total);
        FormattedText {
            text: self.text,
            entities: self.entities,
        }
    }
}

// ---------------------------------------------------------------- markup parser

/// Parse the local composer markup into a [`FormattedText`].
///
/// Supported markers:
/// - `**bold**`, `__italic__`, `++underline++`, `~~strike~~`, `||spoiler||`
/// - `` `code` `` and fenced ``` ```lang\npre``` ```
/// - `[text](https://url)` (only `http`/`https`/`tg`/no-scheme URLs become links)
/// - `> quote` lines
/// - backslash escapes (`\*` → `*`)
///
/// Unmatched markers stay literal, and formatting is never nested inside code or pre.
pub fn parse_markup(input: &str) -> FormattedText {
    let mut em = Emitter::default();
    parse_inline_into(input, &mut em, true);
    em.finish()
}

/// Parse `input` as local markup **without** auto-detecting bare URLs, so a message whose whole
/// text is a bare URL with no markup takes the plain (byte-identical) send path rather than being
/// injected with a `Url` entity. Explicit `[text](url)` links still yield a `TextUrl` entity.
pub fn parse_markup_plain(input: &str) -> FormattedText {
    let mut em = Emitter::default();
    parse_inline_into(input, &mut em, false);
    em.finish()
}

/// Build a snippet of `text` with every spoiler entity's span masked, replacing each masked
/// character with `▒`. A hidden spoiler must never leak its content into a preview/snippet
/// (global search, shared media), so the covered UTF-16 range is replaced by a run of `▒`
/// matching its length in characters. Non-spoiler text is unchanged.
///
/// UTF-16 offsets are converted to character boundaries first, so the spans always land on safe
/// char indices; an entity that cannot be mapped is ignored rather than truncating the snippet.
pub fn mask_spoiler_spans(text: &str, entities: &[TextEntity]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut masked = vec![false; chars.len()];
    for e in entities {
        if e.kind != EntityKind::Spoiler {
            continue;
        }
        let start = utf16_to_char_pos(&chars, e.offset_utf16);
        let end = utf16_to_char_pos(&chars, e.offset_utf16.saturating_add(e.length_utf16));
        let lo = start.min(end).min(chars.len());
        let hi = end.max(start).min(chars.len());
        for slot in masked.iter_mut().take(hi).skip(lo) {
            *slot = true;
        }
    }
    chars
        .iter()
        .enumerate()
        .map(|(i, c)| if masked[i] { '▒' } else { *c })
        .collect()
}

/// Convert a UTF-16 code-unit offset into a char index over `chars`. Clamps to `chars.len()`.
/// A surrogate pair counts as two code units; that matches TDLib-issued offsets, which always
/// land on a character boundary.
fn utf16_to_char_pos(chars: &[char], utf16: usize) -> usize {
    let mut units = 0usize;
    for (i, c) in chars.iter().enumerate() {
        if units >= utf16 {
            return i;
        }
        units += c.len_utf16();
    }
    chars.len()
}

/// Run the inline parser over `input`, appending into `em`.
fn parse_inline_into(input: &str, em: &mut Emitter, detect_urls: bool) {
    let mut parser = InlineParser {
        input,
        pos: 0,
        em,
        detect_urls,
        quote_start: None,
    };
    parser.parse_until(&[]);
}

/// A recursive-descent inline parser that also understands quote lines and fences.
struct InlineParser<'e> {
    input: &'e str,
    pos: usize,
    em: &'e mut Emitter,
    detect_urls: bool,
    quote_start: Option<usize>,
}

impl<'e> InlineParser<'e> {
    fn at_line_start(&self) -> bool {
        self.pos == 0 || self.input.as_bytes()[self.pos - 1] == b'\n'
    }

    /// Parse until one of `terminators` is found (returning `true`) or the end of
    /// input. Any open quote run is closed before returning.
    fn parse_until(&mut self, terminators: &[&str]) -> bool {
        while self.pos < self.input.len() {
            for t in terminators {
                if self.input[self.pos..].starts_with(t) {
                    return true;
                }
            }

            if self.at_line_start() {
                if self.input[self.pos..].starts_with("```") {
                    self.close_quote_if_open();
                    self.fence();
                    continue;
                }
                if self.input.as_bytes()[self.pos] == b'>' {
                    self.quote_line();
                    continue;
                }
                // A normal line ends any open quote run.
                self.close_quote_if_open();
            }

            let ch = self.input[self.pos..].chars().next().unwrap();
            match ch {
                '\n' => {
                    self.em.push_plain("\n", self.detect_urls);
                    self.pos += 1;
                }
                '\\' => self.escape(),
                '`' => self.code_span(),
                '[' => self.link(),
                '|' => {
                    if self.starts_with("||") {
                        self.styled("||", "||", EntityKind::Spoiler);
                    } else {
                        self.literal_char('|');
                    }
                }
                '*' => {
                    if self.starts_with("**") {
                        self.styled("**", "**", EntityKind::Bold);
                    } else {
                        self.literal_char('*');
                    }
                }
                '_' => {
                    if self.starts_with("__") {
                        self.styled("__", "__", EntityKind::Italic);
                    } else {
                        self.literal_char('_');
                    }
                }
                '+' => {
                    if self.starts_with("++") {
                        self.styled("++", "++", EntityKind::Underline);
                    } else {
                        self.literal_char('+');
                    }
                }
                '~' => {
                    if self.starts_with("~~") {
                        self.styled("~~", "~~", EntityKind::Strikethrough);
                    } else {
                        self.literal_char('~');
                    }
                }
                _ => self.plain_run(),
            }
        }
        self.close_quote_if_open();
        false
    }

    fn starts_with(&self, s: &str) -> bool {
        self.input[self.pos..].starts_with(s)
    }

    fn literal_char(&mut self, c: char) {
        self.em.push_plain(&c.to_string(), self.detect_urls);
        self.pos += c.len_utf8();
    }

    fn escape(&mut self) {
        // input[pos] == '\\'
        self.pos += 1;
        if self.pos < self.input.len() {
            let ch = self.input[self.pos..].chars().next().unwrap();
            self.em.push_plain(&ch.to_string(), self.detect_urls);
            self.pos += ch.len_utf8();
        } else {
            self.em.push_plain("\\", self.detect_urls);
        }
    }

    /// Gather a run of plain text until the next marker / newline / special char.
    fn plain_run(&mut self) {
        let start = self.pos;
        let bytes = self.input.as_bytes();
        let len = self.input.len();
        let mut i = start;
        while i < len {
            let c = bytes[i];
            if c == b'\\' || c == b'`' || c == b'[' || c == b'\n' {
                break;
            }
            let doubled = i + 1 < len && bytes[i + 1] == c;
            let doubled_marker = matches!(c, b'|' | b'*' | b'_' | b'+' | b'~') && doubled;
            if doubled_marker {
                break;
            }
            let ch_len = self.input[i..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            i += ch_len;
        }
        let slice = &self.input[start..i];
        self.pos = i;
        self.em.push_plain(slice, self.detect_urls);
    }

    /// Handle one `> …` quote line. Consecutive indistinguishable lines are merged
    /// into a single [`EntityKind::BlockQuote`] entity.
    fn quote_line(&mut self) {
        self.pos += 1; // consume '>'
        if self.pos < self.input.len() && self.input.as_bytes()[self.pos] == b' ' {
            self.pos += 1;
        }
        if self.quote_start.is_none() {
            self.quote_start = Some(self.em.units);
        }
        // Parse the rest of this line; stop at the newline without consuming it.
        self.parse_until(&["\n"]);
    }

    fn close_quote_if_open(&mut self) {
        if let Some(start) = self.quote_start.take() {
            let mut end = self.em.units;
            // A quote run never includes its trailing line break: that newline is the
            // separator before the following (non-quote) content.
            if end > start && self.em.text.ends_with('\n') {
                end -= 1;
            }
            self.em.record_entity(start, end, EntityKind::BlockQuote);
        }
    }

    /// Handle a fenced code/pre block: ```` ```lang\n…\n``` ````. When unmatched, the
    /// opening fence and content are left literal.
    fn fence(&mut self) {
        let s = self.input;
        let opening_end = s[self.pos..]
            .find('\n')
            .map(|x| self.pos + x)
            .unwrap_or(s.len());
        let opening = &s[self.pos..opening_end];
        let lang = opening.trim_start_matches('`').trim();
        let lang = if lang.is_empty() {
            None
        } else {
            Some(lang.to_string())
        };

        // Search for the closing ``` line.
        let mut search = if opening_end < s.len() {
            opening_end + 1
        } else {
            s.len()
        };
        let mut closing: Option<(usize, usize)> = None;
        while search <= s.len() {
            let next = s[search..]
                .find('\n')
                .map(|x| search + x)
                .unwrap_or(s.len());
            let line = &s[search..next];
            if line.trim_start().trim_end().starts_with("```") {
                closing = Some((search, next));
                break;
            }
            if next >= s.len() {
                break;
            }
            search = next + 1;
        }

        if let Some((cstart, cend)) = closing {
            let content = &s[opening_end + 1..cstart];
            let content = content.strip_prefix('\n').unwrap_or(content);
            let content = content.strip_suffix('\n').unwrap_or(content);
            let start = self.em.units;
            self.em.push_text(content);
            self.em
                .record_entity(start, self.em.units, EntityKind::Pre { language: lang });
            // Skip past the ``` on the closing line, but keep any same-line remainder
            // (e.g. ```` ``` tail ````) so no text is silently dropped.
            let line = &s[cstart..cend];
            let marker_at = cstart + line.len() - line.trim_start().len();
            self.pos = (marker_at + 3).min(s.len());
        } else {
            let rest = &s[self.pos..];
            self.em.push_plain(rest, self.detect_urls);
            self.pos = s.len();
        }
    }

    /// Handle a styled span. If there is no matching close, the open marker is left
    /// literal and the rest is parsed normally (the marker stays literal).
    fn styled(&mut self, open: &str, close: &str, kind: EntityKind) {
        let after = self.pos + open.len();
        if find_close(self.input, after, close).is_some() {
            let start = self.em.units;
            self.pos = after;
            let closed = self.parse_until(&[close]);
            let end = self.em.units;
            if closed {
                self.pos += close.len();
            }
            self.em.record_entity(start, end, kind);
        } else {
            self.em.push_plain(open, self.detect_urls);
            self.pos += open.len();
        }
    }

    /// Handle an inline `` `code` `` span. The content is opaque (no markers, no URLs).
    fn code_span(&mut self) {
        let after = self.pos + 1;
        let close_idx = find_unescaped_char(self.input, after, b'`');
        if let Some(ci) = close_idx {
            let content = &self.input[after..ci];
            let start = self.em.units;
            self.em.push_text(content);
            self.em
                .record_entity(start, self.em.units, EntityKind::Code);
            self.pos = ci + 1;
        } else {
            self.em.push_plain("`", self.detect_urls);
            self.pos += 1;
        }
    }

    /// Handle a `[label](url)` link. A disallowed URL scheme leaves the whole thing
    /// literal (the brackets and parens stay in the text).
    fn link(&mut self) {
        let s = self.input;
        let after = self.pos + 1;
        let Some(label_end) = find_byte(s, after, b']') else {
            self.em.push_plain("[", self.detect_urls);
            self.pos += 1;
            return;
        };
        let paren_start = label_end + 1;
        if paren_start >= s.len() || s.as_bytes()[paren_start] != b'(' {
            self.em.push_plain("[", self.detect_urls);
            self.pos += 1;
            return;
        }
        let Some(paren_end) = find_paren_end(s, paren_start + 1) else {
            self.em.push_plain("[", self.detect_urls);
            self.pos += 1;
            return;
        };
        let label = &s[after..label_end];
        let url = &s[paren_start + 1..paren_end];
        if text_url_allowed(url) {
            let start = self.em.units;
            let end;
            {
                let mut sub = InlineParser {
                    input: label,
                    pos: 0,
                    em: self.em,
                    detect_urls: false,
                    quote_start: None,
                };
                sub.parse_until(&[]);
                end = sub.em.units;
            }
            self.em.record_entity(
                start,
                end,
                EntityKind::TextUrl {
                    url: url.to_string(),
                },
            );
            self.pos = paren_end + 1;
        } else {
            self.em
                .push_plain(&s[self.pos..paren_end + 1], self.detect_urls);
            self.pos = paren_end + 1;
        }
    }
}

fn find_close(s: &str, from: usize, close: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < s.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i < s.len() {
                    let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                    i += ch_len;
                }
            }
            b'`' => match s[i + 1..].find('`').map(|x| i + 1 + x) {
                Some(n) => i = n + 1,
                None => i += 1,
            },
            _ => {
                if s[i..].starts_with(close) {
                    return Some(i);
                }
                let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                i += ch_len;
            }
        }
    }
    None
}

/// Find the next occurrence of ASCII byte `ch`, skipping nothing (used for `]`).
fn find_byte(s: &str, from: usize, ch: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < s.len() {
        if bytes[i] == ch {
            return Some(i);
        }
        let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }
    None
}

/// Find the next unescaped occurrence of ASCII byte `ch`, skipping `\ch`.
fn find_unescaped_char(s: &str, from: usize, ch: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < s.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i < s.len() {
                let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                i += ch_len;
            }
            continue;
        }
        if bytes[i] == ch {
            return Some(i);
        }
        let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }
    None
}

/// Find the byte index of the `)` matching the `(` at `from` (balanced parens).
fn find_paren_end(s: &str, from: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = from;
    while i < s.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
        let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }
    None
}

/// Detect the first bare URL in `s` and return its byte start/end. Recognizes
/// `http://`, `https://` and `tg://` (case-insensitive).
fn find_url_bytes(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if i + 7 <= len && bytes[i..i + 7].eq_ignore_ascii_case(b"http://") {
            return Some((i, url_end(s, i + 7)));
        }
        if i + 8 <= len && bytes[i..i + 8].eq_ignore_ascii_case(b"https://") {
            return Some((i, url_end(s, i + 8)));
        }
        if i + 5 <= len && bytes[i..i + 5].eq_ignore_ascii_case(b"tg://") {
            return Some((i, url_end(s, i + 5)));
        }
        let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }
    None
}

/// Byte end of a URL starting at byte `start`, stopping at whitespace / delimiters
/// and trimming trailing punctuation.
fn url_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < s.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() || matches!(c, b')' | b']' | b'}' | b'<' | b'>' | b'"' | b'\'') {
            break;
        }
        let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }
    while i > start && matches!(bytes[i - 1], b'.' | b',' | b';' | b':' | b'!' | b'?') {
        i -= 1;
    }
    i
}

// ---------------------------------------------------------------- markup emission

/// Convert a [`FormattedText`] back to the local composer markup (the inverse of
/// [`parse_markup`]) for the supported subset. Used when editing an existing message.
pub fn to_markup(ft: &FormattedText) -> String {
    let text = &ft.text;
    let total_u16 = utf16_len(text);
    let mut ents: Vec<(Range<usize>, EntityKind)> = Vec::new();
    for e in &ft.entities {
        if e.length_utf16 == 0 || e.offset_utf16 + e.length_utf16 > total_u16 {
            continue;
        }
        let s = u16_to_byte(text, e.offset_utf16, false);
        let en = u16_to_byte(text, e.offset_utf16 + e.length_utf16, true);
        if en <= s {
            continue;
        }
        ents.push((s..en, e.kind.clone()));
    }
    ents.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));

    let range = 0..text.len();
    let children = build_spans(range.clone(), &ents);
    let root = MarkSpan {
        range,
        kind: None,
        children,
    };
    let mut out = String::new();
    emit_span(text, &root, &mut out);
    out
}

/// A node in the reconstructable markup tree.
struct MarkSpan {
    range: Range<usize>,
    kind: Option<EntityKind>,
    children: Vec<MarkSpan>,
}

/// Build a nested [`MarkSpan`] tree from sorted entities. Entities are properly
/// nested (no partial intersection), so each entity attaches under the deepest node
/// that contains it; equal-range entities chain to avoid duplicating text.
fn build_spans(range: Range<usize>, ents: &[(Range<usize>, EntityKind)]) -> Vec<MarkSpan> {
    let mut result: Vec<MarkSpan> = Vec::new();
    let mut i = 0;
    while i < ents.len() {
        let (erange, ekind) = &ents[i];
        if erange.start < range.start {
            i += 1;
            continue;
        }
        if erange.start >= range.end {
            break;
        }
        if erange.end > range.end {
            break;
        }
        let mut inner: Vec<(Range<usize>, EntityKind)> = Vec::new();
        let mut j = i + 1;
        while j < ents.len()
            && ents[j].0.start < erange.end
            && ents[j].0.end <= erange.end
            && ents[j].0.start >= erange.start
        {
            inner.push(ents[j].clone());
            j += 1;
        }
        let children = build_spans(erange.clone(), &inner);
        result.push(MarkSpan {
            range: erange.clone(),
            kind: Some(ekind.clone()),
            children,
        });
        i = j;
    }
    result
}

fn is_blockquote(kind: &EntityKind) -> bool {
    matches!(
        kind,
        EntityKind::BlockQuote | EntityKind::ExpandableBlockQuote
    )
}

fn open_marker(kind: &EntityKind) -> String {
    match kind {
        EntityKind::Bold => "**".to_string(),
        EntityKind::Italic => "__".to_string(),
        EntityKind::Underline => "++".to_string(),
        EntityKind::Strikethrough => "~~".to_string(),
        EntityKind::Spoiler => "||".to_string(),
        EntityKind::Code => "`".to_string(),
        EntityKind::Pre { language } => format!("```{}\n", language.clone().unwrap_or_default()),
        EntityKind::TextUrl { .. } => "[".to_string(),
        EntityKind::Url => String::new(),
        EntityKind::BlockQuote | EntityKind::ExpandableBlockQuote => String::new(),
        _ => String::new(),
    }
}

fn close_marker(kind: &EntityKind) -> String {
    match kind {
        EntityKind::Bold => "**".to_string(),
        EntityKind::Italic => "__".to_string(),
        EntityKind::Underline => "++".to_string(),
        EntityKind::Strikethrough => "~~".to_string(),
        EntityKind::Spoiler => "||".to_string(),
        EntityKind::Code => "`".to_string(),
        EntityKind::Pre { .. } => "\n```".to_string(),
        EntityKind::TextUrl { url } => format!("]({url})"),
        EntityKind::Url => String::new(),
        _ => String::new(),
    }
}

fn emit_span(text: &str, span: &MarkSpan, out: &mut String) {
    if let Some(kind) = &span.kind
        && is_blockquote(kind)
    {
        let mut inner = String::new();
        emit_inner(text, span, &mut inner);
        let mut first = true;
        for line in inner.split('\n') {
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str("> ");
            out.push_str(line);
        }
        return;
    }

    if let Some(kind) = &span.kind {
        out.push_str(&open_marker(kind));
    }
    emit_inner(text, span, out);
    if let Some(kind) = &span.kind {
        out.push_str(&close_marker(kind));
    }
}

fn emit_inner(text: &str, span: &MarkSpan, out: &mut String) {
    let mut children: Vec<&MarkSpan> = span.children.iter().collect();
    children.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then(a.range.end.cmp(&b.range.end))
    });
    let mut pos = span.range.start;
    for child in children {
        out.push_str(&text[pos..child.range.start]);
        emit_span(text, child, out);
        pos = child.range.end;
    }
    out.push_str(&text[pos..span.range.end]);
}

// ---------------------------------------------------------------- toolbar helpers

/// Wraps or unwraps a selection in a markup style. `char_range` is a byte range that
/// must lie on `char` boundaries. Returns the new selection byte range.
pub fn wrap_selection(
    text: &mut String,
    char_range: Range<usize>,
    style: MarkupStyle,
) -> Range<usize> {
    let (open, close) = markers_for(style);
    let text_len = text.len();
    let mut start = clamp_to_boundary(text, char_range.start.min(text_len));
    let mut end = clamp_to_boundary(text, char_range.end.min(text_len));
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }

    // 1. Markers immediately outside the selection -> unwrap (toggle off).
    let outside = start >= open.len()
        && end + close.len() <= text_len
        && text[start - open.len()..start] == open
        && text[end..end + close.len()] == close;
    if outside {
        let open_len = open.len();
        let close_len = close.len();
        text.replace_range(start - open_len..start, "");
        let close_start = end - open_len;
        text.replace_range(close_start..close_start + close_len, "");
        return (start - open_len)..(end - open_len);
    }

    // 2. Markers inside the selection -> unwrap.
    let inside = start + open.len() <= end
        && end >= close.len()
        && text[start..start + open.len()] == open
        && text[end - close.len()..end] == close;
    if inside {
        let open_len = open.len();
        let close_len = close.len();
        text.replace_range(start..start + open_len, "");
        text.replace_range(end - close_len - open_len..end - open_len, "");
        return start..(end - open_len - close_len);
    }

    // 3. Otherwise wrap.
    text.insert_str(end, &close);
    text.insert_str(start, &open);
    (start + open.len())..(end + open.len())
}

/// Return the marker pair for a style. Links use a fixed placeholder URL so wrap /
/// unwrap is reversible without requiring a URL at selection time.
fn markers_for(style: MarkupStyle) -> (String, String) {
    match style {
        MarkupStyle::Bold => ("**".to_string(), "**".to_string()),
        MarkupStyle::Italic => ("__".to_string(), "__".to_string()),
        MarkupStyle::Underline => ("++".to_string(), "++".to_string()),
        MarkupStyle::Strikethrough => ("~~".to_string(), "~~".to_string()),
        MarkupStyle::Spoiler => ("||".to_string(), "||".to_string()),
        MarkupStyle::Code => ("`".to_string(), "`".to_string()),
        MarkupStyle::Link => ("[".to_string(), "](https://)".to_string()),
    }
}

/// Clamp a byte index to a `char` boundary (snapping forward if inside a char).
fn clamp_to_boundary(s: &str, mut i: usize) -> usize {
    if i > s.len() {
        i = s.len();
    }
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Map a keyboard shortcut to a [`MarkupStyle`]:
/// Ctrl+B/I/U, Ctrl+Shift+X/P/M, Ctrl+K.
///
/// The historical hard-coded mapping; the effective (possibly rebound) mapping is
/// resolved by [`crate::telegram::shortcuts::effective`].
#[allow(dead_code)]
pub fn apply_shortcut(modifiers: egui::Modifiers, key: egui::Key) -> Option<MarkupStyle> {
    let ctrl = modifiers.command || modifiers.ctrl;
    if !ctrl {
        return None;
    }
    Some(match key {
        egui::Key::B => MarkupStyle::Bold,
        egui::Key::I => MarkupStyle::Italic,
        egui::Key::U => MarkupStyle::Underline,
        egui::Key::K => MarkupStyle::Link,
        egui::Key::X if modifiers.shift => MarkupStyle::Strikethrough,
        egui::Key::P if modifiers.shift => MarkupStyle::Spoiler,
        egui::Key::M if modifiers.shift => MarkupStyle::Code,
        _ => return None,
    })
}

// ---------------------------------------------------------------- block helpers

/// The byte start of the line containing byte `pos` (the index just after the
/// preceding newline, or 0).
fn line_start(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

/// The byte end of the line containing byte `pos`: the index of the next '\n'
/// (exclusive), or `text.len()` when there is none.
fn line_end(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[pos..]
        .find('\n')
        .map(|i| pos + i)
        .unwrap_or(text.len())
}

/// Byte length of the character at byte `i` (clamped to at least 1).
fn char_len_at(text: &str, i: usize) -> usize {
    text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1)
}

/// Toggle blockquote markup over the selection (or over the caret line when the
/// selection is empty). Each selected line is prefixed with `> `; if every line
/// already has it, the prefixes are removed instead. Returns the new text and a
/// byte range covering the modified block.
pub fn quote_selection(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let start = sel.start.min(text.len());
    let end = sel.end.min(text.len());
    let (ls, le) = if start == end {
        let ls = line_start(text, start);
        let le = line_end(text, start);
        (ls, le)
    } else {
        let lhs = line_start(text, start);
        let rhs = line_end(text, end.max(start));
        (lhs, rhs)
    };
    let block = &text[ls..le];
    let lines: Vec<&str> = block.split('\n').collect();
    let all_quoted = lines
        .iter()
        .all(|l| l.starts_with("> ") || l.starts_with('>'));
    let mut out_block = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out_block.push('\n');
        }
        if all_quoted {
            let stripped = if let Some(rest) = line.strip_prefix("> ") {
                rest
            } else if let Some(rest) = line.strip_prefix('>') {
                rest
            } else {
                line
            };
            out_block.push_str(stripped);
        } else {
            out_block.push_str("> ");
            out_block.push_str(line);
        }
    }
    let out = format!("{}{}{}", &text[..ls], out_block, &text[le..]);
    let new_sel = ls..(ls + out_block.len());
    (out, new_sel)
}

/// Wrap the selection (or the caret) in fenced code-block markup on its own
/// lines: ```` ```\n…\n``` ````. Returns the new text and the byte range of the
/// wrapped code content.
pub fn code_block(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let start = sel.start.min(text.len());
    let end = sel.end.min(text.len());
    let content = &text[start..end];
    let mut wrapped = String::from("```\n");
    wrapped.push_str(content);
    wrapped.push_str("\n```");
    let out = format!("{}{}{}", &text[..start], wrapped, &text[end..]);
    let new_sel = (start + 4)..(start + 4 + content.len());
    (out, new_sel)
}

/// A removable block of markup in the raw composer text: the whole raw span and
/// the precise byte ranges of the markers that must be deleted to clear it.
struct MarkupRegion {
    span: Range<usize>,
    markers: Vec<Range<usize>>,
}

/// Scan the raw composer text for every marker-removable markup block (inline
/// styles, links, inline code, fences, quote prefixes and backslash escapes).
/// Returns one [`MarkupRegion`] per construct, mirroring the parse_markup rules.
fn collect_format_markers(text: &str) -> Vec<MarkupRegion> {
    let bytes = text.as_bytes();
    let len = text.len();
    let mut regions = Vec::new();
    let mut pos = 0usize;
    while pos < len {
        let at_line_start = pos == 0 || bytes[pos - 1] == b'\n';
        if at_line_start && text[pos..].starts_with("```") {
            let fence_start = pos;
            let opening_end = text[pos..].find('\n').map(|x| pos + x).unwrap_or(len);
            let mut search = if opening_end < len {
                opening_end + 1
            } else {
                len
            };
            let mut closing: Option<(usize, usize)> = None;
            while search <= len {
                let next = text[search..].find('\n').map(|x| search + x).unwrap_or(len);
                let line = &text[search..next];
                if line.trim_start().trim_end().starts_with("```") {
                    closing = Some((search, next));
                    break;
                }
                if next >= len {
                    break;
                }
                search = next + 1;
            }
            let mut markers = Vec::new();
            let opening_del_end = if opening_end < len {
                opening_end + 1
            } else {
                opening_end
            };
            markers.push(fence_start..opening_del_end);
            if let Some((cstart, _cend)) = closing {
                let close_del_start = if cstart > 0 && bytes[cstart - 1] == b'\n' {
                    cstart - 1
                } else {
                    cstart
                };
                markers.push(close_del_start..(cstart + 3).min(len));
            }
            let span_end = closing.map(|(_, e)| e).unwrap_or(len);
            regions.push(MarkupRegion {
                span: fence_start..span_end,
                markers,
            });
            pos = span_end;
            continue;
        }
        if at_line_start && bytes[pos] == b'>' {
            let block_start = pos;
            let mut qpos = pos;
            let mut markers = Vec::new();
            while qpos < len {
                if !(qpos == 0 || bytes[qpos - 1] == b'\n') || bytes[qpos] != b'>' {
                    break;
                }
                let mut m_end = qpos + 1;
                if m_end < len && bytes[m_end] == b' ' {
                    m_end += 1;
                }
                markers.push(qpos..m_end);
                let line_end = text[qpos..].find('\n').map(|x| qpos + x).unwrap_or(len);
                qpos = line_end;
                if qpos < len {
                    qpos += 1;
                }
            }
            regions.push(MarkupRegion {
                span: block_start..qpos,
                markers,
            });
            pos = qpos;
            continue;
        }
        match text[pos..].chars().next().unwrap() {
            '\\' => {
                if pos + 1 < len {
                    let next_len = char_len_at(text, pos + 1);
                    regions.push(MarkupRegion {
                        span: pos..(pos + 1 + next_len),
                        markers: std::iter::once(pos..pos + 1).collect(),
                    });
                    pos += 1 + next_len;
                } else {
                    pos += 1;
                }
            }
            '`' => {
                let after = pos + 1;
                if let Some(ci) = find_unescaped_char(text, after, b'`') {
                    regions.push(MarkupRegion {
                        span: pos..(ci + 1),
                        markers: vec![pos..pos + 1, ci..ci + 1],
                    });
                    pos = ci + 1;
                } else {
                    pos += 1;
                }
            }
            '[' => {
                if let Some((close_end, m_open, m_close)) = scan_link_markers(text, pos) {
                    regions.push(MarkupRegion {
                        span: pos..close_end,
                        markers: vec![m_open, m_close],
                    });
                    pos = close_end;
                } else {
                    pos += 1;
                }
            }
            '|' if text[pos..].starts_with("||") => {
                styled_region(&mut regions, text, pos, "||", "||", &mut pos);
            }
            '*' if text[pos..].starts_with("**") => {
                styled_region(&mut regions, text, pos, "**", "**", &mut pos);
            }
            '_' if text[pos..].starts_with("__") => {
                styled_region(&mut regions, text, pos, "__", "__", &mut pos);
            }
            '+' if text[pos..].starts_with("++") => {
                styled_region(&mut regions, text, pos, "++", "++", &mut pos);
            }
            '~' if text[pos..].starts_with("~~") => {
                styled_region(&mut regions, text, pos, "~~", "~~", &mut pos);
            }
            _ => {
                pos += char_len_at(text, pos);
            }
        }
    }
    regions
}

fn styled_region(
    regions: &mut Vec<MarkupRegion>,
    text: &str,
    pos: usize,
    open: &str,
    close: &str,
    next: &mut usize,
) {
    let after = pos + open.len();
    if let Some(ci) = find_close(text, after, close) {
        regions.push(MarkupRegion {
            span: pos..(ci + close.len()),
            markers: vec![pos..pos + open.len(), ci..ci + close.len()],
        });
        // Advance past only the opener so nested markup inside the region is still
        // scanned (e.g. `**bold __it__**` reveals both the bold and italic markers).
        *next = pos + open.len();
    } else {
        *next = pos + open.len();
    }
}

/// Find a `[label](url)` link starting at byte `pos`. Returns the byte offset just
/// past the closing `)`, the opening `[` marker range and the closing `](…)`
/// marker range.
fn scan_link_markers(text: &str, pos: usize) -> Option<(usize, Range<usize>, Range<usize>)> {
    let after = pos + 1;
    let label_end = find_byte(text, after, b']')?;
    let paren_start = label_end + 1;
    if paren_start >= text.len() || text.as_bytes()[paren_start] != b'(' {
        return None;
    }
    let paren_end = find_paren_end(text, paren_start + 1)?;
    Some((paren_end + 1, pos..pos + 1, label_end..paren_end + 1))
}

/// Remove every inline and block markup that intersects `sel`, or the whole
/// text when the selection is empty. The visible text is kept exactly as is
/// (only markup markers are deleted). Returns the cleared text and the new byte
/// range. The selection is remapped to the cleared positions, so it stays valid
/// on character boundaries even with non-ASCII content.
pub fn clear_formatting(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let len = text.len();
    let mut removed = vec![false; len];
    let whole = sel.start == sel.end;
    for region in collect_format_markers(text) {
        let intersects = if whole {
            true
        } else {
            sel.start < region.span.end && region.span.start < sel.end
        };
        if intersects {
            for m in region.markers {
                for slot in removed[m.start..m.end.min(len)].iter_mut() {
                    *slot = true;
                }
            }
        }
    }
    let mut out = String::new();
    let mut raw_to_out = vec![0usize; len + 1];
    let mut out_pos = 0usize;
    let mut raw = 0usize;
    while raw < len {
        raw_to_out[raw] = out_pos;
        if removed[raw] {
            raw += 1;
            continue;
        }
        let cl = char_len_at(text, raw);
        out.push_str(&text[raw..raw + cl]);
        out_pos += cl;
        raw += cl;
    }
    raw_to_out[len] = out_pos;
    if whole {
        let out_len = out.len();
        return (out, 0..out_len);
    }
    let start = raw_to_out[sel.start.min(len)];
    let end = raw_to_out[sel.end.min(len)];
    (out, start.min(end)..end.max(start))
}

// ---------------------------------------------------------------- rendering

/// Render a [`FormattedText`] into an egui [`LayoutJob`] plus interactive spans.
///
/// - Bold/italic come from the font family and `italics`; underline and strikethrough
///   use a [`egui::Stroke`]. Bold uses the `bold` font family (the host should bind
///   one, otherwise bold falls back to the base font).
/// - Code and pre use a monospace font on `code_bg`.
/// - A hidden spoiler renders as a solid block; revealed ones render text on a faint
///   accent background.
/// - A quote is tinted with a faint accent background.
pub fn layout_job(
    ft: &FormattedText,
    base: &egui::TextFormat,
    palette_accent: egui::Color32,
    code_bg: egui::Color32,
    revealed_spoilers: &HashSet<usize>,
) -> (egui::text::LayoutJob, Vec<LinkSpan>) {
    let text = &ft.text;
    let total_u16 = utf16_len(text);

    // Convert entities to byte ranges and assign spoiler indices in order.
    let mut posts: Vec<PostedEntity> = Vec::new();
    for e in &ft.entities {
        if e.length_utf16 == 0 || e.offset_utf16 + e.length_utf16 > total_u16 {
            continue;
        }
        let sb = u16_to_byte(text, e.offset_utf16, false);
        let eb = u16_to_byte(text, e.offset_utf16 + e.length_utf16, true);
        if eb <= sb {
            continue;
        }
        posts.push(PostedEntity {
            start_byte: sb,
            end_byte: eb,
            kind: e.kind.clone(),
            spoiler_index: None,
        });
    }
    posts.sort_by_key(|p| p.start_byte);

    let mut next_spoiler = 0usize;
    for p in &mut posts {
        if p.kind == EntityKind::Spoiler {
            p.spoiler_index = Some(next_spoiler);
            next_spoiler += 1;
        }
    }

    let mut job = egui::text::LayoutJob::default();
    append_sections(
        &mut job,
        text,
        &posts,
        base,
        palette_accent,
        code_bg,
        revealed_spoilers,
    );

    let spans = build_link_spans(text, &posts, revealed_spoilers);
    (job, spans)
}

/// A laid-out entity with byte ranges and (for spoilers) an assigned index.
#[derive(Debug, Clone, PartialEq)]
struct PostedEntity {
    start_byte: usize,
    end_byte: usize,
    kind: EntityKind,
    spoiler_index: Option<usize>,
}

/// Build the wrapped-sections LayoutJob. Adjacent regions with an identical effective
/// format are merged so the section list is minimal.
fn append_sections(
    job: &mut egui::text::LayoutJob,
    text: &str,
    posts: &[PostedEntity],
    base: &egui::TextFormat,
    accent: egui::Color32,
    code_bg: egui::Color32,
    revealed_spoilers: &HashSet<usize>,
) {
    if posts.is_empty() {
        job.append(text, 0.0, base.clone());
        return;
    }

    let mut positions: Vec<usize> = vec![0, text.len()];
    for p in posts {
        positions.push(p.start_byte.min(text.len()));
        positions.push(p.end_byte.min(text.len()));
    }
    positions.sort_unstable();
    positions.dedup();

    let mut pending: Option<(Range<usize>, egui::TextFormat)> = None;
    for win in positions.windows(2) {
        let p0 = win[0];
        let p1 = win[1];
        if p0 == p1 {
            continue;
        }
        if p1 > text.len() {
            continue;
        }
        let active: Vec<&PostedEntity> = posts
            .iter()
            .filter(|p| p.start_byte <= p0 && p1 <= p.end_byte)
            .collect();
        let fmt = build_format(&active, base, accent, code_bg, revealed_spoilers);
        if let Some((range, last_fmt)) = &mut pending {
            if *last_fmt == fmt && range.end == p0 {
                range.end = p1;
                continue;
            }
            let (r, f) = (range.clone(), last_fmt.clone());
            job.append(&text[r.clone()], 0.0, f);
        }
        pending = Some((p0..p1, fmt));
    }
    if let Some((range, fmt)) = pending {
        job.append(&text[range.clone()], 0.0, fmt);
    }
}

/// Compute the merged format for a set of active entities, applying outer-to-inner.
fn build_format(
    active: &[&PostedEntity],
    base: &egui::TextFormat,
    accent: egui::Color32,
    code_bg: egui::Color32,
    revealed_spoilers: &HashSet<usize>,
) -> egui::TextFormat {
    let mut fmt = base.clone();
    let mut ordered: Vec<&PostedEntity> = active.to_vec();
    ordered.sort_by(|a, b| {
        a.start_byte
            .cmp(&b.start_byte)
            .then(b.end_byte.cmp(&a.end_byte))
    });
    for p in ordered {
        apply_kind(
            &mut fmt,
            &p.kind,
            p.spoiler_index,
            accent,
            code_bg,
            revealed_spoilers,
        );
    }
    fmt
}

fn apply_kind(
    fmt: &mut egui::TextFormat,
    kind: &EntityKind,
    spoiler_index: Option<usize>,
    accent: egui::Color32,
    code_bg: egui::Color32,
    revealed_spoilers: &HashSet<usize>,
) {
    match kind {
        EntityKind::Bold => {
            fmt.font_id =
                egui::FontId::new(fmt.font_id.size, egui::FontFamily::Name("bold".into()));
        }
        EntityKind::Italic => fmt.italics = true,
        EntityKind::Underline => {
            fmt.underline = egui::Stroke::new(1.0_f32, fmt.color);
        }
        EntityKind::Strikethrough => {
            fmt.strikethrough = egui::Stroke::new(1.0_f32, fmt.color);
        }
        EntityKind::Spoiler => {
            let idx = spoiler_index.unwrap_or(0);
            if revealed_spoilers.contains(&idx) {
                fmt.background = faint(accent);
            } else {
                fmt.background = code_bg;
                fmt.color = code_bg;
            }
        }
        EntityKind::Code | EntityKind::Pre { .. } => {
            fmt.font_id = egui::FontId::new(fmt.font_id.size, egui::FontFamily::Monospace);
            fmt.background = code_bg;
        }
        EntityKind::BlockQuote | EntityKind::ExpandableBlockQuote => {
            fmt.background = faint(accent);
        }
        _ => {}
    }
}

/// A faint accent tint used for revealed spoilers and quote backgrounds.
fn faint(accent: egui::Color32) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28)
}

/// Build the interactive link / spoiler spans for the host.
fn build_link_spans(
    text: &str,
    posts: &[PostedEntity],
    _revealed_spoilers: &HashSet<usize>,
) -> Vec<LinkSpan> {
    let mut spans = Vec::new();
    for p in posts {
        let range = p.start_byte..p.end_byte;
        let spoiler_index = containing_spoiler_index(p, posts);
        match &p.kind {
            EntityKind::Spoiler => {
                let idx = p.spoiler_index.unwrap_or(0);
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Url(String::new()),
                    spoiler_index: idx,
                });
            }
            EntityKind::TextUrl { url } => {
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Url(url.clone()),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::Url => {
                let url = text[p.start_byte..p.end_byte].to_string();
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Url(url),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::Mention => {
                let m = text[p.start_byte..p.end_byte].to_string();
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Mention(m),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::MentionName { user_id } => {
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::MentionUser(*user_id),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::Hashtag => {
                let h = text[p.start_byte..p.end_byte].to_string();
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Hashtag(h),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::BotCommand => {
                let c = text[p.start_byte..p.end_byte].to_string();
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::BotCommand(c),
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::EmailAddress => {
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Email,
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            EntityKind::PhoneNumber => {
                spans.push(LinkSpan {
                    byte_range: range,
                    target: LinkTarget::Phone,
                    spoiler_index: spoiler_index.unwrap_or(NOT_A_SPOILER),
                });
            }
            _ => {}
        }
    }
    spans
}

/// The spoiler index of the innermost enclosing spoiler for an entity, if any.
fn containing_spoiler_index(e: &PostedEntity, all: &[PostedEntity]) -> Option<usize> {
    all.iter()
        .filter(|c| {
            c.kind == EntityKind::Spoiler
                && *c != e
                && c.start_byte <= e.start_byte
                && e.end_byte <= c.end_byte
        })
        .min_by_key(|c| c.end_byte - c.start_byte)
        .and_then(|c| c.spoiler_index)
}

/// Find the interactive [`LinkSpan`] covering `byte_index`, choosing the innermost
/// (smallest) span when several overlap (e.g. a link inside a spoiler).
pub fn link_at(spans: &[LinkSpan], byte_index: usize) -> Option<&LinkSpan> {
    spans
        .iter()
        .filter(|s| s.byte_range.contains(&byte_index))
        .min_by_key(|s| s.byte_range.len())
}

// ---------------------------------------------------------------- generic json helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn restr_at(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_string)
}

fn field_at(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn int_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entity(offset: usize, length: usize, kind: EntityKind) -> TextEntity {
        TextEntity {
            offset_utf16: offset,
            length_utf16: length,
            kind,
        }
    }

    #[test]
    fn utf16_offsets_with_surrogate_pairs() {
        // "a😀b": byte indices a(0..1), 😀(1..5), b(5..6); utf16 units: a=1,😀=2,b=1.
        let j = json!({
            "text": "a😀b",
            "entities": [{"@type":"textEntity","offset":1,"length":2,
                          "type":{"@type":"textEntityTypeBold"}}]
        });
        let ft = parse_formatted_text(&j).expect("valid");
        assert_eq!(ft.text, "a😀b");
        assert_eq!(ft.entities.len(), 1);
        assert_eq!(ft.entities[0].offset_utf16, 1);
        assert_eq!(ft.entities[0].length_utf16, 2);
        assert_eq!(ft.entities[0].kind, EntityKind::Bold);

        // An offset pointing *into* the middle of the surrogate pair snaps safely.
        let mid = json!({
            "text": "a😀b",
            "entities": [
                {"@type":"textEntity","offset":2,"length":1,"type":{"@type":"textEntityTypeItalic"}}
            ]
        });
        let ft = parse_formatted_text(&mid).expect("valid");
        assert_eq!(ft.entities.len(), 1);
        assert_eq!(ft.entities[0].offset_utf16, 1);
        assert_eq!(ft.entities[0].length_utf16, 2);
        assert_eq!(ft.entities[0].kind, EntityKind::Italic);
    }

    #[test]
    fn overlapping_and_out_of_range_are_dropped() {
        // Italic (0..10) contains bold (1..5). Code (8..12) is out of range and
        // dropped. Spoiler (4..7) partially overlaps bold (1..5) so it is dropped.
        let j = json!({
            "text": "abcdefghij",
            "entities": [
                {"@type":"textEntity","offset":1,"length":4,"type":{"@type":"textEntityTypeBold"}},
                {"@type":"textEntity","offset":0,"length":10,"type":{"@type":"textEntityTypeItalic"}},
                {"@type":"textEntity","offset":8,"length":4,"type":{"@type":"textEntityTypeCode"}},
                {"@type":"textEntity","offset":4,"length":3,"type":{"@type":"textEntityTypeSpoiler"}}
            ]
        });
        let ft = parse_formatted_text(&j).expect("valid");
        let kinds: Vec<&EntityKind> = ft.entities.iter().map(|e| &e.kind).collect();
        assert!(kinds.contains(&&EntityKind::Bold));
        assert!(kinds.contains(&&EntityKind::Italic));
        assert!(!kinds.contains(&&EntityKind::Code));
        assert!(!kinds.contains(&&EntityKind::Spoiler));
    }

    #[test]
    fn malformed_and_unknown_are_ignored() {
        let j = json!({
            "text": "hello",
            "entities": [
                {"@type":"textEntity","offset":0,"length":0,"type":{"@type":"textEntityTypeBold"}},
                {"@type":"textEntity","offset":9,"length":1,"type":{"@type":"textEntityTypeUrl"}},
                {"@type":"textEntity","offset":0,"length":5,"type":{"@type":"textEntityTypeSomeFutureType"}}
            ]
        });
        let ft = parse_formatted_text(&j).expect("valid");
        assert!(ft.entities.is_empty());
    }

    #[test]
    fn text_url_scheme_allowlist() {
        // Inbound parsing accepts both (TDLib would only ever send valid URLs).
        let j = json!({
            "text": "click",
            "entities": [
                {"@type":"textEntity","offset":0,"length":5,
                 "type":{"@type":"textEntityTypeTextUrl","url":"https://x.example"}},
                {"@type":"textEntity","offset":0,"length":5,
                 "type":{"@type":"textEntityTypeTextUrl","url":"javascript:void(0)"}}
            ]
        });
        let ft = parse_formatted_text(&j).expect("valid");
        assert_eq!(ft.entities.len(), 2);

        // Outbound building drops the disallowed scheme, keeping only the https link.
        let built = to_formatted_text_json(&ft);
        assert_eq!(built["text"].as_str().unwrap(), "click");
        let built_entities = built["entities"].as_array().unwrap();
        assert_eq!(built_entities.len(), 1);
        assert_eq!(built_entities[0]["type"]["@type"], "textEntityTypeTextUrl");
        assert_eq!(built_entities[0]["type"]["url"], "https://x.example");

        // A javascript: URL degrades to plain text when building.
        let ft = FormattedText {
            text: "x".to_string(),
            entities: vec![entity(
                0,
                1,
                EntityKind::TextUrl {
                    url: "javascript:x".into(),
                },
            )],
        };
        let built = to_formatted_text_json(&ft);
        assert!(built["entities"].as_array().unwrap().is_empty());
    }

    #[test]
    fn markup_each_marker_escapes_unmatched_and_language() {
        let ft = parse_markup(
            "**bold** __it__ ++under++ ~~strike~~ ||spo|| `code`\n\
             [link](https://e.example) and a javascript:[x](javascript:y) stays literal\n\
             unmatched ** and \\* star and underscore_word\n\
             ```rust\nfn main() {}\n```",
        );
        let kinds: Vec<&EntityKind> = ft.entities.iter().map(|e| &e.kind).collect();
        assert!(kinds.contains(&&EntityKind::Bold));
        assert!(kinds.contains(&&EntityKind::Italic));
        assert!(kinds.contains(&&EntityKind::Underline));
        assert!(kinds.contains(&&EntityKind::Strikethrough));
        assert!(kinds.contains(&&EntityKind::Spoiler));
        assert!(kinds.contains(&&EntityKind::Code));
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, EntityKind::Pre { language: Some(l) } if l == "rust")),
        );
        assert!(kinds.contains(&&EntityKind::TextUrl {
            url: "https://e.example".into()
        }));
        // The javascript: link must not produce a TextUrl entity.
        assert!(
            !kinds
                .iter()
                .any(|k| matches!(k, EntityKind::TextUrl { url } if url.starts_with("javascript"))),
        );
        // The text must contain the literal '[' for the bad-scheme link.
        assert!(ft.text.contains("javascript:y"));
        // Unmatched "**" stays literal.
        assert!(ft.text.contains("unmatched **"));
        // Backslash escape produces a literal '*'.
        assert!(ft.text.contains("* star"));
    }

    #[test]
    fn markup_quote_lines() {
        let ft = parse_markup("> a quote line\n> second line\nplain");
        assert_eq!(ft.text, "a quote line\nsecond line\nplain");
        assert!(ft.entities.iter().any(|e| e.kind == EntityKind::BlockQuote));
        let quote = ft
            .entities
            .iter()
            .find(|e| e.kind == EntityKind::BlockQuote)
            .unwrap();
        assert_eq!(quote.length_utf16, utf16_len("a quote line\nsecond line"));
    }

    #[test]
    fn round_trip_markup() {
        let samples = [
            "just plain text",
            "**bold** and __italic__",
            "++under++ ~~strike~~ ||spoiler||",
            "`code` here",
            "[name](https://e.example) link",
            "> quoted",
            "```rust\nfn f() {}\n``` tail",
        ];
        for sample in samples {
            let ft = parse_markup(sample);
            let out = to_markup(&ft);
            let ft2 = parse_markup(&out);
            assert_eq!(ft, ft2, "round-trip failed for {sample:?} -> {out:?}");
        }
    }

    #[test]
    fn wrap_selection_wraps_and_unwraps() {
        let mut s = "hello world".to_string();
        let r = wrap_selection(&mut s, 0..5, MarkupStyle::Bold);
        assert_eq!(s, "**hello** world");
        assert_eq!(r, 2..7);
        // Unwrap from the outside.
        let r = wrap_selection(&mut s, r, MarkupStyle::Bold);
        assert_eq!(s, "hello world");
        assert_eq!(r, 0..5);

        // Selecting the wrapped content including markers unwraps.
        let mut s2 = "x **bold** y".to_string();
        let r = wrap_selection(&mut s2, 2..10, MarkupStyle::Bold);
        assert_eq!(s2, "x bold y");
        assert_eq!(r, 2..6);

        // Link wraps with a placeholder URL and unwraps.
        let mut s3 = "text".to_string();
        let r = wrap_selection(&mut s3, 0..4, MarkupStyle::Link);
        assert_eq!(s3, "[text](https://)");
        let _ = wrap_selection(&mut s3, r, MarkupStyle::Link);
        assert_eq!(s3, "text");
    }

    #[test]
    fn markup_style_catalog() {
        assert_eq!(MarkupStyle::ALL.len(), 7);
        for style in MarkupStyle::ALL {
            assert!(!style.label().is_empty());
            assert!(!style.shortcut().is_empty());
        }
    }

    #[test]
    fn shortcuts() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(apply_shortcut(ctrl, egui::Key::B), Some(MarkupStyle::Bold));
        assert_eq!(
            apply_shortcut(ctrl, egui::Key::I),
            Some(MarkupStyle::Italic)
        );
        assert_eq!(
            apply_shortcut(ctrl, egui::Key::U),
            Some(MarkupStyle::Underline)
        );
        assert_eq!(apply_shortcut(ctrl, egui::Key::K), Some(MarkupStyle::Link));
        assert_eq!(
            apply_shortcut(shift, egui::Key::X),
            Some(MarkupStyle::Strikethrough)
        );
        assert_eq!(
            apply_shortcut(shift, egui::Key::P),
            Some(MarkupStyle::Spoiler)
        );
        assert_eq!(apply_shortcut(shift, egui::Key::M), Some(MarkupStyle::Code));
        assert_eq!(apply_shortcut(ctrl, egui::Key::A), None);
        assert_eq!(
            apply_shortcut(egui::Modifiers::default(), egui::Key::B),
            None
        );
    }

    #[test]
    fn layout_job_sections_and_link_spans() {
        let ft = FormattedText {
            text: "hi https://e.example world".to_string(),
            entities: vec![entity(
                3,
                17,
                EntityKind::TextUrl {
                    url: "https://e.example".into(),
                },
            )],
        };
        let base = egui::TextFormat::simple(egui::FontId::proportional(14.0), egui::Color32::WHITE);
        let revealed = HashSet::new();
        let (job, spans) = layout_job(
            &ft,
            &base,
            egui::Color32::from_rgb(0, 100, 200),
            egui::Color32::from_gray(20),
            &revealed,
        );
        assert!(!job.sections.is_empty());
        let link = link_at(&spans, 5).expect("link present");
        assert_eq!(link.target, LinkTarget::Url("https://e.example".into()));
        assert!(link.is_link());
        // 'hi ' is 3 bytes; 'https://e.example' -> byte 3..20.
        assert_eq!(link.byte_range, 3..20);
    }

    #[test]
    fn layout_job_spoiler_and_quote_regions() {
        let ft = FormattedText {
            text: "a secret".to_string(),
            entities: vec![
                entity(2, 6, EntityKind::Spoiler),
                entity(0, 1, EntityKind::BlockQuote),
            ],
        };
        let base = egui::TextFormat::simple(egui::FontId::proportional(14.0), egui::Color32::WHITE);
        let hidden = HashSet::new();
        let (_job, spans) = layout_job(
            &ft,
            &base,
            egui::Color32::from_rgb(0, 100, 200),
            egui::Color32::from_gray(25),
            &hidden,
        );
        let spoiler = link_at(&spans, 4).expect("a span");
        assert!(spoiler.is_spoiler());
        assert_eq!(spoiler.byte_range, 2..8);

        // Revealing the spoiler changes the section format (no panic).
        let revealed: HashSet<usize> = [spoiler.spoiler_index].into_iter().collect();
        let (job2, _) = layout_job(
            &ft,
            &base,
            egui::Color32::from_rgb(0, 100, 200),
            egui::Color32::from_gray(25),
            &revealed,
        );
        assert!(!job2.sections.is_empty());
    }

    #[test]
    fn egui_smoke_test() {
        let ft = FormattedText {
            text: "hello **bold** `code`".to_string(),
            entities: vec![
                entity(6, 4, EntityKind::Bold),
                entity(12, 4, EntityKind::Code),
            ],
        };
        let base = egui::TextFormat::simple(egui::FontId::proportional(14.0), egui::Color32::WHITE);
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        fonts
            .families
            .insert(egui::FontFamily::Name("bold".into()), prop);
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        // Fonts are only built once the context has run a frame.
        let _ = ctx.run(Default::default(), |_| {});

        let revealed = HashSet::new();
        let (job, _) = layout_job(
            &ft,
            &base,
            egui::Color32::from_rgb(0, 100, 200),
            egui::Color32::from_gray(25),
            &revealed,
        );
        ctx.fonts_mut(|f| f.layout_job(job));
    }

    #[test]
    fn clear_formatting_removes_selection_markup_but_keeps_text() {
        let (out, sel) = clear_formatting("**bold** and __it__", 0..7);
        assert_eq!(out, "bold and __it__");
        assert_eq!(sel, 0..4);
        // Selecting the wrapping markers also clears them.
        let (out2, _) = clear_formatting("x **bold** y", 2..10);
        assert_eq!(out2, "x bold y");
    }

    #[test]
    fn clear_formatting_empty_selection_clears_whole_text() {
        let (out, sel) = clear_formatting("**bold** __it__", 0..0);
        assert_eq!(out, "bold it");
        assert_eq!(sel, 0..out.len());
    }

    #[test]
    fn clear_formatting_handles_nested_and_partial_overlap() {
        let (out, _) = clear_formatting("**bold __it__**", 2..9);
        assert_eq!(out, "bold it");
        // A partial overlap clears the whole enclosing span.
        let (out2, _) = clear_formatting("hello **world** there", 8..11);
        assert_eq!(out2, "hello world there");
    }

    #[test]
    fn clear_formatting_keeps_selection_valid_on_non_ascii_boundaries() {
        // A brace surrounded by an emoji: selecting the brace clears the style,
        // and the resulting selection stays on char boundaries.
        let (out, sel) = clear_formatting("**héllo**", 2..7);
        assert_eq!(out, "héllo");
        assert!(out.is_char_boundary(sel.start));
        assert!(out.is_char_boundary(sel.end));
        assert_eq!(&out[sel.clone()], "héll");
    }

    #[test]
    fn clear_formatting_removes_quotes_fences_and_links() {
        let (out, _) = clear_formatting("> quoted line\nplain", 0..0);
        assert_eq!(out, "quoted line\nplain");
        let (out2, _) = clear_formatting("[name](https://e.example) rest", 0..0);
        assert_eq!(out2, "name rest");
        let (out3, _) = clear_formatting("```\ncode\n```", 0..0);
        assert_eq!(out3, "code");
    }

    #[test]
    fn quote_selection_prefixes_and_toggles_off() {
        let (out, sel) = quote_selection("hello\nworld", 0..11);
        assert_eq!(out, "> hello\n> world");
        assert_eq!(sel, 0..out.len());
        // Toggle off when every line is already quoted.
        let (out2, _) = quote_selection(&out, sel);
        assert_eq!(out2, "hello\nworld");
    }

    #[test]
    fn quote_selection_toggles_off_mixed_quote_style() {
        // A line that only has '>' but no space is still treated as quoted.
        let (out, _) = quote_selection(">a\n> b", 0..6);
        assert_eq!(out, "a\nb");
    }

    #[test]
    fn quote_selection_uses_caret_line_when_empty() {
        let (out, _) = quote_selection("line one\nline two", 5..5);
        assert_eq!(out, "> line one\nline two");
    }

    #[test]
    fn code_block_wraps_selection_on_its_own_lines() {
        let (out, sel) = code_block("fn main() {}", 0..12);
        assert_eq!(out, "```\nfn main() {}\n```");
        assert_eq!(&out[sel.clone()], "fn main() {}");
    }

    #[test]
    fn blockquote_and_pre_markup_round_trips() {
        // '> ' line prefixes produce BlockQuote and ``` fences produce Pre; the
        // markup round-trips through parse and emit.
        let samples = [
            "> quoted line\n> second line",
            "```\ncode block\n```",
            "```rust\nlet x = 1;\n```",
        ];
        for sample in samples {
            let ft = parse_markup(sample);
            let out = to_markup(&ft);
            let ft2 = parse_markup(&out);
            assert_eq!(ft, ft2, "round-trip failed for {sample:?} -> {out:?}");
        }
    }
}
