//! Edits Telegram chat folders on the server (`createChatFolder`, `editChatFolder`,
//! `deleteChatFolder`) and loads one for editing (`getChatFolder`).
//!
//! This is the *write* half of the folder feature. The read side lives in [`super::chat_folders`]
//! (which turns `updateChatFolders` into a typed [`FolderSet`] and never talks to the server); this
//! module builds the exact `chatFolder` JSON per the pinned schema and correlates a single in-flight
//! op by an exact `fzfe` `@extra` token. It never holds the authoritative folder list: after any
//! create/edit/delete the **server push** `updateChatFolders` is the source of truth, so this
//! coordinator only signals [`Command::FoldersChanged`] and leaves the local list untouched (no
//! optimistic changes).
//!
//! # Scope
//!
//! * **One in-flight op** — a single pending create/edit/delete/load. A second request while one is
//!   pending is refused (fail closed); nothing is dropped silently.
//! * **Exact `fzfe` tokens** — every request carries a unique `@extra` token (prefix
//!   [`TOKEN_PREFIX`]) recorded with the auth epoch it was issued under. A reply only applies when
//!   its token matches the outstanding op **and** that op's epoch is still current; stale or
//!   superseded replies are discarded.
//! * **Delete requires confirmation** — [`FolderEditor::request_delete`] only *arms* delete (it never
//!   sends); [`FolderEditor::confirm_delete`] refuses to dispatch unless that exact folder id was
//!   armed, so an accidental confirm can never delete a folder the user did not select.
//! * **Validate before send** — [`FolderDraft::validate`] rejects an empty/too-long title and a
//!   folder with no include criterion or chat; an invalid draft never dispatches.
//! * **Bounded** — each chat-id list is capped at [`MAX_CHAT_ID_LIST_LEN`]; the coordinator has a
//!   15s timeout ([`Config::op_timeout`]) and a full auth reset. No `Instant::now` is used: deadlines
//!   come from the `now` the caller passes in.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! chatFolder       name:chatFolderName icon:chatFolderIcon color_id:int32 is_shareable:Bool
//!                  pinned_chat_ids:vector<int53> included_chat_ids:vector<int53>
//!                  excluded_chat_ids:vector<int53> exclude_muted:Bool exclude_read:Bool
//!                  exclude_archived:Bool include_contacts:Bool include_non_contacts:Bool
//!                  include_bots:Bool include_groups:Bool include_channels:Bool = ChatFolder;
//! chatFolderName   text:formattedText animate_custom_emoji:Bool = ChatFolderName;
//! chatFolderIcon   name:string = ChatFolderIcon;
//! getChatFolder    chat_folder_id:int32 = ChatFolder;
//! createChatFolder folder:chatFolder = ChatFolderInfo;
//! editChatFolder   chat_folder_id:int32 folder:chatFolder = ChatFolderInfo;
//! deleteChatFolder chat_folder_id:int32 leave_chat_ids:vector<int53> = Ok;
//! ```
//!
//! From the schema docs: the `chatFolderName.text` is *"1-12 characters without line feeds"*
//! ([`MAX_FOLDER_TITLE_CHARS`]); `icon` *"may be null ... use getChatFolderDefaultIconName"* (we send
//! `null` when no icon is chosen); `color_id` is *"from -1 to 6"*; and the chat-id lists are bounded
//! by `getOption("chat_folder_chosen_chat_count_max")` (we clamp to [`MAX_CHAT_ID_LIST_LEN`]).
//!
//! The `folder_editor_ui` egui form is deliberately read-only about the coordinator: it only returns
//! a typed [`FolderEditAction`] which the host then applies via [`FolderEditor`].

use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

/// Prefix for every `@extra` token this coordinator generates. Distinct from every other lane.
pub const TOKEN_PREFIX: &str = "fzfe";

/// Whether `extra` is a `fzfe` correlation token: the exact prefix plus a non-empty lowercase-hex
/// suffix (the coordinator's token counter). Never claims a foreign prefix that merely starts with
/// `fzfe` (e.g. an empty suffix or a non-hex tail).
#[must_use]
pub fn is_folder_edit_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// Maximum title characters (per the schema `chatFolderName` doc: "1-12 characters").
pub const MAX_FOLDER_TITLE_CHARS: usize = 12;

/// Maximum chat ids kept per folder list (schema: `chat_folder_chosen_chat_count_max`).
pub const MAX_CHAT_ID_LIST_LEN: usize = 100;

/// Default timeout for a single in-flight folder op.
pub const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(15);

/// The official `chatFolderIcon.name` vocabulary (read-only; the emoji glyphs are the renderer's
/// concern, not ours). `chat_folders::folder_icon` is private, so we carry the schema names.
pub const FOLDER_ICON_NAMES: &[&str] = &[
    "All", "Unread", "Unmuted", "Bots", "Channels", "Groups", "Private", "Custom", "Setup", "Cat",
    "Crown", "Favorite", "Flower", "Game", "Home", "Love", "Mask", "Party", "Sport", "Study",
    "Trade", "Travel", "Work", "Airplane", "Book", "Light", "Like", "Money", "Note", "Palette",
];

// ---------------------------------------------------------------- config

