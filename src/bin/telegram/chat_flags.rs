//! Lightweight, authoritative sidebar state for chat unread/pin flags.
//!
//! This is the chat-flag slice of the landing. It is deliberately
//! **self-contained**: it consumes raw JSON strings or `serde_json::Value`
//! objects and never touches any shared `model` / `parse` / `session` module. It
//! models only what the pinned `td_api.tl` actually describes:
//!
//! * [`ChatFlags`] — the authoritative, server-derived flags for one chat:
//!   `is_marked_as_unread` (a chat-level bool) and per-list `is_pinned` for the
//!   **Main** and **Archive** list only (the schema has no `updateChatIsPinned`;
//!   pin state is carried exclusively inside `chatPosition.is_pinned` per list);
//! * request builders for the only two explicit mutations used here,
//!   `toggleChatIsMarkedAsUnread` and `toggleChatIsPinned` (which need a
//!   `chat_list`, so we model a [`PinList`]);
//! * strict parsers that read the authoritative flags from a `chat` object, a
//!   `chatPosition`, `updateChatIsMarkedAsUnread`, `updateNewChat` and
//!   `updateChatPosition`;
//! * a bounded [`FlagsCoordinator`] that correlates every toggle reply by a
//!   unique `fzcf` `@extra`, scopes it to the auth epoch, keeps a bounded TTL on
//!   every pending toggle, and **never mutates optimistically**.
//!
//! ## Never optimistic
//!
//! The badge value is only ever changed by server data: a `chat` / `chatPosition`
//! object or an authoritative update. The toggle `ok` is the correlated server
//! confirmation, so applying the requested value on `ok` is not optimistic; an
//! `error` or a timeout leaves the previous value untouched and surfaces a
//! generic note. No badge flips on user intent alone.
//!
//! ## Standalone (non-coordinator) surface
//!
//! The pure helpers are also usable directly: build a request with
//! [`toggle_marked_unread_request`] / [`toggle_pinned_request`], classify any raw
//! reply with [`is_flags_extra`], read authoritative flags from a chat object
//! with [`parse_chat_flags`] or from an update with [`parse_update`]. The
//! coordinator simply automates the exact same correlated sequence and the
//! bounded cache.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix dedicated to this coordinator. It does not collide
/// with any other coordinator namespace (`fz`, `fzg`, `fzr`, `fzs`, `fzq`,
/// `fza`, `fzf`, `fzdt`, `fzpin`, `fzpreview`, `fzds`, `fzip`, `fzra`, `fzpo`,
/// `fzfw`, `fzsp`, `fzap`, `fzcp`, `fzpc`, `fzcl`), none of which start with
/// `fzcf`.
pub const EXTRA_PREFIX: &str = "fzcf";

/// Default time-to-live for a pending toggle before it is dropped.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Largest magnitude accepted for a TDLib `int53` id.
const INT53_MAX: i64 = (1_i64 << 53) - 1;

/// Default cap on tracked chats, so memory is bounded regardless of account size.
const DEFAULT_CAPACITY: usize = 1024;

/// Default cap on concurrent pending toggles. Exceeding it fails closed (the
/// caller retries after a pending resolves).
const DEFAULT_MAX_PENDING: usize = 32;

/// Process-global counter so a token is never recycled across coordinator
/// instances or accounts. Exhaustion fails closed (returns `None`) rather than
/// wrapping and reusing an `@extra`.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this chat-flags coordinator.
#[must_use]
pub fn is_flags_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Allocate a fresh correlated `@extra` token. `None` only on counter exhaustion.
fn fresh_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

/// The chat list a pin toggle applies to. Only Main and Archive are modelled;
/// folder pinning is outside this slice (and is simply not shown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinList {
    Main,
    Archive,
}

impl PinList {
    /// The JSON `ChatList` object to send to TDLib in `toggleChatIsPinned`.
    pub fn td_value(&self) -> Value {
        match self {
            PinList::Main => json!({"@type": "chatListMain"}),
            PinList::Archive => json!({"@type": "chatListArchive"}),
        }
    }
}

