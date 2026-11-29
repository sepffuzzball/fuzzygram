//! Bounded, correlated **global** message search over `searchMessages`.
//!
//! This coordinator drives a single at-a-time global search across all chats (from the Main chat
//! list, or across all chat lists including Archive). It is the stateful decision layer: it owns the
//! debounce, the exact-`@extra` correlation, the opaque string paging offset, the result bound, and
//! the timeout. It never talks to TDLib or renders anything — the lead's session sends each returned
//! JSON payload as-is, routes any raw reply whose `@extra` begins with [`TOKEN_PREFIX`] through
//! [`GlobalSearch::on_reply`], and reads typed snapshots via [`GlobalSearch::results`],
//! [`GlobalSearch::status`] and [`GlobalSearch::has_more`].
//!
//! # Scope
//!
//! * **Exact `fzhs` tokens** — every emitted `searchMessages` request carries a unique `@extra`
//!   token (prefix [`TOKEN_PREFIX`] plus lowercase hex). A reply is only applied when its token
//!   matches a live sub-request of the **current** search epoch; anything else (a stale epoch, a
//!   token from a superseded query) is dropped.
//! * **Debounced submit** — [`GlobalSearch::set_query`] only schedules; [`GlobalSearch::tick`] emits
//!   the request after [`DEBOUNCE`]. Each new query advances the epoch, so a reply for a previous
//!   query is ignored even if it arrives during the debounce window.
//! * **Opaque string paging** — `searchMessages` pages via an opaque `offset` string (`next_offset`
//!   from the previous `foundMessages` page). [`GlobalSearch::load_more`] reuses the retained offset;
//!   an empty `next_offset` means no more results are available.
//! * **Bounded** — at most [`MAX_RESULTS`] raw messages are retained; paging stops at that bound.
//! * **Raw values, host parsing** — results are kept as raw TDLib `message` [`Value`]s so the host
//!   can run its own `message_from` parser; the coordinator never parses message content itself.
//! * **Generic failure notes** — only a short, query-free note leaks to the UI; never raw TDLib
//!   error text.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! searchMessages chat_list:ChatList query:string offset:string limit:int32
//!               filter:SearchMessagesFilter chat_type_filter:SearchMessagesChatTypeFilter
//!               min_date:int32 max_date:int32 = FoundMessages;
//! foundMessages total_count:int32 messages:vector<message> next_offset:string = FoundMessages;
//! searchMessagesFilterPhotoAndVideo/searchMessagesFilterDocument/searchMessagesFilterUrl/
//! searchMessagesFilterVoiceNote/searchMessagesFilterAudio = SearchMessagesFilter;
//! searchMessagesChatTypeFilterPrivate/Group/Channel = SearchMessagesChatTypeFilter;
//! chatListMain = ChatList;
//! ```
//!
//! The chat-list option: to search only the Main list, `chat_list` is `chatListMain`; to also
//! include the Archive (i.e. all chats regardless of list), `chat_list` is `null` per the schema
//! ("pass null to search in all chats regardless of their chat list").

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::search::MessageFilter;

/// Prefix for every `@extra` token this module generates. The lead registers this in the parse
/// routing and `KNOWN_PREFIXES`; it must stay unique (the `fzg`/`fzr` filing/resend and the
/// session `fz{n}` tokens are already taken).
pub const TOKEN_PREFIX: &str = "fzhs";

/// Maximum number of characters kept from a query (trimmed, char-boundary).
const MAX_QUERY_CHARS: usize = 256;

/// Messages requested per page.
const SEARCH_LIMIT: i64 = 50;

/// Hard bound on retained results.
const MAX_RESULTS: usize = 1000;

/// Debounce window between a query change and the emitted request.
const DEBOUNCE: Duration = Duration::from_millis(350);

/// Trim `query`, cap it at [`MAX_QUERY_CHARS`] chars on a char boundary, and return the normalized
/// string. Both the session-side per-frame comparison and the coordinator's `set_query` use this
/// exact normalization, so an over-long query is compared and armed identically on both sides (and
/// cannot keep re-arming the debounce when unchanged).
#[must_use]
pub fn normalize_query(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.chars().count() > MAX_QUERY_CHARS {
        trimmed.chars().take(MAX_QUERY_CHARS).collect()
    } else {
        trimmed.to_string()
    }
}

