//! Bounded native rendering model for TDLib `messageRichMessage` content.
//!
//! TDLib models rich messages as a `richMessage` whose `blocks` field is a list of
//! `PageBlock` objects, each of which may embed `RichText` runs and arbitrary nesting.
//! We do **not** execute HTML and we never open or fetch a URL automatically; the model
//! only captures the structure and the text so the UI can render it natively, or fall
//! back to a safely-extracted plaintext.
//!
//! Scope is deliberately bounded: the common text/structural blocks (paragraphs,
//! headings, lists, block-quotes, preformatted/code, dividers, details, tables,
//! button rows) plus media blocks (rendered as a label + any caption) are modelled.
//! Anything else is coalesced into [`Block::Unsupported`], which still retains the
//! best-effort extracted text and the raw `@type` name, so no content is ever lost.
//!
//! The primary consumer right now is plaintext extraction ([`RichDocument::plain_text`]),
//! which is used to populate `Message.text` so the timeline, search and sidebar never
//! show a raw `@type` tag and newlines are preserved. The structured `Block`/`Span`
//! model is exposed for a future native renderer.

use serde_json::Value;

/// Hard caps that bound the recursive `PageBlock`/`RichText` parser. A `richMessage`
/// subtree is pre-validated **iteratively** (no recursion) against these before the
/// recursive parser runs, so adversarial or malformed input can never overflow the stack
/// or build an unbounded model. If the subtree exceeds a cap we return an empty document
/// instead of crashing.
const MAX_PARSE_DEPTH: u32 = 128;
const MAX_PARSE_NODES: usize = 20_000;
/// Aggregate plaintext cap: extraction never yields more than this many characters.
const MAX_PLAIN_TEXT_CHARS: usize = 65_536;

/// A parsed rich message: an ordered list of top-level blocks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RichDocument {
    pub blocks: Vec<Block>,
}

impl RichDocument {
    /// Parse a `richMessage` object (the `message` field of `messageRichMessage`).
    /// Returns `None` when there is no usable `blocks` list.
    ///
    /// The subtree is pre-validated iteratively for structural size/depth before the
    /// recursive parser runs (never calls the recursive parser on a pathological input),
    /// and a `pageBlockCover` with a missing/null `cover` is handled without recursing into
    /// itself. Oversized/deep input yields an empty document rather than a stack overflow.
    pub fn parse_rich_message(v: &Value) -> Option<Self> {
        let blocks = v.get("blocks")?.as_array()?;
        if !subtree_within_budget(v) {
            // Too large or too deep: return a bounded empty document, never crash.
            return Some(Self::default());
        }
        let blocks = blocks.iter().filter_map(parse_block).collect();
        Some(Self { blocks })
    }

    /// Whether the document has no blocks at all. Reserved for the renderer / preview.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The full plaintext with block boundaries preserved as newlines. Every block keeps
    /// its own text; list items and nested quote blocks add their own line breaks so the
    /// extracted text never collapses the structure into one line. The result is capped at
    /// [`MAX_PLAIN_TEXT_CHARS`] characters.
    pub fn plain_text(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for block in &self.blocks {
            push_block_plain(block, &mut lines);
        }
        truncate_text(&lines.join("\n"), MAX_PLAIN_TEXT_CHARS)
    }

    /// A bounded single-line summary, suitable for a chat-list preview. Returns the first
    /// paragraph / heading / list text truncated to `max` characters.
    pub fn summarize(&self, max: usize) -> String {
        let text = self.plain_text();
        let text = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let text = text.trim();
        if text.chars().count() <= max {
            text.to_string()
        } else {
            let mut out: String = text.chars().take(max).collect();
            while !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.pop();
            }
            if !out.is_empty() {
                out.push('…');
            }
            out
        }
    }
}

