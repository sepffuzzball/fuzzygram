//! Bounded, correlated document-export state machine.
//!
//! This is a **standalone, display-agnostic** slice: it never writes a file, never opens
//! a native picker, and never touches the session/UI. It owns exactly **one** explicit
//! export at a time (bounded) and drives the exact TDLib revalidation/download sequence
//! for a document the user asked to save:
//!
//! 1. `getMessage` revalidates the current document's file identity.
//! 2. `getMessageProperties` revalidates `can_be_saved`; errors stop the export.
//! 3. `downloadFile` requests a bounded transfer at offset zero. Completion
//!    requires the whole expected file.
//!
//! Every reply/update is correlated either by the unique per-phase `@extra` token or, for
//! an `updateFile`, by the exact `file.id`. Completion is only ever reported when the file
//! has a **non-empty local path**, an **exact** size match, and a **true completed
//! download at offset zero** (a missing `is_downloading_completed` / `download_offset`
//! fails closed, so a partial/prefix-only file is never copied):
//! nothing is copied from a partial, mismatched, or path-less file.
//!
//! # Terminal states
//! * [`TransferOutcome::Complete`] — carry the [`CopyDispatch`] inputs.
//! * [`TransferOutcome::Ineligible`] — currently cannot be exported (fail-closed reasons).
//! * [`TransferOutcome::Error`] — hard failure (unexpected reply, size mismatch, TDLib error).
//! * [`TransferOutcome::TimedOut`] — a step never resolved within its deadline.
//!
//! The coordinator never auto-retries; the caller reacts to the outcome and lets the user
//! act again. It never downloads more than one byte past the expected length, so a
//! genuinely larger document is detected as a size mismatch rather than silently copied.
//!
//! [`messageText`]: https://core.telegram.org/tdlib

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::document::DocumentMeta;
use super::preview::{AuthEpoch, TdFile};

// Standalone deliverable: nothing in `session`/`parse` consumes it yet, so every item is
// intentionally unused until the integration lands. The `#![allow(dead_code)]` above keeps
// the build warning-free in the meantime.

/// Monotonic `@extra` prefix dedicated to this coordinator, distinct from `fz`, `fzg`,
/// `fzr`, `fzq`, `fza`, `fzpreview`, and the favorites extras.
const EXTRA_PREFIX: &str = "fzdt";

/// Default time-to-live for a single export step before it is surfaced as timed out.
const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// Default `downloadFile` priority (1-32; higher is scheduled earlier).
const DOWNLOAD_PRIORITY: i32 = 32;

/// Process-global counter so an export token is never recycled across instances.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this document-transfer coordinator.
#[must_use]
pub fn is_document_transfer_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Why a document is currently not exportable, as a fail-closed reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IneligibleReason {
    /// The expected document metadata is not transfer-valid (unknown/too-large size).
    NotTransferable,
    /// The user-selected destination path is empty.
    EmptyTargetPath,
    /// The currently selected message is not a `messageDocument`.
    NotDocument,
    /// The current message's document `file.id` differs from the expected one.
    IdentityMismatch,
    /// A fresh `getMessageProperties` reports `can_be_saved == false`.
    NotSavable,
}

/// A hard failure in the export pipeline (not a permission denial).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferError {
    /// Could not allocate a correlation token (counter overflow; practically never).
    TokenExhausted,
    /// A reply had the right token but an unexpected TDLib type.
    UnexpectedReply,
    /// The on-disk file length does not match the expected document size.
    SizeMismatch { expected: i64, actual: i64 },
    /// TDLib replied with an `error` (e.g. properties/data unavailable).
    TdLibError,
}

/// The worker-dispatch inputs for the lead-owned `document_export::copy_completed`.
///
/// This carries only derived, already-validated data: an authenticated epoch, a stable
/// export token, the exact source (completed local path) and destination, plus the
/// expected metadata used for naming/extension. The copy step does not need to re-fetch
/// anything or re-validate; it may copy `source_path` → `target_path` and use `expected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyDispatch {
    pub epoch: AuthEpoch,
    /// The export's stable correlation token (the first `@extra` allocated for it).
    pub token: String,
    pub chat_id: i64,
    pub message_id: i64,
    /// The expected document metadata (suggested name, mime, unique id, expected size).
    pub expected: DocumentMeta,
    /// The user-picked destination path (never derived from the suggestion).
    pub target_path: PathBuf,
    /// The TDLib completed local path to copy from.
    pub source_path: PathBuf,
    /// The confirmed on-disk size (equals `expected.size` for an exact-length completion).
    pub size: i64,
}

