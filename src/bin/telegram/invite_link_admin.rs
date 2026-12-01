//! Typed, bounded, self-contained coordinator for managing chat invite links for the
//! **currently selected managed chat** and the **signed-in creator**.
//!
//! This is the invite-link admin slice. It is deliberately standalone (`std` +
//! `serde_json` only, like `chat_invites` / `archive`): it parses raw TDLib replies,
//! never touches any shared `model` / `parse` / `session` module, and never emits an
//! HTTP request. The host owns the controls, routing and the actual TDLib send; this
//! module only decides *what to send* and *what to apply*.
//!
//! Strictly per the pinned `td_api.tl`:
//! * [`list_request`] → `getChatInviteLinks` (active only, bounded page, cursor);
//! * [`create_request`] → `createChatInviteLink` (named, ordinary, no payment, and
//!   optionally approval-gated; never a subscription link);
//! * [`revoke_request`] → `revokeChatInviteLink` (returns `ChatInviteLinks`).
//!
//! # Scope & safety properties
//!
//! * **Scoped to one managed chat + one creator.** `set_can_manage` (host-authoritative
//!   `can_invite_users`) and `set_creator` (the signed-in user id) gate every op; a
//!   missing permission or creator refuses (sends nothing, surfaces nothing).
//! * **Bounded, cursor paginated list.** `limit` is clamped `1..=100`; rows are capped
//!   at [`MAX_LINKS`]. Active links only (`is_revoked=false`). `list` resets the cursor
//!   to the beginning; `more` resumes from the last returned link (date + invite_link).
//! * **Named, ordinary, no payment.** `name` is clamped to 32 chars; no
//!   `subscription_pricing` (never a subscription link). `member_limit` is clamped to
//!   `0..=99999`; when `creates_join_request` is set, `member_limit` is forced to `0`
//!   (the schema requires this — no max with approval).
//! * **Explicit, confirmed revoke, never the primary.** The host confirms before
//!   calling [`InviteLinkAdmin::revoke`], which refuses (returns `None`) when the
//!   target link is the chat's primary (`is_primary`), so a chat never loses its stable
//!   primary link.
//! * **No auto-mutations.** `create`/`revoke` never mutate the cached list
//!   optimistically: they record the server reply (`last_created`/`last_revoked`),
//!   mark the list `stale`, and leave the rows untouched until the host lists again.
//!   Only `getChatInviteLinks` replies and join-request updates mutate the list, and
//!   those are authoritative.
//! * **Exact unique namespace, timeout, revalidation, no raw-link leakage.** Every op
//!   carries a unique `fzli` `@extra` plus the auth `epoch` and a TTL; a stale/foreign
//!   /expired reply is ignored. [`InviteLinkAdmin::clear`] (and the automatic chat-scope
//!   reset) drops all cached **raw invite-link strings** on auth/chat switch so the
//!   previous chat's links never leak into the new scope. No debug dumps — only the
//!   structured readers and generic error notes.
//!
//! ## Namespace note
//!
//! The requested `fzal` prefix collides with `actions` (`fza` routers reply-dispatch
//! with `starts_with("fza")`), so this module uses **`fzli`** to guarantee it is never
//! swallowed by the actions coordinator.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix for this coordinator. Deliberately **not** `fzal` (which
/// is caught by the `fza` actions router via `starts_with`); `fzli` collides with no
/// sibling coordinator namespace.
pub const EXTRA_PREFIX: &str = "fzli";

/// Default time-to-live for a pending request before it is dropped.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Largest magnitude accepted for a TDLib `int53` id.
const INT53_MAX: i64 = (1_i64 << 53) - 1;

/// Default page size for `getChatInviteLinks`.
const DEFAULT_LIMIT: i32 = 20;
/// Maximum page size accepted by TDLib.
const MAX_LIMIT: i32 = 100;

/// Hard cap on invite-link rows kept in memory (bounded lifecycle).
const MAX_LINKS: usize = 32;
/// Max invite-link name length (schema: 0-32 chars).
const MAX_NAME_CHARS: usize = 32;
/// Max `member_limit` (schema: 0-99999).
const MAX_MEMBER_LIMIT: i32 = 99_999;
/// Max length of a raw `invite_link` string we retain for display.
const MAX_LINK_LEN: usize = 128;

/// Process-global counter so a token is never recycled across instances/accounts.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this invite-link-admin coordinator.
#[must_use]
pub fn is_link_admin_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

fn fresh_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

// ------------------------------------------------------------------ model types