/// A top-level (or nested) block of a rich message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// A body paragraph.
    Paragraph(Vec<Span>),
    /// A section heading; `level` is 1..=6 where 1 is the largest.
    Heading { level: u8, spans: Vec<Span> },
    /// An ordered or unordered list.
    List { ordered: bool, items: Vec<ListItem> },
    /// A block quote (which may be expandable).
    Quote {
        blocks: Vec<Block>,
        credit: Option<Vec<Span>>,
    },
    /// A preformatted / code block.
    Code {
        language: Option<String>,
        spans: Vec<Span>,
    },
    /// A horizontal divider.
    Divider,
    /// An invisible anchor.
    Anchor(String),
    /// A mathematical expression (LaTeX), rendered as text.
    Math(String),
    /// A "thinking…" placeholder.
    Thinking(Vec<Span>),
    /// An opaque group of nested blocks (collage / slideshow / embedded post / cover).
    Group(Vec<Block>),
    /// Media content we do not decode: rendered as a label plus any caption text.
    Media { label: String, caption: Vec<Span> },
    /// A collapsible details block.
    Details {
        header: Vec<Span>,
        blocks: Vec<Block>,
        open: bool,
    },
    /// A table with a caption and rows of cells.
    Table {
        caption: Vec<Span>,
        rows: Vec<Vec<TableCell>>,
    },
    /// A row of buttons; only their labels are kept.
    ButtonRow(Vec<String>),
    /// A block type this build does not model; text is retained so nothing is lost.
    Unsupported { name: String, text: String },
}

/// A single item of a list, with its display marker resolved at parse time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub marker: String,
    pub blocks: Vec<Block>,
}

/// A single table cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub text: Vec<Span>,
    pub header: bool,
    pub colspan: u32,
    pub rowspan: u32,
}

impl TableCell {
    fn plain(&self) -> String {
        span_plain(&self.text)
    }
}

/// A styled inline text run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanStyle {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Subscript,
    Superscript,
    Marked,
    DateTime,
}

/// A named inline entity (mention, hashtag, command, …). The payload is carried so a
/// future renderer can make it interactive, but opening anything is a caller decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Mention,
    MentionName,
    Hashtag,
    Cashtag,
    Command,
    Email,
    Phone,
    BankCard,
    TonAddress,
}

/// A bounded inline text span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    /// Literal text.
    Text(String),
    /// A styled wrapper around child spans.
    Styled(SpanStyle, Vec<Span>),
    /// A hyperlink; `url` is carried but never fetched automatically.
    Link { text: Vec<Span>, url: String },
    /// A named entity (mention/hashtag/command/email/phone/…).
    Entity {
        kind: EntityKind,
        text: Vec<Span>,
        payload: String,
    },
    /// A custom emoji, rendered as its alternative text.
    Emoji { alt: String },
    /// A small inline image, rendered as a placeholder icon.
    Icon { alt: String },
    /// A mathematical expression (LaTeX), rendered as text.
    Math(String),
}

// ---------------------------------------------------------------- plaintext

fn concat_plain(spans: &[Span]) -> String {
    span_plain(spans)
}

fn span_plain(span: &[Span]) -> String {
    span.iter().map(span_plain_one).collect()
}

fn span_plain_one(span: &Span) -> String {
    match span {
        Span::Text(t) => t.clone(),
        Span::Styled(_, children) => concat_plain(children),
        Span::Link { text, .. } => concat_plain(text),
        Span::Entity { text, .. } => concat_plain(text),
        Span::Emoji { alt } | Span::Icon { alt } => alt.clone(),
        Span::Math(m) => m.clone(),
    }
}