/// Timeout after which an in-flight page is surfaced as a failure (retry allowed).
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Generic timeout note (never leaks raw TDLib text).
const TIMEOUT_NOTE: &str = "Search timed out — try again.";

/// Generic failure note (never leaks raw TDLib text).
const FAILED_NOTE: &str = "Search failed.";

/// Returns whether an `@extra` was allocated by this global-search coordinator.
#[must_use]
pub fn is_global_search_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// The chat-type restriction on a global search. `All` serializes as `null` (no restriction).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlobalChatType {
    /// No chat-type restriction (schema: "pass null to search for messages in all chats").
    #[default]
    All,
    /// Private chats (`searchMessagesChatTypeFilterPrivate`).
    Private,
    /// Basic groups and supergroups (`searchMessagesChatTypeFilterGroup`).
    Group,
    /// Channels (`searchMessagesChatTypeFilterChannel`).
    Channel,
}

impl GlobalChatType {
    /// Human-readable label (never a raw TDLib id).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            GlobalChatType::All => "All",
            GlobalChatType::Private => "Private chats",
            GlobalChatType::Group => "Groups",
            GlobalChatType::Channel => "Channels",
        }
    }

    fn filter_value(self) -> Value {
        match self {
            GlobalChatType::All => Value::Null,
            GlobalChatType::Private => json!({"@type": "searchMessagesChatTypeFilterPrivate"}),
            GlobalChatType::Group => json!({"@type": "searchMessagesChatTypeFilterGroup"}),
            GlobalChatType::Channel => json!({"@type": "searchMessagesChatTypeFilterChannel"}),
        }
    }
}

/// The lifecycle status of the global-search coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalSearchStatus {
    /// No query (empty) — nothing requested, nothing shown.
    Idle,
    /// A request is in flight (or a query is waiting out the debounce window).
    Pending,
    /// A page settled; more results may be available ([`GlobalSearch::has_more`]).
    Ready,
    /// All results loaded (no more pages).
    Exhausted,
    /// The search failed; contains only a short, query-free note.
    Error(String),
}

/// One correlated search sub-request. A single [`MessageFilter`] may expand to several concrete
/// `SearchMessagesFilter` objects in this module (e.g. voice + audio), so an active search owns one
/// sub-request per such object, each with its own exact token, opaque offset, deadline and error.
struct Sub {
    extra: String,
    /// The exact concrete `SearchMessagesFilter` value this sub-request was built with; it is reused
    /// verbatim when paging so a later page never drifts to a different filter.
    filter_value: Value,
    loading: bool,
    /// The opaque `offset` to send for the *next* page. Empty means "no offset yet" (first page or
    /// exhausted after a page whose `next_offset` was empty).
    offset: String,
    error: Option<String>,
    deadline: Instant,
}

/// An active global search. Owns the epoch it was issued under, the concrete sub-requests, the
/// merged result set, and the dedup across sub-requests.
struct Active {
    epoch: u64,
    query: String,
    chat_type: GlobalChatType,
    min_date: i32,
    max_date: i32,
    include_archive: bool,
    subs: Vec<Sub>,
    results: Vec<Value>,
    seen: HashSet<(i64, i64)>,
    total: Option<i32>,
}

impl Active {
    fn can_page(&self) -> bool {
        self.results.len() < MAX_RESULTS
            && self
                .subs
                .iter()
                .any(|s| !s.loading && s.error.is_none() && !s.offset.is_empty())
    }
}

/// A pure state machine driving one global `searchMessages` at a time.
pub struct GlobalSearch {
    active: Option<Active>,
    /// The trimmed, char-capped query (empty => idle).
    query: String,
    /// The query waiting out the debounce window, if any.
    pending: Option<String>,
    /// The time at which the debounced query may be emitted.
    send_after: Option<Instant>,
    /// Monotonic epoch; advanced on every query change and on auth reset, so a reply for a
    /// superseded query is discarded.
    epoch: u64,
    chat_type: GlobalChatType,
    filter: MessageFilter,
    min_date: i32,
    max_date: i32,
    include_archive: bool,
    next_token: u64,
    ttl: Duration,
    debounce: Duration,
    limit: i64,
}