/// A validated, bounded mirror of a `chatInviteLink`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatInviteLink {
    /// The raw invite link (`https://t.me/+…`). This is the "sensitive" string that is
    /// cleared on account/chat switch.
    pub invite_link: String,
    pub name: String,
    pub creator_user_id: i64,
    pub date: i32,
    pub edit_date: i32,
    pub expiration_date: i32,
    /// 0 = unlimited.
    pub member_limit: i32,
    pub member_count: i32,
    pub pending_join_request_count: i32,
    /// Whether joining needs admin approval (member_limit is 0 in this case).
    pub creates_join_request: bool,
    /// True for the chat's single primary invite link.
    pub is_primary: bool,
    pub is_revoked: bool,
    /// True if this is a subscription link (`starSubscriptionPricing` present);
    /// ordinary invite links are always `false`.
    pub subscription: bool,
}

/// A bounded page returned by `getChatInviteLinks`/`revokeChatInviteLink`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinksPage {
    pub total_count: i32,
    pub links: Vec<ChatInviteLink>,
}

// ---------------------------------------------------------------- request builders

/// `getChatInviteLinks` — active (`is_revoked=false`) links for one creator, bounded.
/// `offset_date`/`offset_invite_link` form the cursor (0/"" = from the beginning).
#[must_use]
pub fn list_request(
    extra: &str,
    chat_id: i64,
    creator_user_id: i64,
    is_revoked: bool,
    offset_date: i32,
    offset_invite_link: &str,
    limit: i32,
) -> String {
    json!({
        "@type": "getChatInviteLinks",
        "@extra": extra,
        "chat_id": chat_id,
        "creator_user_id": creator_user_id,
        "is_revoked": is_revoked,
        "offset_date": offset_date.max(0),
        "offset_invite_link": offset_invite_link,
        "limit": clamp_limit(limit),
    })
    .to_string()
}

/// `createChatInviteLink` — named, ordinary, no payment, optional approval. The caller
/// must pass `creates_join_request`/`member_limit` already consistent (this builder
/// forces `member_limit = 0` when approval is on).
#[must_use]
pub fn create_request(
    extra: &str,
    chat_id: i64,
    name: &str,
    expiration_date: i32,
    member_limit: i32,
    creates_join_request: bool,
) -> String {
    let name = clamp_name(name);
    let member_limit = if creates_join_request {
        0
    } else {
        clamp_member_limit(member_limit)
    };
    json!({
        "@type": "createChatInviteLink",
        "@extra": extra,
        "chat_id": chat_id,
        "name": name,
        "expiration_date": expiration_date.max(0),
        "member_limit": member_limit,
        "creates_join_request": creates_join_request,
    })
    .to_string()
}

/// `revokeChatInviteLink` — returns `ChatInviteLinks` (never a single link).
#[must_use]
pub fn revoke_request(extra: &str, chat_id: i64, invite_link: &str) -> String {
    json!({
        "@type": "revokeChatInviteLink",
        "@extra": extra,
        "chat_id": chat_id,
        "invite_link": invite_link,
    })
    .to_string()
}

fn clamp_limit(limit: i32) -> i32 {
    limit.clamp(1, MAX_LIMIT)
}

fn clamp_name(name: &str) -> String {
    name.chars().take(MAX_NAME_CHARS).collect()
}

fn clamp_member_limit(n: i32) -> i32 {
    n.clamp(0, MAX_MEMBER_LIMIT)
}

/// Whether `chat_id` is a sane nonzero int53 target.
#[must_use]
pub fn valid_chat_id(chat_id: i64) -> bool {
    chat_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&chat_id)
}

#[must_use]
pub fn valid_user_id(user_id: i64) -> bool {
    user_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&user_id)
}

// ----------------------------------------------------------------- parsers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn int53_at(v: &Value, key: &str) -> Option<i64> {
    let n = v.get(key)?.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&n).then_some(n)
}

fn int53_at_self(item: &Value) -> Option<i64> {
    if let Value::Number(n) = item {
        let x = n.as_i64()?;
        return (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x);
    }
    None
}

fn i32_at(v: &Value, key: &str) -> i32 {
    v.get(key)
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(0)
        .max(0)
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_at(v: &Value, key: &str, max: usize) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(max)
        .collect()
}

