//! Typed parser for a Telegram `document` object plus safe filename/download helpers.
//!
//! This is a **read-only** slice: it never downloads, never writes, and never asks the
//! user where to put anything. It extracts the identity/size/name of a document and
//! produces a **pure suggested basename** (sanitized against both path separators,
//! control and platform-unsafe characters, Windows reserved device names, and trailing
//! dot/space). The actual user-picked destination is a later concern and is kept fully
//! separate from this suggestion.
//!
//! # Trust posture
//! * `file.id` must be a **positive** TDLib int32; a non-positive id is rejected.
//! * `file.size` is an `int53`; only a known, **positive**, bounded size is considered
//!   a safe transfer — a `0`/unknown size is treated as not-finite and never
//!   export-valid (see [`MAX_DOWNLOAD_BYTES`] and [`DocumentMeta::download_valid`]).
//! * A document is only surfaced/exportable when the message is explicitly
//!   `can_be_saved` and **not** expiring / **not** ephemeral, using the canonical
//!   [`crate::telegram::media::parse_save_signals`] gate
//!   ([`message_eligible`] / [`parse_document_from_content`]).
//!
//! # Later-copy handoff
//! A future copy step needs these exact inputs from the live TDLib file (the same
//! fields a `downloadFile` reply / `updateFile` carries, i.e. `preview::TdFile`):
//!   * `id: i32` — must equal [`DocumentMeta::file_id`] (positive; never 0).
//!   * `size: i64` — must equal [`DocumentMeta::size`]; gate with
//!     [`DocumentMeta::download_valid`] before copying.
//!   * `local_path: Option<String>` — the completed local path (from `local.path`) to
//!     copy **from**, when `download_completed == true`.
//!   * `download_completed: bool` — `true` means `local_path` is a complete file.
//!   * `downloaded_prefix_size` / `download_offset` — only relevant for a partial
//!     finite-limit download; not needed once `download_completed` is true.
//!   * For naming/extension: [`DocumentMeta::suggested_name`] (sanitized basename) and
//!     [`DocumentMeta::mime_type`], and optionally [`DocumentMeta::unique_id`] for an
//!     idempotent destination (a stable name that deduplicates re-downloads).
//!
//! Pinned schema (`td_api.tl`):
//! `document file_name:string mime_type:string minithumbnail:minithumbnail thumbnail:thumbnail document:file = Document;`
//! `file id:int32 size:int53 ...;` `localFile path:string ... is_downloading_completed:Bool ...;`
//! and `messageDocument document:document caption:formattedText = MessageContent;`.

//! This module is a standalone, not-yet-wired deliverable: nothing in
//! `session`/`parse` consumes it yet, so every item here is intentionally
//! unused until the integration lands. Keep the build warning-free in the
//! meantime.
#![allow(dead_code)]

use serde_json::Value;

/// Hard cap on a single safe document download/transfer, in bytes (4 GiB).
///
/// This matches Telegram's maximum single-file transfer size: TDLib never delivers a
/// completed file larger than this, so a document at or below it is considered safe to
/// copy in one shot; anything larger is flagged by [`DocumentMeta::download_valid`].
pub const MAX_DOWNLOAD_BYTES: i64 = 4 * 1024 * 1024 * 1024;

/// Maximum length (in characters) of a sanitized suggested basename. Kept well under
/// common filesystem name limits while preserving the extension.
pub const MAX_SUGGESTION_LEN: usize = 200;

/// Typed, read-only metadata for a Telegram document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentMeta {
    /// Positive TDLib `file.id` (int32); the handle used for `downloadFile`.
    pub file_id: i64,
    /// `file.size` (int53, bytes); `0` means unknown/empty.
    pub size: i64,
    /// The original `file_name` as Telegram provided it (may be empty).
    pub file_name: String,
    /// The document MIME type (may be empty).
    pub mime_type: String,
    /// A pure, sanitized suggested basename — never the user's own destination.
    pub suggested_name: String,
    /// Durable `remote.unique_id`, when present — a stable identity for idempotent naming.
    pub unique_id: Option<String>,
}

