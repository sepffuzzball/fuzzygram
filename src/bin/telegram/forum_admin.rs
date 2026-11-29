//! Bounded, exact `fzfa`-correlated coordinator for **forum topic administration**:
//! create, rename, close and reopen a topic in a forum supergroup chat (or a bot-with-topics
//! chat; create requires the member `can_create_topics` right, the offered admin right, or
//! `can_manage_topics`).
//!
//! It is the *request/response layer only*: it builds the exact TDLib request (`createForumTopic`
//! / `editForumTopic` / `toggleForumTopicIsClosed`), correlates the reply by a unique `fzfa`
//! `@extra`, and surfaces only server-confirmed outcomes. It never mutates any topic list state
//! (the host owns the topic list), so there are **no optimistic state changes**: the host re-reads
//! its topic list only after an [`Command::Accepted`]. There is **no delete**.
//!
//! # Contract
//!
//! * **Explicit submit** — the host calls [`ForumAdmin::create_topic`] / [`ForumAdmin::rename_topic`] /
//!   [`ForumAdmin::close_topic`] / [`ForumAdmin::reopen_topic`] in response to a user action. Each is
//!   an explicit, self-contained submit; nothing is submitted automatically.
//! * **Host-supplied live permission** — the host passes `can_manage` *per submit*, so the gate is
//!   never cached. If it is `false` (or auth is not ready, or the ids/name are invalid) the submit is
//!   refused with [`Command::Denied`] and **no request is sent**.
//! * **Positive selected forum chat/topic** — the host passes the concrete, currently-selected
//!   `chat_id` and a **positive** `forum_topic_id` (`> 0`) for every existing-topic action; a
//!   non-positive topic id is refused. `chat_id` must be a valid `int53` (`!= 0`). The coordinator
//!   does not decide which chat/topic to act on — the host does.
//! * **Bounded + releasing** — outstanding actions are capped ([`Config::max_pending`]); each has an
//!   absolute deadline ([`Config::fetch_timeout`]), released by [`ForumAdmin::tick`] as a
//!   [`Command::Failed`] timeout, and all are released (cleared) by
//!   [`ForumAdmin::set_auth_not_ready`] / [`ForumAdmin::reset`]. Stale-epoch replies are ignored.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! createForumTopic       chat_id:int53 name:string is_name_implicit:Bool icon:forumTopicIcon
//!                        = ForumTopicInfo;
//! editForumTopic         chat_id:int53 forum_topic_id:int32 name:string
//!                        edit_icon_custom_emoji:Bool icon_custom_emoji_id:int64 = Ok;
//! toggleForumTopicIsClosed chat_id:int53 forum_topic_id:int32 is_closed:Bool = Ok;
//! forumTopicIcon         color:int32 custom_emoji_id:int64 = ForumTopicIcon;
//! ```
//!
//! The renderer sends each [`Command::Send`] payload via its client, routes raw replies whose
//! `@extra` begins with [`TOKEN_PREFIX`] through [`ForumAdmin::on_reply`], and reads outcomes to
//! refresh the topic list / surface errors. None of the topic-list paging lives here (that is the
//! host's/forum_topics' concern).

#![allow(dead_code)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Prefix for every `@extra` token this module generates.
pub const TOKEN_PREFIX: &str = "fzfa";

pub fn is_forum_admin_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|suffix| {
        u64::from_str_radix(suffix, 16).is_ok_and(|n| format!("{n:x}") == suffix)
    })
}

/// Default cap on concurrently tracked (in-flight) admin actions.
pub const DEFAULT_MAX_PENDING: usize = 32;
/// Default timeout after which an outstanding admin action is treated as a failure.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// The default forum topic icon color (a valid `forumTopicIcon` color).
pub const DEFAULT_TOPIC_COLOR: i32 = 0x6FB9F0;
/// The complete set of colors `forumTopicIcon.color` accepts.
pub const ALLOWED_TOPIC_COLORS: [i32; 6] =
    [0x6FB9F0, 0xFFD67E, 0xCB86DB, 0x8EEE98, 0xFF93B2, 0xFB6F5F];

// ---------------------------------------------------------------- epoch

/// A monotonically advancing authentication epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AuthEpoch(pub u64);

impl AuthEpoch {
    /// The next epoch after this one.
    pub fn next(self) -> Self {
        AuthEpoch(self.0.wrapping_add(1))
    }
}

// ---------------------------------------------------------------- config