impl Default for GlobalSearch {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalSearch {
    /// Creates a coordinator with safe defaults ([`SEARCH_TIMEOUT`] / [`DEBOUNCE`]).
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            query: String::new(),
            pending: None,
            send_after: None,
            epoch: 0,
            chat_type: GlobalChatType::All,
            filter: MessageFilter::All,
            min_date: 0,
            max_date: 0,
            include_archive: false,
            next_token: 0,
            ttl: SEARCH_TIMEOUT,
            debounce: DEBOUNCE,
            limit: SEARCH_LIMIT,
        }
    }

    /// Schedules a new query. Trims it, caps it at [`MAX_QUERY_CHARS`] chars on a char boundary,
    /// advances the epoch (so any reply for a prior query is ignored), and arms the debounce timer.
    /// An empty query is idle: it cancels any active search and clears results.
    pub fn set_query(&mut self, query: &str, now: Instant) {
        let query = normalize_query(query);
        // The same normalized query (the identical trimmed/capped string) that is already armed and
        // awaiting the debounce must not re-arm the timer or advance the epoch. Without this, setting
        // an over-long (or even unchanged) query each frame pushes the deadline forever and the search
        // would never dispatch.
        if self.pending.as_deref() == Some(query.as_str()) {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        if query.is_empty() {
            self.pending = None;
            self.send_after = None;
            self.query.clear();
            self.active = None;
            return;
        }
        self.query = query.clone();
        self.pending = Some(query);
        self.send_after = Some(now + self.debounce);
    }

    /// The debounce deadline before the next query is dispatched, if one is armed. Used by the host
    /// to schedule a repaint so the debounced search is emitted even on a quiet connection.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.send_after
    }

    /// Sets the chat-type filter for the *next* searched query.
    pub fn set_chat_type(&mut self, chat_type: GlobalChatType) {
        self.chat_type = chat_type;
    }

    /// Sets the message-content filter for the *next* searched query.
    #[cfg(test)]
    pub fn set_filter(&mut self, filter: MessageFilter) {
        self.filter = filter;
    }

    /// Sets the optional absolute date window (UTC Unix seconds); `0` means "unbounded".
    #[cfg(test)]
    pub fn set_date_range(&mut self, min_date: i32, max_date: i32) {
        self.min_date = min_date;
        self.max_date = max_date;
    }

    /// Whether the search should also cover the Archive. When `true`, `searchMessages.chat_list`
    /// is `null` (all chats regardless of list); when `false` it is `chatListMain`.
    pub fn set_include_archive(&mut self, include_archive: bool) {
        self.include_archive = include_archive;
    }

    /// Advances the clock: emits the debounced query (if its window has elapsed) and expires any
    /// in-flight page whose deadline passed. Returns the JSON request(s) to send now (one per
    /// concrete `SearchMessagesFilter` object).
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        let mut reqs = Vec::new();
        let debounce_ready =
            matches!((&self.pending, self.send_after), (Some(_), Some(t)) if now >= t);
        if debounce_ready && let Some(query) = self.pending.take() {
            self.send_after = None;
            reqs.extend(self.begin_search(query, self.epoch, now));
        }
        if let Some(active) = &mut self.active {
            for sub in &mut active.subs {
                if sub.loading && sub.deadline <= now {
                    sub.error = Some(TIMEOUT_NOTE.to_string());
                    sub.loading = false;
                }
            }
        }
        reqs
    }

    /// Requests the next (older) page for every sub-request that can page — or, for a sub-request
    /// that failed (e.g. timed out), retries it from the same opaque offset. Returns the JSON
    /// request(s) to send now, or an empty vec when nothing is pageable.
    pub fn load_more(&mut self, now: Instant) -> Vec<String> {
        let Some(active) = &mut self.active else {
            return Vec::new();
        };
        if active.epoch != self.epoch {
            return Vec::new();
        }
        let mut reqs = Vec::new();
        for sub in &mut active.subs {
            if sub.loading {
                continue;
            }
            if sub.error.is_none() && sub.offset.is_empty() {
                continue;
            }
            let extra = format!("{TOKEN_PREFIX}{:x}", self.next_token);
            self.next_token += 1;
            reqs.push(build_request(
                &extra,
                &active.query,
                &sub.offset,
                self.limit,
                &sub.filter_value,
                active.chat_type,
                active.min_date,
                active.max_date,
                active.include_archive,
            ));
            sub.extra = extra;
            sub.loading = true;
            sub.error = None;
            sub.deadline = now + self.ttl;
        }
        reqs
    }

    /// Processes a correlated raw reply. Only a reply whose `@extra` matches a live (and non-stale)
    /// sub-request is applied; anything else (wrong token, superseded epoch) is dropped. A page is
    /// merged into the shared raw result set (de-duplicated by chat/message id), a page-less reply
    /// surfaces a generic error for that sub-request, and a page that arrives after its deadline is
    /// treated as a timeout.
    pub fn on_reply(&mut self, reply: &Value, now: Instant) {
        let Some(extra) = reply.get("@extra").and_then(Value::as_str) else {
            return;
        };
        let Some(active) = &mut self.active else {
            return;
        };
        if active.epoch != self.epoch {
            return;
        }
        let Some(idx) = active.subs.iter().position(|s| s.extra == extra) else {
            return;
        };
        let sub = &mut active.subs[idx];
        if !sub.loading {
            return;
        }
        if sub.deadline <= now {
            sub.error = Some(TIMEOUT_NOTE.to_string());
            sub.loading = false;
            return;
        }
        match reply.get("@type").and_then(Value::as_str) {
            Some("foundMessages") => {
                let messages = reply
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let total = reply
                    .get("total_count")
                    .and_then(Value::as_i64)
                    .and_then(|t| i32::try_from(t).ok())
                    .filter(|t| *t >= 0);
                if let Some(t) = total {
                    let base = active.total.unwrap_or(0);
                    active.total = Some(base.saturating_add(t));
                }
                for m in messages {
                    if active.results.len() >= MAX_RESULTS {
                        break;
                    }
                    if let Some(key) = message_key(&m)
                        && !active.seen.insert(key)
                    {
                        continue;
                    }
                    active.results.push(m);
                }
                let next = reply
                    .get("next_offset")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                sub.offset = if active.results.len() >= MAX_RESULTS {
                    String::new()
                } else {
                    next
                };
                sub.loading = false;
                sub.error = None;
            }
            _ => {
                sub.loading = false;
                sub.error = Some(FAILED_NOTE.to_string());
            }
        }
    }

    /// Drops any in-flight/active search and clears retained state (auth reset). The epoch is
    /// advanced so a reply that was still in flight is discarded.
    pub fn reset_auth(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active = None;
        self.pending = None;
        self.send_after = None;
        self.query.clear();
    }

    /// The raw message values found so far (for the host's own `message_from`).
    #[must_use]
    pub fn results(&self) -> &[Value] {
        self.active
            .as_ref()
            .map(|a| a.results.as_slice())
            .unwrap_or(&[])
    }

    /// Approximate total found (summed across concrete filters; `-1` unknown).
    #[must_use]
    pub fn total(&self) -> Option<i32> {
        self.active.as_ref().and_then(|a| a.total)
    }

    /// The current search lifecycle status.
    #[must_use]
    pub fn status(&self) -> GlobalSearchStatus {
        let Some(active) = &self.active else {
            return if self.pending.is_some() {
                GlobalSearchStatus::Pending
            } else {
                GlobalSearchStatus::Idle
            };
        };
        if active.epoch != self.epoch || self.pending.is_some() {
            return GlobalSearchStatus::Pending;
        }
        if active.subs.iter().any(|s| s.loading) {
            return GlobalSearchStatus::Pending;
        }
        if let Some(err) = active.subs.iter().find_map(|s| s.error.as_deref()) {
            return GlobalSearchStatus::Error(err.to_string());
        }
        if active.can_page() {
            GlobalSearchStatus::Ready
        } else {
            GlobalSearchStatus::Exhausted
        }
    }

    /// Whether another [`GlobalSearch::load_more`] may return more results.
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.can_page())
    }

    /// The current (trimmed, capped) query, empty when idle.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The currently configured message content filter.
    #[cfg(test)]
    #[must_use]
    pub fn filter(&self) -> MessageFilter {
        self.filter
    }

    /// The active chat-type filter.
    #[must_use]
    pub fn chat_type(&self) -> GlobalChatType {
        self.chat_type
    }

    /// Whether the search also covers the Archive.
    #[must_use]
    pub fn include_archive(&self) -> bool {
        self.include_archive
    }

    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    #[cfg(test)]
    fn with_debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }

    fn begin_search(&mut self, query: String, epoch: u64, now: Instant) -> Vec<String> {
        let filters = filter_values(self.filter);
        let mut subs = Vec::with_capacity(filters.len());
        let mut reqs = Vec::with_capacity(filters.len());
        for f in &filters {
            let extra = format!("{TOKEN_PREFIX}{:x}", self.next_token);
            self.next_token += 1;
            let offset = String::new();
            reqs.push(build_request(
                &extra,
                &query,
                &offset,
                self.limit,
                f,
                self.chat_type,
                self.min_date,
                self.max_date,
                self.include_archive,
            ));
            subs.push(Sub {
                extra,
                filter_value: f.clone(),
                loading: true,
                offset,
                error: None,
                deadline: now + self.ttl,
            });
        }
        self.active = Some(Active {
            epoch,
            query,
            chat_type: self.chat_type,
            min_date: self.min_date,
            max_date: self.max_date,
            include_archive: self.include_archive,
            subs,
            results: Vec::new(),
            seen: HashSet::new(),
            total: None,
        });
        reqs
    }
}