/// Outcome of driving the export one step, or of a pending step's timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferOutcome {
    /// Send this TDLib request JSON next.
    Send(String),
    /// Enough data is present: hand these inputs to the copy worker.
    Complete(CopyDispatch),
    /// The document is currently not exportable.
    Ineligible(IneligibleReason),
    /// A hard failure; no write should happen.
    Error(TransferError),
    /// A pending step never resolved within its deadline.
    TimedOut,
    /// Not ours to act on (foreign token, stale auth epoch, or still pending).
    Ignored,
}

/// The phase of the single active export, along with the `@extra` of the outstanding
/// request that must be correlated before advancing.
enum Phase {
    Message { extra: String },
    Properties { extra: String },
    Download { extra: String },
}

/// A single in-flight export.
struct ActiveExport {
    epoch: AuthEpoch,
    /// Stable token for the whole export; carries into the dispatch.
    token: String,
    chat_id: i64,
    message_id: i64,
    expected: DocumentMeta,
    target_path: PathBuf,
    /// The revalidated document `file.id` (equals `expected.file_id` after identity pass).
    file_id: i64,
    phase: Phase,
    deadline: Instant,
}

impl ActiveExport {
    fn phase_extra(&self) -> Option<&str> {
        match &self.phase {
            Phase::Message { extra } | Phase::Properties { extra } | Phase::Download { extra } => {
                Some(extra)
            }
        }
    }
}

/// Bounded state machine: at most one explicit export is in flight.
pub struct DocumentTransfer {
    active: Option<ActiveExport>,
    ttl: Duration,
}