/// Tuning for the admin coordinator.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum outstanding (in-flight) admin actions.
    pub max_pending: usize,
    /// Timeout for a correlated admin action.
    pub fetch_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_pending: DEFAULT_MAX_PENDING,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------- model

/// The typed, confirmed topic created by a `createForumTopic` reply (server truth, never optimistic).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicCreated {
    pub chat_id: i64,
    pub topic_id: i32,
    pub name: String,
    pub creation_date: i64,
    pub is_general: bool,
    pub is_closed: bool,
}

/// A typed admin action, carrying the exact scope the host selected.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AdminAction {
    /// Create a new topic: `chat_id` + validated `name`.
    Create { chat_id: i64, name: String },
    /// Rename an existing positive `topic_id`.
    Rename {
        chat_id: i64,
        topic_id: i32,
        new_name: String,
    },
    /// Close an existing positive `topic_id` (no new messages).
    Close { chat_id: i64, topic_id: i32 },
    /// Reopen an existing positive `topic_id`.
    Reopen { chat_id: i64, topic_id: i32 },
}

impl AdminAction {
    /// A short human-readable label for the action.
    pub fn label(&self) -> String {
        match self {
            AdminAction::Create { name, .. } => format!("create topic “{name}”"),
            AdminAction::Rename { new_name, .. } => format!("rename topic to “{new_name}”"),
            AdminAction::Close { .. } => "close topic".to_string(),
            AdminAction::Reopen { .. } => "reopen topic".to_string(),
        }
    }

    /// The `chat_id` the action targets.
    pub fn chat_id(&self) -> i64 {
        match self {
            AdminAction::Create { chat_id, .. }
            | AdminAction::Rename { chat_id, .. }
            | AdminAction::Close { chat_id, .. }
            | AdminAction::Reopen { chat_id, .. } => *chat_id,
        }
    }

    /// The `forum_topic_id` the action targets (tied types only), as a positive id.
    pub fn topic_id(&self) -> Option<i32> {
        match self {
            AdminAction::Create { .. } => None,
            AdminAction::Rename { topic_id, .. }
            | AdminAction::Close { topic_id, .. }
            | AdminAction::Reopen { topic_id, .. } => Some(*topic_id),
        }
    }
}

/// Host-supplied **live** permission flags for a single submit. The host computes these from the
/// current participation/rights state every time; they are never cached here.
///
/// * `can_create` gates [`AdminAction::Create`] (a member `can_create_topics`, or an offered
///   `can_manage_topics` right, permits creating a topic).
/// * `can_manage` gates [`AdminAction::Rename`] / [`AdminAction::Close`] / [`AdminAction::Reopen`].
///
/// These are deliberately separate: the panel may enable a create control even when the user cannot
/// manage existing topics, and vice versa, without the coordinator guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Permissions {
    /// The live "may create a topic" right.
    pub can_create: bool,
    /// The live "may rename/close/reopen a topic" right.
    pub can_manage: bool,
}

// ---------------------------------------------------------------- failures

/// A TDLib `error` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdError {
    pub code: i32,
    pub message: String,
}

/// Why an admin action failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    /// A correlated TDLib `error` object.
    Error(TdError),
    /// A correlated reply did not arrive within the fetch timeout.
    Timeout,
    /// A correlated reply whose `@type` was unrecognized / not the expected success type.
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
    /// The submit was refused before any request (auth not ready, no permission, or bad input).
    Denied { action: AdminAction, why: String },
    /// A correlated action succeeded (server-confirmed). For a create, `created` carries the
    /// authoritative new topic; the host should then refresh its topic list.
    Accepted {
        action: AdminAction,
        created: Option<TopicCreated>,
    },
    /// A correlated action failed.
    Failed {
        action: AdminAction,
        failure: FetchFailure,
    },
}

// ---------------------------------------------------------------- builders

/// The pinned `createForumTopic` request body. `icon_color` is normalized to an allowed
/// `forumTopicIcon.color` (see [`normalize_icon_color`]); `custom_emoji_id` is `int64` (serialised
/// as a JSON string per TDLib). `extra` is the internal `fzfa` correlation token.
pub fn create_forum_topic_json(
    chat_id: i64,
    name: &str,
    is_name_implicit: bool,
    icon_color: i32,
    custom_emoji_id: i64,
    extra: &str,
) -> String {
    json!({
        "@type": "createForumTopic",
        "@extra": extra,
        "chat_id": chat_id,
        "name": name,
        "is_name_implicit": is_name_implicit,
        "icon": {
            "@type": "forumTopicIcon",
            "color": normalize_icon_color(icon_color),
            "custom_emoji_id": custom_emoji_id.to_string(),
        },
    })
    .to_string()
}