/// Strict parse of a `chatInviteLink`. Malformed/unknown `@type`, empty invite link,
/// or a bad creator id → `None`.
#[must_use]
pub fn parse_chat_invite_link(v: &Value) -> Option<ChatInviteLink> {
    if type_str(v) != Some("chatInviteLink") {
        return None;
    }
    let invite_link = str_at(v, "invite_link", MAX_LINK_LEN);
    if invite_link.is_empty() {
        return None;
    }
    let creator_user_id = int53_at(v, "creator_user_id").filter(|id| *id != 0)?;
    Some(ChatInviteLink {
        invite_link,
        name: str_at(v, "name", MAX_NAME_CHARS),
        creator_user_id,
        date: i32_at(v, "date"),
        edit_date: i32_at(v, "edit_date"),
        expiration_date: i32_at(v, "expiration_date"),
        member_limit: i32_at(v, "member_limit"),
        member_count: i32_at(v, "member_count"),
        pending_join_request_count: i32_at(v, "pending_join_request_count"),
        creates_join_request: bool_at(v, "creates_join_request"),
        is_primary: bool_at(v, "is_primary"),
        is_revoked: bool_at(v, "is_revoked"),
        subscription: matches!(v.get("subscription_pricing"), Some(s) if !s.is_null()),
    })
}

/// Strict parse of a `chatInviteLinks` page, bounded by [`MAX_LINKS`]. Unknown `@type`
/// → `None`.
#[must_use]
pub fn parse_links_page(v: &Value) -> Option<LinksPage> {
    if type_str(v) != Some("chatInviteLinks") {
        return None;
    }
    let links = v
        .get("invite_links")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(parse_chat_invite_link)
                .take(MAX_LINKS)
                .collect()
        })
        .unwrap_or_default();
    Some(LinksPage {
        total_count: i32_at(v, "total_count"),
        links,
    })
}

// ----------------------------------------------------------------- coordinator

enum PendingOp {
    ListFirst,
    ListMore,
    Create,
    Revoke { invite_link: String },
}

struct Pending {
    extra: String,
    epoch: u64,
    chat_id: i64,
    op: PendingOp,
    deadline: Instant,
}

/// The cursor for `getChatInviteLinks` pagination: the last returned link's creation
/// date + invite link.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkCursor {
    date: i32,
    link: String,
}

/// Scoped, bounded coordinator for the current managed chat + signed-in creator.
pub struct InviteLinkAdmin {
    can_manage: bool,
    creator_user_id: Option<i64>,
    epoch: u64,
    pending: Option<Pending>,
    scope_chat: Option<i64>,
    links: Vec<ChatInviteLink>,
    links_total: Option<i32>,
    cursor: Option<LinkCursor>,
    has_more: bool,
    stale: bool,
    last_created: Option<ChatInviteLink>,
    last_revoked: Option<String>,
    error: Option<String>,
    ttl: Duration,
    limit: i32,
}