impl DocumentTransfer {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            ttl: DEFAULT_TTL,
        }
    }

    /// Sets a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Begins an explicit export for the currently selected `(chat_id, message_id)`.
    ///
    /// Takes the expected document metadata and the user-picked destination path plus the
    /// authenticated epoch. Validates the expected metadata is transfer-valid and the
    /// target path is non-empty; otherwise it surfaces [`TransferOutcome::Ineligible`] and
    /// drops any previous export. Replaces any already-active export (bounded to one).
    /// Returns the `getMessage` JSON to send, or the terminal ineligible outcome.
    pub fn begin_export(
        &mut self,
        chat_id: i64,
        message_id: i64,
        expected: DocumentMeta,
        target_path: PathBuf,
        epoch: AuthEpoch,
        now: Instant,
    ) -> TransferOutcome {
        if !expected.transfer_valid() {
            self.active = None;
            return TransferOutcome::Ineligible(IneligibleReason::NotTransferable);
        }
        if target_path.as_os_str().is_empty() {
            self.active = None;
            return TransferOutcome::Ineligible(IneligibleReason::EmptyTargetPath);
        }
        let Some(seq) = alloc_token() else {
            self.active = None;
            return TransferOutcome::Error(TransferError::TokenExhausted);
        };
        let token = format!("{EXTRA_PREFIX}{seq}");
        let json = get_message_json(&token, chat_id, message_id);
        let file_id = expected.file_id;
        self.active = Some(ActiveExport {
            epoch,
            token: token.clone(),
            chat_id,
            message_id,
            expected,
            target_path,
            file_id,
            phase: Phase::Message { extra: token },
            deadline: now + self.ttl,
        });
        TransferOutcome::Send(json)
    }

    /// Whether exactly one export is in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.active.is_some()
    }

    /// Drops any in-flight export (caller-initiated cancel).
    pub fn cancel(&mut self) {
        self.active = None;
    }

    /// The `(chat_id, message_id)` of the active export, if any.
    #[must_use]
    pub fn active_target(&self) -> Option<(i64, i64)> {
        self.active.as_ref().map(|a| (a.chat_id, a.message_id))
    }

    /// Drops an in-flight export whose deadline passed, reporting a timeout.
    pub fn expire(&mut self, now: Instant) -> Option<TransferOutcome> {
        if self.active.as_ref().is_some_and(|a| a.deadline <= now) {
            self.active = None;
            Some(TransferOutcome::TimedOut)
        } else {
            None
        }
    }

    /// The earliest deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active.as_ref().map(|a| a.deadline)
    }

    /// Process one **tagged `fzdt` reply** that is JSON for the coordinator
    /// (`message`, `messageProperties`, or `error`). `downloadFile` replies and
    /// `updateFile` pushes are fed via [`Self::handle_download`] / [`Self::handle_file_update`].
    ///
    /// `epoch` is the session's *current* authenticated epoch; a result from a different
    /// epoch is stale and dropped. Returns the next action for the caller.
    pub fn handle(&mut self, raw: &str, epoch: AuthEpoch, now: Instant) -> TransferOutcome {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return TransferOutcome::Ignored;
        };
        let Some(active) = self.active.as_ref() else {
            return TransferOutcome::Ignored;
        };
        if active.epoch != epoch {
            self.active = None;
            return TransferOutcome::Ignored;
        }
        if active.deadline <= now {
            self.active = None;
            return TransferOutcome::TimedOut;
        }

        let ty = type_str(&v).unwrap_or("");
        if ty == "updateFile" {
            return self.handle_update_file(&v);
        }

        let Some(extra) = v.get("@extra").and_then(Value::as_str).map(str::to_owned) else {
            return TransferOutcome::Ignored;
        };
        let a = self.active.take().expect("checked active above");
        if a.phase_extra() != Some(extra.as_str()) {
            self.active = Some(a);
            return TransferOutcome::Ignored;
        }
        if ty == "error" {
            // Assumed no state changed (active already dropped).
            return TransferOutcome::Error(TransferError::TdLibError);
        }

        match &a.phase {
            Phase::Message { .. } => self.on_get_message(a, &v, now),
            Phase::Properties { .. } => {
                if ty != "messageProperties" {
                    return TransferOutcome::Error(TransferError::UnexpectedReply);
                }
                self.on_properties(a, &v, now)
            }
            Phase::Download { .. } => {
                if ty != "file" {
                    return TransferOutcome::Error(TransferError::UnexpectedReply);
                }
                let Some(file) = TdFile::from_value(&v) else {
                    return TransferOutcome::Error(TransferError::UnexpectedReply);
                };
                self.evaluate_download(a, &file, now)
            }
        }
    }

    /// Feed a correlated `downloadFile` reply (from a `TgEvent::FileReply`). Accepts only
    /// when the `@extra` matches the outstanding download phase; otherwise `Ignored`.
    pub fn handle_download(
        &mut self,
        extra: &str,
        file: &TdFile,
        epoch: AuthEpoch,
        now: Instant,
    ) -> TransferOutcome {
        let Some(active) = self.active.as_ref() else {
            return TransferOutcome::Ignored;
        };
        if active.epoch != epoch {
            self.active = None;
            return TransferOutcome::Ignored;
        }
        if active.deadline <= now {
            self.active = None;
            return TransferOutcome::TimedOut;
        }
        let matches = matches!(&active.phase, Phase::Download { extra: e } if e == extra);
        if !matches {
            return TransferOutcome::Ignored;
        }
        let file_id = active.file_id;
        let a = self.active.take().expect("phase matched above");
        if file.id as i64 != file_id {
            self.active = Some(a);
            return TransferOutcome::Ignored;
        }
        self.evaluate_download(a, file, now)
    }

    /// Feed an `updateFile` push (from a `TgEvent::FileUpdate`). Accepts only while awaiting
    /// download and only for the exact `file.id`; anything else is `Ignored`.
    pub fn handle_file_update(
        &mut self,
        file: &TdFile,
        epoch: AuthEpoch,
        now: Instant,
    ) -> TransferOutcome {
        let Some(active) = self.active.as_ref() else {
            return TransferOutcome::Ignored;
        };
        if active.epoch != epoch {
            self.active = None;
            return TransferOutcome::Ignored;
        }
        if active.deadline <= now {
            self.active = None;
            return TransferOutcome::TimedOut;
        }
        if !matches!(active.phase, Phase::Download { .. }) {
            return TransferOutcome::Ignored;
        }
        if file.id as i64 != active.file_id {
            return TransferOutcome::Ignored;
        }
        let a = self.active.take().expect("phase checked above");
        self.evaluate_download(a, file, now)
    }

    /// Step 1 of the reply: `getMessage` returned the current `message`; it must be the
    /// exact `(chat_id, message_id)` we asked for and still carry the same document
    /// identity before we ask for properties.
    fn on_get_message(&mut self, mut a: ActiveExport, v: &Value, now: Instant) -> TransferOutcome {
        if type_str(v) != Some("message") {
            return TransferOutcome::Error(TransferError::UnexpectedReply);
        }
        // Exact refreshed identity: the reply must be for the very message we requested.
        if i64_at(v, "chat_id") != Some(a.chat_id) || i64_at(v, "id") != Some(a.message_id) {
            return TransferOutcome::Error(TransferError::UnexpectedReply);
        }
        let Some(meta) = document_meta_from_message(v) else {
            return TransferOutcome::Ineligible(IneligibleReason::NotDocument);
        };
        if meta.file_id != a.expected.file_id {
            return TransferOutcome::Ineligible(IneligibleReason::IdentityMismatch);
        }
        a.file_id = meta.file_id;
        let Some(seq) = alloc_token() else {
            return TransferOutcome::Error(TransferError::TokenExhausted);
        };
        let extra = format!("{EXTRA_PREFIX}{seq}");
        let json = get_message_properties_json(&extra, a.chat_id, a.message_id);
        a.phase = Phase::Properties { extra };
        a.deadline = now + self.ttl;
        self.active = Some(a);
        TransferOutcome::Send(json)
    }

    /// Step 2 of the reply: `getMessageProperties` returned fresh properties. Only an
    /// explicit `true` is acceptable; a TDLib `error` was already routed to `Error`, never
    /// to "assume allows-save". On a positive answer we issue the bounded download.
    fn on_properties(&mut self, mut a: ActiveExport, v: &Value, now: Instant) -> TransferOutcome {
        if !bool_field(v, "can_be_saved").unwrap_or(false) {
            return TransferOutcome::Ineligible(IneligibleReason::NotSavable);
        }
        let Some(seq) = alloc_token() else {
            return TransferOutcome::Error(TransferError::TokenExhausted);
        };
        let extra = format!("{EXTRA_PREFIX}{seq}");
        let json = download_file_json(&extra, a.file_id as i32, a.expected.size);
        a.phase = Phase::Download { extra };
        a.deadline = now + self.ttl;
        self.active = Some(a);
        TransferOutcome::Send(json)
    }

    /// Handle an `updateFile` push: only relevant while awaiting download and only for the
    /// exact `file.id`. Anything else is ignored.
    fn handle_update_file(&mut self, v: &Value) -> TransferOutcome {
        let Some(active) = self.active.as_ref() else {
            return TransferOutcome::Ignored;
        };
        if !matches!(active.phase, Phase::Download { .. }) {
            return TransferOutcome::Ignored;
        }
        let Some(file) = TdFile::from_update_value(v) else {
            return TransferOutcome::Ignored;
        };
        if file.id as i64 != active.file_id {
            return TransferOutcome::Ignored;
        }
        let a = self.active.take().expect("checked above");
        self.evaluate_download(a, &file, Instant::now())
    }

    /// Evaluate a download `file` state. Completion is **strict**: only a non-empty local
    /// path, an **exact** size match, and a **true completed download at offset zero**
    /// count as complete. A missing `is_downloading_completed` / `download_offset` (`-1`)
    /// fails closed — the transfer keeps waiting (and eventually times out) rather than
    /// falsely copying a partial file. A size mismatch with the full prefix is surfaced as
    /// a hard [`TransferError`] instead of a silent copy.
    fn evaluate_download(
        &mut self,
        a: ActiveExport,
        file: &TdFile,
        now: Instant,
    ) -> TransferOutcome {
        if a.deadline <= now {
            return TransferOutcome::TimedOut;
        }
        // Exact refreshed identity: the returned file must be the revalidated file.
        if file.id as i64 != a.file_id {
            self.active = Some(a);
            return TransferOutcome::Ignored;
        }
        let expected_len = a.expected.size;
        let path_ok = file.local_path.as_ref().is_some_and(|p| !p.is_empty());
        if !path_ok {
            self.active = Some(a);
            return TransferOutcome::Ignored;
        }
        if file.size != expected_len {
            // We asked for exactly expected_len + 1. If the file is done (or we already hold
            // the full prefix) but its true length differs, the metadata is stale — a hard
            // error, not a silent copy of a wrong/partial file.
            if (file.download_completed && file.download_offset == 0)
                || file.downloaded_prefix_size >= expected_len
            {
                return TransferOutcome::Error(TransferError::SizeMismatch {
                    expected: expected_len,
                    actual: file.size,
                });
            }
            self.active = Some(a);
            return TransferOutcome::Ignored;
        }
        // Exact length matches; only a genuinely completed download at offset 0 is usable.
        let complete = file.download_completed && file.download_offset == 0;
        if complete {
            let dispatch = CopyDispatch {
                epoch: a.epoch,
                token: a.token,
                chat_id: a.chat_id,
                message_id: a.message_id,
                expected: a.expected,
                target_path: a.target_path,
                source_path: PathBuf::from(file.local_path.clone().expect("path checked")),
                size: file.size,
            };
            return TransferOutcome::Complete(dispatch);
        }
        self.active = Some(a);
        TransferOutcome::Ignored
    }
}