/// Authoritative, server-derived flags for a single chat.
///
/// Values are only set from server `chat`/`chatPosition` objects and updates;
/// an unseen chat simply defaults to all `false` (no badge), which is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChatFlags {
    /// `chat.is_marked_as_unread` (a chat-level bool; `updateChatIsMarkedAsUnread`).
    pub is_marked_as_unread: bool,
    /// Whether the chat is pinned within the Main chat list.
    pub is_pinned_main: bool,
    /// Whether the chat is pinned within the Archive chat list.
    pub is_pinned_archive: bool,
}

/// The kind of toggle being performed (what to apply, and how to report errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleKind {
    /// `toggleChatIsMarkedAsUnread`.
    MarkUnread { is_marked_as_unread: bool },
    /// `toggleChatIsPinned` in a specific list.
    Pin { list: PinList, is_pinned: bool },
}

// ---------------------------------------------------------------- requests

/// `toggleChatIsMarkedAsUnread` request.
pub fn toggle_marked_unread_request(
    extra: &str,
    chat_id: i64,
    is_marked_as_unread: bool,
) -> String {
    json!({
        "@type": "toggleChatIsMarkedAsUnread",
        "@extra": extra,
        "chat_id": chat_id,
        "is_marked_as_unread": is_marked_as_unread,
    })
    .to_string()
}

/// `toggleChatIsPinned` request for a single list.
pub fn toggle_pinned_request(extra: &str, list: PinList, chat_id: i64, is_pinned: bool) -> String {
    json!({
        "@type": "toggleChatIsPinned",
        "@extra": extra,
        "chat_list": list.td_value(),
        "chat_id": chat_id,
        "is_pinned": is_pinned,
    })
    .to_string()
}

/// Whether `chat_id` is a sane nonzero int53 target for a toggle.
#[must_use]
pub fn valid_chat_id(chat_id: i64) -> bool {
    chat_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&chat_id)
}

// ---------------------------------------------------------------- parsers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Strict `int53` chat id (JSON number only, within the safe-integer range,
/// nonzero). Malformed/out-of-range ids are dropped (fail closed).
fn chat_id_at(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX)
        .contains(&x)
        .then_some(x)
        .filter(|id| *id != 0)
}

/// Parse an `order` (int64) that TDLib may serialize as a number or a string.
fn order_i64(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Read the chat id from a `chat` object.
pub fn parse_chat_id(v: &Value) -> Option<i64> {
    if type_str(v) != Some("chat") {
        return None;
    }
    chat_id_at(v, "id")
}

/// Read `chat.is_marked_as_unread` (or an update's `is_marked_as_unread`) as a
/// strict bool. Missing/malformed defaults to `false`.
pub fn parse_is_marked_as_unread(v: &Value) -> bool {
    bool_at(v, "is_marked_as_unread")
}

/// Extract the pinned state for a single list from a `chat` object's
/// `positions` array. Returns `None` when the chat has no position for the list
/// (i.e. not in that list -> not pinned there).
fn chat_pinned_in(chat: &Value, list: &str) -> Option<bool> {
    let positions = chat.get("positions")?.as_array()?;
    for pos in positions {
        if pos
            .get("list")
            .and_then(|l| l.get("@type"))
            .and_then(Value::as_str)
            == Some(list)
        {
            // A real position entry always has a nonzero order; never pin a chat
            // that is absent from the list.
            let order = order_i64(pos, "order").unwrap_or(1);
            if order == 0 {
                return Some(false);
            }
            return Some(bool_at(pos, "is_pinned"));
        }
    }
    None
}

/// Read Main/Archive pin state from a `chat` object. Absent from a list yields
/// `false` (not pinned).
pub fn parse_pinned_main(chat: &Value) -> bool {
    chat_pinned_in(chat, "chatListMain").unwrap_or(false)
}

/// Read Archive pin state from a `chat` object.
pub fn parse_pinned_archive(chat: &Value) -> bool {
    chat_pinned_in(chat, "chatListArchive").unwrap_or(false)
}

/// Strict parse of the fully authoritative flags from a `chat` object, together
/// with its id. `None` for any non-`chat` object or a bad id.
pub fn parse_chat_flags(v: &Value) -> Option<(i64, ChatFlags)> {
    if type_str(v) != Some("chat") {
        return None;
    }
    let id = parse_chat_id(v)?;
    Some((
        id,
        ChatFlags {
            is_marked_as_unread: parse_is_marked_as_unread(v),
            is_pinned_main: parse_pinned_main(v),
            is_pinned_archive: parse_pinned_archive(v),
        },
    ))
}

/// A classified authoritative server change, produced from a raw update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagsUpdate {
    /// A full `chat` (or `updateNewChat` wrapping one): all flags authoritatively.
    Chat(i64, ChatFlags),
    /// `updateChatIsMarkedAsUnread` changed the flag for a chat.
    MarkedUnread(i64, bool),
    /// A pin change for a chat in one list (the bool is the resulting pin state;
    /// an order-0 position yields `false`, i.e. removed from the list).
    PositionPin(i64, PinList, bool),
    Positions(i64, bool, bool),
    /// Not a chat-flag concern.
    Ignored,
}