impl InviteLinkAdmin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            can_manage: false,
            creator_user_id: None,
            epoch: 0,
            pending: None,
            scope_chat: None,
            links: Vec::new(),
            links_total: None,
            cursor: None,
            has_more: false,
            stale: false,
            last_created: None,
            last_revoked: None,
            error: None,
            ttl: DEFAULT_TTL,
            limit: DEFAULT_LIMIT,
        }
    }

    /// Custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Set the page size used by `getChatInviteLinks` (clamped `1..=100`).
    pub fn set_limit(&mut self, limit: i32) {
        self.limit = clamp_limit(limit);
    }

    /// Set whether the host currently has authoritative admin (`can_invite_users`).
    pub fn set_can_manage(&mut self, can_manage: bool) {
        if self.can_manage && !can_manage {
            self.clear();
        }
        self.can_manage = can_manage;
    }

    /// Set the signed-in creator (current user) id. Required for `list`/`more` and
    /// used as the `creator_user_id` filter on `getChatInviteLinks`.
    pub fn set_creator(&mut self, user_id: i64) {
        let next = valid_user_id(user_id).then_some(user_id);
        if self.creator_user_id != next {
            let can_manage = self.can_manage;
            self.clear();
            self.can_manage = can_manage;
            self.creator_user_id = next;
        }
    }

    #[must_use]
    pub fn can_manage(&self) -> bool {
        self.can_manage
    }

    #[must_use]
    pub fn creator_user_id(&self) -> Option<i64> {
        self.creator_user_id
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    // ------------------------------------------------------ scope & permissions

    /// If the host moves to a different chat, drop all cached raw invite-link strings
    /// (so the previous chat's links never leak) and abandon any pending op bound to
    /// the old chat.
    fn ensure_scope(&mut self, chat_id: i64, epoch: u64) {
        if self.scope_chat != Some(chat_id) || self.epoch != epoch {
            self.epoch = epoch;
            self.scope_chat = Some(chat_id);
            self.links.clear();
            self.links_total = None;
            self.cursor = None;
            self.has_more = false;
            self.stale = false;
            self.last_created = None;
            self.last_revoked = None;
            self.error = None;
            self.pending = None;
        }
    }

    fn can_act(&self, chat_id: i64) -> bool {
        self.can_manage && self.creator_user_id.is_some() && valid_chat_id(chat_id)
    }

    // ------------------------------------------------------------ list & paginate

    /// Fetch the first (active) page for `chat_id`. Requires manager permission and a
    /// known creator. Returns the `getChatInviteLinks` JSON, or `None` (refuse/busy).
    pub fn list(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<String> {
        let creator = self.creator_user_id?;
        self.ensure_scope(chat_id, epoch);
        if !self.can_act(chat_id) || self.pending.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.error = None;
        let extra = fresh_extra()?;
        let json = list_request(&extra, chat_id, creator, false, 0, "", self.limit);
        self.pending = Some(Pending {
            extra,
            epoch,
            chat_id,
            op: PendingOp::ListFirst,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Fetch the next page using the last cursor, if more rows exist.
    pub fn more(&mut self, epoch: u64, now: Instant) -> Option<String> {
        let cursor = self.cursor.clone()?;
        if !self.has_more || self.stale || self.epoch != epoch {
            return None;
        }
        let chat_id = self.scope_chat?;
        let creator = self.creator_user_id?;
        if !self.can_act(chat_id) || self.pending.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.error = None;
        let extra = fresh_extra()?;
        let json = list_request(
            &extra,
            chat_id,
            creator,
            false,
            cursor.date,
            &cursor.link,
            self.limit,
        );
        self.pending = Some(Pending {
            extra,
            epoch,
            chat_id,
            op: PendingOp::ListMore,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    // ------------------------------------------------------------- create / revoke

    /// Create a named, ordinary invite link. `expiration_date` 0 = never; `max_members`
    /// is ignored (forced to 0) when `requires_approval` is set. Returns JSON or `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &mut self,
        chat_id: i64,
        name: &str,
        expiration_date: i32,
        max_members: i32,
        requires_approval: bool,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.ensure_scope(chat_id, epoch);
        if !self.can_act(chat_id) || self.pending.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.error = None;
        let extra = fresh_extra()?;
        let json = create_request(
            &extra,
            chat_id,
            name,
            expiration_date,
            max_members,
            requires_approval,
        );
        self.pending = Some(Pending {
            extra,
            epoch,
            chat_id,
            op: PendingOp::Create,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Revoke a non-primary link. Refuses (returns `None`) if the target is the chat's
    /// primary link (so a chat never loses its stable primary). Returns JSON or `None`.
    pub fn revoke(
        &mut self,
        chat_id: i64,
        invite_link: &str,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if self.scope_chat != Some(chat_id)
            || self.epoch != epoch
            || !self.can_act(chat_id)
            || !self.can_revoke(invite_link)
            || self.pending.is_some()
        {
            return None;
        }
        self.epoch = epoch;
        self.error = None;
        let extra = fresh_extra()?;
        let json = revoke_request(&extra, chat_id, invite_link);
        self.pending = Some(Pending {
            extra,
            epoch,
            chat_id,
            op: PendingOp::Revoke {
                invite_link: invite_link.to_string(),
            },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Only a positively identified active, non-primary link in this view may be revoked.
    #[must_use]
    pub fn can_revoke(&self, invite_link: &str) -> bool {
        self.can_manage
            && !self.stale
            && self.links.iter().any(|l| {
                l.invite_link == invite_link
                    && Some(l.creator_user_id) == self.creator_user_id
                    && !l.is_primary
                    && !l.is_revoked
            })
    }

    // ---------------------------------------------------------- correlation

    /// Process one correlated `fzli` reply. Only the exact pending token + epoch are
    /// accepted; a reply from a different chat scope is dropped. Returns a follow-up
    /// JSON to send, or `None`.
    pub fn handle(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<String> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return None;
        };
        let extra = v.get("@extra").and_then(Value::as_str)?;
        let Some(p) = &self.pending else {
            return None;
        };
        if p.extra != extra || p.epoch != epoch {
            return None;
        }
        if p.deadline <= now {
            return None;
        }
        // A reply for a chat we have since switched away from is stale: drop it.
        if self.scope_chat != Some(p.chat_id) {
            self.pending = None;
            return None;
        }
        let pending = self.pending.take().expect("pending was just checked");
        match pending.op {
            PendingOp::ListFirst => self.on_list_reply(&v, false),
            PendingOp::ListMore => self.on_list_reply(&v, true),
            PendingOp::Create => self.on_create_reply(&v),
            PendingOp::Revoke { invite_link } => self.on_revoke_reply(&v, &invite_link),
        }
        None
    }

    fn on_list_reply(&mut self, v: &Value, append: bool) {
        if type_str(v) == Some("chatInviteLinks") {
            match parse_links_page(v) {
                Some(page) => {
                    if !append {
                        self.links.clear();
                    }
                    let old_count = self.links.len();
                    for link in page.links {
                        if self.links.len() == MAX_LINKS {
                            break;
                        }
                        if Some(link.creator_user_id) == self.creator_user_id
                            && !link.is_revoked
                            && !self
                                .links
                                .iter()
                                .any(|row| row.invite_link == link.invite_link)
                        {
                            self.links.push(link);
                        }
                    }
                    self.links_total = Some(page.total_count);
                    self.cursor = self.links.last().map(|l| LinkCursor {
                        date: l.date,
                        link: l.invite_link.clone(),
                    });
                    self.has_more = self.links.len() > old_count
                        && self.links.len() < MAX_LINKS
                        && page.total_count > self.links.len() as i32;
                    self.stale = false;
                    self.error = None;
                }
                None => {
                    self.error = Some("Couldn’t read the invite links.".to_string());
                    self.stale = true;
                }
            }
        } else {
            self.error = Some("Couldn’t load the invite links.".to_string());
        }
    }

    fn on_create_reply(&mut self, v: &Value) {
        if let Some(link) = parse_chat_invite_link(v)
            && Some(link.creator_user_id) == self.creator_user_id
            && !link.is_revoked
        {
            self.last_created = Some(link);
            self.error = None;
        } else {
            self.error = Some("Couldn’t create that invite link.".to_string());
        }
        // The cached list is now incomplete; a refresh is advised.
        self.stale = true;
    }

    fn on_revoke_reply(&mut self, v: &Value, invite_link: &str) {
        if type_str(v) == Some("chatInviteLinks")
            && let Some(page) = parse_links_page(v)
        {
            // Authoritative total; do not mutate the rows (no auto-mutation).
            self.links_total = Some(page.total_count);
            self.last_revoked = Some(invite_link.to_string());
            self.error = None;
        } else {
            self.error = Some("Couldn’t revoke that invite link.".to_string());
        }
        // The cached list is now incomplete; a refresh is advised.
        self.stale = true;
    }

    // ------------------------------------------------- authoritative updates

    /// Ingest a raw TDLib value that affects the invite links (bump the pending count
    /// on a link a user requested via). No raw link is stored beyond the existing rows.
    pub fn apply_update(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        match type_str(&v) {
            Some("updateNewChatJoinRequest") if v["chat_id"].as_i64() == self.scope_chat => {
                if let Some(update) = parse_chat_invite_link(&v["invite_link"])
                    && let Some(l) = self
                        .links
                        .iter_mut()
                        .find(|l| l.invite_link == update.invite_link)
                {
                    l.pending_join_request_count = update.pending_join_request_count;
                }
            }
            _ => {}
        }
    }

    // ----------------------------------------------------------- lifecycle

    /// Drop any pending request whose deadline passed, surfacing a generic note.
    pub fn expire(&mut self, now: Instant) {
        if self.pending.as_ref().is_some_and(|p| p.deadline <= now) {
            self.pending = None;
            self.error = Some("That invite-link update timed out.".to_string());
        }
    }

    /// Earliest outstanding deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|p| p.deadline)
    }

    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Drop all state (auth loss / account or chat switch). Clears every cached raw
    /// invite-link string and the last created/revoked records.
    pub fn clear(&mut self) {
        self.can_manage = false;
        self.creator_user_id = None;
        self.epoch = 0;
        self.pending = None;
        self.scope_chat = None;
        self.links.clear();
        self.links_total = None;
        self.cursor = None;
        self.has_more = false;
        self.stale = false;
        self.last_created = None;
        self.last_revoked = None;
        self.error = None;
    }

    // ------------------------------------------------------------ readers

    #[must_use]
    pub fn links(&self) -> &[ChatInviteLink] {
        self.links.as_slice()
    }

    #[must_use]
    pub fn links_total(&self) -> Option<i32> {
        self.links_total
    }

    #[must_use]
    pub fn has_more(&self) -> bool {
        self.has_more
    }

    #[must_use]
    pub fn stale(&self) -> bool {
        self.stale
    }

    #[must_use]
    pub fn scoped_chat_id(&self) -> Option<i64> {
        self.scope_chat
    }

    #[must_use]
    pub fn last_created(&self) -> Option<&ChatInviteLink> {
        self.last_created.as_ref()
    }

    #[must_use]
    pub fn last_revoked(&self) -> Option<&str> {
        self.last_revoked.as_deref()
    }
}

impl Default for InviteLinkAdmin {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: u64 = 3;
    const CHAT: i64 = 55;
    const CREATOR: i64 = 7;

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn link(id: i64, is_primary: bool) -> serde_json::Value {
        serde_json::json!({
            "@type": "chatInviteLink",
            "invite_link": format!("https://t.me/+{id}"),
            "name": format!("name{id}"),
            "creator_user_id": CREATOR,
            "date": 100,
            "edit_date": 100,
            "expiration_date": 0,
            "subscription_pricing": Value::Null,
            "member_limit": 0,
            "member_count": 5,
            "expired_member_count": 0,
            "pending_join_request_count": 0,
            "creates_join_request": false,
            "is_primary": is_primary,
            "is_revoked": false,
        })
    }

    fn page(links: Vec<serde_json::Value>, total: i32) -> String {
        serde_json::json!({"@type":"chatInviteLinks","total_count":total,"invite_links":links})
            .to_string()
    }

    fn admin() -> InviteLinkAdmin {
        let mut a = InviteLinkAdmin::new();
        a.set_can_manage(true);
        a.set_creator(CREATOR);
        a
    }

    // ------------------------------------------------------- request builders

    #[test]
    fn namespace_is_unique_and_never_collides() {
        assert!(is_link_admin_extra("fzli0"));
        assert!(is_link_admin_extra("fzli123"));
        // A sibling prefix steals only if it is a prefix of ours; ensure none are.
        for sibling in [
            "fza", "fzg", "fzr", "fzs", "fzq", "fzf", "fzdt", "fzpin", "fzds", "fzip:", "fzra",
            "fzpo", "fzfw", "fzsp", "fzcl", "fzcf", "fzci", "fzcd", "fzme", "fzmx", "fzcm", "fzkb",
            "fzft", "fzib", "fzma", "fzsq",
        ] {
            assert!(
                !EXTRA_PREFIX.starts_with(sibling),
                "`{sibling}` must not steal `{EXTRA_PREFIX}`"
            );
        }
        assert!(is_link_admin_extra("fzli"));
        assert!(!is_link_admin_extra(""));
        assert!(!is_link_admin_extra("fzcl0"));
        assert!(!is_link_admin_extra("fza0"));
    }

    #[test]
    fn list_request_matches_schema() {
        let j: Value =
            serde_json::from_str(&list_request("fzli1", CHAT, CREATOR, false, 0, "", 25)).unwrap();
        assert_eq!(j["@type"], "getChatInviteLinks");
        assert_eq!(j["chat_id"], CHAT);
        assert_eq!(j["creator_user_id"], CREATOR);
        assert_eq!(j["is_revoked"], false);
        assert_eq!(j["offset_date"], 0);
        assert_eq!(j["offset_invite_link"], "");
        assert_eq!(j["limit"], 25);
    }

    #[test]
    fn create_request_is_named_ordinary_and_approval_disables_max() {
        let j: Value =
            serde_json::from_str(&create_request("fzli2", CHAT, "my link", 0, 100, false)).unwrap();
        assert_eq!(j["@type"], "createChatInviteLink");
        assert_eq!(j["name"], "my link");
        assert_eq!(j["member_limit"], 100);
        assert_eq!(j["creates_join_request"], false);

        // Approval forces member_limit = 0 (no max with approval).
        let j2: Value =
            serde_json::from_str(&create_request("fzli2", CHAT, "link", 0, 999_999, true)).unwrap();
        assert_eq!(j2["member_limit"], 0);
        assert_eq!(j2["creates_join_request"], true);

        // Name is clamped to 32 chars.
        let long = "x".repeat(40);
        let j3: Value =
            serde_json::from_str(&create_request("fzli2", CHAT, &long, 0, 0, false)).unwrap();
        assert_eq!(j3["name"].as_str().unwrap().chars().count(), 32);
    }

    #[test]
    fn revoke_request_matches_schema() {
        let j: Value =
            serde_json::from_str(&revoke_request("fzli3", CHAT, "https://t.me/+a")).unwrap();
        assert_eq!(j["@type"], "revokeChatInviteLink");
        assert_eq!(j["chat_id"], CHAT);
        assert_eq!(j["invite_link"], "https://t.me/+a");
    }

    // ------------------------------------------------------------- parsing

    #[test]
    fn parse_chat_invite_link_is_strict_and_marks_subscription() {
        let ok = parse_chat_invite_link(&link(1, false)).unwrap();
        assert_eq!(ok.invite_link, "https://t.me/+1");
        assert_eq!(ok.creator_user_id, CREATOR);
        assert!(
            !ok.subscription,
            "ordinary link has no subscription pricing"
        );
        assert!(!ok.is_primary);

        // Malformed / wrong type rejected.
        assert!(parse_chat_invite_link(&serde_json::json!({"@type":"message"})).is_none());
        let mut empty = link(1, false);
        empty["invite_link"] = serde_json::json!("");
        assert!(parse_chat_invite_link(&empty).is_none());
        let mut bad_creator = link(1, false);
        bad_creator["creator_user_id"] = serde_json::json!(0);
        assert!(parse_chat_invite_link(&bad_creator).is_none());
    }

    #[test]
    fn parse_links_page_bounds_and_drops_bad_rows() {
        let mut rows = Vec::new();
        for i in 0..50 {
            rows.push(link(i, i == 0));
        }
        rows.push(serde_json::json!({"@type": "chatJoinRequest", "user_id": 1}));
        let p = parse_links_page(&serde_json::from_str::<Value>(&page(rows.clone(), 60)).unwrap())
            .unwrap();
        assert_eq!(p.links.len(), MAX_LINKS, "bounded to MAX_LINKS");
        assert_eq!(p.total_count, 60);
        assert!(parse_links_page(&serde_json::json!({"@type":"ok"})).is_none());
    }

    // ------------------------------------------------------------- coordinator

    #[test]
    fn gated_on_manage_and_creator() {
        let mut a = InviteLinkAdmin::new();
        // Not an admin / no creator -> refuse.
        assert!(a.list(CHAT, EPOCH, Instant::now()).is_none());
        a.set_can_manage(true);
        assert!(
            a.list(CHAT, EPOCH, Instant::now()).is_none(),
            "creator missing"
        );
        a.set_creator(CREATOR);
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatInviteLinks");
        assert_eq!(v["creator_user_id"], CREATOR);
    }

    #[test]
    fn list_reply_populates_bounded_links_and_cursor() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":2,
            "invite_links":[link(1,false), link(2,true)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert_eq!(a.links().len(), 2);
        assert_eq!(a.links_total(), Some(2));
        assert!(!a.stale());
        assert_eq!(a.cursor.as_ref().unwrap().date, 100);
        assert_eq!(a.cursor.as_ref().unwrap().link, "https://t.me/+2");
        assert!(!a.has_more(), "2 rows < limit, no more");
    }

    #[test]
    fn stale_and_foreign_extras_ignored_and_scoped() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);

        // Wrong epoch ignored (request stays pending).
        let bad_epoch = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":1,"invite_links":[link(1,false)]
        });
        a.handle(&bad_epoch.to_string(), EPOCH + 1, Instant::now());
        assert!(a.is_busy());

        // Foreign extra ignored.
        let foreign = serde_json::json!({
            "@type":"chatInviteLinks","@extra":"fzli999","total_count":1,"invite_links":[link(1,false)]
        });
        a.handle(&foreign.to_string(), EPOCH, Instant::now());
        assert!(a.is_busy());

        // Correct reply applies.
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":1,"invite_links":[link(1,false)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert_eq!(a.links().len(), 1);
    }

    #[test]
    fn chat_switch_clears_raw_links_and_drops_old_pending() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":1,"invite_links":[link(1,false)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert_eq!(a.links().len(), 1);
        assert_eq!(a.scoped_chat_id(), Some(CHAT));

        // Switch to another chat: current cached raw link strings must be dropped.
        a.list(CHAT + 1, EPOCH, Instant::now());
        assert!(a.links().is_empty(), "links cleared on chat switch");
        assert_eq!(a.scoped_chat_id(), Some(CHAT + 1));
    }

    #[test]
    fn permission_loss_retires_pending_and_erases_link_scope() {
        let mut a = admin();
        let request = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        a.set_can_manage(false);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks", "@extra":extra_of(&request),
            "total_count":1, "invite_links":[link(1,false)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert!(a.links().is_empty());
        assert_eq!(a.scoped_chat_id(), None);
        assert!(!a.is_busy());
        assert!(a.more(EPOCH, Instant::now()).is_none());
    }

    #[test]
    fn revoke_refuses_primary_and_allows_non_primary() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":2,
            "invite_links":[link(1,false), link(2,true)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert!(a.can_revoke("https://t.me/+1"));
        assert!(!a.can_revoke("https://t.me/+999"));
        assert!(
            a.revoke(CHAT - 1, "https://t.me/+1", EPOCH, Instant::now())
                .is_none()
        );
        assert!(
            a.revoke(CHAT, "https://t.me/+1", EPOCH + 1, Instant::now())
                .is_none()
        );
        assert!(
            !a.can_revoke("https://t.me/+2"),
            "primary cannot be revoked"
        );

        // Revoking the primary refuses (returns None, no send).
        assert!(
            a.revoke(CHAT, "https://t.me/+2", EPOCH, Instant::now())
                .is_none()
        );
        // Revoking a non-primary sends.
        let json = a
            .revoke(CHAT, "https://t.me/+1", EPOCH, Instant::now())
            .unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "revokeChatInviteLink");
    }

    #[test]
    fn revoke_reply_records_and_marks_stale_without_auto_mutation() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let list_extra = extra_of(&json);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":list_extra,"total_count":2,
            "invite_links":[link(1,false), link(2,false)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert_eq!(a.links().len(), 2);

        // Revoke link 1 (non-primary).
        let json = a
            .revoke(CHAT, "https://t.me/+1", EPOCH, Instant::now())
            .unwrap();
        let extra = extra_of(&json);
        // Before reply, no row is removed (no auto-mutation).
        assert_eq!(a.links().len(), 2);
        // Revoke reply is a ChatInviteLinks; it records + marks stale, mutates nothing.
        let rev = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":1,"invite_links":[link(2,false)]
        });
        a.handle(&rev.to_string(), EPOCH, Instant::now());
        assert_eq!(a.last_revoked(), Some("https://t.me/+1"));
        assert_eq!(a.links_total(), Some(1));
        assert!(a.stale());
        assert_eq!(a.links().len(), 2, "rows untouched until a refresh");
    }

    #[test]
    fn create_reply_records_created_and_marks_stale() {
        let mut a = admin();
        let json = a
            .create(CHAT, "new", 0, 100, false, EPOCH, Instant::now())
            .unwrap();
        let extra = extra_of(&json);
        let mut l = link(99, false);
        l["@extra"] = serde_json::json!(extra);
        a.handle(&l.to_string(), EPOCH, Instant::now());
        assert_eq!(a.last_created().unwrap().invite_link, "https://t.me/+99");
        assert!(a.stale());
        // An error reply surfaces a generic note.
        let json2 = a
            .create(CHAT, "x", 0, 0, false, EPOCH, Instant::now())
            .unwrap();
        let extra2 = extra_of(&json2);
        a.handle(
            &serde_json::json!({"@type":"error","@extra":extra2,"code":400,"message":"raw"})
                .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert!(a.error().is_some());
    }

    #[test]
    fn timeout_drops_pending_and_late_reply_ignored() {
        let mut a = admin().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        a.list(CHAT, EPOCH, now).unwrap();
        let late = now + Duration::from_secs(2);
        a.expire(late);
        assert!(!a.is_busy());
        assert!(a.error().is_some());

        // A reply after the deadline is ignored (request stays pending until expire).
        let json = a.list(CHAT, EPOCH, now).unwrap();
        let extra = extra_of(&json);
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":1,"invite_links":[link(1,false)]
        });
        a.handle(&reply.to_string(), EPOCH, late);
        assert!(a.is_busy());
    }

    #[test]
    fn clear_resets_all_state_including_raw_links() {
        let mut a = admin();
        let json = a
            .create(CHAT, "n", 0, 0, false, EPOCH, Instant::now())
            .unwrap();
        let extra = extra_of(&json);
        let mut created = link(9, false);
        created["@extra"] = serde_json::json!(extra);
        a.handle(&created.to_string(), EPOCH, Instant::now());
        assert!(a.last_created().is_some());
        a.clear();
        assert!(!a.is_busy());
        assert!(a.links().is_empty());
        assert!(a.links_total().is_none());
        assert!(a.last_created().is_none());
        assert!(a.last_revoked().is_none());
        assert!(a.scoped_chat_id().is_none());
        assert!(a.error().is_none());
    }

    #[test]
    fn more_uses_cursor_and_stops_when_no_more() {
        let mut a = admin();
        a.set_limit(2);
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        // Two rows exactly at the limit -> has_more true (total_count > len).
        let reply = serde_json::json!({
            "@type":"chatInviteLinks","@extra":extra,"total_count":3,"invite_links":[link(1,false), link(2,false)]
        });
        a.handle(&reply.to_string(), EPOCH, Instant::now());
        assert!(a.has_more());

        let more = a.more(EPOCH, Instant::now()).unwrap();
        let m: Value = serde_json::from_str(&more).unwrap();
        assert_eq!(m["offset_date"], 100);
        assert_eq!(m["offset_invite_link"], "https://t.me/+2");
    }
}