impl Default for DocumentTransfer {
    fn default() -> Self {
        Self::new()
    }
}

/// Extract the `DocumentMeta` from a `getMessage` `message` reply (must be a
/// `messageDocument`). Mirrors `document::parse_document_from_content` but does not gate on
/// the message's own signals — identity revalidation is handled here.
fn document_meta_from_message(message: &Value) -> Option<DocumentMeta> {
    if type_str(message) != Some("message") {
        return None;
    }
    let content = message.get("content")?;
    if type_str(content) != Some("messageDocument") {
        return None;
    }
    DocumentMeta::parse(content.get("document")?)
}

fn get_message_json(extra: &str, chat_id: i64, message_id: i64) -> String {
    json!({
        "@type": "getMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
    })
    .to_string()
}

fn get_message_properties_json(extra: &str, chat_id: i64, message_id: i64) -> String {
    json!({
        "@type": "getMessageProperties",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
    })
    .to_string()
}

fn download_file_json(extra: &str, file_id: i32, expected_len: i64) -> String {
    json!({
        "@type": "downloadFile",
        "@extra": extra,
        "file_id": file_id,
        "priority": DOWNLOAD_PRIORITY,
        "offset": 0,
        "limit": expected_len + 1,
        "synchronous": false,
    })
    .to_string()
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    v.get(key)?.as_i64()
}