/// The exact concrete `SearchMessagesFilter` JSON value(s) for a [`MessageFilter`], in request
/// order. A [`MessageFilter::VoiceAndAudio`] search yields two objects (voice note + audio), which
/// must both be sent; the results are merged and de-duplicated.
fn filter_values(filter: MessageFilter) -> Vec<Value> {
    match filter {
        MessageFilter::All => vec![Value::Null],
        MessageFilter::PhotoAndVideo => vec![json!({"@type": "searchMessagesFilterPhotoAndVideo"})],
        MessageFilter::Documents => vec![json!({"@type": "searchMessagesFilterDocument"})],
        MessageFilter::Links => vec![json!({"@type": "searchMessagesFilterUrl"})],
        MessageFilter::VoiceAndAudio => vec![
            json!({"@type": "searchMessagesFilterVoiceNote"}),
            json!({"@type": "searchMessagesFilterAudio"}),
        ],
    }
}

/// The pinned `searchMessages` request body with exact correlation `extra`. When `include_archive`
/// is true, `chat_list` is `null` (all chats regardless of list); otherwise it is `chatListMain`.
#[allow(clippy::too_many_arguments)]
fn build_request(
    extra: &str,
    query: &str,
    offset: &str,
    limit: i64,
    filter: &Value,
    chat_type: GlobalChatType,
    min_date: i32,
    max_date: i32,
    include_archive: bool,
) -> String {
    let chat_list = if include_archive {
        Value::Null
    } else {
        json!({"@type": "chatListMain"})
    };
    json!({
        "@type": "searchMessages",
        "@extra": extra,
        "chat_list": chat_list,
        "query": query,
        "offset": offset,
        "limit": limit,
        "filter": filter,
        "chat_type_filter": chat_type.filter_value(),
        "min_date": min_date,
        "max_date": max_date,
    })
    .to_string()
}