/// Tuning for the coordinator.
#[derive(Debug, Clone)]
pub struct Config {
    /// Timeout for a single in-flight folder op.
    pub op_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            op_timeout: DEFAULT_OP_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------- draft

/// A host-side, validated draft for a Telegram chat folder. It is the *only* shape the
/// coordinator knows about; it never leaks a raw `chatFolder` object to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDraft {
    /// Folder title, 1..=[`MAX_FOLDER_TITLE_CHARS`] characters, no line feeds (validated).
    pub title: String,
    /// The chosen `chatFolderIcon.name`, or `None` to let the server pick a default icon.
    pub icon_name: Option<String>,
    /// `color_id`, from -1 to 6 per the schema.
    pub color_id: i32,
    /// Always-included chat ids (clamped to [`MAX_CHAT_ID_LIST_LEN`]).
    pub included_chat_ids: Vec<i64>,
    /// Always-excluded chat ids (clamped).
    pub excluded_chat_ids: Vec<i64>,
    /// Pinned chat ids (clamped).
    pub pinned_chat_ids: Vec<i64>,
    pub include_contacts: bool,
    pub include_non_contacts: bool,
    pub include_groups: bool,
    pub include_channels: bool,
    pub include_bots: bool,
    pub exclude_muted: bool,
    pub exclude_read: bool,
    pub exclude_archived: bool,
}

impl FolderDraft {
    /// Validate the draft against the schema limits and the "at least one include" rule.
    ///
    /// Fails closed: an empty or over-long title (after trim), a title with a line feed, or a folder
    /// with no include criterion and no included chat is rejected. Returns `Ok(())` on success.
    pub fn validate(&self) -> Result<(), String> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err("folder title is empty".to_string());
        }
        let n = title.chars().count();
        if n > MAX_FOLDER_TITLE_CHARS {
            return Err(format!(
                "folder title must be 1..={MAX_FOLDER_TITLE_CHARS} chars (got {n})"
            ));
        }
        if title.contains('\n') {
            return Err("folder title must not contain line feeds".to_string());
        }
        if self.color_id < -1 || self.color_id > 6 {
            return Err(format!("color_id must be -1..=6 (got {})", self.color_id));
        }
        let has_include = self.include_contacts
            || self.include_non_contacts
            || self.include_bots
            || self.include_groups
            || self.include_channels
            || !self.included_chat_ids.is_empty();
        if !has_include {
            return Err(
                "at least one include criterion or an included chat is required".to_string(),
            );
        }
        Ok(())
    }

    /// Whether [`FolderDraft::validate`] would accept this draft (UI enable-gate).
    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }
}

// ---------------------------------------------------------------- failures / outcomes

/// A TDLib `error` object (code + message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdError {
    pub code: i32,
    pub message: String,
}

/// Why a folder op failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderFailure {
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A correlated reply did not arrive within the op timeout.
    Timeout,
    /// A correlated reply whose `@type` was unrecognized.
    Unrecognized(String),
    /// A correlated reply that was not valid JSON or lacked a required field.
    Malformed(String),
}

// ---------------------------------------------------------------- commands

/// An output side-effect the host must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// A `getChatFolder` reply: the host should populate its editor state from `draft` for
    /// `folder_id`. The host still owns that editor state.
    FolderLoaded { folder_id: i32, draft: FolderDraft },
    /// A create/edit/delete succeeded; the authoritative folder list arrives via `updateChatFolders`
    /// (so the host should re-read its folder state). `folder_id` is the folder affected, or `None`
    /// for a delete (the folder no longer exists).
    FoldersChanged { folder_id: Option<i32> },
    /// An op failed (or timed out); nothing changed.
    Failed {
        folder_id: Option<i32>,
        failure: FolderFailure,
    },
}

// ---------------------------------------------------------------- builders

/// The pinned `getChatFolder` request body.
pub fn get_chat_folder_json(folder_id: i32, extra: &str) -> String {
    json!({
        "@type": "getChatFolder",
        "@extra": extra,
        "chat_folder_id": folder_id,
    })
    .to_string()
}

/// The pinned `createChatFolder` request body carrying the exact `chatFolder` object.
pub fn create_chat_folder_json(draft: &FolderDraft, extra: &str) -> String {
    json!({
        "@type": "createChatFolder",
        "@extra": extra,
        "folder": folder_to_json(draft),
    })
    .to_string()
}

/// The pinned `editChatFolder` request body carrying the exact `chatFolder` object.
pub fn edit_chat_folder_json(folder_id: i32, draft: &FolderDraft, extra: &str) -> String {
    json!({
        "@type": "editChatFolder",
        "@extra": extra,
        "chat_folder_id": folder_id,
        "folder": folder_to_json(draft),
    })
    .to_string()
}

/// The pinned `deleteChatFolder` request body. `leave_chat_ids` defaults to empty (the server
/// decides whether to leave the chats), matching the schema default.
pub fn delete_chat_folder_json(folder_id: i32, extra: &str) -> String {
    delete_chat_folder_with_json(folder_id, &[], extra)
}

/// The pinned `deleteChatFolder` request body with an explicit `leave_chat_ids` list.
pub fn delete_chat_folder_with_json(folder_id: i32, leave_chat_ids: &[i64], extra: &str) -> String {
    json!({
        "@type": "deleteChatFolder",
        "@extra": extra,
        "chat_folder_id": folder_id,
        "leave_chat_ids": leave_chat_ids.iter().take(MAX_CHAT_ID_LIST_LEN).copied().collect::<Vec<_>>(),
    })
    .to_string()
}

/// Build the exact `chatFolder` object for a draft. Title is trimmed; chat-id lists are clamped to
/// [`MAX_CHAT_ID_LIST_LEN`]; `icon` is `null` when no icon is chosen (per the schema doc).
fn folder_to_json(d: &FolderDraft) -> Value {
    json!({
        "@type": "chatFolder",
        "name": {
            "@type": "chatFolderName",
            "text": {"@type": "formattedText", "text": d.title.trim(), "entities": []},
            "animate_custom_emoji": false,
        },
        "icon": match d.icon_name.as_deref() {
            Some(name) if !name.is_empty() => json!({"@type": "chatFolderIcon", "name": name}),
            _ => Value::Null,
        },
        "color_id": d.color_id,
        "is_shareable": false,
        "pinned_chat_ids": clamp_ids(&d.pinned_chat_ids),
        "included_chat_ids": clamp_ids(&d.included_chat_ids),
        "excluded_chat_ids": clamp_ids(&d.excluded_chat_ids),
        "exclude_muted": d.exclude_muted,
        "exclude_read": d.exclude_read,
        "exclude_archived": d.exclude_archived,
        "include_contacts": d.include_contacts,
        "include_non_contacts": d.include_non_contacts,
        "include_bots": d.include_bots,
        "include_groups": d.include_groups,
        "include_channels": d.include_channels,
    })
}