fn push_block_plain(block: &Block, lines: &mut Vec<String>) {
    match block {
        Block::Paragraph(spans) => push_nonempty_line(lines, span_plain(spans)),
        Block::Heading { spans, .. } => push_nonempty_line(lines, span_plain(spans)),
        Block::Code { spans, .. } => push_nonempty_line(lines, span_plain(spans)),
        Block::Thinking(spans) => push_nonempty_line(lines, span_plain(spans)),
        Block::Math(m) => push_nonempty_line(lines, m.clone()),
        Block::Anchor(_) => {}
        Block::Divider => lines.push(String::new()),
        Block::List { items, .. } => {
            for item in items {
                if item.marker.is_empty() {
                    // No marker: push the item's own block text directly.
                    let mut item_lines = Vec::new();
                    for b in &item.blocks {
                        push_block_plain(b, &mut item_lines);
                    }
                    lines.extend(item_lines.into_iter().filter(|l| !l.is_empty()));
                } else {
                    // First line carries the marker; subsequent lines are indented.
                    let mut item_lines = Vec::new();
                    for b in &item.blocks {
                        push_block_plain(b, &mut item_lines);
                    }
                    if let Some(first) = item_lines.first_mut() {
                        *first = format!("{}{}", item.marker, first);
                        lines.push(std::mem::take(first));
                    }
                    for rest in item_lines.iter().skip(1) {
                        lines.push(rest.clone());
                    }
                }
            }
        }
        Block::Quote { blocks, credit } => {
            let mut quote_lines = Vec::new();
            for b in blocks {
                push_block_plain(b, &mut quote_lines);
            }
            for l in quote_lines.into_iter().filter(|l| !l.is_empty()) {
                lines.push(l);
            }
            if let Some(credit) = credit {
                let credit = span_plain(credit);
                if !credit.is_empty() {
                    lines.push(format!("— {credit}"));
                }
            }
        }
        Block::Group(blocks) => {
            for b in blocks {
                push_block_plain(b, lines);
            }
        }
        Block::Media { label, caption } => {
            push_nonempty_line(lines, label.clone());
            if !caption.is_empty() {
                let text = span_plain(caption);
                if !text.is_empty() {
                    push_nonempty_line(lines, text);
                }
            }
        }
        Block::Details { header, blocks, .. } => {
            if !header.is_empty() {
                let text = span_plain(header);
                if !text.is_empty() {
                    push_nonempty_line(lines, text);
                }
            }
            for b in blocks {
                push_block_plain(b, lines);
            }
        }
        Block::Table { caption, rows } => {
            if !caption.is_empty() {
                let text = span_plain(caption);
                if !text.is_empty() {
                    push_nonempty_line(lines, text);
                }
            }
            for row in rows {
                let cells: Vec<String> = row.iter().map(|c| c.plain()).collect();
                push_nonempty_line(lines, cells.join(" | "));
            }
        }
        Block::ButtonRow(labels) => {
            push_nonempty_line(lines, labels.join("  "));
        }
        Block::Unsupported { name: _, text } => push_nonempty_line(lines, text.clone()),
    }
}

fn push_nonempty_line(lines: &mut Vec<String>, s: String) {
    if !s.is_empty() {
        lines.push(s);
    }
}

// ---------------------------------------------------------------- parsing

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn field(v: &Value, key: &str) -> String {
    str_at(v, key).unwrap_or("").to_string()
}

