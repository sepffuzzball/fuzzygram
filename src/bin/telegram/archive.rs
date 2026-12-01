//! Typed, bounded TDLib archived-chat-list requests, replies and UI helpers.
//!
//! This is the Archive slice of the chat-list landing. It is deliberately
//! **self-contained**: it consumes already-deserialised `serde_json::Value`
//! objects (or raw JSON strings for the coordinator) and never touches any
//! shared `model` / `parse` / `session` module. It models only what the pinned
//! `td_api.tl` actually describes for the Archive chat list:
//!
//! * [`ChatList`] (`chatListMain` / `chatListArchive` / `chatListFolder`),
//!   plus an [`ArchivedChat`] row and an [`ArchivedSnapshot`] for display;
//! * request builders for `loadChats` (chatListArchive), `getChats`
//!   (chatListArchive), `getChatListsToAddChat`, and the *only* explicit
//!   mutation used here, `addChatToList` (archive = chatListArchive,
//!   unarchive = chatListMain);
//! * strict parsers for the `chatLists` and `chats` replies, with bounded
//!   int53 chat ids and a strict 404 "all chats loaded" terminal detection;
//! * a bounded [`ArchiveCoordinator`] that correlates every request↔reply by a
//!   unique `fzcl` `@extra`, scopes to the auth epoch, never mutates
//!   optimistically, and surfaces only generic outcomes.
//!
//! ## Archive / unarchive is the only mutation here — and it is gated
//!
//! The pinned schema explicitly directs callers to call `getChatListsToAddChat`
//! **before** `addChatToList`. This module does exactly that: the coordinator's
//! [`ArchiveCoordinator::archive`] / [`ArchiveCoordinator::unarchive`] issue the
//! allow-list preflight first, and only dispatch the `addChatToList` mutation
//! when the resolved allow-list actually contains the intended target list. No
//! optimistic mutation: the snapshot is only changed by server replies
//! (`getChats` / `chats`) and by authoritative `updateChatAddedToList` /
//! `updateChatRemovedFromList` / `updateChatPosition` (archive) / `updateNewChat`
//! events — never by assuming an archive/unarchive succeeded before the server
//! confirms.
//!
//! ## Standalone (non-coordinator) surface
//!
//! A caller that prefers to drive the two steps itself can use the pure
//! helpers directly: issue [`get_chat_lists_request`], read the allow-list with
//! [`parse_chat_lists_reply`], decide with [`can_archive`] /
//! [`can_unarchive`], then send [`archive_request`] / [`unarchive_request`].
//! The coordinator simply automates that same exact correlated sequence.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix dedicated to this coordinator. It does not collide
/// with any other coordinator namespace (`fz`, `fzg`, `fzr`, `fzs`, `fzq`,
/// `fza`, `fzf`, `fzdt`, `fzpin`, `fzpreview`, `fzds`, `fzip`, `fzra`, `fzpo`,
/// `fzfw`, `fzsp`, `fzap`, `fzcp`, `fzpc`), none of which start with `fzcl`.
pub const EXTRA_PREFIX: &str = "fzcl";

/// Default page size when the caller does not specify one.
pub const DEFAULT_PAGE: i32 = 50;
/// Maximum page size sent to `loadChats` / `getChats`. TDLib may return fewer
/// even when more exist, and may ignore larger values, so this is clamped.
pub const MAX_PAGE: i32 = 100;

/// Hard bound on archived rows retained in memory. The snapshot is truncated to
/// this after every merge, so the coordinator's memory is bounded regardless of
/// how many chats the account has archived.
pub const MAX_ITEMS: usize = 200;

/// Default time-to-live for a pending request before it is dropped.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Largest magnitude accepted for a TDLib `int53` id.
const INT53_MAX: i64 = (1_i64 << 53) - 1;

/// A `loadChats` that repeatedly returns `ok` without introducing any new
/// archived member is treated as terminal. This bounds against a server that
/// keeps saying `ok` while yielding nothing new, without a single unlucky page
/// ending pagination prematurely. (The authoritative terminal remains the 404
/// error; this is only a safety bound, so it is lenient.)
const NO_GROWTH_LIMIT: u32 = 2;

/// Process-global counter so a token is never recycled across coordinator
/// instances or accounts. Exhaustion fails closed (returns `None`) rather than
/// wrapping and reusing an `@extra`.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this archived-list coordinator.
#[must_use]
pub fn is_archive_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// Allocate a fresh correlated `@extra` token. `None` only on counter
/// exhaustion (fail closed; the caller should not send).
fn fresh_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

fn clamp_limit(limit: i32) -> i32 {
    limit.clamp(1, MAX_PAGE)
}

// ---------------------------------------------------------------- chat list

/// A TDLib `ChatList` (the list a chat may live in / be added to).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatList {
    /// `chatListMain`.
    Main,
    /// `chatListArchive`.
    Archive,
    /// `chatListFolder` with a folder id.
    Folder { folder_id: i32 },
}

impl ChatList {
    #[must_use]
    pub fn is_archive(&self) -> bool {
        matches!(self, ChatList::Archive)
    }

    #[must_use]
    pub fn is_main(&self) -> bool {
        matches!(self, ChatList::Main)
    }

    /// The JSON `ChatList` object to send back to TDLib (e.g. in `addChatToList`).
    pub fn td_value(&self) -> Value {
        match self {
            ChatList::Main => json!({"@type": "chatListMain"}),
            ChatList::Archive => json!({"@type": "chatListArchive"}),
            ChatList::Folder { folder_id } => {
                json!({"@type": "chatListFolder", "chat_folder_id": folder_id})
            }
        }
    }
}

/// Strict parse of a `ChatList` object. `None` for any other/unknown `@type`.
pub fn parse_chat_list(v: &Value) -> Option<ChatList> {
    match type_str(v)? {
        "chatListMain" => Some(ChatList::Main),
        "chatListArchive" => Some(ChatList::Archive),
        "chatListFolder" => Some(ChatList::Folder {
            folder_id: v
                .get("chat_folder_id")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())?,
        }),
        _ => None,
    }
}

/// Strict parse of a `chatLists` reply (the result of `getChatListsToAddChat`).
/// Returns the chat lists the chat can be added to. Unknown/foreign list objects
/// are dropped (fail closed — an unrecognised list is never treated as addable).
pub fn parse_chat_lists_reply(v: &Value) -> Option<Vec<ChatList>> {
    if type_str(v) != Some("chatLists") {
        return None;
    }
    let lists = v.get("chat_lists")?.as_array()?;
    Some(lists.iter().filter_map(parse_chat_list).collect())
}