impl DocumentMeta {
    /// Parse a `document` object. Returns `None` when it is not a document or the file
    /// id is non-positive (fail-closed).
    pub fn parse(document: &Value) -> Option<DocumentMeta> {
        if type_str(document) != Some("document") {
            return None;
        }
        let file = document.get("document")?;
        let file_id = positive_file_id(file)?;
        let size = i64_at(file, "size").unwrap_or(0);
        let file_name = str_at(document, "file_name").unwrap_or("").to_string();
        let mime_type = str_at(document, "mime_type").unwrap_or("").to_string();
        let unique_id = file
            .get("remote")
            .and_then(|r| r.get("unique_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let suggested_name = if file_name.trim().is_empty() {
            default_name_for_mime(&mime_type)
        } else {
            sanitize_basename(&file_name)
        };
        Some(DocumentMeta {
            file_id,
            size,
            file_name,
            mime_type,
            suggested_name,
            unique_id,
        })
    }

    /// The size as an `Option`; `None` when unknown (`0`) or negative (fail-closed).
    pub fn finite_size(&self) -> Option<i64> {
        finite_size(self.size)
    }

    /// Whether this document may be safely downloaded: positive id and a finite size
    /// within [`MAX_DOWNLOAD_BYTES`].
    pub fn download_valid(&self) -> bool {
        self.file_id > 0 && within_max(self.size)
    }

    /// Whether this document may be transferred to a destination: [`download_valid`] and
    /// a non-empty sanitized basename.
    pub fn transfer_valid(&self) -> bool {
        self.download_valid() && !self.suggested_name.trim().is_empty()
    }
}

/// A known, finite size (strictly positive bytes), or `None` when the size is
/// unknown (`0`) or negative. A `0` size is treated as *unknown*, so a downstream
/// caller never mistakes it for a genuine, already-known file length.
pub fn finite_size(size: i64) -> Option<i64> {
    (size > 0).then_some(size)
}

/// Whether `size` is a known, positive size at or below [`MAX_DOWNLOAD_BYTES`].
/// A `0`/unknown size is rejected so it is never treated as export-valid.
pub fn within_max(size: i64) -> bool {
    (1..=MAX_DOWNLOAD_BYTES).contains(&size)
}

/// Whether the outer `message` may be **exported**: strictly non-expiring,
/// non-ephemeral AND explicitly `can_be_saved`. Delegates to the canonical
/// [`crate::telegram::media::parse_save_signals`] so the gate is identical to the
/// catalog/reuse rules and fails closed on missing/unreadable expiry timers or a
/// missing `can_be_saved`. A document is only shown as exportable when the message
/// is genuinely saveable; an unavailable error is never mistaken for "allows save".
pub fn message_eligible(message: &Value) -> bool {
    super::media::parse_save_signals(message).message_eligible()
}

/// Parse a document from a `messageDocument` message, gated on the message being
/// non-expiring/non-ephemeral. Returns `None` for other content or a gated message.
pub fn parse_document_from_content(message: &Value) -> Option<DocumentMeta> {
    if !message_eligible(message) {
        return None;
    }
    let content = message.get("content")?;
    if type_str(content) != Some("messageDocument") {
        return None;
    }
    DocumentMeta::parse(content.get("document")?)
}

/// The sanitized suggested basename for a `document` object, or a mime-based default.
pub fn suggested_basename(document: &Value) -> Option<String> {
    if type_str(document) != Some("document") {
        return None;
    }
    let name = str_at(document, "file_name").unwrap_or("");
    if name.trim().is_empty() {
        let mime = str_at(document, "mime_type").unwrap_or("");
        Some(default_name_for_mime(mime))
    } else {
        Some(sanitize_basename(name))
    }
}

/// Sanitize an untrusted filename into a safe suggested basename.
///
/// * Takes only the basename after the last `/` or `\` (both separators).
/// * Replaces every control character and Windows-platfoorm-unsafe character
///   (`< > : " / \ | ? *`) with `_`.
/// * Trims trailing dots and spaces (Windows/UI invisible).
/// * Bounds the length to [`MAX_SUGGESTION_LEN`] characters, preserving the final
///   extension so a `report.pdf` stays a `report.pdf` even when the stem is long.
/// * Prefixes `_` when the stem is a Windows reserved device name (`CON`, `PRN`, `AUX`,
///   `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), including names where a space precedes the
///   dot (`CON .txt`) or where the device digit is a Unicode superscript (`COM¹`,
///   `LPT⁷`). So `CON.txt` becomes `_CON.txt`.
/// * Falls back to `file` when the result is empty.
pub fn sanitize_basename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let cleaned = cleaned.trim_end_matches([' ', '.']).to_string();
    let cleaned = if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    };
    let cleaned = bound_suggestion(&cleaned);
    if is_reserved_name(&cleaned) {
        return format!("_{cleaned}");
    }
    cleaned
}