fn clamp_ids(ids: &[i64]) -> Vec<i64> {
    ids.iter().take(MAX_CHAT_ID_LIST_LEN).copied().collect()
}

// ---------------------------------------------------------------- parsers

/// Decode a `chatFolder` reply into a [`FolderDraft`]. Fails (`None`) on any required field missing
/// or malformed; an unknown icon boils down to `Some`/`None` name, never a hard error.
pub fn parse_chat_folder(v: &Value) -> Option<FolderDraft> {
    if v.get("@type")?.as_str()? != "chatFolder" {
        return None;
    }
    let title = v
        .get("name")?
        .get("text")?
        .get("text")?
        .as_str()?
        .trim()
        .to_string();
    let icon_name = v
        .get("icon")?
        .get("name")?
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    Some(FolderDraft {
        title,
        icon_name,
        color_id: i64_to_i32(v.get("color_id")?.as_i64()?)?,
        included_chat_ids: i64_array(v.get("included_chat_ids")?)?,
        excluded_chat_ids: i64_array(v.get("excluded_chat_ids")?)?,
        pinned_chat_ids: i64_array(v.get("pinned_chat_ids")?)?,
        include_contacts: bool_at(v, "include_contacts"),
        include_non_contacts: bool_at(v, "include_non_contacts"),
        include_groups: bool_at(v, "include_groups"),
        include_channels: bool_at(v, "include_channels"),
        include_bots: bool_at(v, "include_bots"),
        exclude_muted: bool_at(v, "exclude_muted"),
        exclude_read: bool_at(v, "exclude_read"),
        exclude_archived: bool_at(v, "exclude_archived"),
    })
}

/// Decode the `id` of a `chatFolderInfo` reply (returned by create/edit).
pub fn parse_chat_folder_info_id(v: &Value) -> Option<i32> {
    if v.get("@type")?.as_str()? != "chatFolderInfo" {
        return None;
    }
    i64_to_i32(v.get("id")?.as_i64()?)
}

fn i64_array(v: &Value) -> Option<Vec<i64>> {
    v.as_array()?.iter().map(|x| x.as_i64()).collect()
}

fn i64_to_i32(x: i64) -> Option<i32> {
    i32::try_from(x).ok()
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

// ---------------------------------------------------------------- coordinator

/// The auth epoch guarding in-flight ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AuthEpoch(pub u64);

impl AuthEpoch {
    pub fn next(self) -> Self {
        AuthEpoch(self.0.wrapping_add(1))
    }
}

enum PendingOp {
    Load { folder_id: i32 },
    Create,
    Edit { folder_id: i32 },
    Delete { folder_id: i32 },
}

struct Pending {
    op: PendingOp,
    epoch: AuthEpoch,
    deadline: Instant,
    token: String,
}

/// The explicit lifecycle of the single in-flight folder op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderStatus {
    /// No op in flight.
    Idle,
    /// An op is in flight.
    Pending,
    /// The last op failed; `Some(folder_id)` when the failure is scoped to a folder.
    Failed(FolderFailure),
}

/// The folder-editing coordinator. It owns at most one in-flight op, exact token correlation, and
/// the delete-armed gate. It never sends or renders, and never optimistically mutates the folder
/// list (that comes from `updateChatFolders`).
pub struct FolderEditor {
    cfg: Config,
    ready: bool,
    epoch: AuthEpoch,
    pending: Option<Pending>,
    status: FolderStatus,
    delete_armed: Option<i32>,
    next_token: u64,
}

impl Default for FolderEditor {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl FolderEditor {
    pub fn new(cfg: Config) -> Self {
        FolderEditor {
            cfg,
            ready: false,
            epoch: AuthEpoch(0),
            pending: None,
            status: FolderStatus::Idle,
            delete_armed: None,
            next_token: 0,
        }
    }

    // ------------------------------------------------------------- queries

    #[cfg(test)]
    pub fn status(&self) -> &FolderStatus {
        &self.status
    }