fn bool_field(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(file_id: i64, size: i64) -> DocumentMeta {
        DocumentMeta {
            file_id,
            size,
            file_name: "r.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            suggested_name: "r.pdf".to_string(),
            unique_id: Some("uid".to_string()),
        }
    }

    const CHAT: i64 = 5;
    const MSG: i64 = 100;
    const EPOCH: u64 = 7;

    fn start(c: &mut DocumentTransfer, now: Instant) -> String {
        match c.begin_export(
            CHAT,
            MSG,
            meta(9, 10),
            PathBuf::from("/tmp/out.pdf"),
            AuthEpoch(EPOCH),
            now,
        ) {
            TransferOutcome::Send(json) => json,
            other => panic!("expected getMessage send, got {other:?}"),
        }
    }

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// A `getMessage` `message` reply carrying the correlated `@extra`.
    fn message_reply(extra: &str, file_id: i64, size: i64) -> String {
        json!({
            "@type": "message", "@extra": extra, "id": MSG, "chat_id": CHAT,
            "content": {
                "@type": "messageDocument",
                "document": {
                    "@type": "document",
                    "file_name": "r.pdf",
                    "mime_type": "application/pdf",
                    "document": {"@type": "file", "id": file_id, "size": size},
                },
            },
        })
        .to_string()
    }

    fn properties_reply(can: bool, extra: &str) -> String {
        json!({"@type":"messageProperties","@extra":extra,"can_be_saved":can}).to_string()
    }

    fn file_reply(extra: &str, id: i32, size: i64, path: &str, done: bool) -> String {
        json!({
            "@type": "file", "@extra": extra, "id": id, "size": size,
            "local": {
                "@type": "localFile", "path": path,
                "is_downloading_completed": done,
                "downloaded_prefix_size": if done { size } else { 0 },
                "download_offset": 0,
            },
        })
        .to_string()
    }

    /// Drive `(chat, msg, file 9, size 10)` to the `getMessageProperties` step and return
    /// that step's request JSON.
    fn advance_to_properties(c: &mut DocumentTransfer, now: Instant) -> String {
        let start_extra = extra_of(&start(c, now));
        let out = c.handle(&message_reply(&start_extra, 9, 10), AuthEpoch(EPOCH), now);
        send_of(&out)
    }

    /// Drive to the `downloadFile` step and return that request JSON.
    fn advance_to_download(c: &mut DocumentTransfer, now: Instant) -> String {
        let props = advance_to_properties(c, now);
        let props_extra = extra_of(&props);
        let out = c.handle(&properties_reply(true, &props_extra), AuthEpoch(EPOCH), now);
        send_of(&out)
    }

    fn send_of(out: &TransferOutcome) -> String {
        match out {
            TransferOutcome::Send(json) => json.clone(),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn is_document_transfer_extra_prefix() {
        assert!(is_document_transfer_extra("fzdt0"));
        assert!(is_document_transfer_extra("fzdt123"));
        assert!(!is_document_transfer_extra("fz0"));
        assert!(!is_document_transfer_extra("fzpreview:0:1"));
        assert!(!is_document_transfer_extra(""));
    }

    #[test]
    fn begin_export_sends_get_message_and_marks_busy() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let json = start(&mut c, now);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getMessage");
        assert_eq!(v["chat_id"], CHAT);
        assert_eq!(v["message_id"], MSG);
        assert!(is_document_transfer_extra(v["@extra"].as_str().unwrap()));
        assert!(c.is_busy());
        assert_eq!(c.active_target(), Some((CHAT, MSG)));
    }

    #[test]
    fn begin_rejects_non_transferable_and_empty_target() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();

        // Unknown/zero size is not export-valid.
        let out = c.begin_export(
            CHAT,
            MSG,
            meta(9, 0),
            PathBuf::from("/x.pdf"),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::NotTransferable)
        );
        assert!(!c.is_busy());

        let out = c.begin_export(
            CHAT,
            MSG,
            meta(9, 10),
            PathBuf::from(""),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::EmptyTargetPath)
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn get_message_revalidation_moves_to_properties() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let props = advance_to_properties(&mut c, now);
        let v: Value = serde_json::from_str(&props).unwrap();
        assert_eq!(v["@type"], "getMessageProperties");
        assert_eq!(v["chat_id"], CHAT);
        assert_eq!(v["message_id"], MSG);
        assert!(c.is_busy());
    }

    #[test]
    fn identity_mismatch_is_ineligible() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let start_extra = extra_of(&start(&mut c, now));
        let out = c.handle(&message_reply(&start_extra, 99, 10), AuthEpoch(EPOCH), now);
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::IdentityMismatch)
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn non_document_message_is_ineligible() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let start_extra = extra_of(&start(&mut c, now));
        let out = c.handle(
            &json!({"@type":"message","@extra":start_extra,"id":MSG,"chat_id":CHAT,
                    "content":{"@type":"messageText"}})
            .to_string(),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::NotDocument)
        );
    }

    #[test]
    fn properties_false_is_ineligible_but_error_is_not_deny() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let props = advance_to_properties(&mut c, now);
        let props_extra = extra_of(&props);

        // Explicit false → ineligible, never a hard error.
        let out = c.handle(
            &properties_reply(false, &props_extra),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::NotSavable)
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn properties_error_is_hard_error_not_deny() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let props = advance_to_properties(&mut c, now);
        let props_extra = extra_of(&props);

        // A TDLib `error` while fetching properties is a hard error, not "assume allows-save".
        let out = c.handle(
            &json!({"@type":"error","@extra":props_extra,"code":400,"message":"unavailable"})
                .to_string(),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(out, TransferOutcome::Error(TransferError::TdLibError));
        assert!(!c.is_busy());
    }

    #[test]
    fn properties_true_sends_bounded_download() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let dl = advance_to_download(&mut c, now);
        let v: Value = serde_json::from_str(&dl).unwrap();
        assert_eq!(v["@type"], "downloadFile");
        assert_eq!(v["file_id"], 9);
        assert_eq!(v["offset"], 0);
        // The +1 sentinel: only an exact-length file can complete.
        assert_eq!(v["limit"], 11);
        assert_eq!(v["synchronous"], false);
    }

    #[test]
    fn complete_requires_exact_size_nonempty_path_and_done() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let token = extra_of(&start(&mut c, now));
        let props = send_of(&c.handle(&message_reply(&token, 9, 10), AuthEpoch(EPOCH), now));
        let props_extra = extra_of(&props);
        let dl = send_of(&c.handle(&properties_reply(true, &props_extra), AuthEpoch(EPOCH), now));
        let dl_extra = extra_of(&dl);
        let out = c.handle(
            &file_reply(&dl_extra, 9, 10, "/tmp/a/ok.pdf", true),
            AuthEpoch(EPOCH),
            now,
        );
        match out {
            TransferOutcome::Complete(d) => {
                assert_eq!(d.epoch, AuthEpoch(EPOCH));
                assert_eq!(d.token, token);
                assert_eq!(d.chat_id, CHAT);
                assert_eq!(d.message_id, MSG);
                assert_eq!(d.expected.file_id, 9);
                assert_eq!(d.size, 10);
                assert_eq!(d.source_path, PathBuf::from("/tmp/a/ok.pdf"));
                assert_eq!(d.target_path, PathBuf::from("/tmp/out.pdf"));
            }
            other => panic!("expected Complete, got {other:?}"),
        }
        assert!(!c.is_busy());
    }

    #[test]
    fn size_mismatch_is_error_and_pending_is_ignored() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let dl = advance_to_download(&mut c, now);
        let dl_extra = extra_of(&dl);

        // Partial (not done, size already differs) is still waiting.
        let pending = json!({
            "@type": "file", "@extra": dl_extra, "id": 9, "size": 200,
            "local": {"@type": "localFile", "path": "/tmp/a", "is_downloading_completed": false,
                      "downloaded_prefix_size": 3, "download_offset": 0},
        });
        let out = c.handle(&pending.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(out, TransferOutcome::Ignored);
        assert!(c.is_busy());

        // Full prefix but length still differs → hard size mismatch.
        let mism = json!({
            "@type": "file", "@extra": dl_extra, "id": 9, "size": 200,
            "local": {"@type": "localFile", "path": "/tmp/a", "is_downloading_completed": false,
                      "downloaded_prefix_size": 11, "download_offset": 0},
        });
        let out = c.handle(&mism.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(
            out,
            TransferOutcome::Error(TransferError::SizeMismatch {
                expected: 10,
                actual: 200
            })
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn stale_epoch_and_foreign_token_are_ignored() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let start_extra = extra_of(&start(&mut c, now));
        let out = c.handle(&message_reply(&start_extra, 9, 10), AuthEpoch(99), now);
        assert_eq!(out, TransferOutcome::Ignored);
        assert!(!c.is_busy(), "stale auth must drop the active export");

        // A fresh export ignores a foreign token but keeps waiting.
        start(&mut c, now);
        let out = c.handle(
            &json!({"@type":"file","@extra":"fzdt99999","id":9,"size":10,"local":{
                "@type":"localFile","path":"/x","is_downloading_completed":true,
                "downloaded_prefix_size":10,"download_offset":0}})
            .to_string(),
            AuthEpoch(EPOCH),
            now,
        );
        assert_eq!(out, TransferOutcome::Ignored);
        assert!(c.is_busy());
    }

    #[test]
    fn expire_reports_timeout_after_deadline() {
        let mut c = DocumentTransfer::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        start(&mut c, now);
        assert_eq!(c.next_deadline(), Some(now + Duration::from_secs(1)));
        let late = now + Duration::from_secs(2);
        assert_eq!(c.expire(late), Some(TransferOutcome::TimedOut));
        assert!(!c.is_busy());
        assert_eq!(c.expire(late), None);
    }

    #[test]
    fn update_file_completes_on_exact_identity_only() {
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let _dl = advance_to_download(&mut c, now);

        let foreign = json!({"@type":"updateFile","file":{"@type":"file","id":77,"size":10,
            "local":{"@type":"localFile","path":"/x","is_downloading_completed":true,
            "downloaded_prefix_size":10,"download_offset":0}}});
        let out = c.handle(&foreign.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(out, TransferOutcome::Ignored);

        let matching = foreign.to_string().replace("\"id\":77", "\"id\":9");
        let out = c.handle(&matching, AuthEpoch(EPOCH), now);
        match out {
            TransferOutcome::Complete(d) => assert_eq!(d.source_path, PathBuf::from("/x")),
            other => panic!("expected Complete from updateFile, got {other:?}"),
        }
    }

    #[test]
    fn prefix_only_does_not_complete() {
        // A file with the full prefix but not yet truly complete at offset 0 must NOT
        // complete — it keeps waiting for the real `is_downloading_completed`.
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let dl = advance_to_download(&mut c, now);
        let dl_extra = extra_of(&dl);
        let partial = json!({
            "@type": "file", "@extra": dl_extra, "id": 9, "size": 10,
            "local": {"@type": "localFile", "path": "/tmp/a", "is_downloading_completed": false,
                      "downloaded_prefix_size": 10, "download_offset": 0},
        });
        let out = c.handle(&partial.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(out, TransferOutcome::Ignored);
        assert!(c.is_busy(), "a prefix-only download must not complete");
    }

    #[test]
    fn missing_download_offset_fails_closed() {
        // No `download_offset` field → `-1` → not complete even if `is_downloading_completed`
        // is true. Fail closed rather than copying from an ambiguous offset.
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let dl = advance_to_download(&mut c, now);
        let dl_extra = extra_of(&dl);
        let no_offset = json!({
            "@type": "file", "@extra": dl_extra, "id": 9, "size": 10,
            "local": {"@type": "localFile", "path": "/tmp/a", "is_downloading_completed": true,
                      "downloaded_prefix_size": 10},
        });
        let out = c.handle(&no_offset.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(out, TransferOutcome::Ignored);
        assert!(c.is_busy(), "a missing offset must fail closed");
    }

    #[test]
    fn chat_message_mismatch_is_error() {
        // The getMessage reply must be for the exact `(chat_id, message_id)`; a reply for a
        // different message is a hard error, never acted on.
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let start_extra = extra_of(&start(&mut c, now));
        let msg = json!({
            "@type": "message", "@extra": start_extra, "id": MSG + 1, "chat_id": CHAT,
            "content": {
                "@type": "messageDocument",
                "document": {"@type": "document", "file_name": "r.pdf",
                             "mime_type": "application/pdf",
                             "document": {"@type": "file", "id": 9, "size": 10}},
            },
        });
        let out = c.handle(&msg.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(out, TransferOutcome::Error(TransferError::UnexpectedReply));
        assert!(!c.is_busy());
    }

    #[test]
    fn properties_missing_can_be_saved_fails_closed() {
        // A `messageProperties` reply without `can_be_saved` must NOT be assumed
        // allows-save (fail closed to NotSavable, no download).
        let mut c = DocumentTransfer::new();
        let now = Instant::now();
        let props = advance_to_properties(&mut c, now);
        let props_extra = extra_of(&props);
        let missing = json!({"@type": "messageProperties", "@extra": props_extra});
        let out = c.handle(&missing.to_string(), AuthEpoch(EPOCH), now);
        assert_eq!(
            out,
            TransferOutcome::Ineligible(IneligibleReason::NotSavable)
        );
        assert!(!c.is_busy());
    }
}
