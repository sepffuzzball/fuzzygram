//! Exact, scoped, bounded Telegram invite check / explicit join, and admin
//! single-join-request list / approve / decline.
//!
//! This is the invite slice of the landing. It is deliberately **self-contained**:
//! it parses raw JSON strings / `serde_json::Value` objects and never touches any
//! shared `model` / `parse` / `session` module — and it never issues an external
//! HTTP request. Everything goes through TDLib, strictly per the pinned
//! `td_api.tl`:
//!
//! * [`check_invite_request`] → `checkChatInviteLink` → `chatInviteLinkInfo`
//!   (an offline check that needs no network beyond TDLib);
//! * [`join_invite_request`] → `joinChatByInviteLink` → a `ChatJoinResult`
//!   (`chatJoinResultSuccess` / `chatJoinResultRequestSent` /
//!   `chatJoinResultGuardBotApprovalRequired` / `chatJoinResultDeclined`);
//! * [`join_requests_request`] → `getChatJoinRequests` → `chatJoinRequests`
//!   (admin-gated, requires `can_invite_users`);
//! * [`process_request_request`] → `processChatJoinRequest` → `Ok`;
//! * [`process_all_request`] → `processChatJoinRequests` → `Ok`.
//!
//! Only **canonical Telegram invite forms** are accepted — `t.me/+<hash>`,
//! `t.me/joinchat/<hash>` and `t.me/<public username>` (plus `tg://` and
//! `http://`/`www.` aliases) — never message links, unknown hosts, or garbage.
//!
//! ## No autojoin, no optimism
//!
//! Checking an invite never joins. The caller decides to join by calling
//! [`InvitesCoordinator::join`] explicitly. Neither the check nor the join nor an
//! approve/decline mutates any badge/chat optimistically: results are applied only
//! from exact correlated replies and authoritative updates. An `error` or a
//! timeout leaves prior state untouched and surfaces a generic note.
//!
//! ## Permissions via the host
//!
//! The admin join-request features require current **authoritative** admin
//! permissions, which only the host can know (from the live chat status /
//! `can_invite_users`). The coordinator never guesses: the host must call
//! [`InvitesCoordinator::set_can_manage`] before any admin action, and the gated
//! methods otherwise refuse (send nothing, surface nothing).
//!
//! ## Scoping
//!
//! Every correlated request is tagged with a unique `fzci` `@extra` and the auth
//! epoch; a stale/foreign/expired reply is ignored. The admin list is scoped to
//! exactly one tracked `admin_chat_id` and each request row is addressed by its
//! `user_id`.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix dedicated to this coordinator. It does not collide
/// with any other coordinator namespace (`fz`, `fzg`, `fzr`, `fzs`, `fzq`,
/// `fza`, `fzf`, `fzdt`, `fzpin`, `fzpreview`, `fzds`, `fzip`, `fzra`, `fzpo`,
/// `fzfw`, `fzsp`, `fzap`, `fzcp`, `fzpc`, `fzcl`, `fzcf`), none of which start
/// with `fzci`.
pub const EXTRA_PREFIX: &str = "fzci";

/// Default time-to-live for a pending request before it is dropped.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Largest magnitude accepted for a TDLib `int53` id.
const INT53_MAX: i64 = (1_i64 << 53) - 1;

/// Default join-request page size.
const DEFAULT_LIMIT: i32 = 20;
/// Maximum page size accepted (TDLib may ignore larger values).
const MAX_LIMIT: i32 = 100;

/// Hard cap on join-request rows kept in the admin list (bounded lifecycle).
const MAX_REQUESTS: usize = 24;
/// Hard cap on `member_user_ids` retained from an invite-info reply.
const MAX_MEMBER_IDS: usize = 12;
/// Field length bounds for display strings.
const MAX_TITLE: usize = 96;
const MAX_DESC: usize = 512;
const MAX_BIO: usize = 160;

/// Process-global counter so a token is never recycled across coordinator
/// instances or accounts. Exhaustion fails closed (returns `None`).
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this invite coordinator.
#[must_use]
pub fn is_invites_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Allocate a fresh correlated `@extra` token. `None` only on counter exhaustion.
fn fresh_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

// ---------------------------------------------------------------- invite link

/// The canonical kind of a Telegram invite link, after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteLinkKind {
    /// `https://t.me/+<hash>` (or the legacy `t.me/joinchat/<hash>`), private.
    Private(String),
    /// `https://t.me/<public username>`.
    Public(String),
}