    pub fn in_flight(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether `confirm_delete(folder_id)` would dispatch (armed and no op in flight).
    #[cfg(test)]
    pub fn delete_armed_for(&self, folder_id: i32) -> bool {
        self.delete_armed == Some(folder_id)
    }

    // ------------------------------------------------------ auth lifecycle

    /// Drop any in-flight op and reset to idle (never leaves a stale status).
    pub fn set_auth_not_ready(&mut self) {
        self.ready = false;
        self.pending = None;
        self.delete_armed = None;
        self.status = FolderStatus::Idle;
    }

    pub fn set_auth_ready(&mut self) {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending = None;
        self.delete_armed = None;
        self.status = FolderStatus::Idle;
    }

    // ------------------------------------------------------------- ops

    /// Load a folder for editing (`getChatFolder`). Refuses while an op is in flight or not ready.
    pub fn request_load(&mut self, folder_id: i32, now: Instant) -> Vec<Command> {
        if !self.ready || self.in_flight() {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            op: PendingOp::Load { folder_id },
            epoch: self.epoch,
            deadline: now + self.cfg.op_timeout,
            token: token.clone(),
        };
        self.begin(pending);
        vec![Command::Send(get_chat_folder_json(folder_id, &token))]
    }

    /// Create a folder (`createChatFolder`). Refuses while busy/not ready or when the draft is
    /// invalid.
    pub fn request_create(&mut self, draft: &FolderDraft, now: Instant) -> Vec<Command> {
        if !self.ready || self.in_flight() || !draft.is_valid() {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            op: PendingOp::Create,
            epoch: self.epoch,
            deadline: now + self.cfg.op_timeout,
            token: token.clone(),
        };
        self.begin(pending);
        vec![Command::Send(create_chat_folder_json(draft, &token))]
    }

    /// Edit an existing folder (`editChatFolder`). Refuses while busy/not ready or when the draft is
    /// invalid.
    pub fn request_edit(
        &mut self,
        folder_id: i32,
        draft: &FolderDraft,
        now: Instant,
    ) -> Vec<Command> {
        if !self.ready || self.in_flight() || !draft.is_valid() {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            op: PendingOp::Edit { folder_id },
            epoch: self.epoch,
            deadline: now + self.cfg.op_timeout,
            token: token.clone(),
        };
        self.begin(pending);
        vec![Command::Send(edit_chat_folder_json(
            folder_id, draft, &token,
        ))]
    }

    /// Arm a delete for `folder_id`. This never sends; the host must call [`Self::confirm_delete`] to
    /// actually dispatch. Refuses while an op is in flight (so the armed id cannot be lost) and is a
    /// no-op when already armed for that id. Returns no commands (no network).
    pub fn request_delete(&mut self, folder_id: i32) -> Vec<Command> {
        if self.in_flight() {
            return Vec::new();
        }
        self.delete_armed = Some(folder_id);
        Vec::new()
    }

    /// Confirm a previously armed delete (`deleteChatFolder`). Refuses unless `folder_id` was armed
    /// and no op is in flight — a stale or absent confirm can never delete the wrong folder.
    pub fn confirm_delete(&mut self, folder_id: i32, now: Instant) -> Vec<Command> {
        if !self.ready || self.in_flight() || self.delete_armed != Some(folder_id) {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            op: PendingOp::Delete { folder_id },
            epoch: self.epoch,
            deadline: now + self.cfg.op_timeout,
            token: token.clone(),
        };
        self.begin(pending);
        self.delete_armed = None;
        vec![Command::Send(delete_chat_folder_json(folder_id, &token))]
    }

    // ------------------------------------------------------ reply routing

    /// Route a raw TDLib reply. Exact correlation: only the token of the outstanding op issued under
    /// the current epoch is applied; everything else is ignored.
    pub fn on_reply(&mut self, raw: &str, now: Instant) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(token) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        if pending.token != token {
            // Not ours: put it back and ignore.
            self.pending = Some(pending);
            return Vec::new();
        }
        self.resolve(pending, &v, now)
    }

    /// Advance the clock and enforce the op deadline. An overdue op is failed and cleared.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        if pending.deadline <= now && pending.epoch == self.epoch {
            let folder_id = op_folder_id(&pending.op);
            self.status = FolderStatus::Failed(FolderFailure::Timeout);
            vec![Command::Failed {
                folder_id,
                failure: FolderFailure::Timeout,
            }]
        } else {
            self.pending = Some(pending);
            Vec::new()
        }
    }

    // ------------------------------------------------------------ internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }

    fn begin(&mut self, pending: Pending) {
        self.status = FolderStatus::Pending;
        self.pending = Some(pending);
    }

    fn resolve(&mut self, pending: Pending, v: &Value, now: Instant) -> Vec<Command> {
        if pending.epoch != self.epoch {
            // Stale: discard without applying.
            self.status = FolderStatus::Idle;
            return Vec::new();
        }
        if pending.deadline <= now {
            self.status = FolderStatus::Failed(FolderFailure::Timeout);
            return vec![Command::Failed {
                folder_id: op_folder_id(&pending.op),
                failure: FolderFailure::Timeout,
            }];
        }
        if v.get("@type").and_then(Value::as_str) == Some("error") {
            let e = parse_td_error(v);
            let failure = FolderFailure::Error(e);
            self.status = FolderStatus::Failed(failure.clone());
            return vec![Command::Failed {
                folder_id: op_folder_id(&pending.op),
                failure,
            }];
        }
        match pending.op {
            PendingOp::Load { folder_id } => self.resolve_load(v, folder_id),
            PendingOp::Create => self.resolve_create(v),
            PendingOp::Edit { folder_id } => self.resolve_edit(v, folder_id),
            PendingOp::Delete { folder_id } => self.resolve_delete(v, folder_id),
        }
    }

    fn resolve_load(&mut self, v: &Value, folder_id: i32) -> Vec<Command> {
        match parse_chat_folder(v) {
            Some(draft) => {
                self.status = FolderStatus::Idle;
                vec![Command::FolderLoaded { folder_id, draft }]
            }
            None => {
                self.status = FolderStatus::Failed(FolderFailure::Malformed(
                    "getChatFolder returned an unexpected shape".to_string(),
                ));
                vec![Command::Failed {
                    folder_id: Some(folder_id),
                    failure: FolderFailure::Malformed(
                        "getChatFolder returned an unexpected shape".to_string(),
                    ),
                }]
            }
        }
    }

    fn resolve_create(&mut self, v: &Value) -> Vec<Command> {
        match parse_chat_folder_info_id(v) {
            Some(id) => {
                self.status = FolderStatus::Idle;
                vec![Command::FoldersChanged {
                    folder_id: Some(id),
                }]
            }
            None => {
                self.status = FolderStatus::Failed(FolderFailure::Malformed(
                    "createChatFolder returned an unexpected shape".to_string(),
                ));
                vec![Command::Failed {
                    folder_id: None,
                    failure: FolderFailure::Malformed(
                        "createChatFolder returned an unexpected shape".to_string(),
                    ),
                }]
            }
        }
    }

    fn resolve_edit(&mut self, v: &Value, folder_id: i32) -> Vec<Command> {
        match parse_chat_folder_info_id(v) {
            Some(id) => {
                self.status = FolderStatus::Idle;
                vec![Command::FoldersChanged {
                    folder_id: Some(id),
                }]
            }
            None => {
                self.status = FolderStatus::Failed(FolderFailure::Malformed(
                    "editChatFolder returned an unexpected shape".to_string(),
                ));
                vec![Command::Failed {
                    folder_id: Some(folder_id),
                    failure: FolderFailure::Malformed(
                        "editChatFolder returned an unexpected shape".to_string(),
                    ),
                }]
            }
        }
    }

    fn resolve_delete(&mut self, v: &Value, folder_id: i32) -> Vec<Command> {
        if v.get("@type").and_then(Value::as_str) == Some("ok") {
            self.status = FolderStatus::Idle;
            vec![Command::FoldersChanged { folder_id: None }]
        } else {
            self.status = FolderStatus::Failed(FolderFailure::Unrecognized(
                "deleteChatFolder did not return ok".to_string(),
            ));
            vec![Command::Failed {
                folder_id: Some(folder_id),
                failure: FolderFailure::Unrecognized(
                    "deleteChatFolder did not return ok".to_string(),
                ),
            }]
        }
    }
}