fn int_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Recursively parse one `RichText` object into spans.
fn parse_richtext(v: &Value) -> Vec<Span> {
    match type_str(v) {
        Some("richTextPlain") => vec![Span::Text(field(v, "text"))],
        Some("richTextBold") => styled(v, SpanStyle::Bold),
        Some("richTextItalic") => styled(v, SpanStyle::Italic),
        Some("richTextUnderline") => styled(v, SpanStyle::Underline),
        Some("richTextStrikethrough") => styled(v, SpanStyle::Strikethrough),
        Some("richTextSpoiler") => styled(v, SpanStyle::Spoiler),
        Some("richTextSubscript") => styled(v, SpanStyle::Subscript),
        Some("richTextSuperscript") => styled(v, SpanStyle::Superscript),
        Some("richTextMarked") => styled(v, SpanStyle::Marked),
        Some("richTextDateTime") => styled(v, SpanStyle::DateTime),
        Some("richTextFixed") => styled(v, SpanStyle::Code),
        Some("richTextBotCommand") => entity(v, EntityKind::Command, "bot_command"),
        Some("richTextMention") => entity(v, EntityKind::Mention, "username"),
        Some("richTextMentionName") => entity(v, EntityKind::MentionName, "user_id"),
        Some("richTextHashtag") => entity(v, EntityKind::Hashtag, "hashtag"),
        Some("richTextCashtag") => entity(v, EntityKind::Cashtag, "cashtag"),
        Some("richTextBankCardNumber") => entity(v, EntityKind::BankCard, "bank_card_number"),
        Some("richTextTonAddress") => entity(v, EntityKind::TonAddress, "address"),
        Some("richTextEmailAddress") => entity(v, EntityKind::Email, "email_address"),
        Some("richTextPhoneNumber") => entity(v, EntityKind::Phone, "phone_number"),
        Some("richTextUrl") => vec![Span::Link {
            text: child(v),
            url: field(v, "url"),
        }],
        Some("richTextCustomEmoji") => vec![Span::Emoji {
            alt: field(v, "alternative_text"),
        }],
        Some("richTextIcon") => vec![Span::Icon {
            alt: "🖼".to_string(),
        }],
        Some("richTextMathematicalExpression") => vec![Span::Math(field(v, "expression"))],
        // A concatenation of rich texts.
        Some("richTexts") => v
            .get("texts")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().flat_map(parse_richtext).collect())
            .unwrap_or_default(),
        // A button: render its label text.
        Some("richTextButton") => v
            .get("button")
            .and_then(|b| b.get("text"))
            .map(parse_richtext)
            .unwrap_or_default(),
        // Reference / anchor-link / diff: use the (new) child text.
        Some("richTextReference")
        | Some("richTextReferenceLink")
        | Some("richTextAnchorLink")
        | Some("richTextDiff") => child(v),
        // An anchor has no text.
        Some("richTextAnchor") => Vec::new(),
        // Anything else: best-effort child text (never lose content).
        _ => child(v),
    }
}

fn styled(v: &Value, style: SpanStyle) -> Vec<Span> {
    vec![Span::Styled(style, child(v))]
}

fn entity(v: &Value, kind: EntityKind, payload_field: &str) -> Vec<Span> {
    vec![Span::Entity {
        kind,
        text: child(v),
        payload: field(v, payload_field),
    }]
}

fn child(v: &Value) -> Vec<Span> {
    v.get("text").map(parse_richtext).unwrap_or_default()
}

fn spans(v: &Value, key: &str) -> Vec<Span> {
    v.get(key).map(parse_richtext).unwrap_or_default()
}

fn block_plain_opt(b: &Block) -> String {
    let mut lines = Vec::new();
    push_block_plain(b, &mut lines);
    lines.join("\n")
}

