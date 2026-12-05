//! Explicit, bounded local **file attachment** composer + pinned `inputMessageDocument` JSON.
//!
//! This is a self-contained module: it owns the bounded validation of a locally selected regular
//! file, an egui composer UI that requires an explicit submit (never a silent send), and the exact
//! pinned `td_api.tl` request builders for `sendMessage` / `inputMessageDocument`. It never touches
//! the session; the host owns the dispatch/destination and the outbox correlation.
//!
//! The chosen local path is either an **absolute typed path** (the user types it in the composer)
//! or a **native egui dropped-file path supplied by the caller** (the host extracts the path from
//! `ctx.input(|i| i.raw.dropped_files)` and passes it via [`AttachmentDraft::set_dropped_path`]).
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! inputMessageDocument document:inputDocument caption:formattedText = InputMessageContent;
//! inputDocument        document:InputFile thumbnail:inputThumbnail disable_content_type_detection:Bool = InputDocument;
//! inputFileLocal       path:string = InputFile;
//! formattedText        text:string entities:vector<textEntity> = FormattedText;
//! sendMessage          chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!                      options:messageSendOptions reply_markup:ReplyMarkup
//!                      input_message_content:InputMessageContent = Message;
//! ```
//!
//! * **Bounded, portable validation** — [`validate_local_file`] only calls `std::fs::metadata`
//!   (never reads contents, never spawns a process, no new dependency). It rejects a missing,
//!   non-regular, relative, or oversized file, and a missing/over-long file name. Because it does
//!   no content read it is effectively non-blocking on the UI thread; for a strictly off-UI path
//!   the host may run a [`FileValidationJob`] on a worker thread and feed the result back with
//!   [`AttachmentDraft::set_validation_result`] (the documented worker contract).
//! * **No silent submit** — [`attachment_composer_ui`] only returns
//!   [`AttachmentIntent::Submit`] on an explicit button click, and the button is enabled only when
//!   the selection is valid and the caption is bounded.
//! * **Exact JSON** — [`build_send_message`]/[`input_message_document`] emit the pinned
//!   constructor fields verbatim; the caller supplies the correlation token and target chat.
//!
//! The module never claims delivery: it produces the request and a typed outcome for the host to
//! record in its outbox.

// The lead registers `pub mod attachment_send;` and wires the composer; keep the build warning-free
// until then.
#![allow(dead_code)]

use std::fmt;
use std::path::{Path, PathBuf};

use eframe::egui;
use serde_json::{Value, json};

use crate::telegram::client::TgClient;

// ---------------------------------------------------------------- bounds

/// Base maximum accepted media size for a non-premium account (2,000 MiB).
pub const BASE_MAX_BYTES: u64 = 2000 * 1024 * 1024;
/// Maximum accepted media size for a premium account (4,000 MiB).
pub const PREMIUM_MAX_BYTES: u64 = 4000 * 1024 * 1024;
/// Maximum accepted file size resolved from the premium status. An **unknown** premium flag is
/// treated as non-premium (the lower bound), so stale/absent account data never raises the limit.
pub fn max_bytes_for_premium(is_premium: Option<bool>) -> u64 {
    match is_premium {
        Some(true) => PREMIUM_MAX_BYTES,
        Some(false) | None => BASE_MAX_BYTES,
    }
}

/// Default maximum accepted file size (matching the base premium-aware limit).
pub const DEFAULT_MAX_BYTES: u64 = BASE_MAX_BYTES;
/// Default maximum accepted file-name length (in characters).
pub const DEFAULT_MAX_NAME_CHARS: usize = 255;
/// Maximum accepted caption length (in characters).
pub const MAX_CAPTION_CHARS: usize = 1024;
/// Upper bound for the typed path length (in characters) — a defensive cap, never a real limit.
pub const MAX_PATH_CHARS: usize = 4096;

/// Bounded limits for validating a candidate local file. Unknown/absent inputs are rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileLimits {
    pub max_bytes: u64,
    pub max_name_chars: usize,
    pub max_caption_chars: usize,
}