fn op_folder_id(op: &PendingOp) -> Option<i32> {
    match op {
        PendingOp::Load { folder_id }
        | PendingOp::Edit { folder_id }
        | PendingOp::Delete { folder_id } => Some(*folder_id),
        PendingOp::Create => None,
    }
}

fn parse_td_error(v: &Value) -> TdError {
    TdError {
        code: v
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(-1),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

// ---------------------------------------------------------------- folder editor UI

/// A typed user intent produced by [`folder_editor_ui`]; the host applies it against [`FolderEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderEditAction {
    /// The user pressed Save for `folder_id` (or a new folder when `None`).
    Save {
        folder_id: Option<i32>,
        draft: FolderDraft,
    },
    /// The user pressed Delete once; the host should call [`FolderEditor::request_delete`].
    Delete { folder_id: i32 },
    /// The user pressed Delete again (confirm); the host should call
    /// [`FolderEditor::confirm_delete`].
    ConfirmDelete { folder_id: i32 },
}

/// Transient egui state for the folder editor form. The host owns it and populates it from a
/// [`Command::FolderLoaded`] draft (or clears it for a new folder).
#[derive(Debug, Clone, Default)]
pub struct FolderEditorUiState {
    pub title: String,
    pub icon_name: String,
    pub color_id: i32,
    pub include_contacts: bool,
    pub include_non_contacts: bool,
    pub include_groups: bool,
    pub include_channels: bool,
    pub include_bots: bool,
    pub exclude_muted: bool,
    pub exclude_read: bool,
    pub exclude_archived: bool,
    pub included: Vec<i64>,
    pub excluded: Vec<i64>,
    /// Chat-name search filter for the include/exclude picker.
    pub search: String,
    /// Whether the delete button is in its confirm state.
    pub confirm_delete: bool,
    /// The folder being edited, or `None` when creating a new one.
    pub folder_id: Option<i32>,
}

impl FolderEditorUiState {
    /// A fresh state for creating a new folder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Populate the editor from a loaded `draft` (for `folder_id`).
    pub fn from_draft(folder_id: i32, draft: &FolderDraft) -> Self {
        FolderEditorUiState {
            title: draft.title.clone(),
            icon_name: draft.icon_name.clone().unwrap_or_default(),
            color_id: draft.color_id,
            include_contacts: draft.include_contacts,
            include_non_contacts: draft.include_non_contacts,
            include_groups: draft.include_groups,
            include_channels: draft.include_channels,
            include_bots: draft.include_bots,
            exclude_muted: draft.exclude_muted,
            exclude_read: draft.exclude_read,
            exclude_archived: draft.exclude_archived,
            included: draft.included_chat_ids.clone(),
            excluded: draft.excluded_chat_ids.clone(),
            folder_id: Some(folder_id),
            ..Default::default()
        }
    }

    /// Build a [`FolderDraft`] from the current fields (used by `Save`).
    pub fn to_draft(&self) -> FolderDraft {
        let mut draft = FolderDraft {
            title: self.title.clone(),
            icon_name: {
                let s = self.icon_name.trim();
                if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            },
            color_id: self.color_id,
            included_chat_ids: self.included.clone(),
            excluded_chat_ids: self.excluded.clone(),
            pinned_chat_ids: Vec::new(),
            include_contacts: self.include_contacts,
            include_non_contacts: self.include_non_contacts,
            include_groups: self.include_groups,
            include_channels: self.include_channels,
            include_bots: self.include_bots,
            exclude_muted: self.exclude_muted,
            exclude_read: self.exclude_read,
            exclude_archived: self.exclude_archived,
        };
        draft
            .included_chat_ids
            .retain(|id| !draft.excluded_chat_ids.contains(id));
        draft
    }

    /// Drop every field (used for a new-folder form and on auth/scope change).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Render the folder editor form. `chats` is the host's (id, title) list used only for the
/// include/exclude picker search. Returns a typed [`FolderEditAction`] on a user click, else `None`.
///
/// The form is read-only about [`FolderEditor`]: it never sends, and never inspects the coordinator,
/// so it cannot affect the server on its own.
pub fn folder_editor_ui(
    ui: &mut egui::Ui,
    state: &mut FolderEditorUiState,
    chats: &[(i64, String)],
) -> Option<FolderEditAction> {
    let mut action = None;

    ui.horizontal(|ui| {
        ui.label("Title:");
        ui.add(
            egui::TextEdit::singleline(&mut state.title)
                .char_limit(MAX_FOLDER_TITLE_CHARS)
                .desired_width(220.0)
                .hint_text("1-12 characters"),
        );
    });
    if state.title.chars().count() > MAX_FOLDER_TITLE_CHARS {
        ui.weak(format!(
            "{} / {MAX_FOLDER_TITLE_CHARS}",
            state.title.chars().count()
        ));
    }

    ui.horizontal(|ui| {
        ui.label("Icon:");
        egui::ComboBox::from_id_salt("folder-icon")
            .selected_text(icon_label(&state.icon_name))
            .show_ui(ui, |ui| {
                for name in FOLDER_ICON_NAMES {
                    ui.selectable_value(&mut state.icon_name, (*name).to_string(), *name);
                }
            });
    });

    ui.horizontal(|ui| {
        ui.label("Color:");
        ui.add(
            egui::DragValue::new(&mut state.color_id)
                .range(-1..=6)
                .speed(0.1),
        );
    });

    ui.label("Include:");
    ui.horizontal(|ui| {
        ui.checkbox(&mut state.include_contacts, "Contacts");
        ui.checkbox(&mut state.include_non_contacts, "Non-contacts");
        ui.checkbox(&mut state.include_bots, "Bots");
        ui.checkbox(&mut state.include_groups, "Groups");
        ui.checkbox(&mut state.include_channels, "Channels");
    });
    ui.horizontal(|ui| {
        ui.checkbox(&mut state.exclude_muted, "Exclude muted");
        ui.checkbox(&mut state.exclude_read, "Exclude read");
        ui.checkbox(&mut state.exclude_archived, "Exclude archived");
    });

    ui.separator();
    ui.label("Chats:");
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.search)
                .hint_text("Search chats…")
                .desired_width(220.0),
        );
    });

    let draft = state.to_draft();
    let draft_valid = draft.validate().is_ok();
    let save_hover = if draft_valid {
        "Create or update the folder".to_string()
    } else {
        draft.validate().unwrap_err()
    };

    let query = state.search.trim().to_lowercase();
    let max_height = (chats.len().min(8) as f32) * 22.0 + 4.0;
    egui::ScrollArea::vertical()
        .id_salt("folder-edit-chats")
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (id, name) in chats {
                if !query.is_empty() && !name.to_lowercase().contains(&query) {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.label(name);
                    let in_inc = state.included.contains(id);
                    let in_exc = state.excluded.contains(id);
                    if ui
                        .selectable_label(in_inc, "In")
                        .on_hover_text("Always include")
                        .clicked()
                    {
                        if in_inc {
                            state.included.retain(|x| x != id);
                        } else {
                            state.included.push(*id);
                            state.excluded.retain(|x| x != id);
                        }
                    }
                    if ui
                        .selectable_label(in_exc, "Ex")
                        .on_hover_text("Always exclude")
                        .clicked()
                    {
                        if in_exc {
                            state.excluded.retain(|x| x != id);
                        } else {
                            state.excluded.push(*id);
                            state.included.retain(|x| x != id);
                        }
                    }
                });
            }
        });

    let editing = state.folder_id.is_some();

    ui.separator();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(draft_valid, egui::Button::new("Save"))
            .on_hover_text(save_hover.clone())
            .clicked()
        {
            action = Some(FolderEditAction::Save {
                folder_id: state.folder_id,
                draft: draft.clone(),
            });
            state.confirm_delete = false;
        }
        if editing && let Some(folder_id) = state.folder_id {
            if state.confirm_delete {
                if ui
                    .button("Confirm delete")
                    .on_hover_text("Delete this folder")
                    .clicked()
                {
                    action = Some(FolderEditAction::ConfirmDelete { folder_id });
                    state.confirm_delete = false;
                }
                if ui.button("Cancel").clicked() {
                    state.confirm_delete = false;
                }
            } else if ui
                .button("Delete")
                .on_hover_text("Delete this folder (confirm first)")
                .clicked()
            {
                state.confirm_delete = true;
                action = Some(FolderEditAction::Delete { folder_id });
            }
        }
    });

    if let Err(err) = draft.validate() {
        ui.weak(err);
    }

    action
}