/// Best-effort text extraction for blocks/values not explicitly modelled. Recurses into
/// known text-bearing fields and nested block lists so unsupported content is preserved.
fn deep_text(v: &Value) -> String {
    if let Some(t) = type_str(v)
        && t.starts_with("richText")
    {
        return concat_plain(&parse_richtext(v));
    }
    let mut out = String::new();
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                match k.as_str() {
                    "text" | "caption" | "credit" | "header" | "footer" | "kicker" | "subtitle"
                    | "title" | "label" => {
                        out.push_str(&deep_text(val));
                    }
                    "blocks" => {
                        if let Some(arr) = val.as_array() {
                            for b in arr {
                                if let Some(block) = parse_block(b) {
                                    out.push_str(&block_plain_opt(&block));
                                } else {
                                    out.push_str(&deep_text(b));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(arr) => {
            for el in arr {
                out.push_str(&deep_text(el));
            }
        }
        _ => {}
    }
    out
}

/// Parse one `PageBlock` object. Unknown types become [`Block::Unsupported`], never lost.
fn parse_block(v: &Value) -> Option<Block> {
    let kind = type_str(v)?;
    Some(match kind {
        "pageBlockParagraph" => Block::Paragraph(spans(v, "text")),
        "pageBlockTitle" => Block::Heading {
            level: 1,
            spans: spans(v, "text"),
        },
        "pageBlockSubtitle" => Block::Heading {
            level: 2,
            spans: spans(v, "text"),
        },
        "pageBlockHeader" => Block::Heading {
            level: 1,
            spans: spans(v, "text"),
        },
        "pageBlockSubheader" => Block::Heading {
            level: 2,
            spans: spans(v, "text"),
        },
        "pageBlockKicker" => Block::Paragraph(spans(v, "text")),
        "pageBlockFooter" => Block::Paragraph(spans(v, "text")),
        "pageBlockSectionHeading" => {
            let level = int_at(v, "size")
                .and_then(|s| u8::try_from(s).ok())
                .unwrap_or(4)
                .clamp(1, 6);
            Block::Heading {
                level,
                spans: spans(v, "text"),
            }
        }
        "pageBlockPreformatted" => Block::Code {
            language: str_at(v, "language").map(str::to_string),
            spans: spans(v, "text"),
        },
        "pageBlockThinking" => Block::Thinking(spans(v, "text")),
        "pageBlockDivider" => Block::Divider,
        "pageBlockAnchor" => Block::Anchor(field(v, "name")),
        "pageBlockMathematicalExpression" => Block::Math(field(v, "expression")),
        "pageBlockList" => parse_list(v),
        "pageBlockBlockQuote" | "pageBlockExpandableBlockQuote" => Block::Quote {
            blocks: blocks_from(v),
            credit: caption_credit(v),
        },
        "pageBlockPullQuote" => Block::Quote {
            blocks: vec![Block::Paragraph(spans(v, "text"))],
            credit: caption_credit(v),
        },
        "pageBlockDetails" => Block::Details {
            header: spans(v, "header"),
            blocks: blocks_from(v),
            open: bool_at(v, "is_open"),
        },
        "pageBlockTable" => Block::Table {
            caption: spans(v, "caption"),
            rows: rows_from(v),
        },
        "pageBlockButtonRow" => Block::ButtonRow(labels_from(v)),
        "pageBlockPhoto" => media_block(v, "🖼 photo"),
        "pageBlockVideo" => media_block(v, "🎬 video"),
        "pageBlockAnimation" => media_block(v, "🎞 animation"),
        "pageBlockAudio" => media_block(v, "🎵 audio"),
        "pageBlockVoiceNote" => media_block(v, "🎤 voice note"),
        "pageBlockDocument" => media_block(v, "📄 document"),
        "pageBlockChatLink" => Block::Media {
            label: format!("💬 {}", field(v, "title")),
            caption: Vec::new(),
        },
        "pageBlockMap" => Block::Media {
            label: "🗺 map".to_string(),
            caption: caption_text(v),
        },
        "pageBlockCollage" | "pageBlockSlideshow" | "pageBlockEmbeddedPost" => {
            Block::Group(blocks_from(v))
        }
        "pageBlockCover" => {
            // `cover` is a required `PageBlock` per schema, but a missing/null value must
            // never recurse into the *same* `pageBlockCover` (that would call `parse_block`
            // on ourselves forever). Parse the inner cover when present, else emit nothing.
            v.get("cover")
                .filter(|c| !c.is_null())
                .and_then(parse_block)
                .unwrap_or(Block::Group(Vec::new()))
        }
        "pageBlockRelatedArticles" => Block::Unsupported {
            name: kind.to_string(),
            text: deep_text(v),
        },
        "pageBlockUnsupported" => Block::Unsupported {
            name: kind.to_string(),
            text: String::new(),
        },
        _ => Block::Unsupported {
            name: kind.to_string(),
            text: deep_text(v),
        },
    })
}

fn parse_list(v: &Value) -> Block {
    let items = v
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(list_item).collect())
        .unwrap_or_default();
    // A list is ordered when any item carries a non-empty numbering type.
    let ordered = v
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().any(|it| !field(it, "type").is_empty()))
        .unwrap_or(false);
    Block::List { ordered, items }
}

fn list_item(v: &Value) -> Option<ListItem> {
    let blocks = v
        .get("blocks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_block).collect::<Vec<Block>>())
        .unwrap_or_default();
    Some(ListItem {
        marker: list_marker(v),
        blocks,
    })
}

fn list_marker(v: &Value) -> String {
    let label = field(v, "label");
    if !label.is_empty() {
        return format!("{label} ");
    }
    let type_x = field(v, "type");
    let value = int_at(v, "value").unwrap_or(0);
    if type_x.is_empty() {
        "• ".to_string()
    } else {
        format!("{value}. ")
    }
}

fn blocks_from(v: &Value) -> Vec<Block> {
    v.get("blocks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_block).collect())
        .unwrap_or_default()
}

fn media_block(v: &Value, label: &str) -> Block {
    Block::Media {
        label: label.to_string(),
        caption: caption_text(v),
    }
}

fn caption_text(v: &Value) -> Vec<Span> {
    v.get("caption")
        .and_then(|c| c.get("text"))
        .map(parse_richtext)
        .unwrap_or_default()
}

fn caption_credit(v: &Value) -> Option<Vec<Span>> {
    v.get("credit")
        .map(parse_richtext)
        .filter(|s| !s.is_empty())
}

fn rows_from(v: &Value) -> Vec<Vec<TableCell>> {
    v.get("cells")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    row.as_array()
                        .map(|cells| cells.iter().filter_map(table_cell).collect())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn table_cell(v: &Value) -> Option<TableCell> {
    let text = v
        .get("text")
        .and_then(|t| {
            if t.is_null() {
                None
            } else {
                Some(parse_richtext(t))
            }
        })
        .unwrap_or_default();
    Some(TableCell {
        text,
        header: bool_at(v, "is_header"),
        colspan: int_at(v, "colspan")
            .and_then(|x| u32::try_from(x).ok())
            .unwrap_or(1),
        rowspan: int_at(v, "rowspan")
            .and_then(|x| u32::try_from(x).ok())
            .unwrap_or(1),
    })
}

fn labels_from(v: &Value) -> Vec<String> {
    v.get("buttons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("text").map(parse_richtext).map(|s| span_plain(&s)))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- bounds

/// Iteratively (explicit stack, **no recursion**) validate a `richMessage` subtree's
/// structural complexity and total string bytes before building the render model.
fn subtree_within_budget(root: &Value) -> bool {
    let mut stack: Vec<(&Value, u32)> = vec![(root, 0)];
    let mut nodes = 0usize;
    let mut string_bytes = 0usize;
    while let Some((value, depth)) = stack.pop() {
        nodes += 1;
        if nodes > MAX_PARSE_NODES || depth > MAX_PARSE_DEPTH {
            return false;
        }
        let children = match value {
            Value::Object(map) => map.len(),
            Value::Array(arr) => arr.len(),
            _ => 0,
        };
        if children > MAX_PARSE_NODES - nodes - stack.len() {
            return false;
        }
        match value {
            Value::Object(map) => stack.extend(map.values().map(|child| (child, depth + 1))),
            Value::Array(arr) => stack.extend(arr.iter().map(|child| (child, depth + 1))),
            Value::String(text) => {
                string_bytes = string_bytes.saturating_add(text.len());
                if string_bytes > MAX_PLAIN_TEXT_CHARS * 4 {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// Truncate `s` to at most `max_chars` characters on a UTF-8 boundary. If truncation is
/// needed, back off to the last whitespace and append an ellipsis so no word is split.
fn truncate_text(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        while !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.pop();
        }
        if !out.is_empty() {
            out.push('…');
        }
        out
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(msg: Value) -> RichDocument {
        RichDocument::parse_rich_message(&msg).expect("valid rich message")
    }

    #[test]
    fn plain_text_preserves_block_newlines() {
        let doc = parse(json!({
            "blocks": [
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"first"}},
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"second"}},
                {"@type":"pageBlockDivider"},
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"third"}}
            ]
        }));
        let text = doc.plain_text();
        assert_eq!(text, "first\nsecond\n\nthird");
    }

    #[test]
    fn nested_styled_and_link_spans_extract_text() {
        let doc = parse(json!({
            "blocks": [
                {"@type":"pageBlockParagraph","text":{
                    "@type":"richTexts",
                    "texts":[
                        {"@type":"richTextBold","text":{"@type":"richTextPlain","text":"bold "}},
                        {"@type":"richTextUrl","text":{"@type":"richTextPlain","text":"link"},"url":"https://example.com","is_cached":false},
                        {"@type":"richTextPlain","text":" end"}
                    ]
                }}
            ]
        }));
        assert_eq!(doc.plain_text(), "bold link end");
        // The link URL is carried, never opened here.
        let Block::Paragraph(spans) = &doc.blocks[0] else {
            panic!("paragraph")
        };
        let Span::Styled(_, children) = &spans[0] else {
            panic!("bold")
        };
        let Span::Link { url, .. } = &spans[1] else {
            panic!("link")
        };
        assert_eq!(url, "https://example.com");
        // The bold run's inner content is plain text (a style wrapper is never text).
        assert!(matches!(children[0], Span::Text(_)));
    }

    #[test]
    fn list_items_keep_markers_and_newlines() {
        let doc = parse(json!({
            "blocks": [{
                "@type":"pageBlockList","items":[
                    {"@type":"pageBlockListItem","label":"","type":"","value":0,
                     "blocks":[{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"alpha"}}]},
                    {"@type":"pageBlockListItem","label":"","type":"","value":0,
                     "blocks":[{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"beta"}}]}
                ]
            }]
        }));
        assert_eq!(doc.plain_text(), "• alpha\n• beta");
    }

    #[test]
    fn media_blocks_render_label_and_caption() {
        let doc = parse(json!({
            "blocks": [{
                "@type":"pageBlockPhoto","photo":{"@type":"photo"},"url":"","has_spoiler":false,
                "caption":{"text":{"@type":"richTextPlain","text":"a caption"},"credit":null}
            }]
        }));
        assert_eq!(doc.plain_text(), "🖼 photo\na caption");
    }

    #[test]
    fn unsupported_block_keeps_text_and_name() {
        let doc = parse(json!({
            "blocks": [{
                "@type":"pageBlockSomethingFuture",
                "text":{"@type":"richTextPlain","text":"survives"}
            }]
        }));
        let Block::Unsupported { name, text } = &doc.blocks[0] else {
            panic!("unsupported")
        };
        assert_eq!(name, "pageBlockSomethingFuture");
        assert_eq!(text, "survives");
    }

    #[test]
    fn quote_and_details_preserve_inner_content() {
        let doc = parse(json!({
            "blocks": [
                {"@type":"pageBlockBlockQuote",
                 "blocks":[{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"quoted"}}],
                 "credit":{"@type":"richTextPlain","text":"src"}},
                {"@type":"pageBlockDetails","header":{"@type":"richTextPlain","text":"more"},
                 "is_open":true,
                 "blocks":[{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"inside"}}]}
            ]
        }));
        assert_eq!(doc.plain_text(), "quoted\n— src\nmore\ninside");
    }

    #[test]
    fn summarize_is_bounded_single_line() {
        let doc = parse(json!({
            "blocks": [
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"a very long first paragraph that should be truncated for a chat list preview"}},
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"ignored"}}
            ]
        }));
        let s = doc.summarize(20);
        assert!(!s.is_empty());
        assert!(s.chars().count() <= 21, "with the ellipsis, {s:?}");
        assert!(!s.contains('\n'));
    }

    #[test]
    fn empty_and_missing_blocks_are_safe() {
        let doc = parse(json!({"blocks": []}));
        assert_eq!(doc.plain_text(), "");
        assert!(doc.is_empty());
        assert!(RichDocument::parse_rich_message(&json!({})).is_none());
    }

    #[test]
    fn unknown_richtext_falls_back_to_child_text() {
        let doc = parse(json!({
            "blocks": [{
                "@type":"pageBlockParagraph",
                "text":{"@type":"richTextSomeNewThing","text":{"@type":"richTextPlain","text":"inner"}}
            }]
        }));
        assert_eq!(doc.plain_text(), "inner");
    }

    #[test]
    fn cover_block_parses_inner_and_missing_cover_is_safe() {
        // pageBlockCover cover:PageBlock = PageBlock; (pinned schema)
        let with = parse(json!({
            "blocks": [{
                "@type":"pageBlockCover",
                "cover":{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"cover text"}}
            }]
        }));
        assert_eq!(with.plain_text(), "cover text");

        // A missing `cover` must not recurse into the pageBlockCover itself (previously
        // `parse_block(v.get("cover").unwrap_or(v))` recursed forever).
        let without = parse(json!({"blocks":[{"@type":"pageBlockCover"}]}));
        assert_eq!(without.blocks.len(), 1);
        assert!(matches!(&without.blocks[0], Block::Group(items) if items.is_empty()));

        // A null `cover` is also safe and never recurses into itself.
        let nulled = parse(json!({"blocks":[{"@type":"pageBlockCover","cover":null}]}));
        assert_eq!(nulled.blocks.len(), 1);
    }

    #[test]
    fn deep_nesting_is_bounded_not_overflow() {
        // Nested block-quotes far beyond MAX_PARSE_DEPTH must be refused by iterative
        // prevalidation (empty document) instead of overflowing the recursive parser.
        let mut inner =
            json!({"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"x"}});
        for _ in 0..(MAX_PARSE_DEPTH + 2) {
            inner = json!({"@type":"pageBlockBlockQuote","blocks":[inner],"credit":null});
        }
        let message = json!({"blocks": [inner]});
        assert!(
            !subtree_within_budget(&message),
            "a subtree deeper than MAX_PARSE_DEPTH must be rejected by prevalidation"
        );
        let doc = parse(message);
        assert!(
            doc.blocks.is_empty(),
            "oversized deep input yields an empty document"
        );
    }

    #[test]
    fn too_many_nodes_is_bounded() {
        // Each paragraph contributes ~2 Object nodes (the block plus its rich-text object),
        // so this plainly exceeds MAX_PARSE_NODES and must be rejected, never parsed unbounded.
        let para =
            json!({"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"x"}});
        let n = (MAX_PARSE_NODES / 2) + 1000;
        let blocks = std::iter::repeat_with(|| para.clone())
            .take(n)
            .collect::<Vec<Value>>();
        let message = json!({"blocks": blocks});
        assert!(!subtree_within_budget(&message));
        let doc = parse(message);
        assert!(
            doc.blocks.is_empty(),
            "oversized node budget yields an empty document"
        );
    }

    #[test]
    fn normal_message_is_within_budget() {
        let doc = parse(json!({
            "blocks": [
                {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"hello"}},
                {"@type":"pageBlockDivider"}
            ]
        }));
        assert!(subtree_within_budget(&json!({"blocks":[]})));
        assert_eq!(doc.plain_text(), "hello\n");
    }

    #[test]
    fn pinned_schema_rich_message_shape() {
        // From the pinned td_api.tl:
        //   messageRichMessage message:richMessage = MessageContent;
        //   richMessage blocks:vector<PageBlock> is_rtl:Bool is_full:Bool = RichMessage;
        let doc = parse(json!({
            "blocks":[{"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"ok"}}],
            "is_rtl": false,
            "is_full": true
        }));
        assert_eq!(doc.plain_text(), "ok");
        // The non-structural is_rtl/is_full flags are tolerated and ignored.
    }
}