impl Default for FileLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_name_chars: DEFAULT_MAX_NAME_CHARS,
            max_caption_chars: MAX_CAPTION_CHARS,
        }
    }
}

// ---------------------------------------------------------------- validation

/// Why a candidate local file is not acceptable as a document attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    EmptyPath,
    NotAbsolute,
    Missing,
    NotRegularFile,
    TooLarge { bytes: u64, max_bytes: u64 },
    NameMissing,
    NameTooLong { chars: usize, max_chars: usize },
    CaptionTooLong { chars: usize, max_chars: usize },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValidationError::EmptyPath => write!(f, "Enter or drop a file path."),
            ValidationError::NotAbsolute => write!(f, "Path must be absolute."),
            ValidationError::Missing => write!(f, "File not found."),
            ValidationError::NotRegularFile => write!(f, "Choose a regular file (not a folder)."),
            ValidationError::TooLarge { bytes, max_bytes } => {
                write!(f, "File is {} bytes; limit is {} bytes.", bytes, max_bytes)
            }
            ValidationError::NameMissing => write!(f, "The file has no name."),
            ValidationError::NameTooLong { chars, max_chars } => {
                write!(f, "File name is {chars} characters; limit is {max_chars}.")
            }
            ValidationError::CaptionTooLong { chars, max_chars } => {
                write!(f, "Caption is {chars} characters; limit is {max_chars}.")
            }
        }
    }
}

/// Typed, bounded metadata read for a validated local file. Never carries file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub file_name: String,
    pub bytes: u64,
}

/// The validation state of a candidate attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validation {
    /// Not validated yet (e.g. an off-UI worker is still running).
    Pending,
    Valid(FileMeta),
    Invalid(ValidationError),
}

/// Validate a candidate local file path against `limits`. Portable and non-blocking: it performs
/// `std::fs::metadata` only — no content read, no subprocess, no new dependency. `path` must be
/// absolute; the file must exist, be a regular file, be within the size bound, and have a sane,
/// bounded name.
pub fn validate_local_file(path: &Path, limits: FileLimits) -> Result<FileMeta, ValidationError> {
    if path.as_os_str().is_empty() {
        return Err(ValidationError::EmptyPath);
    }
    if !path.is_absolute() {
        return Err(ValidationError::NotAbsolute);
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name.is_empty() {
        return Err(ValidationError::NameMissing);
    }
    if file_name.chars().count() > limits.max_name_chars {
        return Err(ValidationError::NameTooLong {
            chars: file_name.chars().count(),
            max_chars: limits.max_name_chars,
        });
    }
    let metadata = std::fs::metadata(path).map_err(|_| ValidationError::Missing)?;
    if !metadata.is_file() {
        return Err(ValidationError::NotRegularFile);
    }
    if metadata.len() > limits.max_bytes {
        return Err(ValidationError::TooLarge {
            bytes: metadata.len(),
            max_bytes: limits.max_bytes,
        });
    }
    Ok(FileMeta {
        file_name,
        bytes: metadata.len(),
    })
}

/// Ownership-moving wrapper that is convenient to hand to a worker thread. The documented worker
/// contract: build a job for the exact path + limits, run it off the UI thread, then hand the
/// result back with [`AttachmentDraft::set_validation_result`].
#[derive(Debug, Clone)]
pub struct FileValidationJob {
    path: PathBuf,
    limits: FileLimits,
}

impl FileValidationJob {
    pub fn new(path: PathBuf, limits: FileLimits) -> Self {
        Self { path, limits }
    }

    /// Run the validation (call on any thread). Takes ownership so it is `Send`-friendly.
    pub fn run(self) -> Result<FileMeta, ValidationError> {
        validate_local_file(&self.path, self.limits)
    }
}

// ---------------------------------------------------------------- draft

/// The bounded, explicit attachment composition state. Owns the editable path text, display name
/// and caption, plus the cached validation result for the currently selected path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDraft {
    /// Editable path text bound by the composer's path field. The caller may prefill it by
    /// calling [`AttachmentDraft::set_path`] / [`AttachmentDraft::set_dropped_path`].
    pub path_typing: String,
    /// Editable display name shown in the composer (defaults to the file's basename).
    pub display_name: String,
    /// Optional caption attached to the document.
    pub caption: String,
    /// The parsed local path (absolute) that will be sent.
    pub path: PathBuf,
    /// Bounds applied when (re)validating the path.
    pub limits: FileLimits,
    validation: Validation,
    last_validation_path: Option<PathBuf>,
    display_name_is_auto: bool,
}