/// Classify a raw TDLib value into an authoritative [`FlagsUpdate`]. Everything
/// unrelated yields [`FlagsUpdate::Ignored`].
pub fn parse_update(v: &Value) -> FlagsUpdate {
    match type_str(v) {
        Some("chat") => parse_chat_flags(v)
            .map(|(id, flags)| FlagsUpdate::Chat(id, flags))
            .unwrap_or(FlagsUpdate::Ignored),
        Some("updateNewChat") => v
            .get("chat")
            .and_then(parse_chat_flags)
            .map(|(id, flags)| FlagsUpdate::Chat(id, flags))
            .unwrap_or(FlagsUpdate::Ignored),
        Some("updateChatIsMarkedAsUnread") => {
            match (chat_id_at(v, "chat_id"), v["is_marked_as_unread"].as_bool()) {
                (Some(id), Some(marked)) => FlagsUpdate::MarkedUnread(id, marked),
                _ => FlagsUpdate::Ignored,
            }
        }
        Some("updateChatLastMessage" | "updateChatDraftMessage") if v["positions"].is_array() => {
            chat_id_at(v, "chat_id")
                .map(|id| FlagsUpdate::Positions(id, parse_pinned_main(v), parse_pinned_archive(v)))
                .unwrap_or(FlagsUpdate::Ignored)
        }
        Some("updateChatRemovedFromList") => {
            match (chat_id_at(v, "chat_id"), type_str(&v["chat_list"])) {
                (Some(id), Some("chatListMain")) => {
                    FlagsUpdate::PositionPin(id, PinList::Main, false)
                }
                (Some(id), Some("chatListArchive")) => {
                    FlagsUpdate::PositionPin(id, PinList::Archive, false)
                }
                _ => FlagsUpdate::Ignored,
            }
        }
        Some("updateChatPosition") => {
            let Some(id) = chat_id_at(v, "chat_id") else {
                return FlagsUpdate::Ignored;
            };
            match v.get("position") {
                Some(pos) => position_pin(pos)
                    .map(|(list, is_pinned)| FlagsUpdate::PositionPin(id, list, is_pinned))
                    .unwrap_or(FlagsUpdate::Ignored),
                None => FlagsUpdate::Ignored,
            }
        }
        _ => FlagsUpdate::Ignored,
    }
}

/// Read a single `chatPosition` into `(list, is_pinned)`. Returns `None` for a
/// folder position or a non-`chatPosition` object.
fn position_pin(pos: &Value) -> Option<(PinList, bool)> {
    if type_str(pos) != Some("chatPosition") {
        return None;
    }
    let list = pos
        .get("list")
        .and_then(|l| l.get("@type"))
        .and_then(Value::as_str)?;
    let pin_list = match list {
        "chatListMain" => PinList::Main,
        "chatListArchive" => PinList::Archive,
        _ => return None,
    };
    // An order of 0 means the chat is removed from the list, so it cannot be
    // pinned there.
    let order = order_i64(pos, "order").unwrap_or(1);
    let is_pinned = if order == 0 {
        false
    } else {
        bool_at(pos, "is_pinned")
    };
    Some((pin_list, is_pinned))
}

// ---------------------------------------------------------------- coordinator