fn icon_label(icon: &str) -> String {
    if icon.is_empty() {
        "Default".to_string()
    } else {
        icon.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> FolderDraft {
        FolderDraft {
            title: "Work".to_string(),
            icon_name: Some("Work".to_string()),
            color_id: 3,
            included_chat_ids: vec![1, 2, 3],
            excluded_chat_ids: vec![4],
            pinned_chat_ids: vec![],
            include_contacts: true,
            include_non_contacts: false,
            include_groups: true,
            include_channels: false,
            include_bots: false,
            exclude_muted: false,
            exclude_read: false,
            exclude_archived: false,
        }
    }

    fn folder_value() -> Value {
        json!({
            "@type": "chatFolder",
            "name": {"@type":"chatFolderName","text":{"@type":"formattedText","text":"Work","entities":[]},"animate_custom_emoji":false},
            "icon": {"@type":"chatFolderIcon","name":"Work"},
            "color_id": 3,
            "is_shareable": false,
            "pinned_chat_ids": [],
            "included_chat_ids": [1,2,3],
            "excluded_chat_ids": [4],
            "exclude_muted": false,
            "exclude_read": false,
            "exclude_archived": false,
            "include_contacts": true,
            "include_non_contacts": false,
            "include_bots": false,
            "include_groups": true,
            "include_channels": false,
        })
    }

    #[test]
    fn create_request_json_matches_schema_field_names() {
        let s = create_chat_folder_json(&draft(), "fzfe0");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "createChatFolder");
        assert_eq!(v["@extra"], "fzfe0");
        let f = &v["folder"];
        assert_eq!(f["@type"], "chatFolder");
        assert_eq!(f["name"]["@type"], "chatFolderName");
        assert_eq!(f["name"]["text"]["text"], "Work");
        assert_eq!(f["name"]["text"]["entities"], json!([]));
        assert_eq!(f["icon"]["@type"], "chatFolderIcon");
        assert_eq!(f["icon"]["name"], "Work");
        assert_eq!(f["color_id"], 3);
        assert_eq!(f["included_chat_ids"], json!([1, 2, 3]));
        assert_eq!(f["excluded_chat_ids"], json!([4]));
        assert_eq!(f["pinned_chat_ids"], json!([]));
        assert_eq!(f["include_contacts"], true);
        assert_eq!(f["include_groups"], true);
        assert_eq!(f["include_channels"], false);
        assert_eq!(f["exclude_muted"], false);
    }

    #[test]
    fn edit_and_delete_and_load_request_shapes() {
        let e = edit_chat_folder_json(9, &draft(), "fzfe1");
        let v: Value = serde_json::from_str(&e).unwrap();
        assert_eq!(v["@type"], "editChatFolder");
        assert_eq!(v["chat_folder_id"], 9);
        assert_eq!(v["folder"]["@type"], "chatFolder");

        let d = delete_chat_folder_json(9, "fzfe2");
        let v: Value = serde_json::from_str(&d).unwrap();
        assert_eq!(v["@type"], "deleteChatFolder");
        assert_eq!(v["chat_folder_id"], 9);
        assert_eq!(v["leave_chat_ids"], json!([]));

        let g = get_chat_folder_json(9, "fzfe3");
        let v: Value = serde_json::from_str(&g).unwrap();
        assert_eq!(v["@type"], "getChatFolder");
        assert_eq!(v["chat_folder_id"], 9);
    }

    #[test]
    fn folder_json_encodes_null_icon_when_absent() {
        let mut d = draft();
        d.icon_name = None;
        let v = folder_to_json(&d);
        assert_eq!(v["icon"], Value::Null);
    }

    #[test]
    fn chat_id_lists_are_clamped() {
        let mut d = draft();
        d.included_chat_ids = (0..250).collect();
        d.pinned_chat_ids = (0..150).collect();
        let v = folder_to_json(&d);
        assert_eq!(
            v["included_chat_ids"].as_array().unwrap().len(),
            MAX_CHAT_ID_LIST_LEN
        );
        assert_eq!(
            v["pinned_chat_ids"].as_array().unwrap().len(),
            MAX_CHAT_ID_LIST_LEN
        );
    }

    #[test]
    fn parse_chat_folder_round_trips_draft() {
        let parsed = parse_chat_folder(&folder_value()).expect("parse");
        assert_eq!(parsed.title, "Work");
        assert_eq!(parsed.icon_name.as_deref(), Some("Work"));
        assert_eq!(parsed.color_id, 3);
        assert_eq!(parsed.included_chat_ids, vec![1, 2, 3]);
        assert_eq!(parsed.excluded_chat_ids, vec![4]);
        assert!(parsed.include_contacts);
        assert!(parsed.include_groups);
    }

    #[test]
    fn folder_validation_rejects_empty_include() {
        let d = draft();
        assert!(d.validate().is_ok());

        let mut d = draft();
        d.included_chat_ids.clear();
        d.include_contacts = false;
        d.include_non_contacts = false;
        d.include_groups = false;
        d.include_channels = false;
        d.include_bots = false;
        assert!(d.validate().is_err(), "no include criterion -> invalid");

        let d = draft();
        assert!(d.validate().is_ok(), "a criterion makes it valid");
    }

    #[test]
    fn folder_validation_rejects_bad_title() {
        let mut d = draft();
        d.title = "   ".to_string();
        assert!(d.validate().is_err(), "all-space title rejected");

        let mut d = draft();
        d.title = "x".repeat(13);
        assert!(d.validate().is_err(), "over-long title rejected");

        let mut d = draft();
        d.title = "x".repeat(12);
        assert!(d.validate().is_ok(), "12 chars is the max");

        let mut d = draft();
        d.title = "line\nfeed".to_string();
        assert!(d.validate().is_err(), "line feeds rejected");
    }

    #[test]
    fn delete_requires_confirm_and_refuses_while_busy() {
        let now = Instant::now();
        let mut e = FolderEditor::new(Config::default());
        e.set_auth_ready();

        // No confirm without arming.
        assert!(e.confirm_delete(5, now).is_empty());
        assert!(!e.delete_armed_for(5));

        // request_delete arms without sending.
        assert!(e.request_delete(5).is_empty());
        assert!(e.delete_armed_for(5));

        // confirm_delete dispatches.
        let cmds = e.confirm_delete(5, now);
        assert_eq!(cmds.len(), 1);
        assert_eq!(send_type(&cmds[0]).as_deref(), Some("deleteChatFolder"));
        assert!(e.in_flight());
        assert!(!e.delete_armed_for(5));

        // While busy, a second request is refused (no-op).
        assert!(e.request_delete(6).is_empty());
        assert!(!e.delete_armed_for(6));
    }

    #[test]
    fn stale_and_wrong_extra_are_ignored() {
        let now = Instant::now();
        let mut e = FolderEditor::new(Config::default());
        e.set_auth_ready();
        let cmds = e.request_load(7, now);
        assert_eq!(cmds.len(), 1);

        // Wrong extra -> ignored, op stays pending.
        let ok = json!({"@type":"ok","@extra":"other"}).to_string();
        assert!(e.on_reply(&ok, now).is_empty());
        assert!(e.in_flight());

        // Correct extra -> FolderLoaded.
        let extra = send_extra(&cmds[0]).unwrap();
        let reply = json!({
            "@type":"chatFolder",
            "@extra": extra,
            "name":{"@type":"chatFolderName","text":{"@type":"formattedText","text":"Loaded","entities":[]},"animate_custom_emoji":false},
            "icon":{"@type":"chatFolderIcon","name":"All"},
            "color_id":1,
            "is_shareable":false,
            "pinned_chat_ids":[],
            "included_chat_ids":[9],
            "excluded_chat_ids":[],
            "exclude_muted":false,
            "exclude_read":false,
            "exclude_archived":false,
            "include_contacts":false,
            "include_non_contacts":false,
            "include_bots":false,
            "include_groups":false,
            "include_channels":false,
        }).to_string();
        let out = e.on_reply(&reply, now);
        assert!(matches!(
            out.first(),
            Some(Command::FolderLoaded { folder_id: 7, draft }) if draft.title == "Loaded" && draft.included_chat_ids == vec![9]
        ));
        assert!(!e.in_flight());

        // After auth reset, a late reply for a prior op is discarded.
        let cmds = e.request_create(&draft(), now);
        let extra = send_extra(&cmds[0]).unwrap();
        e.set_auth_not_ready();
        let out = e.on_reply(
            &json!({"@type":"chatFolderInfo","@extra":extra,"id":2}).to_string(),
            now,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn create_and_edit_ok_emit_folders_changed_with_id() {
        let now = Instant::now();
        let mut e = FolderEditor::new(Config::default());
        e.set_auth_ready();

        let cmds = e.request_create(&draft(), now);
        let extra = send_extra(&cmds[0]).unwrap();
        let out = e.on_reply(
            &json!({"@type":"chatFolderInfo","@extra":extra,"id":42}).to_string(),
            now,
        );
        assert!(matches!(
            out.first(),
            Some(Command::FoldersChanged {
                folder_id: Some(42)
            })
        ));

        let cmds = e.request_edit(7, &draft(), now);
        assert_eq!(cmds.len(), 1);
        // A second request while busy is refused (one in-flight op).
        assert!(e.request_edit(7, &draft(), now).is_empty());
        let extra = send_extra(&cmds[0]).unwrap();
        let out = e.on_reply(
            &json!({"@type":"chatFolderInfo","@extra":extra,"id":7}).to_string(),
            now,
        );
        assert!(matches!(
            out.first(),
            Some(Command::FoldersChanged { folder_id: Some(7) })
        ));
    }

    #[test]
    fn timeout_fails_the_op() {
        let mut e = FolderEditor::new(Config::default());
        e.set_auth_ready();
        let start = Instant::now();
        let cmds = e.request_create(&draft(), start);
        assert_eq!(cmds.len(), 1);
        // Not yet overdue.
        assert!(
            e.tick(start + Config::default().op_timeout - Duration::from_secs(1))
                .is_empty()
        );
        // Overdue -> Failed(Timeout).
        let out = e.tick(start + Config::default().op_timeout + Duration::from_secs(1));
        assert!(matches!(
            out.first(),
            Some(Command::Failed {
                failure: FolderFailure::Timeout,
                ..
            })
        ));
        assert!(matches!(
            e.status(),
            FolderStatus::Failed(FolderFailure::Timeout)
        ));
        assert!(!e.in_flight());
    }

    #[test]
    fn error_reply_surfaces_failure() {
        let now = Instant::now();
        let mut e = FolderEditor::new(Config::default());
        e.set_auth_ready();
        let cmds = e.request_create(&draft(), now);
        let extra = send_extra(&cmds[0]).unwrap();
        let out = e.on_reply(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"bad"}).to_string(),
            now,
        );
        assert!(matches!(
            out.first(),
            Some(Command::Failed {
                failure: FolderFailure::Error(TdError { code: 400, .. }),
                ..
            })
        ));
        assert!(!e.in_flight());
    }

    // -------------------------------------------------------------- egui smoke

    fn run(ctx: &egui::Context, screen: egui::Vec2, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    #[test]
    fn folder_editor_ui_smoke() {
        let ctx = egui::Context::default();
        let mut state = FolderEditorUiState::new();
        state.title = "Work".to_string();
        state.include_contacts = true;
        let chats: Vec<(i64, String)> = vec![(1, "Alice".to_string()), (2, "Bob".to_string())];
        run(&ctx, egui::vec2(460.0, 520.0), |ui| {
            let action = folder_editor_ui(ui, &mut state, &chats);
            assert!(action.is_none(), "no click -> no action");
        });
        assert_eq!(state.title, "Work");
        // Save is possible (valid draft) and delete absent for a new folder.
        let draft = state.to_draft();
        assert!(draft.validate().is_ok());
    }

    #[test]
    fn folder_editor_ui_load_draft_round_trip() {
        let ctx = egui::Context::default();
        let loaded = parse_chat_folder(&folder_value()).expect("draft");
        let mut state = FolderEditorUiState::from_draft(9, &loaded);
        let chats: Vec<(i64, String)> = vec![(1, "Alice".to_string())];
        run(&ctx, egui::vec2(460.0, 520.0), |ui| {
            let _ = folder_editor_ui(ui, &mut state, &chats);
        });
        assert_eq!(state.folder_id, Some(9));
        assert_eq!(state.title, "Work");
        let draft = state.to_draft();
        assert_eq!(draft.included_chat_ids, vec![1, 2, 3]);
        assert_eq!(draft.excluded_chat_ids, vec![4]);
    }

    fn send_extra(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@extra").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    fn send_type(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@type").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }
}