impl Default for AttachmentDraft {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachmentDraft {
    /// A blank draft. It is not sendable until a valid absolute file path is selected.
    pub fn new() -> Self {
        Self {
            path_typing: String::new(),
            display_name: String::new(),
            caption: String::new(),
            path: PathBuf::new(),
            limits: FileLimits::default(),
            validation: Validation::Pending,
            last_validation_path: None,
            display_name_is_auto: true,
        }
    }

    pub fn with_limits(limits: FileLimits) -> Self {
        Self {
            limits,
            ..Self::new()
        }
    }

    /// The currently selected path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The cached validation state.
    pub fn validation(&self) -> &Validation {
        &self.validation
    }

    /// Set the limits; falls back to non-sendable until re-validated.
    pub fn set_limits(&mut self, limits: FileLimits) {
        self.limits = limits;
        self.revalidate();
    }

    /// Select an absolute local path supplied by the caller (e.g. from a file picker). The display
    /// name is re-derived from the basename only if the user has not overridden it.
    pub fn set_path(&mut self, path: PathBuf) {
        let was_auto = self.display_name_is_auto || self.display_name.is_empty();
        self.path_typing = path.display().to_string();
        self.path = path;
        if was_auto {
            self.display_name = self.derive_name();
            self.display_name_is_auto = true;
        }
        self.revalidate();
    }

    /// Select a native egui dropped-file path supplied by the caller. Always re-derives the display
    /// name from the basename (a dropped file is a fresh selection).
    pub fn set_dropped_path(&mut self, path: PathBuf) {
        self.path_typing = path.display().to_string();
        self.path = path;
        self.display_name = self.derive_name();
        self.display_name_is_auto = true;
        self.revalidate();
    }

    /// Update the path from the typed text. Re-parses the path, re-derives the name if it was
    /// still automatic, and re-validates. Called by the composer when the path field changes.
    pub fn set_path_text(&mut self, text: &str) {
        let was_auto = self.display_name_is_auto || self.display_name.is_empty();
        self.path_typing = text.to_string();
        self.path = PathBuf::from(text);
        if was_auto {
            self.display_name = self.derive_name();
            self.display_name_is_auto = true;
        }
        self.revalidate();
    }

    /// Record that the user edited the display name, so a later path change does not clobber it.
    pub fn mark_name_edited(&mut self) {
        self.display_name_is_auto = false;
    }

    /// Set the display name directly (marks it as user-edited).
    pub fn set_display_name(&mut self, name: String) {
        self.display_name = name;
        self.display_name_is_auto = false;
    }

    /// Set the caption.
    pub fn set_caption(&mut self, caption: String) {
        self.caption = caption;
    }

    /// Whether the caption is within the bounded limit.
    pub fn caption_bounded(&self) -> bool {
        self.caption.chars().count() <= self.limits.max_caption_chars
    }

    /// Re-run validation for the current path under the current limits, clearing any stale result.
    /// Cheap; call after changing the path or limits.
    pub fn revalidate(&mut self) {
        let limits = self.limits;
        if !self.caption_bounded() {
            self.validation = Validation::Invalid(ValidationError::CaptionTooLong {
                chars: self.caption.chars().count(),
                max_chars: limits.max_caption_chars,
            });
        } else {
            self.validation = match validate_local_file(&self.path, limits) {
                Ok(meta) => Validation::Valid(meta),
                Err(e) => Validation::Invalid(e),
            };
        }
        self.last_validation_path = Some(self.path.clone());
    }

