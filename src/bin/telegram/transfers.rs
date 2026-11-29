//! Outgoing upload progress tracking (bounded, correlated to TDLib updates).
//!
//! This is a self-contained, headless slice for the **upload-transfer lane**: it links pending
//! outgoing messages (`chat_id`, `message_id`, content file id) to `updateFile` progress
//! (`remote.uploaded_size` / `file.expected_size`), aggregates album progress by
//! `media_album_id`, exposes Uploading/Failed/Done states, and issues the `resendMessages` /
//! `deleteMessages` commands for retry / cancel.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation** — every state change is driven only by a TDLib update or reply.
//!   The controller never pretends a byte was uploaded or a message succeeded before TDLib says so.
//! * **Exact correlation** — `updateFile` matches by `file.id`; send-failure/success matches by
//!   message id with an `old_message_id` remap; delete/retry commands are tagged `fzup` and their
//!   acks are correlated by `@extra`.
//! * **Bounded** — at most [`TransfersConfig::max_entries`] tracked messages (default 64), with
//!   least-recently-used eviction. State is cleared on auth/epoch change.
//! * **Terminal states stick** — once a message is Done or Failed, a late `updateFile` never
//!   regresses it.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! remoteFile id:string unique_id:string is_uploading_active:Bool is_uploading_completed:Bool
//!     uploaded_size:int53 = RemoteFile;                                            // :338
//! file id:int32 size:int53 expected_size:int53 local:localFile remote:remoteFile = File; // :346
//! updateFile file:file = Update;                                                  // :12077
//! updateMessageSendFailed message:message old_message_id:int53 error:error = Update; // :11685
//! updateMessageSendSucceeded message:message old_message_id:int53 = Update;       // :11679
//! updateDeleteMessages chat_id:int53 message_ids:vector<int53> is_permanent:Bool from_cache:Bool = Update; // :12003
//! resendMessages chat_id:int53 message_ids:vector<int53> quote:inputTextQuote
//!     paid_message_star_count:int53 = Messages;                                   // :13852
//! deleteMessages chat_id:int53 message_ids:vector<int53> revoke:Bool = Ok;        // :13883
//! message ... media_album_id:int64 ... = Message;                                // :3970
//! ```
//!
//! The lead registers `pub mod transfers;` and wires this controller; it keeps no other state.
//! The session must forward the **raw** `updateFile` / `updateMessageSendFailed` /
//! `updateMessageSendSucceeded` / `updateDeleteMessages` payloads (the parsed `TgEvent` types do
//! not carry the nested file/old-id fields this module needs) via [`Transfers::on_update`], and
//! any `fzup`-tagged reply via [`Transfers::on_reply`].

use serde_json::{Value, json};

use super::lru_map::LruMap;

// ---------------------------------------------------------------------- tag

/// Prefix for every `@extra` token this module generates. The lead routes raw replies whose
/// `@extra` begins with this prefix to [`Transfers::on_reply`].
pub const TOKEN_PREFIX: &str = "fzup";

/// Whether `extra` is one of this module's own `fzup` correlation tags.
pub fn is_transfer_extra(extra: &str) -> bool {
    extra
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Default number of tracked messages (LRU-bound).
pub const DEFAULT_MAX_TRACKED: usize = 64;

/// Configuration for the controller.
#[derive(Debug, Clone, Copy)]
pub struct TransfersConfig {
    /// Maximum number of concurrently tracked messages.
    pub max_entries: usize,
}

impl Default for TransfersConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_TRACKED,
        }
    }
}

// -------------------------------------------------------------------- state

/// The tracked state of one outgoing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadState {
    /// The file is being uploaded (or the message is awaiting delivery).
    Uploading,
    /// The message failed to send.
    Failed { error: String },
    /// The upload finished (or the message was confirmed sent).
    Done { message_id: i64 },
}