/// Bound a suggested basename to [`MAX_SUGGESTION_LEN`] characters, preserving the
/// final extension when present (only the stem is truncated).
fn bound_suggestion(name: &str) -> String {
    if name.chars().count() <= MAX_SUGGESTION_LEN {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext_len = ext.chars().count() + 1; // include the '.'
        let stem_budget = MAX_SUGGESTION_LEN.saturating_sub(ext_len);
        let keep = stem_budget.max(1);
        let truncated: String = stem.chars().take(keep).collect();
        let stem = if truncated.is_empty() {
            "f".to_string()
        } else {
            truncated
        };
        return format!("{stem}.{ext}");
    }
    name.chars().take(MAX_SUGGESTION_LEN).collect()
}

/// Whether a basename (ignoring extension) is a Windows reserved device name.
fn is_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .and_then(device_number);
    matches!(number, Some(n) if (1..=9).contains(&n))
}

/// Parse a Windows device number from the remainder after `COM`/`LPT`, tolerating a
/// leading/trailing space and a Unicode superscript digit (`COM¹` → 1).
fn device_number(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().count() == 1 {
        let ch = s.chars().next().expect("single char");
        if let Some(n) = superscript_digit(ch) {
            return Some(n);
        }
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<u32>().ok();
    }
    None
}

/// Map a Unicode superscript digit to its numeric value (`¹` → 1 … `⁹` → 9, `⁰` → 0).
fn superscript_digit(ch: char) -> Option<u32> {
    match ch {
        '⁰' => Some(0),
        '¹' => Some(1),
        '²' => Some(2),
        '³' => Some(3),
        '⁴' => Some(4),
        '⁵' => Some(5),
        '⁶' => Some(6),
        '⁷' => Some(7),
        '⁸' => Some(8),
        '⁹' => Some(9),
        _ => None,
    }
}

/// A default sanitized name+extension for a document with no `file_name`.
fn default_name_for_mime(mime: &str) -> String {
    let ext = match mime {
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-tar" => "tar",
        "application/gzip" => "gz",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/html" => "html",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        _ => "bin",
    };
    format!("document.{ext}")
}