    /// Inject an off-UI validation result (the worker contract). Applies only if `path` still
    /// matches the currently selected path, so a stale worker cannot overwrite a newer selection.
    pub fn set_validation_result(
        &mut self,
        path: &Path,
        result: Result<FileMeta, ValidationError>,
    ) {
        if self.path != path {
            return;
        }
        self.last_validation_path = Some(path.to_path_buf());
        self.validation = match result {
            Ok(meta) => Validation::Valid(meta),
            Err(e) => Validation::Invalid(e),
        };
    }

    /// Whether the draft may be dispatched: the file validated positively AND the caption is
    /// bounded. Never send without this.
    pub fn is_sendable(&self) -> bool {
        matches!(self.validation, Validation::Valid(_)) && self.caption_bounded()
    }

    fn derive_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------- builders

/// Build a `formattedText` with no entities, from `text`.
pub fn formatted_text(text: &str) -> Value {
    json!({ "@type": "formattedText", "text": text, "entities": [] })
}

/// Build an `inputFileLocal` for the absolute `path`.
pub fn input_file_local(path: &Path) -> Value {
    json!({ "@type": "inputFileLocal", "path": path.to_string_lossy() })
}

/// Build the pinned `inputDocument` for a local path (no thumbnail; content-type detection left on).
pub fn input_document(path: &Path) -> Value {
    json!({
        "@type": "inputDocument",
        "document": input_file_local(path),
        "thumbnail": null,
        "disable_content_type_detection": false,
    })
}

/// Build the pinned `inputMessageDocument` content with the given caption.
pub fn input_message_document(path: &Path, caption: &str) -> Value {
    json!({
        "@type": "inputMessageDocument",
        "document": input_document(path),
        "caption": formatted_text(caption),
    })
}

/// Build the pinned `messageSendOptions` object with every field defaulted (no notification,
/// not background, not protected, not scheduled, no effect, id `0`).
pub fn message_send_options() -> Value {
    json!({
        "@type": "messageSendOptions",
        "suggested_post_info": null,
        "disable_notification": false,
        "from_background": false,
        "protect_content": false,
        "allow_paid_broadcast": false,
        "paid_message_star_count": 0,
        "update_order_of_installed_sticker_sets": false,
        "scheduling_state": null,
        "effect_id": 0,
        "sending_id": 0,
        "only_preview": false,
    })
}

/// Build the complete pinned `sendMessage` JSON for `chat_id`, correlating it with `extra` (the
/// caller owns the token/outbox entry). Returns `None` when the path is empty or not absolute
/// (fail closed — nothing is sent).
pub fn build_send_message(chat_id: i64, path: &Path, caption: &str, extra: &str) -> Option<String> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return None;
    }
    Some(
        json!({
            "@type": "sendMessage",
            "@extra": extra,
            "chat_id": chat_id,
            "topic_id": null,
            "reply_to": null,
            "options": message_send_options(),
            "reply_markup": null,
            "input_message_content": input_message_document(path, caption),
        })
        .to_string(),
    )
}

// ---------------------------------------------------------------- dispatch

/// Result of dispatching a validated attachment send: the correlation token plus the target chat
/// and the display name, so the host can record a pending outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSendOutcome {
    pub extra: String,
    pub chat_id: i64,
    pub file_name: String,
}

/// Validate, acquire a fresh correlation token, send the `sendMessage` JSON, and return the typed
/// dispatch outcome for the host's outbox. Returns `None` when the draft is not sendable (nothing
/// is sent — no silent submit).
pub fn dispatch(
    draft: &AttachmentDraft,
    chat_id: i64,
    client: &dyn TgClient,
) -> Option<AttachmentSendOutcome> {
    if !draft.is_sendable() {
        return None;
    }
    let extra = client.fresh_extra();
    let json = build_send_message(chat_id, &draft.path, &draft.caption, &extra)?;
    client.send(json);
    Some(AttachmentSendOutcome {
        extra,
        chat_id,
        file_name: draft.display_name.clone(),
    })
}