/// A snapshot of one tracked message's upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadInfo {
    pub chat_id: i64,
    pub message_id: i64,
    pub album_id: Option<i64>,
    pub state: UploadState,
    pub uploaded: u64,
    pub expected: u64,
}

/// Aggregate progress for a media album (grouped by `media_album_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumProgress {
    pub chat_id: i64,
    pub album_id: i64,
    pub uploaded: u64,
    pub expected: u64,
    /// True only when every member is Done.
    pub done: bool,
    /// The first member error, if any member Failed.
    pub failed: Option<String>,
}

/// The outcome of requesting a cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The lead should confirm with the user; only [`Transfers::confirm_cancel`] emits a delete.
    NeedsConfirmation { chat_id: i64, message_ids: Vec<i64> },
    /// There was nothing to cancel (empty id list).
    Nothing,
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim (`resendMessages` / `deleteMessages`).
    Send(String),
}

/// A tracked outgoing message.
#[derive(Debug, Clone)]
struct Tracked {
    chat_id: i64,
    message_id: i64,
    file_id: i64,
    album_id: Option<i64>,
    uploaded: u64,
    expected: u64,
    state: UploadState,
}

/// A pending cancel awaiting confirmation, then deleting on `ok` ack.
struct CancelRequest {
    token: Option<String>,
    chat_id: i64,
    message_ids: Vec<i64>,
}

/// Bounded outgoing-upload tracking controller. The lead advances auth via
/// [`set_auth_ready`](Transfers::set_auth_ready)/[`set_auth_not_ready`](Transfers::set_auth_not_ready),
/// registers pending sends via [`track_send`](Transfers::track_send), feeds raw updates via
/// [`on_update`](Transfers::on_update) and raw replies via [`on_reply`](Transfers::on_reply), and
/// issues retry/cancel via [`retry`](Transfers::retry) / [`cancel`](Transfers::cancel) /
/// [`confirm_cancel`](Transfers::confirm_cancel).
pub struct Transfers {
    entries: LruMap<i64, Tracked>,
    pending_cancel: Option<CancelRequest>,
    next_token: u64,
}

impl Default for Transfers {
    fn default() -> Self {
        Self::new(TransfersConfig::default())
    }
}

impl Transfers {
    /// Build a tracking controller.
    pub fn new(cfg: TransfersConfig) -> Self {
        Self {
            entries: LruMap::new(cfg.max_entries),
            pending_cancel: None,
            next_token: 0,
        }
    }

    /// Number of tracked messages.
    #[cfg_attr(not(test), allow(dead_code))] // public accessor; exercised by unit tests.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is tracked.
    #[cfg_attr(not(test), allow(dead_code))] // used by the session auth-reset test; public accessor.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    // ---------------------------------------------------------- auth lifecycle