/// Whether the resolved allow-list permits archiving (adding the chat to the
/// Archive list). Only a positively-present `chatListArchive` counts.
#[must_use]
pub fn can_archive(allow: &[ChatList]) -> bool {
    allow.iter().any(ChatList::is_archive)
}

/// Whether the resolved allow-list permits unarchiving (adding the chat to the
/// Main list). Only a positively-present `chatListMain` counts.
#[must_use]
pub fn can_unarchive(allow: &[ChatList]) -> bool {
    allow.iter().any(ChatList::is_main)
}

// ---------------------------------------------------------------- archived row

/// A validated, bounded archived-chat row for display. `order` is `None` until a
/// real archive-list position is observed; rows with unknown order are kept at
/// the tail in their insertion order (a stable, deterministic fallback) until a
/// position arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedChat {
    /// The `int53` chat id (nonzero, validated).
    pub id: i64,
    /// Bounded human title (never longer than 96 chars).
    pub title: String,
    /// The archive-list order, if positively observed.
    pub order: Option<i64>,
    /// Whether the chat is pinned within the Archive list.
    pub is_pinned: bool,
    /// The unread count, if any.
    pub unread_count: i64,
    /// A short human label for the last message, or `None` for media/unknown.
    pub last_message: Option<String>,
}

impl ArchivedChat {
    /// A bounded human label for a row (the title, or an id fallback).
    #[must_use]
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            format!("Chat {}", self.id)
        } else {
            self.title.clone()
        }
    }

    /// Create a bare placeholder for a chat id whose details are not yet known
    /// (e.g. from a `getChats` id-only reply).
    fn placeholder(id: i64) -> Self {
        ArchivedChat {
            id,
            title: String::new(),
            order: None,
            is_pinned: false,
            unread_count: 0,
            last_message: None,
        }
    }
}

/// A bounded, ordered snapshot of the archived list for rendering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchivedSnapshot {
    /// Ordered (by archive position, then id) rows, bounded by [`MAX_ITEMS`].
    pub items: Vec<ArchivedChat>,
    /// Whether all archived chats are known to be loaded (a 404 from
    /// `loadChats`, or the bounded no-growth heuristic).
    pub terminal: bool,
    /// Whether a list load (getChats/loadChats) is currently in flight.
    pub loading: bool,
    /// A generic last-load failure note (never raw TDLib text).
    pub error: Option<String>,
    /// Approximate total from the last `chats` reply, if any.
    pub total_hint: Option<i32>,
}

// ---------------------------------------------------------------- parsers

/// Strict `int53` (JSON number only, within the safe-integer range). Nonzero
/// chat ids only; malformed/out-of-range ids are dropped (fail closed).
fn int53_at(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

/// Parse an `order` (int64) that TDLib may serialize as a number or a string.
fn order_i64(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// A bounded human label for a message content object (never the raw URL/JSON).
fn content_label(content: &Value, is_outgoing: bool) -> String {
    // Calls and stories can only be described with message-level state (`is_outgoing`,
    // `via_mention`); route them through the shared label helper so no raw `@type`
    // escape is ever shown.
    if let Some(label) = crate::telegram::parse::content_friendly_label(content, is_outgoing) {
        return label;
    }
    match type_str(content) {
        Some("messageText") => content
            .get("text")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(140)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect(),
        Some("messagePhoto") => "Photo".into(),
        Some("messageVideo") => "Video".into(),
        Some("messageAnimation") => "GIF".into(),
        Some("messageSticker") => "Sticker".into(),
        Some("messageDocument") => "File".into(),
        Some("messageAudio") => "Audio".into(),
        Some("messageVoiceNote") => "Voice".into(),
        Some("messagePoll") => "Poll".into(),
        _ => "Message".into(),
    }
}

/// Find an Archive-list position within a `chat.positions` array. Returns
/// `(order, is_pinned)` only when a genuine nonzero archive order is present;
/// an order of 0 means the chat is not in the list and yields `None`.
fn archive_position(chat: &Value) -> Option<(i64, bool)> {
    let positions = chat.get("positions")?.as_array()?;
    for pos in positions {
        let list = pos.get("list")?;
        if list.get("@type").and_then(Value::as_str) == Some("chatListArchive") {
            let order = order_i64(pos, "order").unwrap_or(0);
            if order == 0 {
                return None;
            }
            return Some((order, bool_at(pos, "is_pinned")));
        }
    }
    None
}

/// Strict parse of a `chat` object **as an archived row**. Returns `None` when
/// the chat has no Archive-list position (i.e. it is not archived), or when its
/// id is not a valid nonzero int53.
pub fn parse_archived_chat(v: &Value) -> Option<ArchivedChat> {
    if type_str(v) != Some("chat") {
        return None;
    }
    let id = int53_at(v, "id").filter(|id| *id != 0)?;
    let (order, is_pinned) = archive_position(v)?;
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(96)
        .collect();
    let unread_count = v.get("unread_count").and_then(Value::as_i64).unwrap_or(0);
    let last_message = v
        .get("last_message")
        .and_then(|m| {
            let is_outgoing = bool_at(m, "is_outgoing");
            m.get("content").map(|c| content_label(c, is_outgoing))
        })
        .filter(|s| !s.is_empty());
    Some(ArchivedChat {
        id,
        title,
        order: Some(order),
        is_pinned,
        unread_count,
        last_message,
    })
}

/// A bounded `chats` reply: the ordered beginning of a chat list plus an
/// approximate total. Ids are strictly validated (nonzero int53).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatsPage {
    pub total_count: i32,
    pub chat_ids: Vec<i64>,
}

/// Strict parse of a bare `int53` JSON number (not an object).
fn int53_value(item: &Value) -> Option<i64> {
    match item {
        Value::Number(n) => {
            let x = n.as_i64()?;
            (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
        }
        _ => None,
    }
}

/// Strict parse of a `chats` reply (the result of `getChats`). Malformed /
/// out-of-range / zero ids are dropped; anything else yields `None`.
pub fn parse_chats_reply(v: &Value) -> Option<ChatsPage> {
    if type_str(v) != Some("chats") {
        return None;
    }
    let ids = v
        .get("chat_ids")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(int53_value)
        .filter(|id| *id != 0)
        .collect();
    let total_count = v
        .get("total_count")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|t| *t >= 0)
        .unwrap_or(0);
    Some(ChatsPage {
        total_count,
        chat_ids: ids,
    })
}

/// Whether a reply is an `error` carrying the given code (e.g. 404 terminal).
#[must_use]
pub fn is_error_code(v: &Value, code: i64) -> bool {
    type_str(v) == Some("error") && v.get("code").and_then(Value::as_i64) == Some(code)
}

/// Whether a reply is a plain `ok`.
#[must_use]
pub fn is_ok(v: &Value) -> bool {
    type_str(v) == Some("ok")
}

// ---------------------------------------------------------------- requests

/// `loadChats` for the Archive list. Returns a 404 `error` when all archived
/// chats are already loaded (the terminal condition).
pub fn load_archived_request(extra: &str, limit: i32) -> String {
    let limit = clamp_limit(limit);
    json!({
        "@type": "loadChats",
        "@extra": extra,
        "chat_list": {"@type": "chatListArchive"},
        "limit": limit,
    })
    .to_string()
}

/// `getChats` for the Archive list. Informational: returns the ordered
/// *beginning* of the archive list, plus `total_count` and ids.
pub fn get_archived_request(extra: &str, limit: i32) -> String {
    let limit = clamp_limit(limit);
    json!({
        "@type": "getChats",
        "@extra": extra,
        "chat_list": {"@type": "chatListArchive"},
        "limit": limit,
    })
    .to_string()
}

/// `getChatListsToAddChat` — the allow-list preflight the pinned schema requires
/// before `addChatToList`. Returns a `chatLists` reply.
pub fn get_chat_lists_request(extra: &str, chat_id: i64) -> String {
    json!({
        "@type": "getChatListsToAddChat",
        "@extra": extra,
        "chat_id": chat_id,
    })
    .to_string()
}

/// Explicit `addChatToList` request to the given list. Only ever used here for
/// Archive (archive) or Main (unarchive).
pub fn add_chat_to_list_request(extra: &str, chat_id: i64, list: ChatList) -> String {
    json!({
        "@type": "addChatToList",
        "@extra": extra,
        "chat_id": chat_id,
        "chat_list": list.td_value(),
    })
    .to_string()
}

/// Archive a chat: `addChatToList` to `chatListArchive`.
pub fn archive_request(extra: &str, chat_id: i64) -> String {
    add_chat_to_list_request(extra, chat_id, ChatList::Archive)
}

/// Unarchive a chat: `addChatToList` to `chatListMain`.
pub fn unarchive_request(extra: &str, chat_id: i64) -> String {
    add_chat_to_list_request(extra, chat_id, ChatList::Main)
}

/// Whether `chat_id` is a sane nonzero int53 target for a mutation.
#[must_use]
pub fn valid_chat_id(chat_id: i64) -> bool {
    chat_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&chat_id)
}