// ---------------------------------------------------------------- UI

/// A typed intent returned by [`attachment_composer_ui`]; the host applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentIntent {
    None,
    /// The user explicitly pressed "Attach".
    Submit,
    /// The user explicitly pressed "Cancel" (or the modal was dismissed).
    Cancel,
}

/// Render the attachment composer and return a typed intent. This is a pure egui component: it
/// never sends anything, and only reports [`AttachmentIntent::Submit`] on an explicit (enabled)
/// "Attach" click. The caller may prefill the draft via `set_path` / `set_dropped_path` before
/// showing the UI.
pub fn attachment_composer_ui(ui: &mut egui::Ui, draft: &mut AttachmentDraft) -> AttachmentIntent {
    let mut action = AttachmentIntent::None;

    ui.label(egui::RichText::new("Attach file").strong());

    ui.horizontal(|ui| {
        ui.label("File:");
        let resp = ui.add(
            egui::TextEdit::singleline(&mut draft.path_typing)
                .desired_width(360.0)
                .hint_text("/absolute/path or drop a file here"),
        );
        if resp.changed() {
            let text = draft.path_typing.clone();
            draft.set_path_text(&text);
        }
    });
    ui.weak(draft.path.display().to_string());

    ui.horizontal(|ui| {
        ui.label("Name:");
        let name_resp =
            ui.add(egui::TextEdit::singleline(&mut draft.display_name).desired_width(280.0));
        if name_resp.changed() {
            draft.mark_name_edited();
        }
    });

    ui.vertical(|ui| {
        ui.label("Caption (optional):");
        ui.add(
            egui::TextEdit::multiline(&mut draft.caption)
                .desired_rows(2)
                .desired_width(360.0),
        );
    });

    match draft.validation() {
        Validation::Valid(meta) => {
            ui.weak(format!("{} · {} bytes", meta.file_name, meta.bytes));
        }
        Validation::Invalid(error) => {
            ui.colored_label(egui::Color32::from_rgb(200, 80, 80), error.to_string());
        }
        Validation::Pending => {
            ui.weak("checking…");
        }
    }
    if !draft.caption_bounded() {
        ui.colored_label(
            egui::Color32::from_rgb(200, 80, 80),
            format!(
                "Caption too long (max {} characters).",
                draft.limits.max_caption_chars
            ),
        );
    }

    ui.separator();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(draft.is_sendable(), egui::Button::new("Attach"))
            .on_hover_text("Send this file to the chat")
            .clicked()
        {
            action = AttachmentIntent::Submit;
        }
        if ui.button("Cancel").clicked() {
            action = AttachmentIntent::Cancel;
        }
    });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_file(name: &str, bytes: usize) -> PathBuf {
        let dir = std::env::temp_dir().join("fuzzygram-attachment-tests");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, vec![0u8; bytes]).unwrap();
        p
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("fuzzygram-attachment-tests-dir")
            .join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ------------------------------------------------------------- validation

    #[test]
    fn validates_a_regular_absolute_file() {
        let p = temp_file("ok.txt", 10);
        let meta = validate_local_file(&p, FileLimits::default()).expect("valid file");
        assert_eq!(meta.file_name, "ok.txt");
        assert_eq!(meta.bytes, 10);
    }

    #[test]
    fn rejects_missing_relative_and_dir() {
        let limits = FileLimits::default();
        assert_eq!(
            validate_local_file(Path::new(""), limits),
            Err(ValidationError::EmptyPath)
        );
        assert_eq!(
            validate_local_file(Path::new("relative.txt"), limits),
            Err(ValidationError::NotAbsolute)
        );
        let missing = crate::telegram::test_abs("/definitely/not/here-987123.txt");
        assert_eq!(
            validate_local_file(&missing, limits),
            Err(ValidationError::Missing)
        );
        let dir = temp_dir("a");
        assert_eq!(
            validate_local_file(&dir, limits),
            Err(ValidationError::NotRegularFile)
        );
    }

    #[test]
    fn rejects_oversized_file() {
        let p = temp_file("big.bin", 1000);
        let limits = FileLimits {
            max_bytes: 100,
            ..FileLimits::default()
        };
        assert_eq!(
            validate_local_file(&p, limits),
            Err(ValidationError::TooLarge {
                bytes: 1000,
                max_bytes: 100
            })
        );
    }

    #[test]
    fn rejects_overlong_file_name() {
        let p = temp_file("data.txt", 1);
        let limits = FileLimits {
            max_name_chars: 3,
            ..FileLimits::default()
        };
        assert_eq!(
            validate_local_file(&p, limits),
            Err(ValidationError::NameTooLong {
                chars: 8,
                max_chars: 3
            })
        );
    }

    // ------------------------------------------------------------- builders

    #[test]
    fn input_message_document_is_exact_pinned_shape() {
        let v = input_message_document(Path::new("/tmp/doc.pdf"), "A caption");
        assert_eq!(v["@type"], "inputMessageDocument");
        assert_eq!(v["document"]["@type"], "inputDocument");
        assert_eq!(v["document"]["document"]["@type"], "inputFileLocal");
        assert_eq!(v["document"]["document"]["path"], "/tmp/doc.pdf");
        assert!(v["document"]["thumbnail"].is_null());
        assert_eq!(v["document"]["disable_content_type_detection"], false);
        assert_eq!(v["caption"]["@type"], "formattedText");
        assert_eq!(v["caption"]["text"], "A caption");
        assert!(v["caption"]["entities"].as_array().unwrap().is_empty());
    }

    #[test]
    fn build_send_message_is_exact_pinned_shape() {
        let path = crate::telegram::test_abs("/tmp/a.zip");
        let json = build_send_message(42, &path, "", "tok-1").expect("absolute path builds");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "tok-1");
        assert_eq!(v["chat_id"], 42);
        assert!(v["topic_id"].is_null());
        assert!(v["reply_to"].is_null());
        assert_eq!(v["options"]["@type"], "messageSendOptions");
        assert_eq!(v["options"]["sending_id"], 0);
        assert!(v["reply_markup"].is_null());
        assert_eq!(v["input_message_content"]["@type"], "inputMessageDocument");
        assert_eq!(
            v["input_message_content"]["document"]["document"]["path"],
            path.to_str().unwrap()
        );
        assert_eq!(v["input_message_content"]["caption"]["text"], "");
    }

    #[test]
    fn build_send_message_rejects_relative_or_empty_path() {
        assert!(build_send_message(1, Path::new("rel.txt"), "c", "e").is_none());
        assert!(build_send_message(1, Path::new(""), "c", "e").is_none());
    }

    // ------------------------------------------------------------- draft

    #[test]
    fn set_path_derives_name_and_requires_absolute() {
        let mut d = AttachmentDraft::new();
        d.set_path(crate::telegram::test_abs("/tmp/file.bin"));
        assert_eq!(d.display_name, "file.bin");
        assert!(d.path.is_absolute());
        // Relative path re-validates as NotAbsolute.
        d.set_path_text("rel.txt");
        assert_eq!(
            d.validation(),
            &Validation::Invalid(ValidationError::NotAbsolute)
        );
    }

    #[test]
    fn dropped_path_always_resets_display_name() {
        let mut d = AttachmentDraft::new();
        d.set_display_name("My custom".to_string());
        let p = temp_file("dropped.pdf", 3);
        d.set_dropped_path(p);
        assert_eq!(d.display_name, "dropped.pdf");
        assert!(d.is_sendable());
    }

    #[test]
    fn user_name_override_survives_path_change() {
        let mut d = AttachmentDraft::new();
        d.set_path(PathBuf::from("/tmp/a.txt"));
        d.set_display_name("Custom".to_string());
        d.set_path(PathBuf::from("/tmp/b.txt"));
        // The user override is not clobbered by a later path change.
        assert_eq!(d.display_name, "Custom");
    }

    #[test]
    fn caption_bound_and_sendability() {
        let p = temp_file("doc.txt", 5);
        let mut d = AttachmentDraft::new();
        d.set_path(p);
        assert!(d.is_sendable());
        assert!(d.caption_bounded());
        let long = "x".repeat(MAX_CAPTION_CHARS + 1);
        d.set_caption(long.clone());
        assert!(!d.caption_bounded());
        assert!(!d.is_sendable());
        d.set_caption("short".into());
        assert!(d.is_sendable());
    }

    #[test]
    fn empty_draft_is_not_sendable() {
        let d = AttachmentDraft::new();
        assert!(!d.is_sendable());
    }

    #[test]
    fn set_limits_revalidates() {
        let p = temp_file("bounded.bin", 500);
        let mut d = AttachmentDraft::new();
        d.set_path(p.clone());
        assert!(d.is_sendable());
        d.set_limits(FileLimits {
            max_bytes: 100,
            ..FileLimits::default()
        });
        assert!(!d.is_sendable());
        assert!(matches!(
            d.validation(),
            Validation::Invalid(ValidationError::TooLarge { .. })
        ));
    }

    #[test]
    fn worker_result_only_applies_when_path_matches() {
        let p = temp_file("worker.txt", 7);
        let mut d = AttachmentDraft::new();
        d.set_path(p.clone());
        // A stale worker for a different path is ignored.
        d.set_validation_result(Path::new("/other/path"), Err(ValidationError::Missing));
        assert!(d.is_sendable());
        // A matching worker result applies.
        d.set_validation_result(&p, Err(ValidationError::NotRegularFile));
        assert!(!d.is_sendable());
        assert_eq!(
            d.validation(),
            &Validation::Invalid(ValidationError::NotRegularFile)
        );
    }

    // ------------------------------------------------------------- dispatch

    #[derive(Clone)]
    struct FakeClient {
        sent: RefCell<Vec<String>>,
        next: std::sync::Arc<AtomicU64>,
    }

    impl FakeClient {
        fn new() -> Self {
            Self {
                sent: RefCell::new(Vec::new()),
                next: std::sync::Arc::new(AtomicU64::new(0)),
            }
        }
    }

    impl TgClient for FakeClient {
        fn send(&self, json: String) {
            self.sent.borrow_mut().push(json);
        }
        fn fresh_extra(&self) -> String {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            format!("fzat-{n}")
        }
        fn try_next(&self) -> Option<crate::telegram::model::TgEvent> {
            None
        }
    }

    #[test]
    fn dispatch_sends_exactly_once_and_correlates() {
        let client = FakeClient::new();
        let p = temp_file("dispatch.txt", 3);
        let mut d = AttachmentDraft::new();
        d.set_path(p);
        let outcome = dispatch(&d, 7, &client).expect("sendable draft dispatches");
        assert_eq!(outcome.chat_id, 7);
        assert_eq!(outcome.file_name, "dispatch.txt");
        assert_eq!(client.sent.borrow().len(), 1, "exactly one request");
        let v: Value = serde_json::from_str(&client.sent.borrow()[0]).unwrap();
        assert_eq!(v["@extra"], outcome.extra);
        assert_eq!(v["chat_id"], 7);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageDocument");
        assert_eq!(
            v["input_message_content"]["document"]["document"]["path"],
            d.path.display().to_string()
        );
    }

    #[test]
    fn dispatch_sends_nothing_when_not_sendable() {
        let client = FakeClient::new();
        let d = AttachmentDraft::new();
        assert!(dispatch(&d, 7, &client).is_none());
        assert!(client.sent.borrow().is_empty());
    }
}