    /// Mark auth as not ready: drop every tracked entry and any pending cancel.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.entries.clear();
        self.pending_cancel = None;
        Vec::new()
    }

    /// Mark auth as ready: drop every tracked entry and any pending cancel (fresh epoch).
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.entries.clear();
        self.pending_cancel = None;
        Vec::new()
    }

    // ---------------------------------------------------------------- tracking

    /// Link a pending outgoing message to its content file id so `updateFile` progress can be
    /// matched. `expected_hint` (from the message content, 0 if unknown) seeds the denominator until
    /// an `updateFile` provides `expected_size`. `album_id` is `Some` when the message belongs to a
    /// media album; the lead should pass `message.media_album_id` when it is non-zero.
    pub fn track_send(
        &mut self,
        chat_id: i64,
        message_id: i64,
        file_id: i64,
        album_id: Option<i64>,
        expected_hint: u64,
    ) -> Vec<Command> {
        if let Some(existing) = self.entries.get_mut(&message_id) {
            existing.chat_id = chat_id;
            existing.file_id = file_id;
            existing.album_id = album_id;
            if existing.expected == 0 && expected_hint > 0 {
                existing.expected = expected_hint;
            }
            return Vec::new();
        }
        let entry = Tracked {
            chat_id,
            message_id,
            file_id,
            album_id,
            uploaded: 0,
            expected: expected_hint,
            state: UploadState::Uploading,
        };
        let _ = self.entries.insert(message_id, entry);
        Vec::new()
    }

    /// Snapshot of one tracked message's upload state and progress, if tracked.
    pub fn upload(&mut self, message_id: i64) -> Option<UploadInfo> {
        self.entries.get(&message_id).map(|e| UploadInfo {
            chat_id: e.chat_id,
            message_id: e.message_id,
            album_id: e.album_id,
            state: e.state.clone(),
            uploaded: e.uploaded,
            expected: e.expected,
        })
    }

    /// Aggregate progress for a media album, or `None` when no member is tracked.
    pub fn album_progress(&self, album_id: i64) -> Option<AlbumProgress> {
        let mut chat_id = None;
        let mut uploaded = 0u64;
        let mut expected = 0u64;
        let mut done = true;
        let mut failed = None;
        for (_, e) in self.entries.iter() {
            if e.album_id != Some(album_id) {
                continue;
            }
            chat_id = Some(e.chat_id);
            uploaded += e.uploaded;
            expected += e.expected;
            match &e.state {
                UploadState::Done { .. } => {}
                UploadState::Uploading => done = false,
                UploadState::Failed { error } => {
                    done = false;
                    if failed.is_none() {
                        failed = Some(error.clone());
                    }
                }
            }
        }
        let chat_id = chat_id?;
        Some(AlbumProgress {
            chat_id,
            album_id,
            uploaded,
            expected,
            done,
            failed,
        })
    }

    // ------------------------------------------------------------------ updates

    /// Feed a raw TDLib update (`updateFile`, `updateMessageSendFailed`,
    /// `updateMessageSendSucceeded`, `updateDeleteMessages`). Only those four are consumed.
    pub fn on_update(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        match type_str(&v) {
            Some("updateFile") => self.on_update_file(&v),
            Some("updateMessageSendFailed") => self.on_send_failed(&v),
            Some("updateMessageSendSucceeded") => self.on_send_succeeded(&v),
            Some("updateDeleteMessages") => self.on_delete_messages(&v),
            _ => Vec::new(),
        }
    }

    /// Feed a raw TDLib reply tagged `fzup` (a `deleteMessages` `ok` ack). Used to drop the entries
    /// that were cancelled once deletion is acknowledged by the server.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_transfer_extra(extra) {
            return Vec::new();
        }
        let Some(req) = self.pending_cancel.take() else {
            return Vec::new();
        };
        if req.token.as_deref() == Some(extra) {
            if type_str(&v) == Some("ok") {
                for id in &req.message_ids {
                    self.entries.remove(id);
                }
            }
        } else {
            self.pending_cancel = Some(req);
        }
        Vec::new()
    }

    fn on_update_file(&mut self, v: &Value) -> Vec<Command> {
        let Some(file) = v.get("file") else {
            return Vec::new();
        };
        let Some(id) = file.get("id").and_then(Value::as_i64) else {
            return Vec::new();
        };
        let remote = file.get("remote");
        let uploaded = remote
            .and_then(|r| r.get("uploaded_size"))
            .and_then(Value::as_i64)
            .map(|n| n.max(0) as u64)
            .unwrap_or(0);
        let expected = file
            .get("expected_size")
            .and_then(Value::as_i64)
            .map(|n| n.max(0) as u64)
            .unwrap_or(0);
        let completed = remote
            .and_then(|r| r.get("is_uploading_completed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(key) = self.find_message_id_by_file(id) else {
            return Vec::new();
        };
        let Some(entry) = self.entries.get_mut(&key) else {
            return Vec::new();
        };
        if entry.expected == 0 && expected > 0 {
            entry.expected = expected;
        }
        if completed {
            let message_id = entry.message_id;
            entry.uploaded = if entry.expected > 0 {
                entry.expected
            } else {
                uploaded
            };
            if !matches!(entry.state, UploadState::Failed { .. }) {
                entry.state = UploadState::Done { message_id };
            }
        } else if !matches!(
            entry.state,
            UploadState::Done { .. } | UploadState::Failed { .. }
        ) {
            entry.uploaded = uploaded;
            if expected > 0 {
                entry.expected = expected;
            }
            entry.state = UploadState::Uploading;
        }
        Vec::new()
    }

    fn on_send_failed(&mut self, v: &Value) -> Vec<Command> {
        let Some(message) = v.get("message") else {
            return Vec::new();
        };
        let Some(new_id) = message.get("id").and_then(Value::as_i64) else {
            return Vec::new();
        };
        let old_id = v.get("old_message_id").and_then(Value::as_i64).unwrap_or(0);
        let error = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "send failed".to_string());
        self.remap_and_set(old_id, new_id, UploadState::Failed { error });
        Vec::new()
    }

    fn on_send_succeeded(&mut self, v: &Value) -> Vec<Command> {
        let Some(message) = v.get("message") else {
            return Vec::new();
        };
        let Some(new_id) = message.get("id").and_then(Value::as_i64) else {
            return Vec::new();
        };
        let old_id = v.get("old_message_id").and_then(Value::as_i64).unwrap_or(0);
        self.remap_and_set(old_id, new_id, UploadState::Done { message_id: new_id });
        Vec::new()
    }

    fn on_delete_messages(&mut self, v: &Value) -> Vec<Command> {
        let Some(chat_id) = v.get("chat_id").and_then(Value::as_i64) else {
            return Vec::new();
        };
        let Some(ids) = v.get("message_ids").and_then(Value::as_array) else {
            return Vec::new();
        };
        for id in ids {
            let Some(id) = id.as_i64() else {
                continue;
            };
            if self.entries.get(&id).is_some_and(|e| e.chat_id == chat_id) {
                self.entries.remove(&id);
            }
        }
        Vec::new()
    }

    /// Remap an entry keyed by `old_id` to `new_id` and set its state. Falls back to a direct
    /// update of the entry keyed by `new_id` (e.g. a message the lead re-tracked under the new id).
    fn remap_and_set(&mut self, old_id: i64, new_id: i64, state: UploadState) {
        if old_id != 0
            && let Some(mut entry) = self.entries.remove(&old_id)
        {
            entry.message_id = new_id;
            entry.state = state;
            let _ = self.entries.insert(new_id, entry);
        } else if let Some(entry) = self.entries.get_mut(&new_id) {
            entry.state = state;
        }
    }

    fn find_message_id_by_file(&self, file_id: i64) -> Option<i64> {
        self.entries
            .iter()
            .find(|(_, e)| e.file_id == file_id)
            .map(|(key, _)| *key)
    }

    // ---------------------------------------------------------------- retry / cancel

    /// Retry every failed message in `chat_id` by issuing a `resendMessages` command. The affected
    /// entries are reset to `Uploading` (real intent) so a re-upload drives progress again.
    pub fn retry(&mut self, chat_id: i64) -> Vec<Command> {
        let keys: Vec<i64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.chat_id == chat_id && matches!(e.state, UploadState::Failed { .. }))
            .map(|(key, _)| *key)
            .collect();
        if keys.is_empty() {
            return Vec::new();
        }
        for key in &keys {
            if let Some(entry) = self.entries.get_mut(key) {
                entry.state = UploadState::Uploading;
                entry.uploaded = 0;
            }
        }
        let token = self.fresh_token();
        let json = json!({
            "@type": "resendMessages",
            "@extra": token,
            "chat_id": chat_id,
            "message_ids": keys,
            "quote": null,
            "paid_message_star_count": 0,
        })
        .to_string();
        vec![Command::Send(json)]
    }

    /// Request a cancel of `message_ids` in `chat_id`. Returns a confirmation-needed state; only
    /// [`confirm_cancel`](Self::confirm_cancel) emits the `deleteMessages` (revoke=true).
    pub fn cancel(&mut self, chat_id: i64, message_ids: Vec<i64>) -> CancelOutcome {
        if message_ids.is_empty() {
            return CancelOutcome::Nothing;
        }
        self.pending_cancel = Some(CancelRequest {
            token: None,
            chat_id,
            message_ids: message_ids.clone(),
        });
        CancelOutcome::NeedsConfirmation {
            chat_id,
            message_ids,
        }
    }

    /// Confirm a pending cancel and emit the `deleteMessages` (revoke=true) request. No-op when no
    /// cancel is pending. The entries are only dropped when the `ok` ack is routed via `on_reply`.
    pub fn confirm_cancel(&mut self) -> Vec<Command> {
        let Some(req) = self.pending_cancel.as_mut() else {
            return Vec::new();
        };
        // Generate the token inline (disjoint field borrow) rather than via a `&self` method, so the
        // borrow checker does not see a second whole-`self` borrow while `req` is held.
        let token = format!("{TOKEN_PREFIX}{}", self.next_token);
        self.next_token += 1;
        let json = json!({
            "@type": "deleteMessages",
            "@extra": token,
            "chat_id": req.chat_id,
            "message_ids": req.message_ids,
            "revoke": true,
        })
        .to_string();
        req.token = Some(token);
        vec![Command::Send(json)]
    }

    /// Drop a pending cancel without deleting. Returns whether something was pending.
    pub fn cancel_pending(&mut self) -> bool {
        if self.pending_cancel.is_some() {
            self.pending_cancel = None;
            true
        } else {
            false
        }
    }

    /// Whether a cancel is awaiting confirmation.
    pub fn is_cancel_pending(&self) -> bool {
        self.pending_cancel.is_some()
    }

    /// The `(chat_id, message_ids)` of a pending cancel, if any.
    pub fn pending_cancel(&self) -> Option<(i64, &[i64])> {
        self.pending_cancel
            .as_ref()
            .map(|req| (req.chat_id, req.message_ids.as_slice()))
    }

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{}", self.next_token);
        self.next_token += 1;
        token
    }
}