/// The pinned `editForumTopic` request body (used for a rename). `edit_icon_custom_emoji` is
/// `false` so a pure rename never touches the icon; `icon_custom_emoji_id` (`int64`) is passed as
/// a JSON string and is ignored when `edit_icon_custom_emoji` is `false`.
pub fn edit_forum_topic_json(
    chat_id: i64,
    forum_topic_id: i32,
    name: &str,
    edit_icon_custom_emoji: bool,
    icon_custom_emoji_id: i64,
    extra: &str,
) -> String {
    json!({
        "@type": "editForumTopic",
        "@extra": extra,
        "chat_id": chat_id,
        "forum_topic_id": forum_topic_id,
        "name": name,
        "edit_icon_custom_emoji": edit_icon_custom_emoji,
        "icon_custom_emoji_id": icon_custom_emoji_id.to_string(),
    })
    .to_string()
}

/// The pinned `toggleForumTopicIsClosed` request body. `is_closed` `true` closes the topic;
/// `false` reopens it.
pub fn toggle_forum_topic_is_closed_json(
    chat_id: i64,
    forum_topic_id: i32,
    is_closed: bool,
    extra: &str,
) -> String {
    json!({
        "@type": "toggleForumTopicIsClosed",
        "@extra": extra,
        "chat_id": chat_id,
        "forum_topic_id": forum_topic_id,
        "is_closed": is_closed,
    })
    .to_string()
}

/// Normalize a requested topic icon color to an allowed `forumTopicIcon.color`; an invalid color
/// falls back to [`DEFAULT_TOPIC_COLOR`] (so a create request can never be rejected for a bad color).
pub fn normalize_icon_color(color: i32) -> i32 {
    if ALLOWED_TOPIC_COLORS.contains(&color) {
        color
    } else {
        DEFAULT_TOPIC_COLOR
    }
}

// ---------------------------------------------------------------- validation

/// A valid forum `chat_id`: a non-zero `int53` (forum supergroup chats use negative ids in TDLib,
/// so the sign is not restricted here).
pub fn is_valid_chat_id(id: i64) -> bool {
    id != 0 && id.unsigned_abs() <= 9_007_199_254_740_991
}

/// A valid existing forum `topic_id` must be strictly positive.
pub fn is_valid_topic_id(id: i32) -> bool {
    id > 0
}

/// A topic name must contain visible text on one line and be at most 128 characters.
pub fn is_valid_topic_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().take(129).count() <= 128
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

// ---------------------------------------------------------------- coordinator

struct PendingAction {
    epoch: AuthEpoch,
    action: AdminAction,
    deadline: Instant,
    token: String,
}

/// The bounded, exact-correlated forum-topic admin coordinator. Pure decision layer; it owns no
/// topic-list state, never marks anything, and never sends or renders.
pub struct ForumAdmin {
    cfg: Config,
    ready: bool,
    epoch: AuthEpoch,
    pending: HashMap<String, PendingAction>,
    next_token: u64,
}

impl Default for ForumAdmin {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl ForumAdmin {
    /// Create a coordinator with the given tuning.
    pub fn new(cfg: Config) -> Self {
        ForumAdmin {
            cfg,
            ready: false,
            epoch: AuthEpoch(0),
            pending: HashMap::new(),
            next_token: 0,
        }
    }

    // ------------------------------------------------------------- queries

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn epoch(&self) -> AuthEpoch {
        self.epoch
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|p| p.deadline).min()
    }

    // ------------------------------------------------------ auth lifecycle

    /// Mark auth as not ready: release every outstanding action and reset. Returns nothing (the
    /// host is already tearing down its panel on auth loss).
    pub fn set_auth_not_ready(&mut self) {
        self.ready = false;
        self.pending.clear();
    }