struct PendingToggle {
    extra: String,
    epoch: u64,
    chat_id: i64,
    kind: ToggleKind,
    deadline: Instant,
    observed_update: bool,
}

/// Bounded coordinator that keeps authoritative chat flags and correlates
/// `toggleChatIsMarkedAsUnread` / `toggleChatIsPinned` replies.
///
/// The flags cache is LRU-bounded by `capacity`; at most `max_pending` toggles
/// are in flight, and at most one per chat. A stale/foreign/expired reply is
/// ignored; a dead reply surfaces only a generic note.
pub struct FlagsCoordinator {
    flags: HashMap<i64, ChatFlags>,
    /// Insertion order, used for bounded eviction.
    order: VecDeque<i64>,
    pending: Vec<PendingToggle>,
    last_error: Option<String>,
    ttl: Duration,
    capacity: usize,
    max_pending: usize,
}

impl FlagsCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            flags: HashMap::new(),
            order: VecDeque::new(),
            pending: Vec::new(),
            last_error: None,
            ttl: DEFAULT_TTL,
            capacity: DEFAULT_CAPACITY,
            max_pending: DEFAULT_MAX_PENDING,
        }
    }

    /// Builds a coordinator with a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Set the max number of tracked chats before the oldest are evicted.
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
        self.evict();
    }

    /// Set the max number of concurrent in-flight toggles.
    pub fn set_max_pending(&mut self, max: usize) {
        self.max_pending = max.max(1);
    }

    // ------------------------------------------------ authoritative ingestion

    /// Ingest a raw TDLib value (a `chat` object or a relevant update). This is
    /// the only place flags are set from server data; never optimistic.
    pub fn apply_update(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let update = parse_update(&v);
        for pending in &mut self.pending {
            let applies = match (&update, pending.kind) {
                (FlagsUpdate::Chat(id, _), _) => *id == pending.chat_id,
                (FlagsUpdate::MarkedUnread(id, _), ToggleKind::MarkUnread { .. }) => {
                    *id == pending.chat_id
                }
                (FlagsUpdate::PositionPin(id, updated_list, _), ToggleKind::Pin { list, .. }) => {
                    *id == pending.chat_id && *updated_list == list
                }
                (FlagsUpdate::Positions(id, _, _), ToggleKind::Pin { .. }) => {
                    *id == pending.chat_id
                }
                _ => false,
            };
            pending.observed_update |= applies;
        }
        match update {
            FlagsUpdate::Chat(id, flags) => self.set_flags(id, flags),
            FlagsUpdate::MarkedUnread(id, marked) => {
                self.mutate_flags(id, |f| f.is_marked_as_unread = marked);
            }
            FlagsUpdate::PositionPin(id, list, is_pinned) => {
                self.mutate_flags(id, |f| match list {
                    PinList::Main => f.is_pinned_main = is_pinned,
                    PinList::Archive => f.is_pinned_archive = is_pinned,
                });
            }
            FlagsUpdate::Positions(id, main, archive) => {
                self.mutate_flags(id, |f| {
                    f.is_pinned_main = main;
                    f.is_pinned_archive = archive;
                });
            }
            FlagsUpdate::Ignored => {}
        }
    }

    // ------------------------------------------------ toggles

    /// Toggle the marked-as-unread flag. Refuses when the chat already has a
    /// pending toggle or the pending budget is exhausted, or for a bad id.
    /// Returns the JSON to send.
    pub fn toggle_unread(
        &mut self,
        chat_id: i64,
        is_marked_as_unread: bool,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.toggle_impl(
            chat_id,
            ToggleKind::MarkUnread {
                is_marked_as_unread,
            },
            epoch,
            now,
        )
    }

    /// Toggle the pinned state in one list. Same gating as [`Self::toggle_unread`].
    pub fn toggle_pin(
        &mut self,
        list: PinList,
        chat_id: i64,
        is_pinned: bool,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.toggle_impl(chat_id, ToggleKind::Pin { list, is_pinned }, epoch, now)
    }

    fn toggle_impl(
        &mut self,
        chat_id: i64,
        kind: ToggleKind,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if !valid_chat_id(chat_id) || self.pending.len() >= self.max_pending {
            return None;
        }
        if self.pending.iter().any(|p| p.chat_id == chat_id) {
            return None;
        }
        let extra = fresh_extra()?;
        let json = match kind {
            ToggleKind::MarkUnread {
                is_marked_as_unread,
            } => toggle_marked_unread_request(&extra, chat_id, is_marked_as_unread),
            ToggleKind::Pin { list, is_pinned } => {
                toggle_pinned_request(&extra, list, chat_id, is_pinned)
            }
        };
        self.pending.push(PendingToggle {
            extra,
            epoch,
            chat_id,
            kind,
            deadline: now + self.ttl,
            observed_update: false,
        });
        Some(json)
    }

    /// Process one correlated `fzcf` reply. Only the exact pending token and epoch
    /// are accepted; anything else is ignored. On `ok` the requested value is
    /// applied (server confirmation); on an `error`/malformed reply the previous
    /// value is kept and a generic note is surfaced. Returns no follow-up.
    pub fn handle(&mut self, raw: &str, epoch: u64, now: Instant) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return;
        };
        let Some(idx) = self
            .pending
            .iter()
            .position(|p| p.extra == extra && p.epoch == epoch)
        else {
            return;
        };
        // A reply that arrived after the deadline is stale: drop it and note.
        if self.pending[idx].deadline <= now {
            self.pending.remove(idx);
            self.last_error = Some("That update didn’t go through.".to_string());
            return;
        }
        let pending = self.pending.remove(idx);
        if type_str(&v) == Some("ok") {
            self.last_error = None;
            if pending.observed_update {
                return;
            }
            match pending.kind {
                ToggleKind::MarkUnread {
                    is_marked_as_unread,
                } => {
                    self.mutate_flags(pending.chat_id, |f| {
                        f.is_marked_as_unread = is_marked_as_unread
                    });
                }
                ToggleKind::Pin { list, is_pinned } => {
                    let chat_id = pending.chat_id;
                    self.mutate_flags(chat_id, |f| match list {
                        PinList::Main => f.is_pinned_main = is_pinned,
                        PinList::Archive => f.is_pinned_archive = is_pinned,
                    });
                }
            }
        } else {
            // An `error` (or a malformed reply) means the mutation did not apply;
            // keep the previous value and surface a generic note.
            self.last_error = Some("That update didn’t go through.".to_string());
        }
    }

    // ------------------------------------------------ lifecycle

    /// Drop any pending toggle whose deadline passed. Surfaces a generic note;
    /// no state change.
    pub fn expire(&mut self, now: Instant) {
        let before = self.pending.len();
        self.pending.retain(|p| p.deadline > now);
        if self.pending.len() != before {
            self.last_error = Some("That update timed out.".to_string());
        }
    }

    /// The earliest outstanding toggle deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.iter().map(|p| p.deadline).min()
    }

    /// Whether any toggle is in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether a toggle is in flight for exactly this chat (disable its buttons).
    #[must_use]
    pub fn is_pending(&self, chat_id: i64) -> bool {
        self.pending.iter().any(|p| p.chat_id == chat_id)
    }

    /// A generic note from the latest failed/expired toggle, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The authoritative flags for a chat (defaults to all-false if unseen).
    #[must_use]
    pub fn flags(&self, chat_id: i64) -> ChatFlags {
        self.flags.get(&chat_id).copied().unwrap_or_default()
    }

    #[must_use]
    pub fn is_marked_unread(&self, chat_id: i64) -> bool {
        self.flags(chat_id).is_marked_as_unread
    }

    #[must_use]
    pub fn is_pinned_main(&self, chat_id: i64) -> bool {
        self.flags(chat_id).is_pinned_main
    }

    #[must_use]
    pub fn is_pinned_archive(&self, chat_id: i64) -> bool {
        self.flags(chat_id).is_pinned_archive
    }

    /// Whether any flags are currently tracked for a chat.
    #[must_use]
    pub fn contains(&self, chat_id: i64) -> bool {
        self.flags.contains_key(&chat_id)
    }

    /// Number of currently tracked chats.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flags.len()
    }

    /// Drop flags for a chat (e.g. it is no longer in the sidebar).
    pub fn forget(&mut self, chat_id: i64) {
        self.flags.remove(&chat_id);
        self.order.retain(|&id| id != chat_id);
    }

    /// Drop all state (auth loss / account switch).
    pub fn clear(&mut self) {
        self.flags.clear();
        self.order.clear();
        self.pending.clear();
        self.last_error = None;
    }

    // ------------------------------------------------ internals

    fn set_flags(&mut self, id: i64, flags: ChatFlags) {
        if !self.flags.contains_key(&id) {
            self.order.push_back(id);
        }
        self.flags.insert(id, flags);
        self.evict();
    }

    fn mutate_flags(&mut self, id: i64, f: impl FnOnce(&mut ChatFlags)) {
        if !self.flags.contains_key(&id) {
            self.order.push_back(id);
        }
        let entry = self.flags.entry(id).or_default();
        f(entry);
        self.evict();
    }

    fn evict(&mut self) {
        while self.flags.len() > self.capacity {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.flags.remove(&old);
        }
    }
}

