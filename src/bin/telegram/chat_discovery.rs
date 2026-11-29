//! Global chat directory search over TDLib's `searchChatsOnServer` and
//! `searchPublicChats`: a correlated, bounded, nonblocking coordinator plus a
//! small reusable egui front-end.
//!
//! The coordinator never issues a request itself; it builds the exact pinned JSON
//! and returns it, so the caller (the session lane) keeps ownership of the
//! `TgClient` and merely `send`s each returned request string. It is deliberately
//! self-contained: it owns no `ChatInfo`, no session, no catalog, and no network.
//! Results are just validated chat ids; titles/avatars are resolved by the host
//! through the existing `updateNewChat` / `getChat` path (see the integration
//! contract below).
//!
//! # Explicit, bounded, correlated contract
//!
//! * **Explicit submit** — `begin` only ever runs when the caller submits a query;
//!   a blank query cancels the current search and sends nothing. There is no
//!   implicit network traffic.
//! * **Pinned requests** — `searchChatsOnServer` (bounded by `limit`, int53 ids)
//!   and `searchPublicChats` (which takes no `limit` in the pinned schema) are
//!   built exactly per the pinned `td_api.tl`: `query:string`,
//!   `type_filter:SearchChatTypeFilter` (nullable) and, for the server call,
//!   `limit:int32`. The reply is a `chats` object:
//!   `chats total_count:int32 chat_ids:vector<int53> = Chats`. [`TypeFilter`]
//!   maps to `null` (all) or the exact `searchChatTypeFilterBot` /
//!   `searchChatTypeFilterChannel` object.
//! * **Bounded / deduped** — retained hits are capped at [`MAX_RESULTS`] and
//!   de-duplicated by chat id; a chat shared by a server hit and a public hit is
//!   never shown twice.
//! * **Per-request correlation** — every sub-request gets an exact, process-unique
//!   `@extra` (never reused, never wrapped) and a per-request deadline. A reply is
//!   only accepted if its `@extra` matches a live request; anything else is
//!   ignored as stale/replayed. [`ChatDiscovery::expire`] surfaces a generic
//!   timeout note, never raw TDLib text.
//! * **Auth/account isolation** — `begin` records an `epoch`; the host calls
//!   [`ChatDiscovery::invalidate_epoch`] on any auth loss or account switch so a
//!   search from a previous session is dropped.
//! * **ID resolution** — results are chat ids. The host resolves them through the
//!   *existing* `updateNewChat` / `chat` reply path (there is no new `TgEvent`
//!   required for that): issue `client.get_chat(id)` for any id not already known
//!   via [`ChatDiscovery::unresolved`], and the resulting `chat` object is merged
//!   by the session's existing chat gate exactly as an `updateNewChat` would be.
//!
//! # Selecting a result through the existing chat gates
//!
//! To *select* (open) a discovered chat the host calls the existing
//! `TelegramSession::open_chat(chat_id)`. That is the established chat gate: it
//! stops the previous chat's sponsored/pins/forward/resend scope, calls
//! `client.open_chat`, marks the chat selected, requests its history, and cancels
//! per-chat state. A result is only ever opened by id, so nothing here bypasses
//! any gate — the coordinator never selects, never claims a chat is writable, and
//! never downloads.
//!
//! # Integration (lead-owned, not done here)
//!
//! No `model.rs` / `session.rs` / `parse.rs` edits are made by this module. To
//! wire it in the lead:
//! 1. `mod.rs`: `pub mod chat_discovery;`.
//! 2. `parse.rs`: before the `match kind`, route `fzcd`-prefixed non-update
//!    replies with [`parse_chats_reply`] (e.g. add a `TgEvent::ChatDiscovery(...)`
//!    variant or a raw-carrying variant) so `chats`/`error` payloads reach the
//!    coordinator instead of being consumed as bare `ChatIds` / `Reply{Empty}`.
//! 3. `session.rs`: on submit call `begin(...)` and `client.send` each returned
//!    JSON; route the parsed reply to `handle`; call `expire` / `invalidate_epoch`
//!    in the existing frames and account-change hooks; and render
//!    `chat_discovery_ui` with a resolver that reads titles from `state.chats`.

// The module is self-contained and reusable; until the session lane wires it in,
// every item is exercised only by this module's own tests, so silence the
// (clippy `-D warnings`) dead-code lints that a not-yet-wired module would trip.
// Remove this allow once the session uses the coordinator and the UI.
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

/// `@extra` prefix dedicated to this coordinator. Chosen to not collide with the
/// session's `fz{n}` tokens or any other coordinator prefix (`fzq`, `fzg`, `fzr`,
/// `fzf`, `fza`, `fzdt`, `fzpin`, `fzds`, `fzip`, `fzra`, `fzpo`, `fzfw`, `fzsp`,
/// `fzcp`, `fzdp`, `fzm`, ...). `fzcd` is not a prefix of any of them.
const EXTRA_PREFIX: &str = "fzcd";

/// Bound on a single `searchChatsOnServer` request. `searchPublicChats` has no
/// `limit` in the pinned schema, so it is not bounded client-side.
const LIMIT: i64 = 50;

/// Bounded retained results. Beyond this the coordinator stops adding hits, so a
/// huge directory never grows an unbounded list.
const MAX_RESULTS: usize = 200;