    /// Mark auth as ready and advance the epoch. Any stale pended action is released (a late reply
    /// from a prior session is ignored), so no actions are re-submitted here.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending.clear();
        Vec::new()
    }

    /// Alias of [`ForumAdmin::set_auth_not_ready`]: release deadlines and reset.
    pub fn reset(&mut self) {
        self.set_auth_not_ready();
    }

    // ------------------------------------------------------ explicit submits

    /// Explicitly create a topic. Refuses (no request) if auth is not ready, `can_manage` is false,
    /// the chat id is invalid, or the name is not 1..=128 characters.
    pub fn create_topic(
        &mut self,
        chat_id: i64,
        name: &str,
        is_name_implicit: bool,
        icon_color: Option<i32>,
        can_manage: bool,
    ) -> Vec<Command> {
        let action = AdminAction::Create {
            chat_id,
            name: name.to_string(),
        };
        if let Some(reason) = self.deny_reason(&action, can_manage, is_valid_topic_name(name)) {
            return vec![Command::Denied {
                action,
                why: reason,
            }];
        }
        let color = normalize_icon_color(icon_color.unwrap_or(DEFAULT_TOPIC_COLOR));
        let token = self.fresh_token();
        let wire = create_forum_topic_json(chat_id, name, is_name_implicit, color, 0, &token);
        self.insert_pending(
            token.clone(),
            PendingAction {
                epoch: self.epoch,
                action: action.clone(),
                deadline: Instant::now() + self.cfg.fetch_timeout,
                token: token.clone(),
            },
        );
        vec![Command::Send(wire)]
    }

    /// Explicitly rename an existing topic (the host must supply a positive `topic_id` and the
    /// live `can_manage` permission). No optimistic rename: the host re-reads after [`Command::Accepted`].
    pub fn rename_topic(
        &mut self,
        chat_id: i64,
        topic_id: i32,
        new_name: &str,
        can_manage: bool,
    ) -> Vec<Command> {
        let action = AdminAction::Rename {
            chat_id,
            topic_id,
            new_name: new_name.to_string(),
        };
        if let Some(reason) = self.deny_reason(&action, can_manage, is_valid_topic_name(new_name)) {
            return vec![Command::Denied {
                action,
                why: reason,
            }];
        }
        let token = self.fresh_token();
        let wire = edit_forum_topic_json(chat_id, topic_id, new_name, false, 0, &token);
        self.insert_pending(
            token.clone(),
            PendingAction {
                epoch: self.epoch,
                action: action.clone(),
                deadline: Instant::now() + self.cfg.fetch_timeout,
                token: token.clone(),
            },
        );
        vec![Command::Send(wire)]
    }

    /// Explicitly close an existing topic.
    pub fn close_topic(&mut self, chat_id: i64, topic_id: i32, can_manage: bool) -> Vec<Command> {
        self.toggle_closed(chat_id, topic_id, true, can_manage)
    }

    /// Explicitly reopen an existing topic.
    pub fn reopen_topic(&mut self, chat_id: i64, topic_id: i32, can_manage: bool) -> Vec<Command> {
        self.toggle_closed(chat_id, topic_id, false, can_manage)
    }

    /// Single entry point that maps a typed [`AdminAction`] (for example, the output of the admin
    /// panel) to the matching explicit submit, using the host-supplied live [`Permissions`].
    ///
    /// Only a [`AdminAction::Create`] is gated on `perms.can_create`; every existing-topic action is
    /// gated on `perms.can_manage`. A create uses the default topic icon and `is_name_implicit:
    /// false` — call [`ForumAdmin::create_topic`] directly if you need a specific icon.
    ///
    /// The permission is never inferred: the host passes the flags it derived this frame, and a
    /// `false` flag (or auth not ready / invalid scope / invalid name) refuses the submit with
    /// [`Command::Denied`] and sends nothing.
    pub fn submit(&mut self, action: AdminAction, perms: Permissions) -> Vec<Command> {
        match action {
            AdminAction::Create { chat_id, name } => {
                self.create_topic(chat_id, &name, false, None, perms.can_create)
            }
            AdminAction::Rename {
                chat_id,
                topic_id,
                new_name,
            } => self.rename_topic(chat_id, topic_id, &new_name, perms.can_manage),
            AdminAction::Close { chat_id, topic_id } => {
                self.close_topic(chat_id, topic_id, perms.can_manage)
            }
            AdminAction::Reopen { chat_id, topic_id } => {
                self.reopen_topic(chat_id, topic_id, perms.can_manage)
            }
        }
    }

    fn toggle_closed(
        &mut self,
        chat_id: i64,
        topic_id: i32,
        closed: bool,
        can_manage: bool,
    ) -> Vec<Command> {
        let action = if closed {
            AdminAction::Close { chat_id, topic_id }
        } else {
            AdminAction::Reopen { chat_id, topic_id }
        };
        // For close/reopen there is no name to validate.
        if let Some(reason) = self.deny_reason(&action, can_manage, true) {
            return vec![Command::Denied {
                action,
                why: reason,
            }];
        }
        let token = self.fresh_token();
        let wire = toggle_forum_topic_is_closed_json(chat_id, topic_id, closed, &token);
        self.insert_pending(
            token.clone(),
            PendingAction {
                epoch: self.epoch,
                action: action.clone(),
                deadline: Instant::now() + self.cfg.fetch_timeout,
                token: token.clone(),
            },
        );
        vec![Command::Send(wire)]
    }

    /// The shared reason a submit is refused before sending, or `None` to allow it. Enforces the
    /// host-supplied live permission and the positive-selected-scope/name validation.
    fn deny_reason(
        &self,
        action: &AdminAction,
        can_manage: bool,
        name_valid: bool,
    ) -> Option<String> {
        if !self.ready {
            return Some("auth isn't ready".to_string());
        }
        if !can_manage {
            return Some("no manage permission".to_string());
        }
        if !is_valid_chat_id(action.chat_id()) {
            return Some("invalid chat id".to_string());
        }
        if let Some(topic_id) = action.topic_id()
            && !is_valid_topic_id(topic_id)
        {
            return Some("invalid topic id".to_string());
        }
        if !name_valid {
            return Some("name must be 1–128 characters".to_string());
        }
        if self.pending.len() >= self.cfg.max_pending
            || self.pending.values().any(|p| {
                p.action.chat_id() == action.chat_id() && p.action.topic_id() == action.topic_id()
            })
        {
            return Some("an update is already pending".to_string());
        }
        None
    }

    // ------------------------------------------------------ reply routing

    /// Route a raw reply; exact correlation by token + current epoch. A reply with no `@extra`, or
    /// with a token no longer outstanding (or from a stale epoch), is ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(pending) = self.pending.remove(extra) else {
            return Vec::new();
        };
        if pending.epoch != self.epoch {
            return Vec::new(); // stale epoch: discard
        }
        if pending.deadline <= Instant::now() {
            return vec![Command::Failed {
                action: pending.action,
                failure: FetchFailure::Timeout,
            }];
        }
        self.resolve(pending, &v)
    }

    /// Advance the clock and release any action whose deadline passed (fails it closed).
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let overdue: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        let mut cmds = Vec::new();
        for token in overdue {
            if let Some(p) = self.pending.remove(&token)
                && p.epoch == self.epoch
            {
                cmds.push(Command::Failed {
                    action: p.action,
                    failure: FetchFailure::Timeout,
                });
            }
        }
        cmds
    }

    // ------------------------------------------------------------ internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }

    fn insert_pending(&mut self, token: String, pending: PendingAction) {
        self.pending.insert(token, pending);
    }

    fn resolve(&mut self, pending: PendingAction, v: &Value) -> Vec<Command> {
        match classify_reply(&pending.action, v) {
            Ok(created) => vec![Command::Accepted {
                action: pending.action,
                created,
            }],
            Err(failure) => vec![Command::Failed {
                action: pending.action,
                failure,
            }],
        }
    }
}