// ---------------------------------------------------------------- coordinator

/// The archive/unarchive intent the coordinator is driving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    Archive,
    Unarchive,
}

impl Intent {
    fn target_list(&self) -> ChatList {
        match self {
            Intent::Archive => ChatList::Archive,
            Intent::Unarchive => ChatList::Main,
        }
    }

    fn noun(&self) -> &'static str {
        match self {
            Intent::Archive => "Archive",
            Intent::Unarchive => "Unarchive",
        }
    }

    fn deny_note(&self) -> String {
        match self {
            Intent::Archive => "Can’t archive this chat.".to_string(),
            Intent::Unarchive => "Can’t unarchive this chat.".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListAction {
    /// A `getChats` refresh (authoritative ordered beginning).
    Refresh,
    /// A `loadChats` page (streams more via updates).
    More,
}

struct ListPending {
    extra: String,
    epoch: u64,
    action: ListAction,
    deadline: Instant,
    /// Item count / fingerprint captured before the request, for the bounded
    /// no-growth terminal heuristic.
    items_before: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionPhase {
    /// Awaiting the `getChatListsToAddChat` allow-list reply.
    Preflight,
    /// Awaiting the `addChatToList` reply (`ok`).
    Mutate,
}

struct ActionPending {
    extra: String,
    epoch: u64,
    chat_id: i64,
    intent: Intent,
    phase: ActionPhase,
    deadline: Instant,
}

/// Bounded coordinator for the archived chat list and archive/unarchive actions.
///
/// Only one list request and one action request are ever in flight (bounded
/// lifecycle). Every request is correlated by a fresh `fzcl` `@extra` and the
/// auth epoch; a stale/foreign/expired reply is ignored. No optimistic
/// mutation: the snapshot changes only from authoritative server data.
pub struct ArchiveCoordinator {
    /// The auth epoch the coordinator was last told about; replies from other
    /// epochs are ignored.
    epoch: u64,
    items: Vec<ArchivedChat>,
    terminal: bool,
    loading: bool,
    last_error: Option<String>,
    last_action_error: Option<String>,
    total_hint: Option<i32>,
    list: Option<ListPending>,
    action: Option<ActionPending>,
    /// Set when a mutation confirmed and a re-sync is still owed.
    refresh_pending: bool,
    /// Consecutive `loadChats` pages that produced no new archived member.
    no_growth: u32,
    limit: i32,
    ttl: Duration,
}

impl ArchiveCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: 0,
            items: Vec::new(),
            terminal: false,
            loading: false,
            last_error: None,
            last_action_error: None,
            total_hint: None,
            list: None,
            action: None,
            refresh_pending: false,
            no_growth: 0,
            limit: DEFAULT_PAGE,
            ttl: DEFAULT_TTL,
        }
    }

    /// Builds a coordinator with a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Sets the page size used by `getChats`/`loadChats` (clamped).
    pub fn set_limit(&mut self, limit: i32) {
        self.limit = clamp_limit(limit);
    }

    /// The epoch used to scope correlated replies.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Start a full refresh of the archived list (`getChats`, authoritative
    /// ordered beginning). Refuses while a list request is in flight. Returns the
    /// JSON to send, or `None`.
    pub fn refresh(&mut self, epoch: u64, now: Instant) -> Option<String> {
        if self.list.is_some() {
            return None;
        }
        self.epoch = epoch;
        let extra = fresh_extra()?;
        let json = get_archived_request(&extra, self.limit);
        self.list = Some(ListPending {
            extra,
            epoch,
            action: ListAction::Refresh,
            deadline: now + self.ttl,
            items_before: self.items.len(),
        });
        self.loading = true;
        self.no_growth = 0;
        Some(json)
    }

    /// Load the next page of archived chats via `loadChats`. Refuses while a list
    /// request is in flight, or when the list is already terminal. Returns the
    /// JSON to send, or `None`.
    pub fn more(&mut self, epoch: u64, now: Instant) -> Option<String> {
        if self.list.is_some() || self.terminal {
            return None;
        }
        self.epoch = epoch;
        let extra = fresh_extra()?;
        let json = load_archived_request(&extra, self.limit);
        self.list = Some(ListPending {
            extra,
            epoch,
            action: ListAction::More,
            deadline: now + self.ttl,
            items_before: self.items.len(),
        });
        self.loading = true;
        Some(json)
    }

    /// Begin archiving `chat_id`. Issues the `getChatListsToAddChat` allow-list
    /// preflight; the mutation is only dispatched if the allow-list permits it.
    /// Refuses while an action is in flight, or for a bad chat id. Returns the
    /// JSON to send, or `None`.
    pub fn archive(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<String> {
        self.begin_action(chat_id, Intent::Archive, epoch, now)
    }

    /// Begin unarchiving `chat_id` (same gated preflight, target = Main).
    pub fn unarchive(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<String> {
        self.begin_action(chat_id, Intent::Unarchive, epoch, now)
    }

    fn begin_action(
        &mut self,
        chat_id: i64,
        intent: Intent,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if self.action.is_some() || !valid_chat_id(chat_id) {
            return None;
        }
        self.epoch = epoch;
        self.last_action_error = None;
        let extra = fresh_extra()?;
        let json = get_chat_lists_request(&extra, chat_id);
        self.action = Some(ActionPending {
            extra,
            epoch,
            chat_id,
            intent,
            phase: ActionPhase::Preflight,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Process one raw TDLib message (a correlated `fzcl` reply). Only the exact
    /// pending token and epoch are accepted; anything else is ignored. Returns a
    /// follow-up JSON to send (e.g. the `addChatToList` after a permitted
    /// preflight, or a re-sync after a confirmed mutation), or `None`.
    pub fn handle(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<String> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return None;
        };
        let extra = v.get("@extra").and_then(Value::as_str)?;

        if let Some(ap) = &self.action
            && ap.extra == extra
            && ap.epoch == epoch
        {
            if ap.deadline <= now {
                let intent = ap.intent;
                self.action = None;
                self.last_action_error = Some(format!("{} timed out.", intent.noun()));
                return None;
            }
            return self.on_action_reply(&v, now);
        }

        if let Some(lp) = &self.list
            && lp.extra == extra
            && lp.epoch == epoch
        {
            if lp.deadline <= now {
                self.list = None;
                self.loading = false;
                self.last_error = Some("Couldn’t load the archived list.".to_string());
                return self.drain_refresh(now);
            }
            return self.on_list_reply(&v, now);
        }

        None
    }

    // ------------------------------------------------- answer routing

    fn on_action_reply(&mut self, v: &Value, now: Instant) -> Option<String> {
        let ap = self.action.take()?;
        match ap.phase {
            ActionPhase::Preflight => self.on_preflight_reply(v, ap, now),
            ActionPhase::Mutate => self.on_mutation_reply(v, ap, now),
        }
    }

    fn on_preflight_reply(
        &mut self,
        v: &Value,
        ap: ActionPending,
        _now: Instant,
    ) -> Option<String> {
        // A TDLib `error` (or a malformed reply) is not a genuine deny; it is a
        // failure to resolve the allow-list at all.
        if type_str(v) == Some("error") {
            self.last_action_error = Some("Couldn’t check the chat list.".to_string());
            return None;
        }
        let allow = match parse_chat_lists_reply(v) {
            Some(lists) => lists,
            None => {
                self.last_action_error = Some("Couldn’t check the chat list.".to_string());
                return None;
            }
        };
        let allowed = match ap.intent {
            Intent::Archive => can_archive(&allow),
            Intent::Unarchive => can_unarchive(&allow),
        };
        if !allowed {
            self.last_action_error = Some(ap.intent.deny_note());
            return None;
        }
        let Some(mut_extra) = fresh_extra() else {
            self.last_action_error = Some("Couldn’t update the chat list.".to_string());
            return None;
        };
        let json = add_chat_to_list_request(&mut_extra, ap.chat_id, ap.intent.target_list());
        self.action = Some(ActionPending {
            extra: mut_extra,
            epoch: ap.epoch,
            chat_id: ap.chat_id,
            intent: ap.intent,
            phase: ActionPhase::Mutate,
            deadline: ap.deadline,
        });
        Some(json)
    }

    fn on_mutation_reply(&mut self, v: &Value, ap: ActionPending, now: Instant) -> Option<String> {
        if is_ok(v) {
            self.last_action_error = None;
            // No optimistic change: re-sync the snapshot from the server. If a
            // list request is already in flight, queue the refresh for later.
            self.refresh_pending = true;
            return self.drain_refresh(now);
        }
        self.last_action_error = Some(format!("{} failed.", ap.intent.noun()));
        None
    }

    fn on_list_reply(&mut self, v: &Value, now: Instant) -> Option<String> {
        let lp = self.list.take()?;
        match lp.action {
            ListAction::Refresh => self.on_get_chats_reply(v, now),
            ListAction::More => self.on_load_chats_reply(&lp, v, now),
        }
    }

    fn on_get_chats_reply(&mut self, v: &Value, now: Instant) -> Option<String> {
        if is_error_code(v, 404) {
            self.terminal = true;
            self.loading = false;
            self.last_error = None;
        } else if let Some(page) = parse_chats_reply(v) {
            self.loading = false;
            self.last_error = None;
            self.total_hint = Some(page.total_count);
            for id in page.chat_ids {
                if !self.items.iter().any(|i| i.id == id) {
                    self.items.push(ArchivedChat::placeholder(id));
                }
            }
        } else {
            self.loading = false;
            self.last_error = Some("Couldn’t load the archived list.".to_string());
        }
        self.sort_and_bound();
        self.drain_refresh(now)
    }

    fn on_load_chats_reply(&mut self, lp: &ListPending, v: &Value, now: Instant) -> Option<String> {
        if is_error_code(v, 404) {
            self.terminal = true;
            self.loading = false;
            self.last_error = None;
            self.no_growth = 0;
            return self.drain_refresh(now);
        }
        if is_ok(v) {
            self.loading = false;
            self.last_error = None;
            // Did this page introduce a new archived member? (Reorders alone are
            // not new members, so only a count change counts as growth.)
            let grew = self.items.len() != lp.items_before;
            if grew {
                self.no_growth = 0;
            } else {
                self.no_growth += 1;
                if self.no_growth >= NO_GROWTH_LIMIT {
                    self.terminal = true;
                }
            }
            self.sort_and_bound();
            return self.drain_refresh(now);
        }
        self.loading = false;
        self.last_error = Some("Couldn’t load the archived list.".to_string());
        self.drain_refresh(now)
    }

    /// If a re-sync is owed and the list slot is free, start a refresh and return
    /// its JSON; otherwise leave it queued.
    fn drain_refresh(&mut self, now: Instant) -> Option<String> {
        if !self.refresh_pending {
            return None;
        }
        if self.list.is_some() {
            return None;
        }
        self.refresh_pending = false;
        let extra = fresh_extra()?;
        let json = get_archived_request(&extra, self.limit);
        self.list = Some(ListPending {
            extra,
            epoch: self.epoch,
            action: ListAction::Refresh,
            deadline: now + self.ttl,
            items_before: self.items.len(),
        });
        self.loading = true;
        Some(json)
    }

    /// Apply an authoritative TDLib update (server-sent, never optimistic) that
    /// concerns the archive list. Re-parses the raw JSON so the coordinator keeps
    /// its own archive position / membership view independently of the session's
    /// main-list discarding logic.
    pub fn apply_update(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        match type_str(&v) {
            Some("updateNewChat") => {
                if let Some(chat) = v.get("chat") {
                    self.apply_chat_object(chat);
                }
            }
            Some("chat") => self.apply_chat_object(&v),
            Some("updateChatPosition") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let (Some(chat_id), Some(pos)) = (chat_id, v.get("position")) {
                    self.apply_position(chat_id, pos);
                }
            }
            Some("updateChatAddedToList") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let Some(chat_id) = chat_id {
                    self.apply_added_list(chat_id, v.get("chat_list"));
                }
            }
            Some("updateChatRemovedFromList") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let Some(chat_id) = chat_id {
                    self.apply_removed_list(chat_id, v.get("chat_list"));
                }
            }
            Some("updateChatTitle") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let Some(chat_id) = chat_id {
                    let title = v
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(96)
                        .collect();
                    self.set_title(chat_id, title);
                }
            }
            Some("updateChatLastMessage") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let Some(chat_id) = chat_id {
                    let last = v
                        .get("last_message")
                        .and_then(|m| {
                            let is_outgoing = bool_at(m, "is_outgoing");
                            m.get("content").map(|c| content_label(c, is_outgoing))
                        })
                        .filter(|s| !s.is_empty());
                    self.set_last_message(chat_id, last);
                    if let Some((order, pinned)) = v.get("positions").and_then(archive_position) {
                        self.set_order(chat_id, order, pinned);
                    }
                }
            }
            Some("updateChatReadInbox") => {
                let chat_id = int53_at(&v, "chat_id").filter(|id| *id != 0);
                if let Some(chat_id) = chat_id {
                    let unread = v.get("unread_count").and_then(Value::as_i64).unwrap_or(0);
                    self.set_unread(chat_id, unread);
                }
            }
            _ => {}
        }
    }

    fn apply_chat_object(&mut self, chat: &Value) {
        if let Some(row) = parse_archived_chat(chat) {
            self.upsert(row);
        } else if let Some(id) = int53_at(chat, "id").filter(|id| *id != 0) {
            // The chat no longer carries an archive position -> drop it.
            self.remove(id);
        }
        self.sort_and_bound();
    }

    fn apply_position(&mut self, chat_id: i64, pos: &Value) {
        if type_str(pos) != Some("chatPosition") {
            return;
        }
        let list_ty = pos
            .get("list")
            .and_then(|l| l.get("@type"))
            .and_then(Value::as_str);
        if list_ty != Some("chatListArchive") {
            // A non-archive position does not tell us the archive state here;
            // removal is delivered by updateChatRemovedFromList instead.
            return;
        }
        let order = order_i64(pos, "order").unwrap_or(0);
        if order == 0 {
            self.remove(chat_id);
        } else {
            self.upsert(ArchivedChat {
                id: chat_id,
                title: self.title_for(chat_id),
                order: Some(order),
                is_pinned: bool_at(pos, "is_pinned"),
                unread_count: self.unread_for(chat_id),
                last_message: self.last_for(chat_id),
            });
        }
        self.sort_and_bound();
    }

    fn apply_added_list(&mut self, chat_id: i64, chat_list: Option<&Value>) {
        let Some(v) = chat_list else { return };
        match parse_chat_list(v) {
            Some(ChatList::Archive) => {
                // A server-confirmed add: ensure presence, but no optimistic
                // detail (title/order filled in by the follow-up chat/position).
                if !self.items.iter().any(|i| i.id == chat_id) {
                    self.items.push(ArchivedChat::placeholder(chat_id));
                    self.sort_and_bound();
                }
            }
            Some(ChatList::Main) => {
                // Added to Main; the chat cannot be archived simultaneously, so
                // drop any stale archived placeholder.
                self.remove(chat_id);
                self.sort_and_bound();
            }
            Some(ChatList::Folder { .. }) | None => {}
        }
    }

    fn apply_removed_list(&mut self, chat_id: i64, chat_list: Option<&Value>) {
        let Some(v) = chat_list else { return };
        if parse_chat_list(v) == Some(ChatList::Archive) {
            self.remove(chat_id);
            self.sort_and_bound();
        }
    }

    // ------------------------------------------------- item primitives

    fn upsert(&mut self, row: ArchivedChat) {
        if let Some(existing) = self.items.iter_mut().find(|i| i.id == row.id) {
            *existing = row;
        } else {
            self.items.push(row);
        }
    }

    fn remove(&mut self, id: i64) {
        self.items.retain(|i| i.id != id);
    }

    fn set_title(&mut self, id: i64, title: String) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.title = title;
        }
    }

    fn set_unread(&mut self, id: i64, unread: i64) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.unread_count = unread;
        }
    }

    fn set_last_message(&mut self, id: i64, last: Option<String>) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.last_message = last;
        }
    }

    fn set_order(&mut self, id: i64, order: i64, is_pinned: bool) {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.order = Some(order);
            i.is_pinned = is_pinned;
        }
    }

    fn title_for(&self, id: i64) -> String {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.title.clone())
            .unwrap_or_default()
    }

    fn unread_for(&self, id: i64) -> i64 {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.unread_count)
            .unwrap_or(0)
    }

    fn last_for(&self, id: i64) -> Option<String> {
        self.items
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.last_message.clone())
    }

    /// Sort by (archive order desc, id desc), then truncate to [`MAX_ITEMS`].
    /// Rows with unknown order remain at the tail, keeping their relative order
    /// (stable sort) as a deterministic fallback.
    fn sort_and_bound(&mut self) {
        self.items.sort_by(|a, b| match (a.order, b.order) {
            (Some(oa), Some(ob)) => ob.cmp(&oa).then_with(|| b.id.cmp(&a.id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        self.items.truncate(MAX_ITEMS);
    }

    // ------------------------------------------------- lifecycle

    /// Drop any request whose deadline passed. A timed-out list load surfaces a
    /// generic note; a timed-out action surfaces a generic note. No optimistic
    /// state is changed.
    pub fn expire(&mut self, now: Instant) {
        if self.list.as_ref().is_some_and(|l| l.deadline <= now) {
            self.list = None;
            self.loading = false;
            self.last_error = Some("Couldn’t load the archived list.".to_string());
        }
        if let Some(ap) = self.action.as_ref()
            && ap.deadline <= now
        {
            let intent = ap.intent;
            self.action = None;
            self.last_action_error = Some(format!("{} timed out.", intent.noun()));
        }
    }

    /// The earliest outstanding deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.list.as_ref().map(|l| l.deadline),
            self.action.as_ref().map(|a| a.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Drop all coordinator state (auth loss / account switch).
    pub fn clear(&mut self) {
        self.epoch = 0;
        self.items.clear();
        self.terminal = false;
        self.loading = false;
        self.last_error = None;
        self.last_action_error = None;
        self.total_hint = None;
        self.list = None;
        self.action = None;
        self.refresh_pending = false;
        self.no_growth = 0;
    }

    // ------------------------------------------------- readers

    /// Whether any request is outstanding (list load or action).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.list.is_some() || self.action.is_some()
    }

    /// Whether a list request is currently in flight.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether an archive/unarchive action is currently tracked (preflight or
    /// mutation).
    #[must_use]
    pub fn action_pending(&self) -> bool {
        self.action.is_some()
    }

    #[must_use]
    pub fn terminal(&self) -> bool {
        self.terminal
    }

    #[must_use]
    pub fn total_hint(&self) -> Option<i32> {
        self.total_hint
    }

    /// The bounded, ordered snapshot for rendering.
    #[must_use]
    pub fn snapshot(&self) -> ArchivedSnapshot {
        ArchivedSnapshot {
            items: self.items.clone(),
            terminal: self.terminal,
            loading: self.loading,
            error: self.last_error.clone(),
            total_hint: self.total_hint,
        }
    }

    /// A generic list-load failure note, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// A generic archive/unarchive action note, if any.
    #[must_use]
    pub fn last_action_error(&self) -> Option<&str> {
        self.last_action_error.as_deref()
    }

    /// The set of currently known archived chat ids (for gating UI affordances).
    #[must_use]
    pub fn contains(&self, chat_id: i64) -> bool {
        self.items.iter().any(|i| i.id == chat_id)
    }
}

impl Default for ArchiveCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EPOCH: u64 = 11;
    const CHAT: i64 = 42;

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type":"ok","@extra":extra}).to_string()
    }

    fn chat_lists_reply(extra: &str, lists: &[&str]) -> String {
        json!({"@type":"chatLists","@extra":extra,
            "chat_lists": lists.iter().map(|s| json!({"@type": s})).collect::<Vec<_>>()})
        .to_string()
    }

    fn archived_chat_reply() -> Value {
        json!({"@type":"chat","id":CHAT,"title":"Archived One","unread_count":3,
            "positions":[{"@type":"chatPosition","list":{"@type":"chatListArchive"},
                "order":"500","is_pinned":false,"source":null}],
            "last_message":{"@type":"message","content":{"@type":"messageText",
                "text":{"@type":"formattedText","text":"hi","entities":[]}}}})
    }

    #[test]
    fn prefix_is_recognized_and_never_collides() {
        assert!(is_archive_extra("fzcl0"));
        assert!(is_archive_extra("fzcl123"));
        // Other namespaces must not be claimed.
        assert!(!is_archive_extra("fzra0"));
        assert!(!is_archive_extra("fzg0"));
        assert!(!is_archive_extra("fza0"));
        assert!(!is_archive_extra("fzpin0"));
        assert!(!is_archive_extra("fzdt0"));
        assert!(!is_archive_extra("fz0"));
        assert!(!is_archive_extra(""));
    }

    #[test]
    fn request_builders_target_archive_and_clamp() {
        let load: Value = serde_json::from_str(&load_archived_request("fzcl1", 99)).unwrap();
        assert_eq!(load["@type"], "loadChats");
        assert_eq!(load["chat_list"]["@type"], "chatListArchive");
        assert_eq!(load["limit"], 99);

        let get: Value = serde_json::from_str(&get_archived_request("fzcl2", 999)).unwrap();
        assert_eq!(get["@type"], "getChats");
        assert_eq!(get["chat_list"]["@type"], "chatListArchive");
        assert_eq!(get["limit"], MAX_PAGE, "limit clamped to 100");

        let low: Value = serde_json::from_str(&load_archived_request("fzcl3", 0)).unwrap();
        assert_eq!(low["limit"], 1, "limit clamped to min 1");

        let preflight: Value =
            serde_json::from_str(&get_chat_lists_request("fzcl4", CHAT)).unwrap();
        assert_eq!(preflight["@type"], "getChatListsToAddChat");
        assert_eq!(preflight["chat_id"], CHAT);

        let arch: Value = serde_json::from_str(&archive_request("fzcl5", CHAT)).unwrap();
        assert_eq!(arch["@type"], "addChatToList");
        assert_eq!(arch["chat_list"]["@type"], "chatListArchive");
        assert_eq!(arch["chat_id"], CHAT);

        let unarch: Value = serde_json::from_str(&unarchive_request("fzcl6", CHAT)).unwrap();
        assert_eq!(unarch["chat_list"]["@type"], "chatListMain");
    }

    #[test]
    fn chat_list_parsers_round_trip_and_reject_unknown() {
        assert_eq!(
            parse_chat_list(&json!({"@type":"chatListArchive"})),
            Some(ChatList::Archive)
        );
        assert_eq!(
            parse_chat_list(&json!({"@type":"chatListMain"})),
            Some(ChatList::Main)
        );
        assert_eq!(
            parse_chat_list(&json!({"@type":"chatListFolder","chat_folder_id":5})),
            Some(ChatList::Folder { folder_id: 5 })
        );
        assert_eq!(parse_chat_list(&json!({"@type":"chatListNope"})), None);

        // chatLists reply parses only known lists; unknown dropped.
        let lists = parse_chat_lists_reply(&json!({
            "@type":"chatLists",
            "chat_lists":[
                {"@type":"chatListArchive"},
                {"@type":"chatListMain"},
                {"@type":"chatListNope"}
            ]
        }))
        .unwrap();
        assert_eq!(lists, vec![ChatList::Archive, ChatList::Main]);
    }

    #[test]
    fn allow_list_decisions_require_positively_present_target() {
        assert!(can_archive(&[ChatList::Archive]));
        assert!(!can_archive(&[ChatList::Main]));
        assert!(!can_archive(&[]));

        assert!(can_unarchive(&[ChatList::Main]));
        assert!(!can_unarchive(&[ChatList::Archive]));
        assert!(!can_unarchive(&[ChatList::Folder { folder_id: 3 }]));
    }

    #[test]
    fn parse_chats_reply_is_strict_on_ids() {
        let v = json!({
            "@type":"chats","total_count":4,
            "chat_ids":[1, 2, 9007199254740992i64, "3"]
        });
        let page = parse_chats_reply(&v).unwrap();
        // 9007199254740992 (2^53) out of int53 range -> dropped; "3" is a string id
        // -> dropped for a bare id. Only 1 and 2 remain.
        assert_eq!(page.chat_ids, vec![1, 2]);
        assert_eq!(page.total_count, 4);

        assert!(parse_chats_reply(&json!({"@type":"chatsNope"})).is_none());
    }

    #[test]
    fn parse_archived_chat_requires_archive_position() {
        let row = parse_archived_chat(&archived_chat_reply()).unwrap();
        assert_eq!(row.id, CHAT);
        assert_eq!(row.title, "Archived One");
        assert_eq!(row.order, Some(500));
        assert_eq!(row.unread_count, 3);
        assert_eq!(row.last_message.as_deref(), Some("hi"));

        // A main-list-only chat is not archived.
        let main_only = json!({"@type":"chat","id":7,"title":"x","positions":[
            {"@type":"chatPosition","list":{"@type":"chatListMain"},"order":"9","is_pinned":false}
        ]});
        assert!(parse_archived_chat(&main_only).is_none());

        // Unknown @type -> None.
        assert!(parse_archived_chat(&json!({"@type":"message"})).is_none());
    }

    #[test]
    fn refresh_issues_get_chats_and_marks_loading() {
        let mut c = ArchiveCoordinator::new();
        let json = c.refresh(EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChats");
        assert!(is_archive_extra(extra_of(&json).as_str()));
        assert!(c.is_loading() && c.is_busy());
        // A second refresh while in flight is refused.
        assert!(c.refresh(EPOCH, Instant::now()).is_none());
    }

    #[test]
    fn get_chats_reply_seeds_membership_and_total_hint() {
        let mut c = ArchiveCoordinator::new();
        let json = c.refresh(EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = json!({"@type":"chats","@extra":extra,"total_count":120,
            "chat_ids":[11, 22, 33]})
        .to_string();
        let follow = c.handle(&reply, EPOCH, Instant::now());
        assert!(follow.is_none());
        let snap = c.snapshot();
        assert!(!snap.loading);
        assert_eq!(snap.total_hint, Some(120));
        assert_eq!(snap.items.len(), 3);
        assert!(snap.items.iter().all(|i| i.title.is_empty()));
        assert!(snap.items.iter().any(|i| i.id == 11));
    }

    #[test]
    fn foreign_and_stale_replies_are_ignored() {
        let mut c = ArchiveCoordinator::new();
        let json = c.refresh(EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        // Wrong extra.
        let wrong =
            json!({"@type":"chats","@extra":"fzcl999","total_count":0,"chat_ids":[]}).to_string();
        assert!(c.handle(&wrong, EPOCH, Instant::now()).is_none());
        // Wrong epoch.
        let wrong_epoch =
            json!({"@type":"chats","@extra":extra,"total_count":0,"chat_ids":[]}).to_string();
        assert!(c.handle(&wrong_epoch, EPOCH + 1, Instant::now()).is_none());
        assert!(
            c.is_loading(),
            "stale replies must not clear the pending request"
        );
        assert!(c.snapshot().items.is_empty());
    }

    #[test]
    fn archive_preflight_then_mutation_then_nothing_optimistic() {
        let mut c = ArchiveCoordinator::new();
        let preflight = c.archive(CHAT, EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&preflight).unwrap();
        assert_eq!(v["@type"], "getChatListsToAddChat");
        assert!(c.action_pending());
        assert!(
            c.snapshot().items.is_empty(),
            "no optimistic add before confirm"
        );

        // Allow-list permits archive -> dispatch addChatToList to Archive.
        let allowed = chat_lists_reply(&extra_of(&preflight), &["chatListArchive", "chatListMain"]);
        let mut_json = c
            .handle(&allowed, EPOCH, Instant::now())
            .expect("mutation follows");
        let mv: Value = serde_json::from_str(&mut_json).unwrap();
        assert_eq!(mv["@type"], "addChatToList");
        assert_eq!(mv["chat_list"]["@type"], "chatListArchive");
        assert_eq!(mv["chat_id"], CHAT);

        // Server confirms with `ok` -> no optimistic snapshot change, and a
        // re-sync (getChats) is issued if the list slot is free.
        let follow = c.handle(&ok_reply(&extra_of(&mut_json)), EPOCH, Instant::now());
        assert_eq!(
            serde_json::from_str::<Value>(&follow.unwrap()).unwrap()["@type"],
            "getChats"
        );
        assert!(c.snapshot().items.is_empty(), "still no optimistic change");
    }

    #[test]
    fn unarchive_denied_when_allow_list_missing_main() {
        let mut c = ArchiveCoordinator::new();
        let preflight = c.unarchive(CHAT, EPOCH, Instant::now()).unwrap();
        // Allow-list only has Archive -> cannot unarchive.
        let reply = chat_lists_reply(&extra_of(&preflight), &["chatListArchive"]);
        assert!(c.handle(&reply, EPOCH, Instant::now()).is_none());
        assert_eq!(c.last_action_error(), Some("Can’t unarchive this chat."));
        assert!(!c.action_pending());
    }

    #[test]
    fn preflight_error_is_not_a_deny_and_clears_cleanly() {
        let mut c = ArchiveCoordinator::new();
        let preflight = c.archive(CHAT, EPOCH, Instant::now()).unwrap();
        // A TDLib `error` resolving the allow-list -> generic note, no mutation.
        let reply =
            json!({"@type":"error","@extra":extra_of(&preflight),"code":500,"message":"boom"});
        assert!(
            c.handle(&reply.to_string(), EPOCH, Instant::now())
                .is_none()
        );
        assert_eq!(c.last_action_error(), Some("Couldn’t check the chat list."));
        assert!(!c.action_pending());
    }

    #[test]
    fn archive_allowed_only_when_archive_present_in_allow_list() {
        let mut c = ArchiveCoordinator::new();
        let preflight = c.archive(CHAT, EPOCH, Instant::now()).unwrap();
        // Only Main present -> archive denied.
        let reply = chat_lists_reply(&extra_of(&preflight), &["chatListMain"]);
        assert!(c.handle(&reply, EPOCH, Instant::now()).is_none());
        assert_eq!(c.last_action_error(), Some("Can’t archive this chat."));
    }

    #[test]
    fn load_more_404_is_terminal() {
        let mut c = ArchiveCoordinator::new();
        // Seed via refresh so we are past the initial page.
        let r = c.refresh(EPOCH, Instant::now()).unwrap();
        c.handle(
            &json!({"@type":"chats","@extra":extra_of(&r),"total_count":1,"chat_ids":[CHAT]})
                .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert!(!c.terminal());
        let more = c.more(EPOCH, Instant::now()).unwrap();
        let reply =
            json!({"@type":"error","@extra":extra_of(&more),"code":404,"message":"not found"});
        let follow = c.handle(&reply.to_string(), EPOCH, Instant::now());
        assert!(follow.is_none());
        assert!(c.terminal());
        assert!(!c.is_loading());
        assert_eq!(c.last_error(), None, "a 404 is not a failure");
    }

    #[test]
    fn load_more_bounded_no_growth_terminal() {
        let mut c = ArchiveCoordinator::new();
        let r = c.refresh(EPOCH, Instant::now()).unwrap();
        c.handle(
            &json!({"@type":"chats","@extra":extra_of(&r),"total_count":1,"chat_ids":[CHAT]})
                .to_string(),
            EPOCH,
            Instant::now(),
        );
        let snap_count = c.snapshot().items.len();
        // Two consecutive loadChats `ok` with no growth -> terminal.
        for _ in 0..NO_GROWTH_LIMIT {
            let more = c.more(EPOCH, Instant::now()).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&more).unwrap()["@type"],
                "loadChats"
            );
            c.handle(&ok_reply(&extra_of(&more)), EPOCH, Instant::now());
        }
        assert!(c.terminal());
        assert_eq!(c.snapshot().items.len(), snap_count);
    }

    #[test]
    fn apply_updates_add_remove_and_reorder_archived_chats() {
        let mut c = ArchiveCoordinator::new();
        // An updateNewChat with an archive position -> item added.
        c.apply_update(&json!({"@type":"updateNewChat","chat": archived_chat_reply()}).to_string());
        assert!(c.contains(CHAT));
        assert_eq!(c.snapshot().items[0].title, "Archived One");

        // An updateChatAddedToList (archive) for a new id -> placeholder added.
        c.apply_update(
            &json!({"@type":"updateChatAddedToList","chat_id":77,"chat_list":{"@type":"chatListArchive"}})
                .to_string()
        );
        assert!(c.contains(77));

        // archive removed -> dropped.
        c.apply_update(
            &json!({"@type":"updateChatRemovedFromList","chat_id":77,"chat_list":{"@type":"chatListArchive"}})
                .to_string()
        );
        assert!(!c.contains(77));

        // Removing the original chat from archive -> dropped.
        c.apply_update(
            &json!({"@type":"updateChatRemovedFromList","chat_id":CHAT,"chat_list":{"@type":"chatListArchive"}})
                .to_string()
        );
        assert!(!c.contains(CHAT));

        // Re-adding via a fresh updateNewChat, then order-0 removal.
        c.apply_update(&json!({"@type":"updateNewChat","chat": archived_chat_reply()}).to_string());
        assert!(c.contains(CHAT));
        // A positional update with order 0 removes.
        c.apply_update(
            &json!({"@type":"updateChatPosition","chat_id":CHAT,"position":{
                "@type":"chatPosition","list":{"@type":"chatListArchive"},"order":0,"is_pinned":false,"source":null}})
                .to_string()
        );
        assert!(!c.contains(CHAT));
    }

    #[test]
    fn chat_object_without_archive_position_is_dropped() {
        let mut c = ArchiveCoordinator::new();
        c.apply_update(&json!({"@type":"updateNewChat","chat": archived_chat_reply()}).to_string());
        assert!(c.contains(CHAT));
        // A chat object for the same id but only a Main position -> removed.
        c.apply_update(
            &json!({"@type":"updateNewChat","chat":{"@type":"chat","id":CHAT,"title":"x",
              "positions":[{"@type":"chatPosition","list":{"@type":"chatListMain"},"order":9,"is_pinned":false}]}})
                .to_string()
        );
        assert!(!c.contains(CHAT));
    }

    #[test]
    fn snapshot_is_bounded_to_max_items() {
        let mut c = ArchiveCoordinator::new();
        // Seed FAR more placeholders than MAX_ITEMS.
        let ids: Vec<i64> = (1..=(MAX_ITEMS as i64 + 50)).collect();
        let json = c.refresh(EPOCH, Instant::now()).unwrap();
        let page = json!({"@type":"chats","@extra":extra_of(&json),"total_count":ids.len(),
            "chat_ids": ids});
        c.handle(&page.to_string(), EPOCH, Instant::now());
        assert_eq!(c.snapshot().items.len(), MAX_ITEMS, "snapshot bounded");
    }

    #[test]
    fn expire_drops_timed_out_request_and_notes_it() {
        let mut c = ArchiveCoordinator::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        let json = c.refresh(EPOCH, now).unwrap();
        let late = now + Duration::from_secs(2);
        // A reply after the deadline is _not_ accepted: the slot is reaped with a
        // generic note and no items are populated.
        let reply =
            json!({"@type":"chats","@extra":extra_of(&json),"total_count":1,"chat_ids":[CHAT]});
        assert!(c.handle(&reply.to_string(), EPOCH, late).is_none());
        assert!(
            c.snapshot().items.is_empty(),
            "late reply must not populate items"
        );
        assert!(!c.is_loading(), "late reply reaps the out-of-date request");
        assert_eq!(c.last_error(), Some("Couldn’t load the archived list."));

        // Action timeout.
        c.archive(CHAT, EPOCH, now).unwrap();
        c.expire(now + Duration::from_secs(2));
        assert!(!c.action_pending());
        assert_eq!(c.last_action_error(), Some("Archive timed out."));
    }

    #[test]
    fn clear_resets_all_state() {
        let mut c = ArchiveCoordinator::new();
        let json = c.refresh(EPOCH, Instant::now()).unwrap();
        c.handle(
            &json!({"@type":"chats","@extra":extra_of(&json),"total_count":1,"chat_ids":[CHAT]})
                .to_string(),
            EPOCH,
            Instant::now(),
        );
        c.clear();
        let snap = c.snapshot();
        assert!(snap.items.is_empty() && !snap.loading && !snap.terminal);
        assert!(c.last_error().is_none() && c.last_action_error().is_none());
        assert!(!c.is_busy());
    }

    #[test]
    fn valid_chat_id_rejects_zero_and_out_of_range() {
        assert!(!valid_chat_id(0));
        assert!(!valid_chat_id(1_i64 << 53));
        assert!(valid_chat_id(1));
        assert!(valid_chat_id(-5));
    }
}