// ------------------------------------------------------------------ helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type").and_then(Value::as_str)
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> Transfers {
        Transfers::new(TransfersConfig { max_entries: 64 })
    }

    fn update_file(file_id: i64, uploaded: i64, expected: i64, completed: bool) -> String {
        json!({
            "@type": "updateFile",
            "file": {
                "@type": "file",
                "id": file_id,
                "size": expected,
                "expected_size": expected,
                "remote": {
                    "@type": "remoteFile",
                    "id": format!("r{file_id}"),
                    "unique_id": format!("u{file_id}"),
                    "is_uploading_active": !completed,
                    "is_uploading_completed": completed,
                    "uploaded_size": uploaded,
                },
            },
        })
        .to_string()
    }

    #[test]
    fn tag_prefix_is_distinct() {
        assert!(is_transfer_extra("fzup0"));
        assert!(is_transfer_extra("fzup123"));
        assert!(!is_transfer_extra("fzup"));
        assert!(!is_transfer_extra("fzup1a"));
        assert!(!is_transfer_extra("fzcm0"));
        assert!(!is_transfer_extra(""));
    }

    #[test]
    fn track_send_then_update_file_progress() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let u = t.upload(100).unwrap();
        assert_eq!(u.state, UploadState::Uploading);
        assert_eq!(u.expected, 1000);

        let update = update_file(7, 400, 1000, false);
        let cmds = t.on_update(&update);
        assert!(cmds.is_empty());
        let u = t.upload(100).unwrap();
        assert_eq!(u.uploaded, 400);
        assert_eq!(u.expected, 1000);
        assert_eq!(u.state, UploadState::Uploading);

        let done = update_file(7, 1000, 1000, true);
        t.on_update(&done);
        let u = t.upload(100).unwrap();
        assert_eq!(u.state, UploadState::Done { message_id: 100 });
        assert_eq!(u.uploaded, 1000);
    }

    #[test]
    fn update_file_for_unknown_id_is_ignored() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let cmds = t.on_update(&update_file(999, 10, 1000, false));
        assert!(cmds.is_empty());
        assert_eq!(t.upload(100).unwrap().uploaded, 0);
    }

    #[test]
    fn send_failed_remaps_old_id_and_marks_failed() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let fail = json!({
            "@type": "updateMessageSendFailed",
            "old_message_id": 100,
            "error": {"@type": "error", "code": 400, "message": "flood"},
            "message": {"@type": "message", "id": 101, "chat_id": 5},
        })
        .to_string();
        t.on_update(&fail);
        assert!(t.upload(100).is_none(), "old key must be remapped away");
        let u = t.upload(101).unwrap();
        assert_eq!(
            u.state,
            UploadState::Failed {
                error: "flood".into()
            }
        );
    }

    #[test]
    fn terminal_failed_is_not_regressed_by_late_update_file() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let fail = json!({
            "@type": "updateMessageSendFailed",
            "old_message_id": 100,
            "error": {"@type": "error", "code": 400, "message": "flood"},
            "message": {"@type": "message", "id": 101, "chat_id": 5},
        })
        .to_string();
        t.on_update(&fail);
        // A late 100%-upload update must not turn a Failed message into Done.
        t.on_update(&update_file(7, 1000, 1000, true));
        let u = t.upload(101).unwrap();
        assert!(matches!(u.state, UploadState::Failed { .. }));
    }

    #[test]
    fn send_succeeded_marks_done_and_remaps() {
        let mut t = controller();
        t.track_send(5, 100, 7, Some(900), 1000);
        let ok = json!({
            "@type": "updateMessageSendSucceeded",
            "old_message_id": 100,
            "message": {"@type": "message", "id": 101, "chat_id": 5},
        })
        .to_string();
        t.on_update(&ok);
        assert!(t.upload(100).is_none());
        let u = t.upload(101).unwrap();
        assert_eq!(u.state, UploadState::Done { message_id: 101 });
        assert_eq!(u.album_id, Some(900));
    }

    #[test]
    fn album_progress_aggregates_and_reports_failure() {
        let mut t = controller();
        t.track_send(5, 100, 7, Some(900), 1000);
        t.track_send(5, 200, 8, Some(900), 2000);
        t.on_update(&update_file(7, 500, 1000, false));

        // Second member fails.
        let fail = json!({
            "@type": "updateMessageSendFailed",
            "old_message_id": 200,
            "error": {"@type": "error", "code": 400, "message": "boom"},
            "message": {"@type": "message", "id": 201, "chat_id": 5},
        })
        .to_string();
        t.on_update(&fail);

        let p = t.album_progress(900).unwrap();
        assert_eq!(p.chat_id, 5);
        assert_eq!(p.uploaded, 500);
        assert_eq!(p.expected, 1000 + 2000);
        assert!(!p.done);
        assert_eq!(p.failed.as_deref(), Some("boom"));

        // Unknown album / no members.
        assert!(t.album_progress(999).is_none());
    }

    #[test]
    fn retry_emits_resend_messages_and_resets_failed() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let fail = json!({
            "@type": "updateMessageSendFailed",
            "old_message_id": 100,
            "error": {"@type": "error", "code": 400, "message": "x"},
            "message": {"@type": "message", "id": 101, "chat_id": 5},
        })
        .to_string();
        t.on_update(&fail);

        let cmds = t.retry(5);
        assert_eq!(cmds.len(), 1);
        let Command::Send(json) = &cmds[0];
        let v: Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["@type"], "resendMessages");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_ids"], json!([101]));
        assert!(v["quote"].is_null());
        assert_eq!(v["paid_message_star_count"], 0);
        assert!(is_transfer_extra(v["@extra"].as_str().unwrap()));

        // The entry is back to Uploading (real intent) with reset progress.
        let u = t.upload(101).unwrap();
        assert_eq!(u.state, UploadState::Uploading);
        assert_eq!(u.uploaded, 0);

        // A chat with no failures emits nothing.
        t.retry(6);
        assert_eq!(t.retry(6).len(), 0);
    }

    #[test]
    fn cancel_requires_confirmation_then_deletes() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        let out = t.cancel(5, vec![100]);
        assert!(matches!(
            out,
            CancelOutcome::NeedsConfirmation { chat_id: 5, .. }
        ));
        assert!(t.is_cancel_pending());
        // Not deleted yet.
        assert!(t.upload(100).is_some());

        // Confirm emits deleteMessages revoke=true.
        let cmds = t.confirm_cancel();
        assert_eq!(cmds.len(), 1);
        let Command::Send(json) = &cmds[0];
        let v: Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["@type"], "deleteMessages");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_ids"], json!([100]));
        assert_eq!(v["revoke"], true);
        let extra = v["@extra"].as_str().unwrap().to_string();

        // The `ok` ack drops the entry.
        let ack = json!({"@type": "ok", "@extra": extra}).to_string();
        assert!(t.on_reply(&ack).is_empty());
        assert!(t.upload(100).is_none());
        assert!(!t.is_cancel_pending());
    }

    #[test]
    fn cancel_empty_is_nothing_and_dismiss_works() {
        let mut t = controller();
        assert_eq!(t.cancel(5, vec![]), CancelOutcome::Nothing);
        t.cancel(5, vec![100]);
        assert!(t.is_cancel_pending());
        assert_eq!(t.pending_cancel(), Some((5, &[100][..])));
        assert!(t.cancel_pending());
        assert!(!t.is_cancel_pending());
        assert!(!t.cancel_pending());
        // Confirm with nothing pending is a no-op.
        assert!(t.confirm_cancel().is_empty());
    }

    #[test]
    fn on_reply_ignores_foreign_token_and_keeps_pending() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        t.cancel(5, vec![100]);
        t.confirm_cancel();
        let ack = json!({"@type": "ok", "@extra": "fzup-not-mine"}).to_string();
        assert!(t.on_reply(&ack).is_empty());
        // Still pending; entry retained.
        assert!(t.is_cancel_pending());
        assert!(t.upload(100).is_some());
        // A wholly unrelated reply is ignored.
        let foreign = json!({"@type": "message", "@extra": "fzcm0"}).to_string();
        assert!(t.on_reply(&foreign).is_empty());
    }

    #[test]
    fn delete_messages_update_drops_tracked_entries() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        t.track_send(6, 200, 8, None, 1000);
        let del = json!({
            "@type": "updateDeleteMessages",
            "chat_id": 5,
            "message_ids": [100],
            "is_permanent": true,
            "from_cache": false,
        })
        .to_string();
        t.on_update(&del);
        assert!(t.upload(100).is_none(), "chat 5 entry removed");
        assert!(t.upload(200).is_some(), "chat 6 entry untouched");
    }

    #[test]
    fn lru_bounds_entries() {
        let mut t = Transfers::new(TransfersConfig { max_entries: 3 });
        for i in 0..5 {
            t.track_send(5, i, i * 10, None, 0);
        }
        assert_eq!(t.len(), 3, "oldest entries evicted");
        // The most-recent three survive.
        assert!(t.upload(2).is_some());
        assert!(t.upload(3).is_some());
        assert!(t.upload(4).is_some());
    }

    #[test]
    fn auth_reset_clears_everything() {
        let mut t = controller();
        t.track_send(5, 100, 7, None, 1000);
        t.cancel(5, vec![100]);
        t.set_auth_not_ready();
        assert!(t.is_empty());
        assert!(!t.is_cancel_pending());
        t.track_send(5, 100, 7, None, 1000);
        assert_eq!(t.len(), 1);
        t.set_auth_ready();
        assert!(t.is_empty());
        assert!(!t.is_cancel_pending());
    }
}