// ---------------------------------------------------------------- decoding

/// Classify a correlated reply into success (and, for a create, the authoritative created topic)
/// or a failure. Only the exact expected `@type` is a success: `forumTopicInfo` for create,
/// `ok` for rename/close/reopen. An `error` object is a failure.
fn classify_reply(action: &AdminAction, v: &Value) -> Result<Option<TopicCreated>, FetchFailure> {
    let expected = match action {
        AdminAction::Create { .. } => "forumTopicInfo",
        _ => "ok",
    };
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "error" => Err(FetchFailure::Error(parse_td_error(v))),
        "forumTopicInfo" if expected == "forumTopicInfo" => parse_created_topic(v)
            .filter(|topic| topic.chat_id == action.chat_id())
            .map(Some)
            .ok_or_else(|| FetchFailure::Malformed("Created topic did not match this chat".into())),
        "ok" if expected == "ok" => Ok(None),
        other => Err(FetchFailure::Unrecognized(other.to_string())),
    }
}

/// Decode the authoritative `forumTopicInfo` object from a `createForumTopic` reply. Returns
/// `None` if the required topic identity is absent or malformed.
fn parse_created_topic(v: &Value) -> Option<TopicCreated> {
    let topic_id = i32::try_from(v["forum_topic_id"].as_i64()?).ok()?;
    let name = v["name"].as_str()?;
    if !is_valid_topic_id(topic_id) || !is_valid_topic_name(name) {
        return None;
    }
    Some(TopicCreated {
        chat_id: v["chat_id"].as_i64()?,
        topic_id,
        name: name.to_owned(),
        creation_date: v.get("creation_date").and_then(Value::as_i64).unwrap_or(0),
        is_general: bool_field(v, "is_general"),
        is_closed: bool_field(v, "is_closed"),
    })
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

fn bool_field(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    fn cmd_string(cmd: &Command) -> String {
        match cmd {
            Command::Send(s) => s.clone(),
            other => panic!("expected Send, got {other:?}"),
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

    fn send_extra(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@extra").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type": "ok", "@extra": extra}).to_string()
    }

    fn error_reply(extra: &str) -> String {
        json!({"@type": "error", "@extra": extra, "code": 400, "message": "bad topic"}).to_string()
    }

    fn created_reply(extra: &str, topic_id: i32) -> String {
        json!({
            "@type": "forumTopicInfo",
            "@extra": extra,
            "chat_id": 5,
            "forum_topic_id": topic_id,
            "name": "My topic",
            "icon": {"@type": "forumTopicIcon", "color": 0, "custom_emoji_id": "0"},
            "creation_date": 1_752_000_000,
            "creator_id": {"@type": "messageSenderUser", "user_id": 1},
            "is_general": false,
            "is_outgoing": false,
            "is_closed": false,
            "is_hidden": false,
            "is_name_implicit": false,
        })
        .to_string()
    }

    #[test]
    fn request_builders_are_exact_and_echo_extra() {
        let c = create_forum_topic_json(5, "hello", false, 0x6FB9F0, 0, "fzfa0");
        let v: Value = serde_json::from_str(&c).unwrap();
        assert_eq!(v["@type"], "createForumTopic");
        assert_eq!(v["@extra"], "fzfa0");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["name"], "hello");
        assert_eq!(v["is_name_implicit"], false);
        // int64 custom_emoji_id is a JSON string; color is an int32 number.
        assert_eq!(v["icon"]["@type"], "forumTopicIcon");
        assert_eq!(v["icon"]["color"], 0x6FB9F0);
        assert_eq!(v["icon"]["custom_emoji_id"], "0");

        let e = edit_forum_topic_json(5, 9, "new", false, 0, "fzfa1");
        let v: Value = serde_json::from_str(&e).unwrap();
        assert_eq!(v["@type"], "editForumTopic");
        assert_eq!(v["@extra"], "fzfa1");
        assert_eq!(v["forum_topic_id"], 9);
        assert_eq!(v["name"], "new");
        assert_eq!(v["edit_icon_custom_emoji"], false);
        assert_eq!(v["icon_custom_emoji_id"], "0");

        let t = toggle_forum_topic_is_closed_json(5, 9, true, "fzfa2");
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["@type"], "toggleForumTopicIsClosed");
        assert_eq!(v["@extra"], "fzfa2");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["forum_topic_id"], 9);
        assert_eq!(v["is_closed"].as_bool(), Some(true));
    }

    #[test]
    fn icon_color_normalization_never_emits_an_invalid_color() {
        assert_eq!(normalize_icon_color(0x6FB9F0), 0x6FB9F0);
        assert_eq!(normalize_icon_color(0xFFD67E), 0xFFD67E);
        assert_eq!(normalize_icon_color(0xDEAD), DEFAULT_TOPIC_COLOR);
    }

    #[test]
    fn validation_rejects_bad_scope_and_names() {
        assert!(is_valid_chat_id(-42));
        assert!(is_valid_chat_id(5));
        assert!(!is_valid_chat_id(0));
        assert!(is_valid_topic_id(9));
        assert!(!is_valid_topic_id(0));
        assert!(!is_valid_topic_id(-1));
        assert!(is_valid_topic_name("abc"));
        assert!(is_valid_topic_name("x"));
        assert!(!is_valid_topic_name(""));
        assert!(!is_valid_topic_name("   "));
        assert!(!is_valid_topic_name("foo\nbar"));
        assert!(!is_valid_topic_name("foo\u{2028}bar"));
        assert!(is_valid_topic_name("予定 📅"));
        assert!(!is_valid_topic_name(&"z".repeat(129)));
    }

    #[test]
    fn submit_refuses_without_permission_or_bad_input() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let no_perm = admin.create_topic(5, "a", false, None, false);
        assert!(matches!(
            no_perm[0],
            Command::Denied { ref why, .. } if why.contains("permission")
        ));

        let bad_name = admin.create_topic(5, "", false, None, true);
        assert!(matches!(
            bad_name[0],
            Command::Denied { ref why, .. } if why.contains("name")
        ));

        let bad_topic = admin.rename_topic(5, 0, "a", true);
        assert!(matches!(
            bad_topic[0],
            Command::Denied { ref why, .. } if why.contains("topic id")
        ));

        // Not ready -> denied.
        let not_ready = ForumAdmin::new(cfg()).create_topic(5, "a", false, None, true);
        assert!(matches!(not_ready[0], Command::Denied { .. }));
    }

    #[test]
    fn create_submits_and_accepts_with_confirmed_topic() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let cmds = admin.create_topic(5, "hello", false, None, true);
        assert_eq!(cmds.len(), 1);
        assert_eq!(send_type(&cmds[0]).as_deref(), Some("createForumTopic"));
        let extra = send_extra(&cmds[0]).unwrap();
        assert!(extra.starts_with(TOKEN_PREFIX));
        assert_eq!(admin.pending_count(), 1);

        let out = admin.on_reply(&created_reply(&extra, 77));
        assert!(matches!(
            out[0],
            Command::Accepted { ref action, ref created } if
                matches!(action, AdminAction::Create { name: n, .. } if n == "hello")
                && created.as_ref().is_some_and(|t| t.topic_id == 77 && t.name == "My topic")
        ));
        assert_eq!(admin.pending_count(), 0);
    }

    #[test]
    fn rename_and_toggle_correlate_exactly_and_fail_on_error() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();

        // Rename -> ok accepted.
        let rename = admin.rename_topic(5, 9, "new", true);
        let extra = send_extra(&rename[0]).unwrap();
        let out = admin.on_reply(&ok_reply(&extra));
        assert!(matches!(out[0], Command::Accepted { created: None, .. }));

        // Close -> error fails.
        let close = admin.close_topic(5, 9, true);
        let extra = send_extra(&close[0]).unwrap();
        let out = admin.on_reply(&error_reply(&extra));
        assert!(matches!(
            out[0],
            Command::Failed { failure: FetchFailure::Error(ref e), .. } if e.code == 400
        ));
    }

    #[test]
    fn close_and_reopen_emit_opposite_flags_and_both_deny_bad_topic() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();

        let close = admin.close_topic(5, 9, true);
        let v: Value = serde_json::from_str(&cmd_string(&close[0])).unwrap();
        assert_eq!(v["is_closed"].as_bool(), Some(true));
        assert!(matches!(
            admin.reopen_topic(5, 9, true)[0],
            Command::Denied { .. }
        ));
        admin.on_reply(&ok_reply(&send_extra(&close[0]).unwrap()));

        let reopen = admin.reopen_topic(5, 9, true);
        let v: Value = serde_json::from_str(&cmd_string(&reopen[0])).unwrap();
        assert_eq!(v["is_closed"].as_bool(), Some(false));

        let bad = admin.close_topic(5, 0, true);
        assert!(matches!(bad[0], Command::Denied { .. }));
    }

    #[test]
    fn create_response_requires_the_exact_chat_and_positive_topic() {
        for reply in [(6, 9), (5, 0)] {
            let mut admin = ForumAdmin::new(cfg());
            admin.set_auth_ready();
            let command = admin.create_topic(5, "a", false, None, true);
            let extra = send_extra(&command[0]).unwrap();
            let mut v: Value = serde_json::from_str(&created_reply(&extra, reply.1)).unwrap();
            v["chat_id"] = json!(reply.0);
            assert!(matches!(
                admin.on_reply(&v.to_string())[0],
                Command::Failed {
                    failure: FetchFailure::Malformed(_),
                    ..
                }
            ));
        }
    }

    #[test]
    fn tick_times_out_an_action_and_fails_closed() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let start = Instant::now();
        admin.create_topic(5, "a", false, None, true);
        let out = admin.tick(start + cfg().fetch_timeout + Duration::from_secs(1));
        assert!(matches!(
            out[0],
            Command::Failed {
                failure: FetchFailure::Timeout,
                ..
            }
        ));
        assert_eq!(admin.pending_count(), 0);
    }

    #[test]
    fn stale_epoch_reply_is_ignored_after_reset() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let cmds = admin.create_topic(5, "a", false, None, true);
        let extra = send_extra(&cmds[0]).unwrap();
        // Auth cycle releases the pending action and advances the epoch.
        admin.set_auth_ready();
        assert_eq!(admin.pending_count(), 0);
        assert!(admin.on_reply(&ok_reply(&extra)).is_empty());
    }

    #[test]
    fn foreign_token_is_ignored_but_correct_token_completes() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        admin.create_topic(5, "a", false, None, true);
        // A token that is not outstanding is ignored; the action stays in flight.
        assert!(admin.on_reply(&ok_reply("fzfaNotThere")).is_empty());
        assert_eq!(admin.pending_count(), 1);
        // The exact outstanding token completes the action and releases the pending slot.
        assert!(!admin.on_reply(&ok_reply("fzfa0")).is_empty());
        assert_eq!(admin.pending_count(), 0);
    }

    #[test]
    fn auth_not_ready_clears_pending_and_denies() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        admin.create_topic(5, "a", false, None, true);
        assert_eq!(admin.pending_count(), 1);
        admin.set_auth_not_ready();
        assert_eq!(admin.pending_count(), 0);
        let cmds = admin.create_topic(5, "a", false, None, true);
        assert!(matches!(cmds[0], Command::Denied { .. }));
    }

    #[test]
    fn submit_maps_create_only_through_can_create_gate() {
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();

        // `can_create` alone is enough to create (manage is irrelevant for a create).
        let cmds = admin.submit(
            AdminAction::Create {
                chat_id: 5,
                name: "hello".into(),
            },
            Permissions {
                can_create: true,
                can_manage: false,
            },
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(send_type(&cmds[0]).as_deref(), Some("createForumTopic"));
        assert_eq!(admin.pending_count(), 1);
        let extra = send_extra(&cmds[0]).unwrap();
        let out = admin.on_reply(&created_reply(&extra, 77));
        assert!(matches!(
            out[0],
            Command::Accepted {
                created: Some(_),
                ..
            }
        ));

        // Without `can_create`, even full manage rights do not allow a create -> denied, nothing sent.
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let denied = admin.submit(
            AdminAction::Create {
                chat_id: 5,
                name: "hello".into(),
            },
            Permissions {
                can_create: false,
                can_manage: true,
            },
        );
        assert!(matches!(denied[0], Command::Denied { .. }));
        assert_eq!(admin.pending_count(), 0);
    }

    #[test]
    fn submit_maps_existing_actions_only_through_can_manage_gate() {
        // Rename
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let rename = admin.submit(
            AdminAction::Rename {
                chat_id: 5,
                topic_id: 9,
                new_name: "new".into(),
            },
            Permissions {
                can_create: true,
                can_manage: true,
            },
        );
        assert_eq!(send_type(&rename[0]).as_deref(), Some("editForumTopic"));

        // Close
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let close = admin.submit(
            AdminAction::Close {
                chat_id: 5,
                topic_id: 9,
            },
            Permissions {
                can_create: false,
                can_manage: true,
            },
        );
        assert_eq!(
            send_type(&close[0]).as_deref(),
            Some("toggleForumTopicIsClosed")
        );
        let c: Value = serde_json::from_str(&cmd_string(&close[0])).unwrap();
        assert_eq!(c["is_closed"].as_bool(), Some(true));

        // Reopen
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let reopen = admin.submit(
            AdminAction::Reopen {
                chat_id: 5,
                topic_id: 9,
            },
            Permissions {
                can_create: false,
                can_manage: true,
            },
        );
        let r: Value = serde_json::from_str(&cmd_string(&reopen[0])).unwrap();
        assert_eq!(r["is_closed"].as_bool(), Some(false));

        // Without can_manage, a rename and a close are denied (even with create rights).
        let mut admin = ForumAdmin::new(cfg());
        admin.set_auth_ready();
        let denied = admin.submit(
            AdminAction::Rename {
                chat_id: 5,
                topic_id: 9,
                new_name: "new".into(),
            },
            Permissions {
                can_create: true,
                can_manage: false,
            },
        );
        assert!(matches!(denied[0], Command::Denied { .. }));
        let denied = admin.submit(
            AdminAction::Close {
                chat_id: 5,
                topic_id: 9,
            },
            Permissions {
                can_create: true,
                can_manage: false,
            },
        );
        assert!(matches!(denied[0], Command::Denied { .. }));
        assert_eq!(admin.pending_count(), 0);
    }
}