impl Default for FlagsCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EPOCH: u64 = 7;
    const CHAT: i64 = 42;

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn chat_object(marked: bool, main_pinned: bool, archive_pinned: bool) -> Value {
        let mut positions = vec![];
        if main_pinned || !archive_pinned {
            // Always include an explicit main position to exercise both branches.
            positions.push(json!({
                "@type":"chatPosition","list":{"@type":"chatListMain"},
                "order":"10","is_pinned": main_pinned, "source":null,
            }));
        }
        positions.push(json!({
            "@type":"chatPosition","list":{"@type":"chatListArchive"},
            "order":"5","is_pinned": archive_pinned, "source":null,
        }));
        json!({
            "@type":"chat","id":CHAT,"title":"T","is_marked_as_unread": marked,
            "positions": positions,
        })
    }

    #[test]
    fn prefix_is_recognized_and_never_collides() {
        assert!(is_flags_extra("fzcf0"));
        assert!(is_flags_extra("fzcf123"));
        // Other namespaces must not be claimed by flags.
        assert!(!is_flags_extra("fzcl0"));
        assert!(!is_flags_extra("fzra0"));
        assert!(!is_flags_extra("fzg0"));
        assert!(!is_flags_extra("fzpin0"));
        assert!(!is_flags_extra("fza0"));
        assert!(!is_flags_extra("fz0"));
        assert!(!is_flags_extra(""));
    }

    #[test]
    fn request_builders_match_schema() {
        let mu: Value =
            serde_json::from_str(&toggle_marked_unread_request("fzcf1", CHAT, true)).unwrap();
        assert_eq!(mu["@type"], "toggleChatIsMarkedAsUnread");
        assert_eq!(mu["chat_id"], CHAT);
        assert_eq!(mu["is_marked_as_unread"], true);

        let pin: Value =
            serde_json::from_str(&toggle_pinned_request("fzcf2", PinList::Main, CHAT, true))
                .unwrap();
        assert_eq!(pin["@type"], "toggleChatIsPinned");
        assert_eq!(pin["chat_list"]["@type"], "chatListMain");
        assert_eq!(pin["chat_id"], CHAT);
        assert_eq!(pin["is_pinned"], true);

        let pin_a: Value = serde_json::from_str(&toggle_pinned_request(
            "fzcf3",
            PinList::Archive,
            CHAT,
            false,
        ))
        .unwrap();
        assert_eq!(pin_a["chat_list"]["@type"], "chatListArchive");
        assert_eq!(pin_a["is_pinned"], false);
    }

    #[test]
    fn parse_chat_object_extracts_all_flags_authoritatively() {
        let (id, flags) = parse_chat_flags(&chat_object(true, true, false)).unwrap();
        assert_eq!(id, CHAT);
        assert!(flags.is_marked_as_unread);
        assert!(flags.is_pinned_main);
        assert!(!flags.is_pinned_archive);

        let (_, flags2) = parse_chat_flags(&chat_object(false, false, true)).unwrap();
        assert!(!flags2.is_marked_as_unread);
        assert!(!flags2.is_pinned_main);
        assert!(flags2.is_pinned_archive);

        assert!(parse_chat_flags(&json!({"@type":"message"})).is_none());
    }

    #[test]
    fn parse_update_classifies_marked_unread_and_position() {
        assert_eq!(
            parse_update(&json!({
                "@type":"updateChatIsMarkedAsUnread","chat_id":CHAT,"is_marked_as_unread":true
            })),
            FlagsUpdate::MarkedUnread(CHAT, true)
        );
        // Position update for main with a pin.
        assert_eq!(
            parse_update(&json!({
                "@type":"updateChatPosition","chat_id":CHAT,"position":{
                    "@type":"chatPosition","list":{"@type":"chatListMain"},
                    "order":"4","is_pinned":true,"source":null}
            })),
            FlagsUpdate::PositionPin(CHAT, PinList::Main, true)
        );
        // Order 0 in a list -> not pinned there.
        assert_eq!(
            parse_update(&json!({
                "@type":"updateChatPosition","chat_id":CHAT,"position":{
                    "@type":"chatPosition","list":{"@type":"chatListArchive"},
                    "order":0,"is_pinned":true,"source":null}
            })),
            FlagsUpdate::PositionPin(CHAT, PinList::Archive, false)
        );
        // updateNewChat wraps a chat object.
        assert!(matches!(
            parse_update(&json!({"@type":"updateNewChat","chat": chat_object(true, false, false)})),
            FlagsUpdate::Chat(id, _) if id == CHAT
        ));
        // Unrelated update ignored.
        assert_eq!(
            parse_update(&json!({"@type":"updateChatTitle","chat_id":CHAT,"title":"x"})),
            FlagsUpdate::Ignored
        );
    }

    #[test]
    fn apply_update_ingests_authoritative_chat_and_updates() {
        let mut c = FlagsCoordinator::new();
        c.apply_update(&chat_object(true, false, true).to_string());
        assert!(c.is_marked_unread(CHAT));
        assert!(!c.is_pinned_main(CHAT));
        assert!(c.is_pinned_archive(CHAT));

        // A marked-unread update flips only that flag.
        c.apply_update(&json!({"@type":"updateChatIsMarkedAsUnread","chat_id":CHAT,"is_marked_as_unread":false}).to_string());
        assert!(!c.is_marked_unread(CHAT));
        assert!(c.is_pinned_archive(CHAT));

        // A main pin position update.
        c.apply_update(
            &json!({"@type":"updateChatPosition","chat_id":CHAT,"position":{
                "@type":"chatPosition","list":{"@type":"chatListMain"},"order":"9","is_pinned":true,"source":null}})
            .to_string(),
        );
        assert!(c.is_pinned_main(CHAT));
    }

    #[test]
    fn toggle_unread_sends_request_and_never_mutates_before_ok() {
        let mut c = FlagsCoordinator::new();
        c.apply_update(&chat_object(true, false, false).to_string());
        assert!(c.is_marked_unread(CHAT));

        let json = c.toggle_unread(CHAT, false, EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "toggleChatIsMarkedAsUnread");
        assert_eq!(v["is_marked_as_unread"], false);
        assert!(c.is_pending(CHAT));
        // Still the OLD value until the server confirms (no optimistic flip).
        assert!(c.is_marked_unread(CHAT));

        // A stale/foreign extra is ignored.
        c.handle(
            &json!({"@type":"ok","@extra":"fzcf999"}).to_string(),
            EPOCH,
            Instant::now(),
        );
        assert!(c.is_marked_unread(CHAT));

        // The exact correlated ok applies the value and clears the pending.
        let extra = extra_of(&json);
        c.handle(&ok_reply(&extra), EPOCH, Instant::now());
        assert!(!c.is_marked_unread(CHAT));
        assert!(!c.is_pending(CHAT));
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type":"ok","@extra":extra}).to_string()
    }

    #[test]
    fn error_leaves_previous_value_and_notes_it() {
        let mut c = FlagsCoordinator::new();
        c.apply_update(&chat_object(false, false, false).to_string());
        let json = c.toggle_unread(CHAT, true, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        c.handle(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"denied"}).to_string(),
            EPOCH,
            Instant::now(),
        );
        // Value unchanged.
        assert!(!c.is_marked_unread(CHAT));
        assert_eq!(c.last_error(), Some("That update didn’t go through."));
        assert!(!c.is_pending(CHAT));
    }

    #[test]
    fn toggle_pin_correlates_main_and_archive() {
        let mut c = FlagsCoordinator::new();
        c.apply_update(&chat_object(false, false, false).to_string());
        let json = c
            .toggle_pin(PinList::Main, CHAT, true, EPOCH, Instant::now())
            .unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["chat_list"]["@type"], "chatListMain");
        let extra = extra_of(&json);
        c.handle(&ok_reply(&extra), EPOCH, Instant::now());
        assert!(c.is_pinned_main(CHAT));
        assert!(!c.is_pinned_archive(CHAT));
    }

    #[test]
    fn one_pending_per_chat_is_enforced() {
        let mut c = FlagsCoordinator::new();
        assert!(c.toggle_unread(CHAT, true, EPOCH, Instant::now()).is_some());
        // A second toggle for the same chat is refused while the first is in flight.
        assert!(
            c.toggle_pin(PinList::Main, CHAT, true, EPOCH, Instant::now())
                .is_none()
        );
        // Another chat can proceed (bounded by max_pending, not one-global).
        assert!(c.toggle_unread(99, true, EPOCH, Instant::now()).is_some());
    }

    #[test]
    fn expired_toggle_is_reaped_and_noted() {
        let mut c = FlagsCoordinator::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        let json = c.toggle_unread(CHAT, true, EPOCH, now).unwrap();
        let extra = extra_of(&json);
        let late = now + Duration::from_secs(2);
        // A reply after the deadline is stale: dropped and noted.
        c.handle(&ok_reply(&extra), EPOCH, late);
        assert!(!c.is_pending(CHAT));
        assert_eq!(c.last_error(), Some("That update didn’t go through."));
        // The value is NOT applied for a stale reply (we can't trust it).
        assert!(!c.is_marked_unread(CHAT));
        // Expire drops a still-pending one too.
        c.toggle_unread(99, true, EPOCH, now).unwrap();
        c.expire(late);
        assert!(!c.is_pending(99));
        assert_eq!(c.last_error(), Some("That update timed out."));
    }

    #[test]
    fn flags_cache_is_capacity_bounded() {
        let mut c = FlagsCoordinator::new();
        c.set_capacity(3);
        for i in 1..=6 {
            c.apply_update(
                &json!({"@type":"chat","id":i,"is_marked_as_unread":false,
                "positions":[]})
                .to_string(),
            );
        }
        assert_eq!(c.len(), 3, "cache bounded to capacity");
        // The oldest (1..=3) were evicted; the newest remain.
        assert!(!c.contains(1));
        assert!(!c.contains(2));
        assert!(c.contains(6));
    }

    #[test]
    fn clear_and_forget_drop_state() {
        let mut c = FlagsCoordinator::new();
        c.apply_update(&chat_object(true, true, true).to_string());
        assert!(c.contains(CHAT));
        c.forget(CHAT);
        assert!(!c.contains(CHAT));
        assert!(!c.is_marked_unread(CHAT), "defaults to false after forget");

        c.apply_update(&chat_object(true, true, true).to_string());
        c.toggle_unread(CHAT, false, EPOCH, Instant::now()).unwrap();
        c.clear();
        assert!(!c.contains(CHAT) && !c.is_busy() && c.last_error().is_none());
    }

    #[test]
    fn valid_chat_id_rejects_zero_and_out_of_range() {
        assert!(!valid_chat_id(0));
        assert!(!valid_chat_id(1_i64 << 53));
        assert!(valid_chat_id(1));
        assert!(valid_chat_id(-5));
    }

    #[test]
    fn witness_pending_capacity() {
        // Just a guard that max_pending is honored (fail closed).
        let mut c = FlagsCoordinator::new();
        c.set_max_pending(1);
        assert!(c.toggle_unread(CHAT, true, EPOCH, Instant::now()).is_some());
        assert!(c.toggle_unread(99, true, EPOCH, Instant::now()).is_none());
    }
}