/// Stricter public username: 3-64 ASCII alnum/underscore, not purely numeric,
/// and not starting with a digit.
fn valid_public(name: &str) -> bool {
    if name.len() < 3 || name.len() > 64 {
        return false;
    }
    if name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    if name.chars().all(|c| c.is_ascii_digit() || c == '_')
        && !name.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Private hash: 1-128 base64url chars (`A-Za-z0-9-_`).
fn valid_hash(hash: &str) -> bool {
    !hash.is_empty()
        && hash.len() <= 128
        && hash
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Canonicalise an invite link. Accepts only canonical Telegram forms; `None`
/// for everything else (message links, foreign hosts, empty strings).
fn canonical(s: &str) -> Option<(String, InviteLinkKind)> {
    if s.is_empty() {
        return None;
    }
    // `tg://join?invite=<hash>` and `tg://resolve?domain=<name>`.
    if let Some(rest) = s.strip_prefix("tg://join?invite=") {
        let hash = rest.trim();
        if valid_hash(hash) {
            return Some((
                format!("https://t.me/+{hash}"),
                InviteLinkKind::Private(hash.to_owned()),
            ));
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix("tg://resolve?domain=") {
        let name = rest.split(['&', '?']).next().unwrap_or(rest);
        if valid_public(name) {
            return Some((
                format!("https://t.me/{name}"),
                InviteLinkKind::Public(name.to_owned()),
            ));
        }
        return None;
    }

    // Strip scheme (https/http, or none) and an optional `www.`.
    let no_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let hostpath = no_scheme.strip_prefix("www.").unwrap_or(no_scheme);

    let (host, path) = hostpath.split_once('/').unwrap_or((hostpath, ""));
    if host != "t.me" && host != "telegram.me" {
        return None;
    }
    let path = path.trim_end_matches('/');
    // Drop any query string and trailing junk.
    let path0 = path.split('?').next().unwrap_or(path);
    if path0.is_empty() {
        return None;
    }

    // Private: +hash (and the legacy joinchat/<hash> form).
    if let Some(hash) = path0.strip_prefix('+') {
        return valid_hash(hash).then(|| {
            (
                format!("https://t.me/+{hash}"),
                InviteLinkKind::Private(hash.to_owned()),
            )
        });
    }
    if let Some(rest) = path0.strip_prefix("joinchat/") {
        let hash = rest.strip_prefix('+').unwrap_or(rest);
        return valid_hash(hash).then(|| {
            (
                format!("https://t.me/+{hash}"),
                InviteLinkKind::Private(hash.to_owned()),
            )
        });
    }
    // Public username only (single path segment; message links like
    // `t.me/name/123` contain a slash and are rejected).
    if path0.contains('/') {
        return None;
    }
    valid_public(path0).then(|| {
        (
            format!("https://t.me/{path0}"),
            InviteLinkKind::Public(path0.to_owned()),
        )
    })
}

/// Validate and normalise a raw invite link into the canonical TDLib form.
/// Returns `None` for any non-canonical input.
#[must_use]
pub fn normalize_invite_link(raw: &str) -> Option<String> {
    canonical(raw.trim()).map(|(link, _)| link)
}

/// Validate and classify a raw invite link. Returns `None` for non-canonical input.
#[must_use]
pub fn classify_invite_link(raw: &str) -> Option<InviteLinkKind> {
    canonical(raw.trim()).map(|(_, kind)| kind)
}

// ---------------------------------------------------------------- requests

/// `checkChatInviteLink` request (offline validity + info).
pub fn check_invite_request(extra: &str, link: &str) -> String {
    json!({"@type": "checkChatInviteLink", "@extra": extra, "invite_link": link}).to_string()
}

/// `joinChatByInviteLink` request (explicit join — never automatic).
pub fn join_invite_request(extra: &str, link: &str) -> String {
    json!({"@type": "joinChatByInviteLink", "@extra": extra, "invite_link": link}).to_string()
}

/// `getChatJoinRequests` request. `invite_link` empty means "all request links".
/// `offset_request` is passed as `null` (from the beginning).
pub fn join_requests_request(
    extra: &str,
    chat_id: i64,
    invite_link: &str,
    query: &str,
    limit: i32,
) -> String {
    json!({
        "@type": "getChatJoinRequests",
        "@extra": extra,
        "chat_id": chat_id,
        "invite_link": invite_link,
        "query": query,
        "offset_request": null,
        "limit": clamp_limit(limit),
    })
    .to_string()
}

/// `processChatJoinRequest` — approve/decline a single pending request.
pub fn process_request_request(extra: &str, chat_id: i64, user_id: i64, approve: bool) -> String {
    json!({
        "@type": "processChatJoinRequest",
        "@extra": extra,
        "chat_id": chat_id,
        "user_id": user_id,
        "approve": approve,
    })
    .to_string()
}

/// `processChatJoinRequests` — approve/decline all requests for a link (or all).
pub fn process_all_request(extra: &str, chat_id: i64, invite_link: &str, approve: bool) -> String {
    json!({
        "@type": "processChatJoinRequests",
        "@extra": extra,
        "chat_id": chat_id,
        "invite_link": invite_link,
        "approve": approve,
    })
    .to_string()
}

fn clamp_limit(limit: i32) -> i32 {
    limit.clamp(1, MAX_LIMIT)
}

/// Whether `chat_id` is a sane nonzero int53 target.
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

fn int53_at(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

fn str_at(v: &Value, key: &str, max: usize) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(max)
        .collect()
}

/// Whether a reply is an `error` carrying the given code.
#[must_use]
pub fn is_error_code(v: &Value, code: i64) -> bool {
    type_str(v) == Some("error") && v.get("code").and_then(Value::as_i64) == Some(code)
}

/// Whether a reply is a plain `ok`.
#[must_use]
pub fn is_ok(v: &Value) -> bool {
    type_str(v) == Some("ok")
}

/// Kind of chat an invite points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteChatKind {
    BasicGroup,
    Supergroup,
    Channel,
    Unknown,
}

/// A bounded, validated `chatInviteLinkInfo` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteInfo {
    /// The chat id; `None` when the user has no access before joining (0 in the
    /// schema), or when the id is not a valid nonzero int53.
    pub chat_id: Option<i64>,
    /// Seconds of read access granted before joining; 0 if none.
    pub accessible_for: i32,
    pub kind: InviteChatKind,
    pub title: String,
    pub description: String,
    pub member_count: i32,
    /// A bounded set of member ids known to the current user.
    pub member_user_ids: Vec<i64>,
    /// Whether the link only creates a join request (approval required).
    pub creates_join_request: bool,
    pub is_public: bool,
}

/// Strict parse of a `chatInviteLinkInfo` reply. Malformed/unknown `@type` → `None`.
pub fn parse_invite_info(v: &Value) -> Option<InviteInfo> {
    if type_str(v) != Some("chatInviteLinkInfo") {
        return None;
    }
    let chat_id = int53_at(v, "chat_id").filter(|id| *id != 0);
    let kind = match v.get("type").and_then(type_str) {
        Some("inviteLinkChatTypeBasicGroup") => InviteChatKind::BasicGroup,
        Some("inviteLinkChatTypeSupergroup") => InviteChatKind::Supergroup,
        Some("inviteLinkChatTypeChannel") => InviteChatKind::Channel,
        _ => InviteChatKind::Unknown,
    };
    let member_user_ids = v
        .get("member_user_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(int53_at_self)
                .take(MAX_MEMBER_IDS)
                .collect()
        })
        .unwrap_or_default();
    Some(InviteInfo {
        chat_id,
        accessible_for: v
            .get("accessible_for")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
        kind,
        title: str_at(v, "title", MAX_TITLE),
        description: str_at(v, "description", MAX_DESC),
        member_count: v
            .get("member_count")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
        member_user_ids,
        creates_join_request: bool_at(v, "creates_join_request"),
        is_public: bool_at(v, "is_public"),
    })
}

/// Strict int53 read of a bare JSON number (not an object).
fn int53_at_self(item: &Value) -> Option<i64> {
    match item {
        Value::Number(n) => {
            let x = n.as_i64()?;
            (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
        }
        _ => None,
    }
}

/// The semantic outcome of a `joinChatByInviteLink` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinOutcome {
    /// Joined successfully; `chat_id` is the now-accessible chat.
    Success { chat_id: i64 },
    /// The join request was sent and awaits administrator approval.
    RequestSent,
    /// A guard bot must approve through a Web App before joining.
    GuardBotApprovalRequired { bot_user_id: i64, query_id: i64 },
    /// The join was declined.
    Declined,
}

/// Strict parse of a `ChatJoinResult` reply. Anything not a known variant → `None`.
pub fn parse_join_result(v: &Value) -> Option<JoinOutcome> {
    match type_str(v)? {
        "chatJoinResultSuccess" => Some(JoinOutcome::Success {
            chat_id: int53_at(v, "chat_id").filter(|id| *id != 0)?,
        }),
        "chatJoinResultRequestSent" => Some(JoinOutcome::RequestSent),
        "chatJoinResultGuardBotApprovalRequired" => Some(JoinOutcome::GuardBotApprovalRequired {
            bot_user_id: int53_at(v, "bot_user_id").filter(|id| *id != 0)?,
            query_id: v.get("query_id").and_then(Value::as_i64).unwrap_or(0),
        }),
        "chatJoinResultDeclined" => Some(JoinOutcome::Declined),
        _ => None,
    }
}

/// A single pending join request (a row in the admin list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRequest {
    pub user_id: i64,
    pub date: i32,
    pub bio: String,
}