fn positive_file_id(file: &Value) -> Option<i64> {
    if type_str(file) != Some("file") {
        return None;
    }
    let id = file.get("id")?.as_i64()?;
    (id > 0).then_some(id)
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn i64_at(value: &Value, key: &str) -> Option<i64> {
    value.get(key)?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn doc_obj(file_id: i64, size: i64, name: &str, mime: &str) -> Value {
        json!({
            "@type": "document",
            "file_name": name,
            "mime_type": mime,
            "document": {
                "@type": "file", "id": file_id, "size": size,
                "local": {"@type": "localFile", "path": "/tmp/f"},
                "remote": {"@type": "remoteFile", "id": "r", "unique_id": "uid-1"},
            },
        })
    }

    fn message_document(doc: Value) -> Value {
        json!({
            "@type": "message", "id": 1, "chat_id": 5, "date": 1, "is_outgoing": false,
            "can_be_saved": true, "self_destruct_in": 0.0, "auto_delete_in": 0.0,
            "ephemeral_message_id": 0,
            "content": {"@type": "messageDocument", "document": doc},
        })
    }

    #[test]
    fn parses_document_identity_size_and_sanitized_name() {
        let meta = DocumentMeta::parse(&doc_obj(
            7,
            1024,
            "/some/path/My Report.PDF",
            "application/pdf",
        ))
        .unwrap();
        assert_eq!(meta.file_id, 7);
        assert_eq!(meta.size, 1024);
        assert_eq!(meta.file_name, "/some/path/My Report.PDF");
        assert_eq!(meta.suggested_name, "My Report.PDF");
        assert_eq!(meta.mime_type, "application/pdf");
        assert_eq!(meta.unique_id.as_deref(), Some("uid-1"));
    }

    #[test]
    fn rejects_non_positive_file_id() {
        assert!(DocumentMeta::parse(&doc_obj(0, 1, "x.pdf", "application/pdf")).is_none());
        assert!(DocumentMeta::parse(&doc_obj(-3, 1, "x.pdf", "application/pdf")).is_none());
        assert!(DocumentMeta::parse(&json!({"@type": "document"})).is_none());
    }

    #[test]
    fn sanitize_basename_strips_both_separators_and_unsafe_chars() {
        assert_eq!(sanitize_basename("a/b/c.txt"), "c.txt");
        assert_eq!(sanitize_basename("a\\b\\c.txt"), "c.txt");
        assert_eq!(sanitize_basename("C:\\dir\\a:b<q>?.txt"), "a_b_q__.txt");
        assert_eq!(
            sanitize_basename("file\twith\ncontrol\u{1}.txt"),
            "file_with_control_.txt"
        );
        assert_eq!(sanitize_basename("trailing.  "), "trailing");
        assert_eq!(sanitize_basename(""), "file");
        assert_eq!(sanitize_basename("..."), "file");
    }

    #[test]
    fn sanitize_basename_prefixes_windows_reserved_devices() {
        assert_eq!(sanitize_basename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_basename("con"), "_con");
        assert_eq!(sanitize_basename("NUL.tar.gz"), "_NUL.tar.gz");
        assert_eq!(sanitize_basename("COM1.png"), "_COM1.png");
        assert_eq!(sanitize_basename("lpt9.dat"), "_lpt9.dat");
        assert_eq!(
            sanitize_basename("COM10.txt"),
            "COM10.txt",
            "COM10 is not reserved"
        );
        assert_eq!(sanitize_basename("README.md"), "README.md");
    }

    #[test]
    fn sanitize_basename_detects_space_before_dot_and_superscript_digits() {
        // A space before the extension must not defeat the reserved-name check.
        assert_eq!(sanitize_basename("CON .txt"), "_CON .txt");
        assert_eq!(sanitize_basename("AUX .pdf"), "_AUX .pdf");
        // Superscript device digits (Unicode) are treated as COM1..LPT9.
        assert_eq!(sanitize_basename("COM\u{00b9}.png"), "_COM\u{00b9}.png");
        assert_eq!(sanitize_basename("lpt\u{2077}.dat"), "_lpt\u{2077}.dat");
        // A leading space before the digit is tolerated too.
        assert_eq!(sanitize_basename("COM 1.txt"), "_COM 1.txt");
    }

    #[test]
    fn sanitize_basename_bounds_length_preserving_extension() {
        let long_stem = "a".repeat(300);
        let name = format!("{long_stem}.pdf");
        let out = sanitize_basename(&name);
        assert!(
            out.chars().count() <= MAX_SUGGESTION_LEN,
            "must stay within the cap, got {} chars",
            out.chars().count()
        );
        assert!(
            out.ends_with(".pdf"),
            "extension must be preserved, got {out:?}"
        );
        assert!(
            out.starts_with('a'),
            "stem must survive truncation, got {out:?}"
        );
        assert!(
            out.chars().count() < name.chars().count(),
            "must actually shorten"
        );

        // No extension: truncated directly to the cap.
        let no_ext = "b".repeat(400);
        let out2 = sanitize_basename(&no_ext);
        assert_eq!(out2.chars().count(), MAX_SUGGESTION_LEN);
        assert!(out2.chars().all(|c| c == 'b'));
    }

    #[test]
    fn zero_size_is_unknown_and_not_export_valid() {
        let zero = DocumentMeta::parse(&doc_obj(5, 0, "x.pdf", "application/pdf")).unwrap();
        assert_eq!(zero.size, 0);
        assert_eq!(finite_size(0), None, "0 must be treated as unknown");
        assert!(!zero.download_valid(), "0-size must not be download-valid");
        assert!(!zero.transfer_valid(), "0-size must not be export-valid");
        assert_eq!(zero.finite_size(), None);
    }

    #[test]
    fn download_and_transfer_validation() {
        let good = DocumentMeta::parse(&doc_obj(5, 100, "ok.pdf", "application/pdf")).unwrap();
        assert!(good.download_valid());
        assert!(good.transfer_valid());
        assert_eq!(good.finite_size(), Some(100));

        let big = DocumentMeta::parse(&doc_obj(
            5,
            MAX_DOWNLOAD_BYTES + 1,
            "big.pdf",
            "application/pdf",
        ))
        .unwrap();
        assert!(!big.download_valid());
        assert!(!big.transfer_valid());

        let negative = DocumentMeta::parse(&doc_obj(5, -1, "neg.pdf", "application/pdf")).unwrap();
        assert!(!negative.download_valid());

        let no_name = DocumentMeta::parse(&doc_obj(5, 10, "   ", "application/pdf")).unwrap();
        assert_eq!(no_name.suggested_name, "document.pdf");
        assert!(no_name.transfer_valid());
    }

    #[test]
    fn default_name_for_mime_uses_extension() {
        assert_eq!(default_name_for_mime("application/pdf"), "document.pdf");
        assert_eq!(default_name_for_mime("text/plain"), "document.txt");
        assert_eq!(default_name_for_mime("image/png"), "document.png");
        assert_eq!(default_name_for_mime("unknown/type"), "document.bin");
    }

    #[test]
    fn parse_document_from_content_gates_on_message() {
        let msg = message_document(doc_obj(9, 10, "x.pdf", "application/pdf"));
        let meta = parse_document_from_content(&msg).expect("document parses");
        assert_eq!(meta.file_id, 9);

        let mut exp = msg.clone();
        exp["self_destruct_in"] = json!(10.0);
        assert!(parse_document_from_content(&exp).is_none());

        let mut eph = msg.clone();
        eph["ephemeral_message_id"] = json!(4);
        assert!(parse_document_from_content(&eph).is_none());

        let mut text = msg.clone();
        text["content"] =
            json!({"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}});
        assert!(parse_document_from_content(&text).is_none());
    }

    #[test]
    fn document_export_requires_explicit_can_be_saved() {
        // A fixture document message that is explicitly saveable parses.
        let ok = message_document(doc_obj(9, 10, "x.pdf", "application/pdf"));
        assert!(parse_document_from_content(&ok).is_some());

        // Missing `can_be_saved` (unavailable/absent) must NOT be assumed allows-save.
        let raw = FIXTURE_DOC.replace("\"can_be_saved\": true,", "");
        let no_can: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            parse_document_from_content(&no_can).is_none(),
            "absent can_be_saved must be ineligible for export"
        );

        // Explicit false is also ineligible.
        let false_can = FIXTURE_DOC.replace("\"can_be_saved\": true", "\"can_be_saved\": false");
        let no: Value = serde_json::from_str(&false_can).unwrap();
        assert!(parse_document_from_content(&no).is_none());
    }

    #[test]
    fn message_eligible_only_for_clean_messages() {
        let m = message_document(doc_obj(9, 10, "x.pdf", "application/pdf"));
        assert!(message_eligible(&m));
        let mut no_can = m.clone();
        no_can["can_be_saved"] = json!(false);
        assert!(!message_eligible(&no_can));
    }

    /// A fixture document message used by the save-gating tests. It is deliberately
    /// stored as raw JSON text so the tests exercise the canonical parser entry point
    /// over a realistic TDLib payload, not a hand-built object.
    const FIXTURE_DOC: &str = r#"{
        "@type": "message",
        "id": 1, "chat_id": 5, "date": 1, "is_outgoing": false,
        "can_be_saved": true, "self_destruct_in": 0.0, "auto_delete_in": 0.0,
        "ephemeral_message_id": 0,
        "content": {
            "@type": "messageDocument",
            "document": {
                "@type": "document",
                "file_name": "x.pdf",
                "mime_type": "application/pdf",
                "document": {"@type": "file", "id": 9, "size": 10}
            }
        }
    }"#;
}