/// Per-request timeout; a search that has not settled by its deadline is expired
/// with a generic note so the user can retry instead of being stuck.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Generic timeout note (never leaks raw TDLib text).
const TIMEOUT_NOTE: &str = "Search timed out — try again.";

/// Generic failure notes for an `error` reply (never leaks raw TDLib text).
const FAILED_NOTE: &str = "Couldn’t search.";
const FAILED_PUBLIC_NOTE: &str = "Couldn’t search public chats.";

/// Largest safe integer exactly representable as a double; TDLib `int53`.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

/// Process-global counter so a search token is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocate a monotonically increasing, never-reused token. Returns `None` only
/// when the counter is exhausted (`checked_add` never wraps, so a recycled `@extra`
/// is impossible).
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this chat-discovery coordinator. Requires
/// the exact prefix plus a nonempty decimal token, so a bare `fzcd` (or a non-numeric
/// suffix) is never claimed by mistake.
#[must_use]
pub fn is_chat_discovery_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// The scope of a directory search: which TDLib calls are issued for a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchScope {
    /// Issue both `searchChatsOnServer` and `searchPublicChats` and merge/dedupe.
    #[default]
    All,
    /// Issue only `searchChatsOnServer` (already-known chats, server-side).
    ServerOnly,
    /// Issue only `searchPublicChats` (public chats by username/title).
    PublicOnly,
}

impl SearchScope {
    /// The exact ordering of sub-requests for this scope. `All` runs the server
    /// search first, then the public search, but their results are merged and
    /// de-duplicated regardless of arrival order.
    fn modes(self) -> &'static [SearchMode] {
        match self {
            SearchScope::All => &[SearchMode::Server, SearchMode::Public],
            SearchScope::ServerOnly => &[SearchMode::Server],
            SearchScope::PublicOnly => &[SearchMode::Public],
        }
    }
}

/// Which concrete TDLib call produced a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchMode {
    /// `searchChatsOnServer`.
    Server,
    /// `searchPublicChats`.
    Public,
}

impl SearchMode {
    /// Human-readable, non-error source label for the UI (never an internal id).
    fn label(self) -> &'static str {
        match self {
            SearchMode::Server => "my chats",
            SearchMode::Public => "public",
        }
    }
}

/// A single directory-search hit: a validated chat id plus the source request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryHit {
    pub chat_id: i64,
    pub source: SearchMode,
}

/// Optional type filter for a directory search. `All` serializes as `null` (the
/// pinned schema allows a nullable `type_filter`); the others are the exact
/// `SearchChatTypeFilter` objects from the pinned schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TypeFilter {
    /// Search for chats of all types (`type_filter` is `null`).
    #[default]
    All,
    /// Return only private chats with bots (`searchChatTypeFilterBot`).
    Bot,
    /// Return only channel chats (`searchChatTypeFilterChannel`).
    Channel,
}

impl TypeFilter {
    fn to_json(self) -> Value {
        match self {
            TypeFilter::All => Value::Null,
            TypeFilter::Bot => json!({"@type":"searchChatTypeFilterBot"}),
            TypeFilter::Channel => json!({"@type":"searchChatTypeFilterChannel"}),
        }
    }
}

/// A validated page of chat ids from a `chats` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatsPage {
    /// Strict int53 chat ids (positive/negative within range, never zero).
    pub chat_ids: Vec<i64>,
    /// Approximate total count, if a non-negative value was present.
    pub total: Option<i32>,
}