/// Strict parse of a `chatJoinRequest` object. Unknown `@type` or a bad user id → `None`.
pub fn parse_join_request(v: &Value) -> Option<JoinRequest> {
    if type_str(v) != Some("chatJoinRequest") {
        return None;
    }
    let user_id = int53_at(v, "user_id").filter(|id| *id != 0)?;
    Some(JoinRequest {
        user_id,
        date: v
            .get("date")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
        bio: str_at(v, "bio", MAX_BIO),
    })
}

/// A bounded page of join requests (`chatJoinRequests` reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestsPage {
    pub total_count: i32,
    pub requests: Vec<JoinRequest>,
}

/// Strict parse of a `chatJoinRequests` reply, bounded by [`MAX_REQUESTS`].
pub fn parse_join_requests_page(v: &Value) -> Option<RequestsPage> {
    if type_str(v) != Some("chatJoinRequests") {
        return None;
    }
    let requests = v
        .get("requests")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(parse_join_request)
                .take(MAX_REQUESTS)
                .collect()
        })
        .unwrap_or_default();
    let total_count = v
        .get("total_count")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|t| *t >= 0)
        .unwrap_or(0);
    Some(RequestsPage {
        total_count,
        requests,
    })
}

/// The pending-join-request summary carried by `updateChatPendingJoinRequests`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSummary {
    pub total_count: i32,
    pub user_ids: Vec<i64>,
}

/// Strict parse of a `chatJoinRequestsInfo` object (update summary).
pub fn parse_pending_summary(v: &Value) -> Option<PendingSummary> {
    if type_str(v) != Some("chatJoinRequestsInfo") {
        return None;
    }
    let user_ids = v
        .get("user_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(int53_at_self).take(3).collect())
        .unwrap_or_default();
    let total_count = v
        .get("total_count")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|t| *t >= 0)
        .unwrap_or(0);
    Some(PendingSummary {
        total_count,
        user_ids,
    })
}

// ---------------------------------------------------------------- coordinator

enum InviteFlow {
    Check { link: String },
    Join { link: String },
}

struct InvitePending {
    extra: String,
    epoch: u64,
    flow: InviteFlow,
    deadline: Instant,
}

enum AdminAction {
    List { invite_link: String, query: String },
    Process { user_id: i64, approve: bool },
    ProcessAll { invite_link: String, approve: bool },
}

struct AdminPending {
    extra: String,
    epoch: u64,
    chat_id: i64,
    action: AdminAction,
    deadline: Instant,
}

/// Scoped, bounded coordinator for invite check/join and admin join-request
/// management. Never mutates optimistically; surfaces only generic outcomes.
pub struct InvitesCoordinator {
    can_manage: bool,
    epoch: u64,
    invite: Option<InvitePending>,
    admin: Option<AdminPending>,
    invite_info: Option<InviteInfo>,
    checked: Option<(u64, String, Instant)>,
    join_result: Option<JoinOutcome>,
    joined_chat_id: Option<i64>,
    requests: Vec<JoinRequest>,
    requests_total: Option<i32>,
    requests_stale: bool,
    /// The single chat the admin join-request list is scoped to.
    admin_chat_id: Option<i64>,
    invite_error: Option<String>,
    admin_error: Option<String>,
    ttl: Duration,
    limit: i32,
}