/// The stable dedup key for a raw message: its chat and message id (`int53`). `None` for a
/// malformed message, which is then kept without dedup.
fn message_key(v: &Value) -> Option<(i64, i64)> {
    let chat_id = v.get("chat_id")?.as_i64()?;
    let id = v.get("id")?.as_i64().filter(|id| *id > 0)?;
    Some((chat_id, id))
}

/// Groups raw results by chat id (chat id -> messages), preserving intra-chat order.
#[must_use]
pub fn group_by_chat(results: &[Value]) -> Vec<(i64, Vec<Value>)> {
    let mut order: Vec<i64> = Vec::new();
    let mut map: std::collections::HashMap<i64, Vec<Value>> = std::collections::HashMap::new();
    for m in results {
        let Some(chat_id) = m.get("chat_id").and_then(Value::as_i64) else {
            continue;
        };
        if !map.contains_key(&chat_id) {
            order.push(chat_id);
        }
        map.entry(chat_id).or_default().push(m.clone());
    }
    order
        .into_iter()
        .filter_map(|c| map.remove(&c).map(|msgs| (c, msgs)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(extra: &str, messages: Vec<Value>, total: i32, next_offset: &str) -> Value {
        json!({
            "@type": "foundMessages",
            "@extra": extra,
            "total_count": total,
            "messages": messages,
            "next_offset": next_offset,
        })
    }

    fn msg(id: i64, chat_id: i64) -> Value {
        json!({"@type": "message", "id": id, "chat_id": chat_id, "date": 1, "content": {"@type": "messageText"}})
    }

    fn search_with(q: &str, now: Instant) -> (GlobalSearch, String) {
        let mut s = GlobalSearch::new();
        s.set_query(q, now);
        let reqs = s.tick(now + DEBOUNCE);
        let req = reqs.first().expect("one request").clone();
        (s, req)
    }

    #[test]
    fn is_extra_prefix_hex() {
        assert!(is_global_search_extra("fzhs0"));
        assert!(is_global_search_extra("fzhs1a2b"));
        assert!(!is_global_search_extra("fzhs")); // empty suffix
        assert!(!is_global_search_extra("fzhm0")); // shared-media prefix
        assert!(!is_global_search_extra("fzg0")); // filing prefix
    }

    #[test]
    fn request_matches_pinned_schema() {
        let mut s = GlobalSearch::new();
        s.set_filter(MessageFilter::PhotoAndVideo);
        s.set_chat_type(GlobalChatType::Channel);
        s.set_date_range(1_700_000, 0);
        s.set_include_archive(true);
        s.set_query("  duck  ", Instant::now());
        let req = s
            .tick(Instant::now() + DEBOUNCE)
            .first()
            .expect("one request")
            .clone();
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "searchMessages");
        assert_eq!(v["query"], "duck");
        assert_eq!(v["offset"], "");
        assert_eq!(v["limit"], 50);
        assert_eq!(v["filter"]["@type"], "searchMessagesFilterPhotoAndVideo");
        assert_eq!(
            v["chat_type_filter"]["@type"],
            "searchMessagesChatTypeFilterChannel"
        );
        assert_eq!(v["min_date"], 1_700_000);
        assert_eq!(v["max_date"], 0);
        // include_archive nulls chat_list; otherwise chatListMain.
        assert_eq!(v["chat_list"], Value::Null);
        assert!(s.include_archive());
        assert_eq!(s.chat_type(), GlobalChatType::Channel);
        assert_eq!(s.query(), "duck");
    }

    #[test]
    fn default_chat_list_is_main_and_query_truncated() {
        let now = Instant::now();
        let long = "x".repeat(400);
        let (s, req) = search_with(&long, now);
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["chat_list"]["@type"], "chatListMain");
        assert_eq!(s.query().chars().count(), MAX_QUERY_CHARS);
        assert_eq!(v["query"], s.query());
    }

    /// Re-setting the same over-long (or unchanged) query must not re-arm the debounce: the deadline
    /// stays fixed and only one search is dispatched after the window.
    #[test]
    fn overlong_unchanged_query_does_not_rearm_debounce() {
        let now = Instant::now();
        let mut s = GlobalSearch::new();
        let long = "x".repeat(300);
        // Arm the debounce.
        s.set_query(&long, now);
        let deadline = s.next_deadline().expect("a debounce must be armed");
        // Repeatedly re-setting the same over-long query must not push the deadline.
        for step in 1..10u64 {
            s.set_query(&long, now + Duration::from_millis(step * 25));
            assert_eq!(
                s.next_deadline(),
                Some(deadline),
                "an unchanged over-long query must not push the debounce deadline"
            );
        }
        // After the (unchanged) window elapses, exactly one search is dispatched, carrying the capped
        // query; the armed debounce is then cleared.
        let reqs = s.tick(now + Duration::from_millis(351));
        assert_eq!(reqs.len(), 1, "exactly one search must be dispatched");
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(v["query"], s.query());
        assert_eq!(s.query().chars().count(), MAX_QUERY_CHARS);
        assert_eq!(
            s.next_deadline(),
            None,
            "dispatching clears the armed debounce"
        );
    }

    #[test]
    fn idle_empty_query_sends_nothing() {
        let now = Instant::now();
        let mut s = GlobalSearch::new();
        s.set_query("  ", now);
        assert_eq!(s.status(), GlobalSearchStatus::Idle);
        assert!(s.tick(now + DEBOUNCE).is_empty());
        assert_eq!(s.status(), GlobalSearchStatus::Idle);
        assert!(s.results().is_empty());
        assert!(!s.has_more());
        assert_eq!(s.query(), "");
    }

    #[test]
    fn debounce_delays_and_then_sends() {
        let now = Instant::now();
        let mut s = GlobalSearch::new();
        s.set_query("cat", now);
        // Before the window elapses: nothing sent, status Pending (debouncing).
        assert!(s.tick(now + DEBOUNCE - Duration::from_millis(1)).is_empty());
        assert_eq!(s.status(), GlobalSearchStatus::Pending);
        // At/after the window: the request is emitted.
        let reqs = s.tick(now + DEBOUNCE);
        assert_eq!(reqs.len(), 1);
        assert_eq!(s.status(), GlobalSearchStatus::Pending); // still loading
        assert!(s.loading_for_test());
    }

    #[test]
    fn new_query_bumps_epoch_and_ignores_old_reply() {
        let now = Instant::now();
        let (mut s, req) = search_with("old", now);
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        // A new query advances the epoch before the old reply can be applied.
        s.set_query("new", now + Duration::from_millis(10));
        s.on_reply(
            &page(&extra, vec![msg(1, 5)], 1, ""),
            now + Duration::from_millis(20),
        );
        assert!(s.results().is_empty(), "stale-epoch reply is ignored");
        // The new query eventually emits and is accepted.
        let reqs = s.tick(now + Duration::from_millis(400));
        assert_eq!(reqs.len(), 1);
        let extra2 = serde_json::from_str::<Value>(&reqs[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        s.on_reply(
            &page(&extra2, vec![msg(2, 5)], 1, ""),
            now + Duration::from_millis(401),
        );
        assert_eq!(s.results().len(), 1);
    }

    #[test]
    fn wrong_extra_is_ignored() {
        let now = Instant::now();
        let (mut s, req) = search_with("abc", now);
        let _ = req;
        s.on_reply(
            &page("fzhs999", vec![msg(1, 5)], 1, ""),
            now + Duration::from_millis(1),
        );
        assert!(s.results().is_empty());
        assert!(s.loading_for_test(), "still waiting for the real page");
    }

    #[test]
    fn paging_uses_next_offset_and_exhausts() {
        let now = Instant::now();
        let (mut s, req) = search_with("abc", now);
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        s.on_reply(
            &page(&extra, vec![msg(1, 5), msg(2, 5)], 10, "offset-1"),
            now + Duration::from_millis(1),
        );
        assert!(s.has_more());
        assert_eq!(s.results().len(), 2);
        // The next page uses the retained opaque offset.
        let more = s
            .load_more(now + Duration::from_millis(2))
            .first()
            .cloned()
            .expect("more");
        let v: Value = serde_json::from_str(&more).unwrap();
        assert_eq!(v["offset"], "offset-1");
        let extra2 = v["@extra"].as_str().unwrap().to_string();
        assert_ne!(extra, extra2, "each page is exactly correlated");
        // Exhaustion: an empty next_offset marks the end.
        s.on_reply(
            &page(&extra2, vec![msg(3, 5)], 10, ""),
            now + Duration::from_millis(3),
        );
        assert!(!s.has_more());
        assert_eq!(s.status(), GlobalSearchStatus::Exhausted);
    }

    #[test]
    fn results_cap_at_max() {
        let now = Instant::now();
        let mut s = GlobalSearch::new()
            .with_debounce(Duration::from_millis(0))
            .with_ttl(Duration::from_secs(15));
        s.set_query("abc", now);
        // Emit the first page request (debounce is 0 for this test).
        let mut reqs = s.tick(now);
        assert_eq!(reqs.len(), 1);
        let mut page_index = 0usize;
        loop {
            let req = reqs.first().cloned().expect("a page request");
            let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
                .as_str()
                .unwrap()
                .to_string();
            let start = page_index * 50;
            let messages: Vec<Value> = (0..50).map(|k| msg((start + k) as i64 + 1, 5)).collect();
            let more_expected = start + 50 < 1500;
            let next_offset = if more_expected {
                format!("off-{}", page_index + 1)
            } else {
                String::new()
            };
            s.on_reply(&page(&extra, messages, 1500, &next_offset), now);
            page_index += 1;
            if s.results().len() >= MAX_RESULTS || !s.has_more() {
                break;
            }
            reqs = s.load_more(now);
        }
        assert_eq!(
            s.results().len(),
            MAX_RESULTS,
            "retained results are bounded"
        );
        assert!(!s.has_more(), "no more pages at the bound");
    }

    #[test]
    fn timeout_surfaces_error_and_retry_allowed() {
        let now = Instant::now();
        let mut s = GlobalSearch::new()
            .with_ttl(Duration::from_secs(1))
            .with_debounce(Duration::from_millis(0));
        s.set_query("abc", now);
        let _ = s.tick(now); // debounce 0 -> immediately sent
        assert_eq!(s.status(), GlobalSearchStatus::Pending);
        // After the deadline, the request is timed out.
        let late = now + Duration::from_secs(2);
        s.tick(late);
        assert!(matches!(s.status(), GlobalSearchStatus::Error(_)));
        // A retry via load_more re-issues from the same (first-page) offset and succeeds.
        let retry = s.load_more(late).first().cloned().expect("retry request");
        let extra = serde_json::from_str::<Value>(&retry).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        s.on_reply(
            &page(&extra, vec![msg(1, 5)], 1, ""),
            late + Duration::from_millis(1),
        );
        assert_eq!(s.status(), GlobalSearchStatus::Exhausted);
        assert_eq!(s.results().len(), 1);
    }

    #[test]
    fn voice_and_audio_merges_and_dedupes() {
        let now = Instant::now();
        let mut s = GlobalSearch::new().with_debounce(Duration::from_millis(0));
        s.set_filter(MessageFilter::VoiceAndAudio);
        s.set_query("duck", now);
        let reqs = s.tick(now);
        assert_eq!(reqs.len(), 2);
        let e0 = serde_json::from_str::<Value>(&reqs[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        let e1 = serde_json::from_str::<Value>(&reqs[1]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(e0, e1);
        s.on_reply(
            &page(&e0, vec![msg(1, 5), msg(2, 5)], 3, ""),
            now + Duration::from_millis(1),
        );
        s.on_reply(
            &page(&e1, vec![msg(2, 5), msg(3, 5)], 3, ""),
            now + Duration::from_millis(2),
        );
        assert_eq!(s.results().len(), 3, "duplicate id is shown once");
        assert_eq!(s.total(), Some(6));
    }

    #[test]
    fn group_by_chat_groups_and_orders() {
        let results = vec![
            msg(1, 5),
            msg(2, 7),
            msg(3, 5),
            json!({"@type": "message", "chat_id": "bad", "id": 4}),
        ];
        let groups = group_by_chat(&results);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, 5);
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(groups[1].0, 7);
    }

    #[test]
    fn chat_type_labels_and_accessors() {
        assert_eq!(GlobalChatType::All.label(), "All");
        assert_eq!(GlobalChatType::Private.label(), "Private chats");
        assert_eq!(GlobalChatType::Group.label(), "Groups");
        assert_eq!(GlobalChatType::Channel.label(), "Channels");
        let mut s = GlobalSearch::new();
        s.set_chat_type(GlobalChatType::Group);
        assert_eq!(s.chat_type(), GlobalChatType::Group);
        s.set_filter(MessageFilter::Documents);
        s.set_query("doc", Instant::now());
        assert_eq!(s.filter(), MessageFilter::Documents);
    }

    #[test]
    fn ready_status_then_reset_auth_clears_everything() {
        let now = Instant::now();
        let (mut s, req) = search_with("abc", now);
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        s.on_reply(
            &page(&extra, vec![msg(1, 5)], 10, "offset-1"),
            now + Duration::from_millis(1),
        );
        assert_eq!(s.status(), GlobalSearchStatus::Ready);
        assert!(s.has_more());
        s.reset_auth();
        assert_eq!(s.status(), GlobalSearchStatus::Idle);
        assert!(s.results().is_empty());
        assert!(!s.has_more());
        assert_eq!(s.query(), "");
        // A reply that was still in flight (from before the reset) is discarded.
        let stale_extra = "fzhs999";
        s.on_reply(&page(stale_extra, vec![msg(9, 5)], 1, ""), now);
        assert!(s.results().is_empty());
    }

    impl GlobalSearch {
        fn loading_for_test(&self) -> bool {
            self.active
                .as_ref()
                .is_some_and(|a| a.subs.iter().any(|s| s.loading))
        }
    }
}