/// A correlated `chats` reply. `page` is `None` for an `error` (or otherwise
/// malformed) reply, which the coordinator surfaces generically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatsReply {
    pub extra: String,
    pub page: Option<ChatsPage>,
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// Strict numeric `int53`: JSON number only (TDLib serializes int53 fields as JSON
/// numbers, never strings), within the safe-integer range.
fn int53_at_value(v: &Value) -> Option<i64> {
    let n = match v {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

/// Parse a `chats` reply (a `@type:"chats"` object, or an `error`) into a typed
/// [`ChatsReply`]. A `chats` page is parsed with strict int53 validation; anything
/// else (notably an `error`) yields a page-less reply so the coordinator surfaces
/// a generic error. A reply that is neither `chats` nor `error` (e.g. `ok`) yields
/// a page-less reply with the same extra.
pub fn parse_chats_reply(v: &Value) -> Option<ChatsReply> {
    let extra = v.get("@extra").and_then(Value::as_str)?.to_string();
    let page = (|| {
        if type_str(v) != Some("chats") {
            return None;
        }
        let chat_ids = v
            .get("chat_ids")?
            .as_array()?
            .iter()
            .filter_map(int53_at_value)
            .filter(|id| *id != 0)
            .collect();
        let total = v
            .get("total_count")
            .and_then(Value::as_i64)
            .and_then(|t| i32::try_from(t).ok())
            .filter(|t| *t >= 0);
        Some(ChatsPage { chat_ids, total })
    })();
    Some(ChatsReply { extra, page })
}

/// Build the exact pinned `searchChatsOnServer` request JSON.
fn build_server_json(extra: &str, query: &str, limit: i64, filter: TypeFilter) -> String {
    json!({
        "@type":"searchChatsOnServer",
        "@extra": extra,
        "query": query,
        "type_filter": filter.to_json(),
        "limit": limit,
    })
    .to_string()
}

/// Build the exact pinned `searchPublicChats` request JSON. The pinned schema
/// (`searchPublicChats query:string type_filter:SearchChatTypeFilter = Chats`)
/// has no `limit` parameter.
fn build_public_json(extra: &str, query: &str, filter: TypeFilter) -> String {
    json!({
        "@type":"searchPublicChats",
        "@extra": extra,
        "query": query,
        "type_filter": filter.to_json(),
    })
    .to_string()
}

/// A single in-flight sub-request, correlated by its exact `@extra`.
struct InFlight {
    extra: String,
    deadline: Instant,
}

/// The active search. It may hold up to two in-flight sub-requests (server and
/// public) for the same query; results are merged and de-duplicated across them.
struct Active {
    query: String,
    epoch: u64,
    server: Option<InFlight>,
    public: Option<InFlight>,
    seen: HashSet<i64>,
    hits: Vec<DiscoveryHit>,
    server_total: Option<i32>,
    public_total: Option<i32>,
    server_error: Option<String>,
    public_error: Option<String>,
}

/// A correlated, bounded, nonblocking global chat-directory search coordinator.
///
/// It never sends anything itself: [`ChatDiscovery::begin`] returns the exact JSON
/// request(s) for the caller to `send`, and [`ChatDiscovery::handle`] consumes a
/// correlated reply. Only one search is active at a time; starting a new one
/// replaces (and drops) any previous one. Results are bounded and deduplicated.
pub struct ChatDiscovery {
    active: Option<Active>,
    ttl: Duration,
    limit: i64,
    max_results: usize,
}

impl ChatDiscovery {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            ttl: TIMEOUT,
            limit: LIMIT,
            max_results: MAX_RESULTS,
        }
    }

    /// Grow the state to work with different bounds (test hooks only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    #[cfg(test)]
    fn with_cap(mut self, cap: usize) -> Self {
        self.max_results = cap;
        self
    }

    /// Start a directory search for `query`, replacing any previous one. Returns the
    /// JSON request(s) to send now — exactly one per mode in `scope` — or an empty
    /// vec when the query is blank (which also cancels any active search). Nothing is
    /// sent implicitly; the caller sends each returned string.
    ///
    /// `epoch` is the host's auth/account epoch; a search begun under a different
    /// epoch is dropped by [`ChatDiscovery::invalidate_epoch`].
    pub fn begin(
        &mut self,
        query: &str,
        scope: SearchScope,
        epoch: u64,
        now: Instant,
    ) -> Vec<String> {
        self.begin_filtered(query, scope, TypeFilter::All, epoch, now)
    }

    /// [`ChatDiscovery::begin`], but with an explicit [`TypeFilter`] (serialized as
    /// `null` for [`TypeFilter::All`], else the exact pinned filter object).
    pub fn begin_filtered(
        &mut self,
        query: &str,
        scope: SearchScope,
        filter: TypeFilter,
        epoch: u64,
        now: Instant,
    ) -> Vec<String> {
        let query = query.trim();
        if query.is_empty() {
            self.cancel();
            return Vec::new();
        }
        // Allocate every token up front so a failure never leaves a half-built state.
        let modes = scope.modes();
        let mut tokens = Vec::with_capacity(modes.len());
        for _ in modes {
            match alloc_token() {
                Some(token) => tokens.push(token),
                None => {
                    self.cancel();
                    return Vec::new();
                }
            }
        }
        let mut requests = Vec::with_capacity(modes.len());
        let mut server = None;
        let mut public = None;
        for (mode, token) in modes.iter().zip(tokens.iter()) {
            let extra = format!("{EXTRA_PREFIX}{token}");
            let json = match mode {
                SearchMode::Server => build_server_json(&extra, query, self.limit, filter),
                SearchMode::Public => build_public_json(&extra, query, filter),
            };
            requests.push(json);
            let in_flight = InFlight {
                extra,
                deadline: now + self.ttl,
            };
            match mode {
                SearchMode::Server => server = Some(in_flight),
                SearchMode::Public => public = Some(in_flight),
            }
        }
        self.active = Some(Active {
            query: query.to_string(),
            epoch,
            server,
            public,
            seen: HashSet::new(),
            hits: Vec::new(),
            server_total: None,
            public_total: None,
            server_error: None,
            public_error: None,
        });
        requests
    }

    /// Consume a correlated reply. Only the exact `@extra` of a live sub-request is
    /// accepted; a stale/foreign/after-cancel reply is ignored. A `chats` page is
    /// merged (de-duplicated by chat id, capped at `max_results`); a page-less reply
    /// surfaces a generic error for that source. A reply that arrives after its
    /// deadline is still accepted (real data beats a timeout note), but the source
    /// is marked settled either way.
    pub fn handle(&mut self, reply: &ChatsReply, _now: Instant) {
        let cap = self.max_results;
        let Some(active) = &mut self.active else {
            return;
        };
        // Find the live sub-request this exact `@extra` belongs to.
        let mode = if active
            .server
            .as_ref()
            .is_some_and(|i| i.extra == reply.extra)
        {
            Some(SearchMode::Server)
        } else if active
            .public
            .as_ref()
            .is_some_and(|i| i.extra == reply.extra)
        {
            Some(SearchMode::Public)
        } else {
            None
        };
        let Some(mode) = mode else {
            return;
        };
        // The request is answered; clear it regardless of how the reply parsed.
        match mode {
            SearchMode::Server => {
                active.server = None;
            }
            SearchMode::Public => {
                active.public = None;
            }
        }
        match &reply.page {
            None => {
                let err = match mode {
                    SearchMode::Server => FAILED_NOTE.to_string(),
                    SearchMode::Public => FAILED_PUBLIC_NOTE.to_string(),
                };
                let slot = match mode {
                    SearchMode::Server => &mut active.server_error,
                    SearchMode::Public => &mut active.public_error,
                };
                *slot = Some(err);
            }
            Some(page) => {
                match mode {
                    SearchMode::Server => {
                        active.server_error = None;
                        active.server_total = page.total;
                    }
                    SearchMode::Public => {
                        active.public_error = None;
                        active.public_total = page.total;
                    }
                }
                for id in &page.chat_ids {
                    if active.hits.len() >= cap {
                        break;
                    }
                    if active.seen.insert(*id) {
                        active.hits.push(DiscoveryHit {
                            chat_id: *id,
                            source: mode,
                        });
                    }
                }
            }
        }
    }

    /// Expire any sub-request whose deadline has passed, surfacing a generic timeout
    /// note for that source. Returns whether anything was expired. The host calls
    /// this from its frame loop so a stuck request never leaks state.
    pub fn expire(&mut self, now: Instant) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        let mut expired = false;
        for (slot, err_slot) in [
            (&mut active.server, &mut active.server_error),
            (&mut active.public, &mut active.public_error),
        ] {
            let past = slot.as_ref().is_some_and(|i| i.deadline <= now);
            if past {
                *slot = None;
                *err_slot = Some(TIMEOUT_NOTE.to_string());
                expired = true;
            }
        }
        expired
    }

    /// Drop the active search entirely.
    pub fn cancel(&mut self) {
        self.active = None;
    }

    /// Drop the active search when it belongs to a different auth/account epoch. The
    /// host calls this on any auth loss or account switch so a search from a previous
    /// session can never leak into the new one.
    pub fn invalidate_epoch(&mut self, epoch: u64) {
        if self.active.as_ref().is_some_and(|a| a.epoch != epoch) {
            self.active = None;
        }
    }

    /// Whether a search is active (even if it has already settled with results).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Whether any in-flight sub-request is still pending.
    #[must_use]
    pub fn loading(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.server.is_some() || a.public.is_some())
    }

    /// Whether the server sub-request is still pending.
    #[must_use]
    pub fn server_loading(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.server.is_some())
    }

    /// Whether the public sub-request is still pending.
    #[must_use]
    pub fn public_loading(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.public.is_some())
    }

    /// The active query (trimmed), or `""` when inactive.
    #[must_use]
    pub fn query(&self) -> &str {
        self.active.as_ref().map(|a| a.query.as_str()).unwrap_or("")
    }

    /// The auth/account epoch recorded when the search began, or `None` when inactive.
    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.epoch)
    }

    /// The server sub-request's generic error note, if any.
    #[must_use]
    pub fn server_error(&self) -> Option<&str> {
        self.active.as_ref().and_then(|a| a.server_error.as_deref())
    }

    /// The public sub-request's generic error note, if any.
    #[must_use]
    pub fn public_error(&self) -> Option<&str> {
        self.active.as_ref().and_then(|a| a.public_error.as_deref())
    }

    /// The first surfaced error note (server then public), used as a generic status
    /// line; `None` when no source reported an error.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.server_error().or_else(|| self.public_error())
    }

    /// The de-duplicated, bounded list of hits.
    #[must_use]
    pub fn results(&self) -> &[DiscoveryHit] {
        self.active
            .as_ref()
            .map(|a| a.hits.as_slice())
            .unwrap_or(&[])
    }

    /// Whether any hits are retained.
    #[must_use]
    pub fn has_results(&self) -> bool {
        self.active.as_ref().is_some_and(|a| !a.hits.is_empty())
    }

    /// Approximate total across the settled sources, when known. For a combined
    /// search this is the sum of the server and public totals (capped at i32::MAX);
    /// if only one source settled, it is that source's total.
    #[must_use]
    pub fn total(&self) -> Option<i32> {
        let a = self.active.as_ref()?;
        let server = a.server_total;
        let public = a.public_total;
        match (server, public) {
            (Some(s), Some(p)) => s.checked_add(p).filter(|t| *t >= 0),
            (s, p) => s.or(p),
        }
    }

    /// The earliest live deadline, if any, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let a = self.active.as_ref()?;
        [a.server.as_ref(), a.public.as_ref()]
            .into_iter()
            .flatten()
            .map(|i| i.deadline)
            .min()
    }

    /// The result chat ids that are *not* yet known to `is_known`. The host uses
    /// this to hydrate only the missing ids via the existing `getChat` path (whose
    /// `chat` reply is merged by the session's existing chat gate), so it never
    /// re-fetches a chat it already has.
    #[must_use]
    pub fn unresolved(&self, mut is_known: impl FnMut(i64) -> bool) -> Vec<i64> {
        self.active
            .as_ref()
            .map(|a| {
                a.hits
                    .iter()
                    .map(|h| h.chat_id)
                    .filter(|id| !is_known(*id))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Default for ChatDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

/// A resolved, displayable summary for a discovered chat id. Returned by the host's
/// resolver closure; `Default` is the neutral "unknown" case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatSummary {
    pub title: String,
    /// Optional secondary line (kind / username); empty when unknown.
    pub subtitle: String,
}

/// A typed action the discovery UI surfaced this frame, for the host to apply after
/// the UI's borrows are released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatDiscoveryAction {
    /// The user pressed Search (or Enter); the host should call `begin` and send the
    /// returned JSON requests.
    Submit,
    /// The user pressed Clear; the host should clear the query draft and `cancel`.
    Clear,
    /// The user selected a discovered chat; the host should open it via the existing
    /// open-chat gate (after hydrating the id via `getChat` if it is not known).
    Open(i64),
}

// The row/button screen rects this frame produced (Search button, Clear button,
// then each result row in order). Filled on every call so a host that needs to
// hit-test or drive tests has exact geometry; ignored by hosts that do not care.
#[cfg(test)]
thread_local! {
    static CLICK_RECTS: std::cell::RefCell<Vec<egui::Rect>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Draw the reusable nonblocking chat-directory search UI.
///
/// The host owns and edits `query`; `discovery` is read-only (the results/status
/// snapshot); `resolve` maps a chat id to an optional [`ChatSummary`] so the row can
/// show a real title, or the neutral "chat #id" / "Loading…" placeholder when the
/// chat has not been resolved yet (the host hydrates it via `getChat`). Returns
/// `None` when nothing actionable happened this frame.
///
/// This is display-only: it never sends, never selects, never downloads.
pub fn chat_discovery_ui(
    ui: &mut egui::Ui,
    query: &mut String,
    discovery: &ChatDiscovery,
    resolve: &mut dyn FnMut(i64) -> Option<ChatSummary>,
) -> Option<ChatDiscoveryAction> {
    let mut action = None;
    ui.vertical(|ui| {
        let resp = ui.add(
            egui::TextEdit::singleline(query)
                .desired_width(ui.available_width())
                .hint_text("title or @username…"),
        );
        let submitted = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.horizontal(|ui| {
            let search = ui.button("Search");
            if search.clicked() || submitted {
                action = Some(ChatDiscoveryAction::Submit);
            }
            #[cfg(test)]
            CLICK_RECTS.with(|r| r.borrow_mut().push(search.rect));
            let clear = ui.button("Clear");
            if clear.clicked() {
                action = Some(ChatDiscoveryAction::Clear);
            }
            #[cfg(test)]
            CLICK_RECTS.with(|r| r.borrow_mut().push(clear.rect));
        });
    });

    let loading = discovery.loading();
    let error = discovery.error().map(str::to_string);
    let total = discovery.total();
    if loading {
        ui.weak("Searching…");
    } else if let Some(err) = &error {
        ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(220, 90, 90)));
    } else if let Some(t) = total {
        ui.label(format!("{t} chat{} found", if t == 1 { "" } else { "s" }));
    } else if discovery.is_active() && !discovery.has_results() {
        ui.weak("No chats found.");
    } else if discovery.is_active() && discovery.has_results() {
        let n = discovery.results().len();
        ui.label(format!("{n} chat{} found", if n == 1 { "" } else { "s" }));
    }

    if !discovery.has_results() {
        return action;
    }

    // A stable snapshot so the scroll closure can freely borrow `resolve` and
    // `action` without holding a borrow on `discovery`.
    let hits = discovery.results().to_vec();
    egui::ScrollArea::vertical()
        .max_height((ui.available_height() - 88.0).max(0.0))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for hit in &hits {
                let summary = resolve(hit.chat_id);
                let title = summary
                    .as_ref()
                    .map(|s| s.title.clone())
                    .unwrap_or_else(|| "Chat details unavailable".into());
                let subtitle = summary
                    .as_ref()
                    .map(|s| s.subtitle.clone())
                    .unwrap_or_else(|| "Loading…".to_string());
                if discovery_row(ui, &title, &subtitle, hit.source.label()) {
                    action = Some(ChatDiscoveryAction::Open(hit.chat_id));
                }
            }
        });
    action
}