impl InvitesCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            can_manage: false,
            epoch: 0,
            invite: None,
            admin: None,
            invite_info: None,
            checked: None,
            join_result: None,
            joined_chat_id: None,
            requests: Vec::new(),
            requests_total: None,
            requests_stale: false,
            admin_chat_id: None,
            invite_error: None,
            admin_error: None,
            ttl: DEFAULT_TTL,
            limit: DEFAULT_LIMIT,
        }
    }

    /// Builds a coordinator with a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Set the page size used by `getChatJoinRequests` (clamped).
    pub fn set_limit(&mut self, limit: i32) {
        self.limit = clamp_limit(limit);
    }

    /// Set whether the host currently has authoritative admin (`can_invite_users`)
    /// permission. Gated admin methods refuse when this is `false`.
    pub fn set_can_manage(&mut self, can_manage: bool) {
        self.can_manage = can_manage;
    }

    /// Whether admin join-request features are currently permitted.
    #[must_use]
    pub fn can_manage(&self) -> bool {
        self.can_manage
    }

    /// Report generic invite-check/join failures. `set_can_manage` never uses it.
    #[must_use]
    pub fn invite_error(&self) -> Option<&str> {
        self.invite_error.as_deref()
    }

    /// Report generic admin join-request failures.
    #[must_use]
    pub fn admin_error(&self) -> Option<&str> {
        self.admin_error.as_deref()
    }

    // ------------------------------------------------------- invite check/join

    /// Check an invite link (offline). Never autojoins. Refuses while an invite
    /// request is in flight. Returns the `checkChatInviteLink` JSON, or `None`.
    pub fn check(&mut self, link: &str, epoch: u64, now: Instant) -> Option<String> {
        let (link, InviteLinkKind::Private(_)) = canonical(link.trim())? else {
            return None; // public usernames belong to searchPublicChat
        };
        if self.invite.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.invite_error = None;
        self.checked = None;
        self.invite_info = None;
        self.join_result = None;
        self.joined_chat_id = None;
        let extra = fresh_extra()?;
        let json = check_invite_request(&extra, &link);
        self.invite = Some(InvitePending {
            extra,
            epoch,
            flow: InviteFlow::Check { link },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Explicitly join by invite link. Refuses while an invite request is in
    /// flight, or if the link is not canonical. Returns the `joinChatByInviteLink`
    /// JSON, or `None`.
    pub fn join(&mut self, link: &str, epoch: u64, now: Instant) -> Option<String> {
        let link = normalize_invite_link(link)?;
        if self.invite.is_some()
            || !self
                .checked
                .as_ref()
                .is_some_and(|(checked_epoch, checked_link, until)| {
                    *checked_epoch == epoch && checked_link == &link && now < *until
                })
        {
            return None;
        }
        self.epoch = epoch;
        self.invite_error = None;
        let extra = fresh_extra()?;
        self.checked = None;
        let json = join_invite_request(&extra, &link);
        self.invite = Some(InvitePending {
            extra,
            epoch,
            flow: InviteFlow::Join { link },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    // -------------------------------------------------- admin join requests

    /// List pending join requests for `chat_id`. Gated on [`Self::can_manage`].
    /// Refuses if an admin request is already in flight. Returns the
    /// `getChatJoinRequests` JSON, or `None`.
    pub fn list_requests(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<String> {
        self.list_requests_with(chat_id, "", "", epoch, now)
    }

    /// List pending join requests with an explicit invite-link filter and query.
    pub fn list_requests_with(
        &mut self,
        chat_id: i64,
        invite_link: &str,
        query: &str,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if !self.can_manage || !valid_chat_id(chat_id) || self.admin.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.admin_error = None;
        self.requests_stale = false;
        let extra = fresh_extra()?;
        let json = join_requests_request(&extra, chat_id, invite_link, query, self.limit);
        self.admin_chat_id = Some(chat_id);
        self.admin = Some(AdminPending {
            extra,
            epoch,
            chat_id,
            action: AdminAction::List {
                invite_link: invite_link.to_string(),
                query: query.to_string(),
            },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Approve a single pending request. Gated on [`Self::can_manage`]. Returns
    /// the `processChatJoinRequest` JSON, or `None`. No optimistic removal: the
    /// row stays until the server confirms (`ok`), then the list is re-fetched.
    pub fn approve(
        &mut self,
        chat_id: i64,
        user_id: i64,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.process(chat_id, user_id, true, epoch, now)
    }

    /// Decline a single pending request. Gated on [`Self::can_manage`].
    pub fn decline(
        &mut self,
        chat_id: i64,
        user_id: i64,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.process(chat_id, user_id, false, epoch, now)
    }

    fn process(
        &mut self,
        chat_id: i64,
        user_id: i64,
        approve: bool,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if !self.can_manage
            || !valid_chat_id(chat_id)
            || !(user_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&user_id))
            || self.admin.is_some()
        {
            return None;
        }
        self.epoch = epoch;
        self.admin_error = None;
        let extra = fresh_extra()?;
        let json = process_request_request(&extra, chat_id, user_id, approve);
        self.admin_chat_id = Some(chat_id);
        self.admin = Some(AdminPending {
            extra,
            epoch,
            chat_id,
            action: AdminAction::Process { user_id, approve },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Approve all pending requests for a link (empty = all links). Gated.
    pub fn approve_all(
        &mut self,
        chat_id: i64,
        invite_link: &str,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.process_all(chat_id, invite_link, true, epoch, now)
    }

    /// Decline all pending requests for a link (empty = all links). Gated.
    pub fn decline_all(
        &mut self,
        chat_id: i64,
        invite_link: &str,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        self.process_all(chat_id, invite_link, false, epoch, now)
    }

    fn process_all(
        &mut self,
        chat_id: i64,
        invite_link: &str,
        approve: bool,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if !self.can_manage || !valid_chat_id(chat_id) || self.admin.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.admin_error = None;
        let extra = fresh_extra()?;
        let json = process_all_request(&extra, chat_id, invite_link, approve);
        self.admin_chat_id = Some(chat_id);
        self.admin = Some(AdminPending {
            extra,
            epoch,
            chat_id,
            action: AdminAction::ProcessAll {
                invite_link: invite_link.to_string(),
                approve,
            },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    // ------------------------------------------------- correlation

    /// Process one correlated `fzci` reply. Only the exact pending token and epoch
    /// are accepted. Returns a follow-up JSON to send (e.g. a re-list after an
    /// approve/decline `ok`), or `None`.
    pub fn handle(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<String> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return None;
        };
        let extra = v.get("@extra").and_then(Value::as_str)?;

        if let Some(inv) = &self.invite
            && inv.extra == extra
            && inv.epoch == epoch
        {
            // A reply past its deadline is stale: ignore it (the request stays
            // pending until `expire` reaps it, which surfaces the generic note).
            if inv.deadline <= now {
                return None;
            }
            return self.on_invite_reply(&v, now);
        }

        if let Some(p) = &self.admin
            && p.extra == extra
            && p.epoch == epoch
        {
            if p.deadline <= now {
                return None;
            }
            return self.on_admin_reply(&v, now);
        }

        None
    }

    fn on_invite_reply(&mut self, v: &Value, now: Instant) -> Option<String> {
        let inv = self.invite.take()?;
        match inv.flow {
            InviteFlow::Check { link } => match type_str(v) {
                Some("chatInviteLinkInfo") => {
                    self.invite_info = parse_invite_info(v);
                    self.invite_error = None;
                    // A well-typed reply that fails to parse is a generic failure.
                    if self.invite_info.is_none() {
                        self.invite_error = Some("Couldn’t read the invite link.".to_string());
                    } else {
                        self.checked = Some((inv.epoch, link, now + Duration::from_secs(60)));
                    }
                    None
                }
                Some("error") => {
                    self.invite_error = Some("That invite link isn’t valid here.".to_string());
                    None
                }
                _ => {
                    self.invite_error = Some("Couldn’t check the invite link.".to_string());
                    None
                }
            },
            InviteFlow::Join { .. } => match parse_join_result(v) {
                Some(JoinOutcome::Success { chat_id }) => {
                    self.join_result = Some(JoinOutcome::Success { chat_id });
                    self.joined_chat_id = Some(chat_id);
                    self.invite_error = None;
                    None
                }
                Some(outcome) => {
                    self.join_result = Some(outcome);
                    self.invite_error = None;
                    None
                }
                None => {
                    self.invite_error = Some("Couldn’t join by that invite link.".to_string());
                    None
                }
            },
        }
    }

    fn on_admin_reply(&mut self, v: &Value, now: Instant) -> Option<String> {
        let pending = self.admin.take()?;
        match pending.action {
            AdminAction::List {
                invite_link: _,
                query: _,
            } => {
                if type_str(v) == Some("chatJoinRequests") {
                    match parse_join_requests_page(v) {
                        Some(page) => {
                            self.requests = page.requests;
                            self.requests_total = Some(page.total_count);
                            self.requests_stale = false;
                            self.admin_error = None;
                        }
                        None => {
                            self.requests = Vec::new();
                            self.requests_total = None;
                            self.admin_error = Some("Couldn’t read the join requests.".to_string());
                        }
                    }
                } else {
                    self.admin_error = Some("Couldn’t load the join requests.".to_string());
                }
                None
            }
            AdminAction::Process {
                user_id: _,
                approve: _,
            } => {
                if is_ok(v) {
                    self.admin_error = None;
                    return self.relist(now);
                }
                self.admin_error = Some("Couldn’t update that request.".to_string());
                None
            }
            AdminAction::ProcessAll {
                invite_link: _,
                approve: _,
            } => {
                if is_ok(v) {
                    self.admin_error = None;
                    return self.relist(now);
                }
                self.admin_error = Some("Couldn’t update the requests.".to_string());
                None
            }
        }
    }

    /// Re-list the tracked admin chat after a confirmed process, so rows are
    /// removed only by the server's authoritative `getChatJoinRequests`.
    fn relist(&mut self, now: Instant) -> Option<String> {
        let chat_id = self.admin_chat_id?;
        if self.admin.is_some() {
            return None;
        }
        let extra = fresh_extra()?;
        let json = join_requests_request(&extra, chat_id, "", "", self.limit);
        self.admin_chat_id = Some(chat_id);
        self.admin = Some(AdminPending {
            extra,
            epoch: self.epoch,
            chat_id,
            action: AdminAction::List {
                invite_link: String::new(),
                query: String::new(),
            },
            deadline: now + self.ttl,
        });
        Some(json)
    }

    // ------------------------------------------------- authoritative updates

    /// Ingest a raw TDLib value that affects the join-request / join state. Only
    /// authoritative server-sent changes are applied; never optimistic.
    pub fn apply_update(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        match type_str(&v) {
            Some("updateNewChatJoinRequest") => {
                // A brand-new pending request for the tracked chat: add the row
                // (authoritative) and flag that the cached list is stale.
                if let Some(request) = v.get("request")
                    && let Some(row) = parse_join_request(request)
                    && self.tracks(&v)
                    && !self.requests.iter().any(|r| r.user_id == row.user_id)
                {
                    self.requests.push(row);
                    self.requests.truncate(MAX_REQUESTS);
                    self.requests_stale = true;
                }
            }
            Some("updateChatPendingJoinRequests") => {
                // The pending-requests summary changed for the tracked chat: update
                // the total hint and mark the list stale (source of truth is a
                // fresh getChatJoinRequests).
                if self.tracks(&v)
                    && let Some(summary) = v
                        .get("pending_join_requests")
                        .and_then(parse_pending_summary)
                {
                    self.requests_total = Some(summary.total_count);
                    self.requests_stale = true;
                }
            }
            Some("chat") | Some("updateNewChat") => {
                // A chat object can confirm a join succeeded. We only note that the
                // chat is now accessible via `joined_chat_id`; the host renders it
                // from its own chat store, and nothing here changes optimistically.
                let id = parse_chat_id(&v);
                if self.joined_chat_id.is_some() && self.joined_chat_id == id {
                    // no-op marker: the chat described is the one we just joined.
                }
            }
            _ => {}
        }
    }

    /// Whether a raw update concerns the currently tracked admin chat.
    fn tracks(&self, v: &Value) -> bool {
        let Some(id) = int53_at(v, "chat_id") else {
            return false;
        };
        self.admin_chat_id == Some(id)
    }

    // ------------------------------------------------- lifecycle

    /// Drop any pending request whose deadline passed. Surfaces a generic note.
    pub fn expire(&mut self, now: Instant) {
        if self.invite.as_ref().is_some_and(|p| p.deadline <= now) {
            self.invite = None;
            self.invite_error = Some("That check timed out.".to_string());
        }
        if self.admin.as_ref().is_some_and(|p| p.deadline <= now) {
            self.admin = None;
            self.admin_error = Some("That update timed out.".to_string());
        }
    }

    /// The earliest outstanding deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.invite.as_ref().map(|p| p.deadline),
            self.admin.as_ref().map(|p| p.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether any request is outstanding.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.invite.is_some() || self.admin.is_some()
    }

    #[must_use]
    pub fn invite_busy(&self) -> bool {
        self.invite.is_some()
    }

    #[must_use]
    pub fn admin_busy(&self) -> bool {
        self.admin.is_some()
    }

    /// Drop all state (auth loss / account switch).
    pub fn clear(&mut self) {
        self.epoch = 0;
        self.invite = None;
        self.admin = None;
        self.invite_info = None;
        self.checked = None;
        self.join_result = None;
        self.joined_chat_id = None;
        self.requests.clear();
        self.requests_total = None;
        self.requests_stale = false;
        self.admin_chat_id = None;
        self.invite_error = None;
        self.admin_error = None;
    }

    // ------------------------------------------------- readers

    /// The last successful `chatInviteLinkInfo`, if any.
    #[must_use]
    pub fn invite_info(&self) -> Option<&InviteInfo> {
        self.invite_info.as_ref()
    }

    /// The last `ChatJoinResult` semantics, if any.
    #[must_use]
    pub fn join_result(&self) -> Option<&JoinOutcome> {
        self.join_result.as_ref()
    }

    /// The chat id confirmed joined (from a success result), if any.
    #[must_use]
    pub fn joined_chat_id(&self) -> Option<i64> {
        self.joined_chat_id
    }

    /// The admin join-request rows (bounded), scoped to the tracked chat.
    #[must_use]
    pub fn requests(&self) -> &[JoinRequest] {
        self.requests.as_slice()
    }

    /// The approximate total pending requests from the last authoritative source.
    #[must_use]
    pub fn requests_total(&self) -> Option<i32> {
        self.requests_total
    }

    /// Whether the cached request list is stale and a re-list is recommended.
    #[must_use]
    pub fn requests_stale(&self) -> bool {
        self.requests_stale
    }

    /// The chat the admin list is currently scoped to, if any.
    #[must_use]
    pub fn admin_chat_id(&self) -> Option<i64> {
        self.admin_chat_id
    }
}

impl Default for InvitesCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// Small helper to read a chat id from either a `chat` object or an
/// `updateNewChat` wrapper.
fn parse_chat_id(v: &Value) -> Option<i64> {
    match type_str(v) {
        Some("chat") => int53_at(v, "id").filter(|id| *id != 0),
        Some("updateNewChat") => v
            .get("chat")
            .and_then(|c| int53_at(c, "id"))
            .filter(|id| *id != 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EPOCH: u64 = 9;
    const CHAT: i64 = 55;

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type":"ok","@extra":extra}).to_string()
    }

    #[test]
    fn prefix_is_recognized_and_never_collides() {
        assert!(is_invites_extra("fzci0"));
        assert!(is_invites_extra("fzci123"));
        assert!(!is_invites_extra("fzcl0"));
        assert!(!is_invites_extra("fzcf0"));
        assert!(!is_invites_extra("fzra0"));
        // The bare prefix is still recognised (a degenerate token never occurs,
        // but it does start with the prefix).
        assert!(is_invites_extra("fzci"));
        assert!(!is_invites_extra(""));
        assert!(!is_invites_extra("fz0"));
    }

    #[test]
    fn canonical_forms_only() {
        // Private invite via +hash.
        assert_eq!(
            normalize_invite_link("https://t.me/+AbC_123").as_deref(),
            Some("https://t.me/+AbC_123")
        );
        // Legacy joinchat form normalises to +hash.
        assert_eq!(
            normalize_invite_link("https://t.me/joinchat/AbC123").as_deref(),
            Some("https://t.me/+AbC123")
        );
        // Public username.
        assert_eq!(
            normalize_invite_link("https://t.me/my_channel").as_deref(),
            Some("https://t.me/my_channel")
        );
        // Bare / www / http aliases.
        assert_eq!(
            normalize_invite_link("t.me/+h").as_deref(),
            Some("https://t.me/+h")
        );
        assert_eq!(
            normalize_invite_link("http://www.telegram.me/joinchat/xyz").as_deref(),
            Some("https://t.me/+xyz")
        );
        // tg:// forms.
        assert_eq!(
            normalize_invite_link("tg://join?invite=hash9").as_deref(),
            Some("https://t.me/+hash9")
        );
        assert_eq!(
            normalize_invite_link("tg://resolve?domain=name").as_deref(),
            Some("https://t.me/name")
        );
        // Whitespace is trimmed.
        assert_eq!(
            normalize_invite_link("  https://t.me/+h  ").as_deref(),
            Some("https://t.me/+h")
        );

        // Reject non-canonical / garbage.
        assert_eq!(normalize_invite_link(""), None);
        assert_eq!(normalize_invite_link("https://example.com/+h"), None);
        assert_eq!(
            normalize_invite_link("https://t.me/name/123"),
            None,
            "message link rejected"
        );
        assert_eq!(
            normalize_invite_link("https://t.me/+"),
            None,
            "empty hash rejected"
        );
        assert_eq!(
            normalize_invite_link("https://t.me/1"),
            None,
            "numeric username rejected"
        );
    }

    #[test]
    fn classify_invite_link_reports_kind() {
        assert_eq!(
            classify_invite_link("https://t.me/+AbC").as_ref(),
            Some(&InviteLinkKind::Private("AbC".to_string()))
        );
        assert_eq!(
            classify_invite_link("https://t.me/my_chan").as_ref(),
            Some(&InviteLinkKind::Public("my_chan".to_string()))
        );
        assert_eq!(classify_invite_link("https://x"), None);
    }

    #[test]
    fn request_builders_match_schema() {
        let check: Value =
            serde_json::from_str(&check_invite_request("fzci1", "https://t.me/+h")).unwrap();
        assert_eq!(check["@type"], "checkChatInviteLink");
        assert_eq!(check["invite_link"], "https://t.me/+h");

        let join: Value =
            serde_json::from_str(&join_invite_request("fzci2", "https://t.me/+h")).unwrap();
        assert_eq!(join["@type"], "joinChatByInviteLink");

        let list: Value =
            serde_json::from_str(&join_requests_request("fzci3", CHAT, "", "q", 25)).unwrap();
        assert_eq!(list["@type"], "getChatJoinRequests");
        assert_eq!(list["chat_id"], CHAT);
        assert_eq!(list["query"], "q");
        assert_eq!(list["offset_request"], Value::Null);
        assert_eq!(list["limit"], 25);

        let proc: Value =
            serde_json::from_str(&process_request_request("fzci4", CHAT, 99, true)).unwrap();
        assert_eq!(proc["@type"], "processChatJoinRequest");
        assert_eq!(proc["user_id"], 99);
        assert_eq!(proc["approve"], true);

        let all: Value =
            serde_json::from_str(&process_all_request("fzci5", CHAT, "", false)).unwrap();
        assert_eq!(all["@type"], "processChatJoinRequests");
        assert_eq!(all["approve"], false);
    }

    #[test]
    fn parse_invite_info_bounds_and_rejects_unknown() {
        let v = json!({
            "@type":"chatInviteLinkInfo","chat_id": 0, "accessible_for": 0,
            "type":{"@type":"inviteLinkChatTypeChannel"},
            "title":"A Channel","description":"desc","member_count": 12,
            "member_user_ids": [1,2,3, 9007199254740992i64, 4],
            "creates_join_request": false, "is_public": true,
        });
        let info = parse_invite_info(&v).unwrap();
        assert_eq!(info.chat_id, None, "chat_id 0 -> None (no access yet)");
        assert_eq!(info.kind, InviteChatKind::Channel);
        assert_eq!(info.title, "A Channel");
        assert_eq!(info.member_count, 12);
        assert_eq!(
            info.member_user_ids,
            vec![1, 2, 3, 4],
            "out-of-range id dropped"
        );
        assert!(info.is_public);
        assert!(parse_invite_info(&json!({"@type":"message"})).is_none());
    }

    #[test]
    fn parse_join_result_handles_all_variants() {
        assert_eq!(
            parse_join_result(&json!({"@type":"chatJoinResultSuccess","chat_id":CHAT})),
            Some(JoinOutcome::Success { chat_id: CHAT })
        );
        assert_eq!(
            parse_join_result(&json!({"@type":"chatJoinResultRequestSent"})),
            Some(JoinOutcome::RequestSent)
        );
        assert_eq!(
            parse_join_result(
                &json!({"@type":"chatJoinResultGuardBotApprovalRequired","bot_user_id":7,"query_id":88})
            ),
            Some(JoinOutcome::GuardBotApprovalRequired {
                bot_user_id: 7,
                query_id: 88
            })
        );
        assert_eq!(
            parse_join_result(&json!({"@type":"chatJoinResultDeclined"})),
            Some(JoinOutcome::Declined)
        );
        assert_eq!(parse_join_result(&json!({"@type":"ok"})), None);
    }

    #[test]
    fn parse_join_requests_page_bounded_and_strict() {
        let items: Vec<Value> = (0..50)
            .map(|i| json!({"@type":"chatJoinRequest","user_id": i, "date": i, "bio":"b"}))
            .collect();
        let v = json!({"@type":"chatJoinRequests","total_count": 50, "requests": items});
        let page = parse_join_requests_page(&v).unwrap();
        assert_eq!(page.requests.len(), MAX_REQUESTS, "bounded to MAX_REQUESTS");
        assert_eq!(page.total_count, 50);
        // Bad user id (0) dropped.
        let v2 = json!({"@type":"chatJoinRequests","total_count":1,"requests":[
            {"@type":"chatJoinRequest","user_id":0,"date":0,"bio":""}]});
        let p2 = parse_join_requests_page(&v2).unwrap();
        assert!(p2.requests.is_empty());
    }

    #[test]
    fn check_and_join_are_gated_by_a_single_invite_slot() {
        let mut c = InvitesCoordinator::new();
        let check = c.check("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&check).unwrap();
        assert_eq!(v["@type"], "checkChatInviteLink");
        assert!(c.invite_busy());
        // A second check or a join is refused while one invite op is in flight.
        assert!(c.check("https://t.me/+h", EPOCH, Instant::now()).is_none());
        assert!(c.join("https://t.me/+h", EPOCH, Instant::now()).is_none());

        // Non-canonical link refuses without sending.
        assert!(c.check("  https://bad", EPOCH, Instant::now()).is_none());
    }

    #[test]
    fn check_reply_populates_info_and_stale_extra_is_ignored() {
        let mut c = InvitesCoordinator::new();
        let json = c.check("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        // A foreign extra is ignored (still busy, no info).
        c.handle(
            &json!({"@type":"chatInviteLinkInfo","@extra":"fzci999","chat_id":0,
            "accessible_for":0,"type":{"@type":"inviteLinkChatTypeBasicGroup"},
            "title":"G","description":"","member_count":3,"member_user_ids":[],
            "creates_join_request":false,"is_public":false})
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert!(c.invite_busy() && c.invite_info().is_none());

        let reply = json!({"@type":"chatInviteLinkInfo","@extra":extra,"chat_id":0,
            "accessible_for":0,"type":{"@type":"inviteLinkChatTypeBasicGroup"},
            "title":"G","description":"","member_count":3,"member_user_ids":[],
            "creates_join_request":false,"is_public":false});
        c.handle(&reply.to_string(), EPOCH, Instant::now());
        assert!(!c.invite_busy());
        assert_eq!(c.invite_info().unwrap().title, "G");
        assert_eq!(c.invite_info().unwrap().member_count, 3);
    }

    #[test]
    fn invalid_link_error_surfaces_generic_note() {
        let mut c = InvitesCoordinator::new();
        let json = c.check("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        c.handle(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"bad"}).to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.invite_error(), Some("That invite link isn’t valid here."));
        assert!(c.invite_info().is_none());
    }

    #[test]
    fn join_never_auto_mutates_until_correlated_reply() {
        let mut c = InvitesCoordinator::new();
        check_for_join(&mut c);
        let json = c.join("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        // No optimistic join result before the reply.
        assert!(c.join_result().is_none());
        c.handle(
            &json!({"@type":"chatJoinResultRequestSent","@extra":extra}).to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.join_result(), Some(&JoinOutcome::RequestSent));
        assert!(c.joined_chat_id().is_none());
    }

    #[test]
    fn join_success_sets_joined_chat_id_and_no_optimistic_add() {
        let mut c = InvitesCoordinator::new();
        check_for_join(&mut c);
        let json = c.join("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        c.handle(
            &json!({"@type":"chatJoinResultSuccess","@extra":extra,"chat_id":CHAT}).to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.joined_chat_id(), Some(CHAT));
        assert_eq!(
            c.join_result(),
            Some(&JoinOutcome::Success { chat_id: CHAT })
        );
    }

    fn check_for_join(c: &mut InvitesCoordinator) {
        let now = Instant::now();
        assert!(c.check("https://t.me/public_group", EPOCH, now).is_none());
        assert!(c.join("https://t.me/+h", EPOCH, now).is_none());
        let wire = c.check("https://t.me/+h", EPOCH, now).unwrap();
        c.handle(
            &json!({"@type":"chatInviteLinkInfo","@extra":extra_of(&wire),"chat_id":0,
                "accessible_for":0,"type":{"@type":"inviteLinkChatTypeBasicGroup"},
                "title":"G","description":"","member_count":3,"member_user_ids":[],
                "creates_join_request":false,"is_public":false})
            .to_string(),
            EPOCH,
            now,
        );
        assert!(c.join("https://t.me/+other", EPOCH, now).is_none());
        assert!(c.join("https://t.me/+h", EPOCH + 1, now).is_none());
        assert!(
            c.join("https://t.me/+h", EPOCH, now + Duration::from_secs(60))
                .is_none()
        );
    }

    #[test]
    fn admin_gated_on_can_manage() {
        let mut c = InvitesCoordinator::new();
        // Default: not an admin -> refuse, send nothing, no error surfacing.
        assert!(c.list_requests(CHAT, EPOCH, Instant::now()).is_none());
        assert!(c.approve(CHAT, 1, EPOCH, Instant::now()).is_none());
        // Grant admin -> requests flow.
        c.set_can_manage(true);
        let json = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatJoinRequests");
        assert_eq!(v["chat_id"], CHAT);
    }

    #[test]
    fn list_reply_populates_bounded_requests() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let json = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = json!({"@type":"chatJoinRequests","@extra":extra,"total_count":2,"requests":[
            {"@type":"chatJoinRequest","user_id":1,"date":10,"bio":"a"},
            {"@type":"chatJoinRequest","user_id":2,"date":11,"bio":"b"}]});
        c.handle(&reply.to_string(), EPOCH, Instant::now());
        assert_eq!(c.requests().len(), 2);
        assert_eq!(c.requests_total(), Some(2));
        assert_eq!(c.requests()[0].user_id, 1);
        assert!(!c.admin_busy());
    }

    #[test]
    fn approve_replies_ok_then_relist_no_optimistic_removal() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let list = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let list_extra = extra_of(&list);
        c.handle(
            &json!({"@type":"chatJoinRequests","@extra":list_extra,"total_count":2,"requests":[
                {"@type":"chatJoinRequest","user_id":1,"date":10,"bio":""},
                {"@type":"chatJoinRequest","user_id":2,"date":11,"bio":""}]}
            )
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.requests().len(), 2);

        // Approve user 2; before `ok` nothing is removed (no optimistic).
        let json = c.approve(CHAT, 2, EPOCH, Instant::now()).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "processChatJoinRequest");
        assert_eq!(v["approve"], true);
        assert!(c.admin_busy());
        assert_eq!(c.requests().len(), 2, "still both rows pending ok");
        let proc_extra = extra_of(&json);
        // The correlated ok triggers a re-list (getChatJoinRequests) follow-up.
        let follow = c.handle(&ok_reply(&proc_extra), EPOCH, Instant::now());
        let follow = follow.expect("an ok must trigger a re-list");
        let fv: Value = serde_json::from_str(&follow).unwrap();
        assert_eq!(fv["@type"], "getChatJoinRequests");
        assert_eq!(fv["chat_id"], CHAT);
        // Still no optimistic removal until the re-list round-trips.
        assert_eq!(c.requests().len(), 2);
    }

    #[test]
    fn stale_admin_reply_ignored_and_error_leaves_state() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let list = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let list_extra = extra_of(&list);
        // Wrong epoch ignored.
        c.handle(
            &json!({"@type":"chatJoinRequests","@extra":list_extra,"total_count":1,
                "requests":[{"@type":"chatJoinRequest","user_id":1,"date":0,"bio":""}]}
            )
            .to_string(),
            EPOCH + 1,
            Instant::now(),
        );
        assert!(c.admin_busy());
        // Correct reply applies.
        c.handle(
            &json!({"@type":"chatJoinRequests","@extra":list_extra,"total_count":1,
                "requests":[{"@type":"chatJoinRequest","user_id":1,"date":0,"bio":""}]}
            )
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.requests().len(), 1);
    }

    #[test]
    fn timeout_drops_and_notes() {
        let mut c = InvitesCoordinator::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        c.check("https://t.me/+h", EPOCH, now).unwrap();
        let late = now + Duration::from_secs(2);
        c.expire(late);
        assert!(!c.invite_busy());
        assert_eq!(c.invite_error(), Some("That check timed out."));
        // A reply after the deadline is stale (ignored, request stays pending).
        let json = c.check("https://t.me/+h", EPOCH, now).unwrap();
        let extra = extra_of(&json);
        c.handle(
            &json!({"@type":"chatInviteLinkInfo","@extra":extra,"chat_id":0,
                "accessible_for":0,"type":{"@type":"inviteLinkChatTypeBasicGroup"},
                "title":"G","description":"","member_count":1,"member_user_ids":[],
                "creates_join_request":false,"is_public":false}
            )
            .to_string(),
            EPOCH,
            late,
        );
        assert!(c.invite_busy(), "late reply ignored");
    }

    #[test]
    fn apply_update_tracks_new_request_and_pending_summary() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let list = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&list);
        c.handle(
            &json!({"@type":"chatJoinRequests","@extra":extra,"total_count":1,
                "requests":[{"@type":"chatJoinRequest","user_id":1,"date":0,"bio":""}]}
            )
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert_eq!(c.requests().len(), 1);
        assert!(!c.requests_stale());

        // A brand-new authoritative request for the tracked chat is appended.
        c.apply_update(
            &json!({"@type":"updateNewChatJoinRequest","chat_id":CHAT,
                "request":{"@type":"chatJoinRequest","user_id":2,"date":5,"bio":""},
                "user_chat_id":2,"invite_link":null,"query_id":0})
            .to_string(),
        );
        assert_eq!(c.requests().len(), 2);
        assert!(c.requests_stale());

        // Pending summary for a NON-tracked chat is ignored.
        c.apply_update(
            &json!({"@type":"updateChatPendingJoinRequests","chat_id":999,
                "pending_join_requests":{"@type":"chatJoinRequestsInfo","total_count":9,"user_ids":[]}}).to_string(),
        );
        assert_eq!(c.requests_total(), Some(1));
        // Pending summary for the tracked chat updates the total hint + stale.
        c.apply_update(
            &json!({"@type":"updateChatPendingJoinRequests","chat_id":CHAT,
                "pending_join_requests":{"@type":"chatJoinRequestsInfo","total_count":5,"user_ids":[]}}).to_string(),
        );
        assert_eq!(c.requests_total(), Some(5));
        assert!(c.requests_stale());
    }

    #[test]
    fn clear_resets_all_state() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        c.check("https://t.me/+h", EPOCH, Instant::now()).unwrap();
        c.set_can_manage(false);
        c.clear();
        assert!(!c.is_busy());
        assert!(c.invite_info().is_none() && c.join_result().is_none());
        assert!(c.requests().is_empty());
        assert!(c.admin_chat_id().is_none());
        assert!(c.invite_error().is_none() && c.admin_error().is_none());
    }
}