/// Render one full-width, clickable discovery row. Returns whether the row was
/// clicked (the caller should open the chat). Style mirrors the chat-list rows: a
/// title on top and a small muted source/type line below, never an internal id.
fn discovery_row(ui: &mut egui::Ui, title: &str, subtitle: &str, source: &str) -> bool {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::click());
    // Tests use the clickable row geometry to drive an exact click.
    #[cfg(test)]
    CLICK_RECTS.with(|r| r.borrow_mut().push(rect));
    let bg = if resp.hovered() {
        ui.visuals().widgets.hovered.weak_bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    if bg != egui::Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    ui.painter().text(
        egui::pos2(rect.left() + 8.0, rect.top() + 5.0),
        egui::Align2::LEFT_TOP,
        title,
        egui::FontId::proportional(14.0),
        ui.visuals().text_color(),
    );
    let detail = if subtitle.trim().is_empty() {
        source.to_string()
    } else {
        format!("{subtitle} · {source}")
    };
    ui.painter().text(
        egui::pos2(rect.left() + 8.0, rect.top() + 21.0),
        egui::Align2::LEFT_TOP,
        detail,
        egui::FontId::proportional(11.0),
        ui.visuals().weak_text_color(),
    );
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: egui::Vec2 = egui::vec2(520.0, 420.0);

    // ------------------------------------------------------------ request builders

    /// A pinned-schema `chats` reply, exactly as TDLib would emit it (int53 ids as
    /// JSON numbers, `total_count` as int32).
    fn chats_reply(extra: &str, total: i32, ids: &[i64]) -> Value {
        json!({
            "@type": "chats",
            "@extra": extra,
            "total_count": total,
            "chat_ids": ids,
        })
    }

    #[test]
    fn is_extra_prefix_does_not_collide_with_neighbours() {
        assert!(is_chat_discovery_extra("fzcd0"));
        assert!(is_chat_discovery_extra("fzcd123"));
        assert!(!is_chat_discovery_extra("fzcd"));
        assert!(!is_chat_discovery_extra("fz"));
        // Adjacent prefixes must never be claimed.
        for other in [
            "fzcp0", "fzq0", "fzg0", "fzr0", "fzf0", "fza0", "fzdt0", "fzpin0", "fzds0", "fzip:0",
            "fzra0", "fzpo0", "fzfw0", "fzsp0",
        ] {
            assert!(!is_chat_discovery_extra(other), "{other} must not match");
        }
    }

    #[test]
    fn server_request_matches_pinned_schema_with_null_filter() {
        let v: Value =
            serde_json::from_str(&build_server_json("fzcd0", "duck", 50, TypeFilter::All)).unwrap();
        assert_eq!(v["@type"], "searchChatsOnServer");
        assert_eq!(v["@extra"], "fzcd0");
        assert_eq!(v["query"], "duck");
        assert_eq!(v["type_filter"], Value::Null);
        assert_eq!(v["limit"], 50);
    }

    #[test]
    fn public_request_matches_pinned_schema_without_limit() {
        let v: Value =
            serde_json::from_str(&build_public_json("fzcd1", "@duck", TypeFilter::All)).unwrap();
        assert_eq!(v["@type"], "searchPublicChats");
        assert_eq!(v["@extra"], "fzcd1");
        assert_eq!(v["query"], "@duck");
        assert_eq!(v["type_filter"], Value::Null);
        assert!(
            v.get("limit").is_none(),
            "searchPublicChats has no limit in the pinned schema"
        );
    }

    #[test]
    fn type_filter_maps_to_exact_pinned_objects() {
        let v: Value =
            serde_json::from_str(&build_server_json("fzcd2", "x", 50, TypeFilter::Bot)).unwrap();
        assert_eq!(v["type_filter"], json!({"@type":"searchChatTypeFilterBot"}));
        let v: Value =
            serde_json::from_str(&build_public_json("fzcd3", "x", TypeFilter::Channel)).unwrap();
        assert_eq!(
            v["type_filter"],
            json!({"@type":"searchChatTypeFilterChannel"})
        );
    }

    // ------------------------------------------------------------ reply parsing

    #[test]
    fn parses_a_chats_page_with_strict_int53_ids() {
        let v = chats_reply("fzcd4", 3, &[100, 200, 300]);
        let reply = parse_chats_reply(&v).expect("parses");
        assert_eq!(reply.extra, "fzcd4");
        let page = reply.page.expect("a page");
        assert_eq!(page.chat_ids, vec![100, 200, 300]);
        assert_eq!(page.total, Some(3));
    }

    #[test]
    fn parse_drops_malformed_and_out_of_range_ids() {
        // String ids (not int53 numbers), zero ids, and an out-of-range chat id are
        // dropped (fail closed), while valid numeric ids are kept.
        let v = json!({
            "@type":"chats",
            "@extra":"fzcd5",
            "total_count": 4,
            "chat_ids": [
                42,
                0,
                "99",                       // string -> dropped
                9007199254740992i64,        // 2^53 -> out of range -> dropped
                9_007_199_254_740_991i64,   // 2^53 - 1 -> valid
            ]
        });
        let reply = parse_chats_reply(&v).expect("parses");
        let page = reply.page.expect("a page");
        assert_eq!(page.chat_ids, vec![42, 9_007_199_254_740_991]);
    }

    #[test]
    fn parse_error_reply_yields_page_less() {
        let v = json!({"@type":"error","@extra":"fzcd6","code":400,"message":"not found"});
        let reply = parse_chats_reply(&v).expect("parses");
        assert_eq!(reply.extra, "fzcd6");
        assert!(reply.page.is_none());
        // A `chats` reply without the `chat_ids` array is also page-less.
        let v = json!({"@type":"chats","@extra":"fzcd7","total_count":0});
        assert!(parse_chats_reply(&v).unwrap().page.is_none());
    }

    // ------------------------------------------------------------ coordinator

    #[test]
    fn begin_blank_query_cancels_and_sends_nothing() {
        let mut c = ChatDiscovery::new();
        // A prior search is dropped by a blank submit.
        c.begin("duck", SearchScope::All, 7, Instant::now());
        assert!(c.is_active());
        assert!(
            c.begin("   ", SearchScope::All, 7, Instant::now())
                .is_empty()
        );
        assert!(!c.is_active());
        assert!(c.results().is_empty());
    }

    #[test]
    fn begin_all_issues_both_pinned_requests_with_distinct_extras() {
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        assert_eq!(requests.len(), 2);
        let v0: Value = serde_json::from_str(&requests[0]).unwrap();
        let v1: Value = serde_json::from_str(&requests[1]).unwrap();
        assert_eq!(v0["@type"], "searchChatsOnServer");
        assert_eq!(v1["@type"], "searchPublicChats");
        assert_ne!(v0["@extra"], v1["@extra"]);
        assert!(is_chat_discovery_extra(v0["@extra"].as_str().unwrap()));
        assert!(is_chat_discovery_extra(v1["@extra"].as_str().unwrap()));
        assert_eq!(c.query(), "duck");
        assert_eq!(c.epoch(), Some(7));
        assert!(c.server_loading());
        assert!(c.public_loading());
        assert!(c.loading());
    }

    #[test]
    fn begin_scopes_to_a_single_method() {
        let mut c = ChatDiscovery::new();
        let server = c.begin("duck", SearchScope::ServerOnly, 7, Instant::now());
        assert_eq!(server.len(), 1);
        let v: Value = serde_json::from_str(&server[0]).unwrap();
        assert_eq!(v["@type"], "searchChatsOnServer");
        assert!(c.server_loading());
        assert!(!c.public_loading());

        let mut c = ChatDiscovery::new();
        let public = c.begin("duck", SearchScope::PublicOnly, 7, Instant::now());
        assert_eq!(public.len(), 1);
        let v: Value = serde_json::from_str(&public[0]).unwrap();
        assert_eq!(v["@type"], "searchPublicChats");
        assert!(!c.server_loading());
        assert!(c.public_loading());
    }

    fn reply_from_value(v: &Value) -> ChatsReply {
        parse_chats_reply(v).expect("valid reply")
    }

    fn extra_of(requests: &[String], index: usize) -> String {
        serde_json::from_str::<Value>(&requests[index]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn handle_accepts_only_the_exact_live_extra() {
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);

        // A foreign/stale extra is ignored entirely.
        let stale = reply_from_value(&chats_reply("fzcd999", 2, &[9, 10]));
        c.handle(&stale, Instant::now());
        assert!(c.server_loading());
        assert!(c.public_loading());

        // The exact server extra is accepted.
        let hit = reply_from_value(&chats_reply(&server_extra, 2, &[1, 2]));
        c.handle(&hit, Instant::now());
        assert!(!c.server_loading());
        assert_eq!(c.results().len(), 2);
        assert_eq!(c.results()[0].source, SearchMode::Server);
        assert!(
            c.public_loading(),
            "the public sub-request is still pending"
        );
    }

    #[test]
    fn handle_dedupes_across_sources_and_caps_results() {
        let mut c = ChatDiscovery::new().with_cap(3);
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        let public_extra = extra_of(&requests, 1);

        // Server returns [1,2,3,4]; unique so far, capped at 3.
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 4, &[1, 2, 3, 4])),
            Instant::now(),
        );
        assert_eq!(c.results().len(), 3, "capped at the bound");

        // Public returns a duplicate (1) plus new (5,6); the cap is already reached,
        // so nothing more is added, and the duplicate is deduplicated.
        c.handle(
            &reply_from_value(&chats_reply(&public_extra, 6, &[1, 5, 6])),
            Instant::now(),
        );
        assert_eq!(c.results().len(), 3);
        assert!(!c.loading());
    }

    #[test]
    fn handle_tracks_per_source_error_and_total() {
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        let public_extra = extra_of(&requests, 1);

        // Server succeeds with results; public errors.
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 3, &[1, 2, 3])),
            Instant::now(),
        );
        let err = json!({"@type":"error","@extra":public_extra,"code":400,"message":"x"});
        c.handle(&reply_from_value(&err), Instant::now());
        assert!(!c.loading());
        assert_eq!(c.results().len(), 3);
        assert_eq!(c.total(), Some(3));
        assert_eq!(c.public_error(), Some(FAILED_PUBLIC_NOTE));
        assert!(c.server_error().is_none());
        assert_eq!(c.error(), Some(FAILED_PUBLIC_NOTE));
    }

    #[test]
    fn timeout_expires_with_generic_note_and_stale_reply_is_ignored() {
        let mut c = ChatDiscovery::new().with_ttl(Duration::from_secs(1));
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        let late = Instant::now() + Duration::from_secs(2);
        assert!(c.expire(late), "expiry surfaces a timeout");
        assert!(!c.server_loading());
        assert!(!c.public_loading());
        assert_eq!(c.error(), Some(TIMEOUT_NOTE));

        // A late reply for the timed-out request is now ignored (extra no longer
        // matches a live request), so the timeout note is preserved.
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 1, &[1])),
            late,
        );
        assert_eq!(c.error(), Some(TIMEOUT_NOTE));
        assert!(c.results().is_empty());
    }

    #[test]
    fn invalidate_epoch_drops_a_stale_account_search() {
        let mut c = ChatDiscovery::new();
        c.begin("duck", SearchScope::All, 7, Instant::now());
        assert!(c.is_active());
        c.invalidate_epoch(8);
        assert!(!c.is_active());
        // Same epoch is left untouched.
        c.begin("duck", SearchScope::All, 7, Instant::now());
        c.invalidate_epoch(7);
        assert!(c.is_active());
    }

    #[test]
    fn cancel_drops_the_active_search() {
        let mut c = ChatDiscovery::new();
        c.begin("duck", SearchScope::All, 7, Instant::now());
        c.cancel();
        assert!(!c.is_active());
        assert!(c.results().is_empty());
    }

    #[test]
    fn unresolved_returns_only_unknown_ids() {
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 3, &[1, 2, 3])),
            Instant::now(),
        );
        let unknown = c.unresolved(|id| id == 2);
        assert_eq!(unknown, vec![1, 3]);
        assert_eq!(c.total(), Some(3));
    }

    #[test]
    fn a_new_begin_drops_previous_results_unless_replied() {
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 2, &[1, 2])),
            Instant::now(),
        );
        assert_eq!(c.results().len(), 2);
        // A new query replaces the previous search; stale results are dropped.
        c.begin("goose", SearchScope::All, 7, Instant::now());
        assert!(c.results().is_empty());
        assert_eq!(c.query(), "goose");
    }

    // ------------------------------------------------------------ UI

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

    fn run_events(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        f: impl FnOnce(&mut egui::Ui),
    ) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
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

    fn clear_click_rects() {
        CLICK_RECTS.with(|r| r.borrow_mut().clear());
    }

    fn click_rects() -> Vec<egui::Rect> {
        CLICK_RECTS.with(|r| r.borrow().clone())
    }

    fn press(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        }
    }

    fn release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        }
    }

    fn duck_summary(id: i64) -> Option<ChatSummary> {
        (id == 42).then(|| ChatSummary {
            title: "Duck Club".into(),
            subtitle: "Public".into(),
        })
    }

    #[test]
    fn ui_idle_state_renders_and_is_quiet() {
        let ctx = egui::Context::default();
        let c = ChatDiscovery::new();
        let mut query = String::new();
        clear_click_rects();
        run(&ctx, SCREEN, |ui| {
            let action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
            assert!(action.is_none());
        });
    }

    #[test]
    fn ui_search_button_submits_on_click() {
        let ctx = egui::Context::default();
        let mut c = ChatDiscovery::new();
        c.begin("duck", SearchScope::All, 7, Instant::now());
        let mut query = "duck".to_string();

        // Capture the Search button rect (index 0), then press+release on it.
        clear_click_rects();
        run(&ctx, SCREEN, |ui| {
            let _ = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        let search = click_rects()[0];
        let pos = search.center();

        let mut action = None;
        run_events(&ctx, SCREEN, vec![press(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        assert!(action.is_none(), "a press alone is not a click");
        run_events(&ctx, SCREEN, vec![release(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        assert_eq!(action, Some(ChatDiscoveryAction::Submit));
    }

    #[test]
    fn ui_result_row_open_is_driven_by_exact_chat_id() {
        let ctx = egui::Context::default();
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        let public_extra = extra_of(&requests, 1);
        // Resolve both so the search completes and rows render.
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 1, &[42])),
            Instant::now(),
        );
        c.handle(
            &reply_from_value(&chats_reply(&public_extra, 0, &[])),
            Instant::now(),
        );
        let mut query = String::new();

        // Capture the first row rect (index 2: 0=Search, 1=Clear, then rows), then
        // press+release on it.
        clear_click_rects();
        run(&ctx, SCREEN, |ui| {
            let _ = chat_discovery_ui(ui, &mut query, &c, &mut duck_summary);
        });
        let rects = click_rects();
        let row = rects.get(2).copied().expect("a result row was rendered");
        let pos = row.center();

        let mut action = None;
        run_events(&ctx, SCREEN, vec![press(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut duck_summary);
        });
        assert!(action.is_none());
        run_events(&ctx, SCREEN, vec![release(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut duck_summary);
        });
        assert_eq!(action, Some(ChatDiscoveryAction::Open(42)));
    }

    #[test]
    fn ui_uses_placeholder_when_resolver_has_no_title() {
        let ctx = egui::Context::default();
        let mut c = ChatDiscovery::new();
        let requests = c.begin("duck", SearchScope::All, 7, Instant::now());
        let server_extra = extra_of(&requests, 0);
        c.handle(
            &reply_from_value(&chats_reply(&server_extra, 1, &[7])),
            Instant::now(),
        );
        let mut query = String::new();
        // Renders without panicking even though the id is unresolved, and reports no
        // action without a pointer event.
        clear_click_rects();
        run(&ctx, SCREEN, |ui| {
            let action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
            assert!(action.is_none());
        });
    }

    #[test]
    fn ui_clear_action_is_returned_when_clear_clicked() {
        let ctx = egui::Context::default();
        let mut c = ChatDiscovery::new();
        c.begin("duck", SearchScope::All, 7, Instant::now());
        let mut query = "duck".to_string();

        clear_click_rects();
        run(&ctx, SCREEN, |ui| {
            let _ = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        let clear = click_rects()[1];
        let pos = clear.center();

        let mut action = None;
        run_events(&ctx, SCREEN, vec![press(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        run_events(&ctx, SCREEN, vec![release(pos)], |ui| {
            action = chat_discovery_ui(ui, &mut query, &c, &mut |_| None);
        });
        assert_eq!(action, Some(ChatDiscoveryAction::Clear));
    }
}
