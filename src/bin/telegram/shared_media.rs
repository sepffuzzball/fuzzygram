//! Bounded, correlated **shared-media** browser for one chat (and optional forum topic).
//!
//! This coordinator drives a set of per-tab searches into a single chat via `searchChatMessages`,
//! one tab at a time, plus an optional bulk count fetch via `getChatMessageCounts`. It is the
//! stateful decision layer: it owns the chat/topic scope, the tab state machine, the exact
//! `@extra` correlation, the `from_message_id` paging, the per-tab bounds, and the timeout. It never
//! talks to TDLib or renders anything — the lead's session sends each returned JSON payload as-is,
//! routes any raw reply whose `@extra` begins with [`TOKEN_PREFIX`] through
//! [`SharedMedia::on_reply`], and reads typed snapshots via the `tab_*` accessors.
//!
//! # Scope
//!
//! * **Exact `fzhm` tokens** — every emitted request carries a unique `@extra` token (prefix
//!   [`TOKEN_PREFIX`] plus lowercase hex). A reply is only applied when its token matches the
//!   outstanding request for its tab *and* that tab's request epoch is current; stale
//!   chat/tab/token replies are dropped.
//! * **Per-tab state is preserved** — switching tabs ([`SharedMedia::select_tab`]) never clears
//!   another tab's loaded messages, cursor, exhaustion, count or error. [`SharedMedia::open`]
//!   resets every tab.
//! * **`from_message_id` paging** — each tab pages via `searchChatMessages` using the previous
//!   page's `next_from_message_id` ([`PAGE_LIMIT`] per page). A reply cursor of `0` means no more
//!   results.
//! * **Bounded** — at most [`MAX_PER_TAB`] raw messages are retained per tab; paging stops at that
//!   bound.
//! * **Raw values, host parsing** — results are kept as raw TDLib `message` [`Value`]s so the host
//!   can run its own `message_from` parser.
//! * **Generic failure notes** — only a short, query-free note leaks to the UI; never raw TDLib
//!   error text.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! searchChatMessages chat_id:int53 topic_id:MessageTopic query:string sender_id:MessageSender
//!                   from_message_id:int53 offset:int32 limit:int32 filter:SearchMessagesFilter
//!                   = FoundChatMessages;
//! foundChatMessages total_count:int32 messages:vector<message>
//!                   next_from_message_id:int53 = FoundChatMessages;
//! getChatMessageCounts chat_id:int53 topic_id:MessageTopic
//!                      filters:vector<SearchMessagesFilter> return_local:Bool
//!                      = ChatMessageCounts;
//! chatMessageCounts counts:vector<int32> = ChatMessageCounts;
//! messageTopicForum forum_topic_id:int32 = MessageTopic;
//! searchMessagesFilterPhotoAndVideo/Video/Document/Url/Audio/VoiceNote/Animation = SearchMessagesFilter;
//! ```

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Prefix for every `@extra` token this module generates. The lead registers this in the parse
/// routing and `KNOWN_PREFIXES`; it must stay unique.
pub const TOKEN_PREFIX: &str = "fzhm";

/// `@extra` prefix dedicated to the shared-media **export** collection lane (the "Export this tab"
/// flow). It is deliberately distinct from [`TOKEN_PREFIX`] so the panel's own paging handler never
/// claims these replies and the media-export `fzmx` download lane never confuses them.
pub const EXPORT_COLLECT_PREFIX: &str = "fzmt";

/// Whether an `@extra` was allocated by the shared-media export collection lane. Replies carrying
/// these tokens are `searchChatMessages` pages owned by the export, not the panel's coordinator.
#[must_use]
pub fn is_export_collect_extra(extra: &str) -> bool {
    extra
        .strip_prefix(EXPORT_COLLECT_PREFIX)
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Messages requested per page (shared by the panel coordinator and the export collection lane).
pub const PAGE_LIMIT: i64 = 60;

/// Hard bound on retained messages per tab.
const MAX_PER_TAB: usize = 2000;

/// Timeout after which an in-flight page (or count fetch) is surfaced as a failure.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Generic timeout note (never leaks raw TDLib text).
const TIMEOUT_NOTE: &str = "Search timed out — try again.";

/// Generic failure note (never leaks raw TDLib text).
const FAILED_NOTE: &str = "Search failed.";

/// Returns whether an `@extra` was allocated by this shared-media coordinator.
#[must_use]
pub fn is_shared_media_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// The tab of shared media to browse. Each tab maps to exactly one pinned `SearchMessagesFilter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaTab {
    /// Photos and videos (`searchMessagesFilterPhotoAndVideo`).
    PhotoAndVideo,
    /// Videos only (`searchMessagesFilterVideo`).
    Video,
    /// Documents / files (`searchMessagesFilterDocument`).
    File,
    /// Messages containing URLs (`searchMessagesFilterUrl`).
    Link,
    /// Audio (`searchMessagesFilterAudio`).
    Music,
    /// Voice notes (`searchMessagesFilterVoiceNote`).
    Voice,
    /// Animated GIFs (`searchMessagesFilterAnimation`).
    Gif,
}

impl MediaTab {
    /// All tabs in a fixed enumeration order; also the order of the `filters` vector sent to
    /// `getChatMessageCounts` (the reply's `counts` vector is parallel to this).
    pub const ALL: [MediaTab; 7] = [
        MediaTab::PhotoAndVideo,
        MediaTab::Video,
        MediaTab::File,
        MediaTab::Link,
        MediaTab::Music,
        MediaTab::Voice,
        MediaTab::Gif,
    ];

    /// Human-readable tab label (never a raw TDLib id).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            MediaTab::PhotoAndVideo => "Photos & videos",
            MediaTab::Video => "Videos",
            MediaTab::File => "Files",
            MediaTab::Link => "Links",
            MediaTab::Music => "Music",
            MediaTab::Voice => "Voice",
            MediaTab::Gif => "GIFs",
        }
    }

    /// The exact pinned `SearchMessagesFilter` value for this tab, reused verbatim so a page (or an
    /// export collection page) never drifts to a different filter.
    #[must_use]
    pub fn filter_value(self) -> Value {
        match self {
            MediaTab::PhotoAndVideo => json!({"@type": "searchMessagesFilterPhotoAndVideo"}),
            MediaTab::Video => json!({"@type": "searchMessagesFilterVideo"}),
            MediaTab::File => json!({"@type": "searchMessagesFilterDocument"}),
            MediaTab::Link => json!({"@type": "searchMessagesFilterUrl"}),
            MediaTab::Music => json!({"@type": "searchMessagesFilterAudio"}),
            MediaTab::Voice => json!({"@type": "searchMessagesFilterVoiceNote"}),
            MediaTab::Gif => json!({"@type": "searchMessagesFilterAnimation"}),
        }
    }
}

/// The retained state of a single tab's search. Every field is owned and preserved across tab
/// switches.
struct TabState {
    /// The exact pinned `SearchMessagesFilter` value this tab pages with; reused verbatim so a page
    /// never drifts to a different filter.
    filter_value: Value,
    messages: Vec<Value>,
    seen: HashSet<(i64, i64)>,
    /// `from_message_id` cursor for the next page; `0` means "start" (or exhausted).
    next_from: i64,
    total: Option<i32>,
    count: Option<i32>,
    exhausted: bool,
    loading: bool,
    active_token: String,
    error: Option<String>,
    /// The epoch under which the latest page request was issued; a reply for a different epoch is
    /// discarded (stale chat/scope).
    epoch: u64,
    deadline: Option<Instant>,
}

impl TabState {
    fn fresh(filter_value: Value) -> Self {
        TabState {
            filter_value,
            messages: Vec::new(),
            seen: HashSet::new(),
            next_from: 0,
            total: None,
            count: None,
            exhausted: false,
            loading: false,
            active_token: String::new(),
            error: None,
            epoch: 0,
            deadline: None,
        }
    }
}

/// A pure state machine driving per-tab `searchChatMessages` into one chat/topic.
pub struct SharedMedia {
    chat_id: i64,
    topic_id: Option<i32>,
    current_tab: MediaTab,
    tabs: HashMap<MediaTab, TabState>,
    epoch: u64,
    counts_pending: Option<String>,
    counts_epoch: u64,
    counts_deadline: Option<Instant>,
    next_token: u64,
    ttl: Duration,
}

impl Default for SharedMedia {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedMedia {
    /// Creates a coordinator with no chat bound (call [`SharedMedia::open`] first).
    #[must_use]
    pub fn new() -> Self {
        SharedMedia {
            chat_id: 0,
            topic_id: None,
            current_tab: MediaTab::PhotoAndVideo,
            tabs: HashMap::new(),
            epoch: 0,
            counts_pending: None,
            counts_epoch: 0,
            counts_deadline: None,
            next_token: 0,
            ttl: SEARCH_TIMEOUT,
        }
    }

    /// Binds a new chat/topic scope, resets every tab and the count fetch, and advances the epoch so
    /// any reply still in flight from the previous scope is discarded.
    pub fn open(&mut self, chat_id: i64, topic_id: Option<i32>) {
        self.chat_id = chat_id;
        self.topic_id = topic_id;
        self.epoch = self.epoch.wrapping_add(1);
        self.current_tab = MediaTab::PhotoAndVideo;
        self.counts_pending = None;
        self.counts_deadline = None;
        self.reset_tabs();
    }

    /// Requests the approximate message counts for every tab in one bulk `getChatMessageCounts`
    /// call (`return_local: false`). Returns the JSON to send, or `None` if a count fetch is already
    /// in flight.
    pub fn request_counts(&mut self, now: Instant) -> Option<String> {
        if self.counts_pending.is_some() {
            return None;
        }
        let extra = self.next_extra();
        let filters: Vec<Value> = MediaTab::ALL.iter().map(|t| t.filter_value()).collect();
        self.counts_pending = Some(extra.clone());
        self.counts_epoch = self.epoch;
        self.counts_deadline = Some(now + self.ttl);
        Some(build_counts_request(
            &extra,
            self.chat_id,
            self.topic_value(),
            &filters,
        ))
    }

    /// Switches the active tab. Results already loaded for other tabs are preserved.
    pub fn select_tab(&mut self, tab: MediaTab) {
        self.current_tab = tab;
    }

    /// Requests the next page for the active tab (starting with the first page from `0`) via
    /// `searchChatMessages` with `from_message_id` paging. Returns the JSON to send, or `None` when
    /// nothing is pageable (already loading, exhausted, or in a stale scope).
    #[cfg(test)]
    pub fn load_more(&mut self, now: Instant) -> Option<String> {
        self.load_more_tab(self.current_tab, now)
    }

    /// Requests the next page for a specific tab.
    pub fn load_more_tab(&mut self, tab: MediaTab, now: Instant) -> Option<String> {
        let (next_from, filter_value) = {
            let state = self.tabs.get(&tab)?;
            if state.loading || state.exhausted {
                return None;
            }
            (state.next_from, state.filter_value.clone())
        };
        let extra = self.next_extra();
        let topic = self.topic_value();
        let chat_id = self.chat_id;
        let epoch = self.epoch;
        let ttl = self.ttl;
        let state = self.tabs.get_mut(&tab)?;
        state.active_token = extra.clone();
        state.loading = true;
        state.error = None;
        state.epoch = epoch;
        state.deadline = Some(now + ttl);
        Some(build_search_request(
            &extra,
            chat_id,
            topic,
            next_from,
            PAGE_LIMIT,
            &filter_value,
        ))
    }

    /// Processes a correlated raw reply. A reply whose token matches the outstanding count fetch is
    /// parsed into per-tab counts; otherwise it must match a live page request of a current-scope
    /// tab. Anything else (wrong token, stale epoch) is dropped.
    pub fn on_reply(&mut self, reply: &Value, now: Instant) {
        let Some(extra) = reply.get("@extra").and_then(Value::as_str) else {
            return;
        };
        if self.counts_pending.as_deref() == Some(extra) {
            if self.counts_epoch != self.epoch {
                self.counts_pending = None;
                self.counts_deadline = None;
                return;
            }
            self.handle_counts(reply, now);
            return;
        }
        if self.topic_id.is_some() {
            // Scope is implicit by token match; nothing further to validate here.
        }
        let Some((tab, state)) = self.tabs.iter_mut().find(|(_, s)| s.active_token == extra) else {
            return;
        };
        let _ = tab;
        if state.epoch != self.epoch {
            return;
        }
        if !state.loading {
            return;
        }
        if state.deadline.is_some_and(|d| d <= now) {
            state.loading = false;
            state.active_token = String::new();
            state.error = Some(TIMEOUT_NOTE.to_string());
            state.deadline = None;
            return;
        }
        match reply.get("@type").and_then(Value::as_str) {
            Some("foundChatMessages") => {
                let messages = reply
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let next_from = reply
                    .get("next_from_message_id")
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 0)
                    .unwrap_or(0);
                let total = reply
                    .get("total_count")
                    .and_then(Value::as_i64)
                    .and_then(|t| i32::try_from(t).ok())
                    .filter(|t| *t >= 0);
                for m in messages {
                    if state.messages.len() >= MAX_PER_TAB {
                        break;
                    }
                    if let Some(key) = message_key(&m)
                        && !state.seen.insert(key)
                    {
                        continue;
                    }
                    state.messages.push(m);
                }
                state.loading = false;
                state.active_token = String::new();
                state.error = None;
                if state.messages.len() >= MAX_PER_TAB || next_from == 0 {
                    state.exhausted = true;
                    state.next_from = 0;
                } else {
                    state.next_from = next_from;
                }
                if let Some(t) = total {
                    state.total = Some(t);
                }
            }
            _ => {
                state.loading = false;
                state.active_token = String::new();
                state.error = Some(FAILED_NOTE.to_string());
            }
        }
    }

    /// Advances the clock: expires any in-flight page or count fetch whose deadline passed (surfacing
    /// a generic note for a tab; clearing the count fetch so it can be retried). Returns no requests.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        if self.counts_pending.is_some() && self.counts_deadline.is_some_and(|d| d <= now) {
            self.counts_pending = None;
            self.counts_deadline = None;
        }
        for state in self.tabs.values_mut() {
            if state.loading && state.deadline.is_some_and(|d| d <= now) {
                state.loading = false;
                state.active_token = String::new();
                state.error = Some(TIMEOUT_NOTE.to_string());
                state.deadline = None;
            }
        }
        Vec::new()
    }

    /// Drops any in-flight requests and resets every tab and the count fetch (auth reset). The epoch
    /// is advanced so a reply that was still in flight is discarded.
    pub fn reset_auth(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.counts_pending = None;
        self.counts_deadline = None;
        self.reset_tabs();
    }

    /// The active tab.
    #[must_use]
    pub fn current_tab(&self) -> MediaTab {
        self.current_tab
    }

    /// The chat id of the open scope.
    #[must_use]
    pub fn chat_id(&self) -> i64 {
        self.chat_id
    }

    /// The forum topic id of the open scope (`None` for the whole chat).
    #[must_use]
    pub fn topic_id(&self) -> Option<i32> {
        self.topic_id
    }

    /// The raw messages for a tab (for the host's own `message_from`).
    #[must_use]
    pub fn tab_messages(&self, tab: MediaTab) -> &[Value] {
        self.tabs
            .get(&tab)
            .map(|s| s.messages.as_slice())
            .unwrap_or(&[])
    }

    /// The approximate server-side total for a tab (from `foundChatMessages.total_count`).
    #[must_use]
    pub fn tab_total(&self, tab: MediaTab) -> Option<i32> {
        self.tabs.get(&tab).and_then(|s| s.total)
    }

    /// The approximate count for a tab (from `getChatMessageCounts`), if fetched.
    #[must_use]
    pub fn tab_count(&self, tab: MediaTab) -> Option<i32> {
        self.tabs.get(&tab).and_then(|s| s.count)
    }

    /// Whether a tab has loaded all results.
    #[must_use]
    pub fn tab_exhausted(&self, tab: MediaTab) -> bool {
        self.tabs.get(&tab).is_some_and(|s| s.exhausted)
    }

    /// Whether a tab currently has a page request in flight.
    #[must_use]
    pub fn tab_loading(&self, tab: MediaTab) -> bool {
        self.tabs.get(&tab).is_some_and(|s| s.loading)
    }

    /// A query-free error note for a tab, if it failed.
    #[must_use]
    pub fn tab_error(&self, tab: MediaTab) -> Option<&str> {
        self.tabs.get(&tab).and_then(|s| s.error.as_deref())
    }

    /// Whether another [`SharedMedia::load_more_tab`] may return more for this tab.
    #[must_use]
    pub fn has_more(&self, tab: MediaTab) -> bool {
        self.tabs
            .get(&tab)
            .is_some_and(|s| !s.loading && !s.exhausted && s.error.is_none() && s.next_from != 0)
    }

    fn reset_tabs(&mut self) {
        self.tabs.clear();
        for tab in MediaTab::ALL {
            let filter_value = tab.filter_value();
            self.tabs.insert(tab, TabState::fresh(filter_value));
        }
    }

    fn next_extra(&mut self) -> String {
        let extra = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        extra
    }

    fn topic_value(&self) -> Value {
        match self.topic_id {
            Some(topic_id) => json!({"@type": "messageTopicForum", "forum_topic_id": topic_id}),
            None => Value::Null,
        }
    }

    fn handle_counts(&mut self, reply: &Value, _now: Instant) {
        self.counts_pending = None;
        self.counts_deadline = None;
        if reply.get("@type").and_then(Value::as_str) != Some("chatMessageCounts") {
            return;
        }
        let Some(counts) = reply.get("counts").and_then(Value::as_array) else {
            return;
        };
        for (i, tab) in MediaTab::ALL.iter().enumerate() {
            let count = counts
                .get(i)
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok());
            if let Some(state) = self.tabs.get_mut(tab) {
                state.count = count;
            }
        }
    }

    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }
}

/// The pinned `searchChatMessages` request body with a blank query (search by filter only).
fn build_search_request(
    extra: &str,
    chat_id: i64,
    topic_value: Value,
    from_message_id: i64,
    limit: i64,
    filter: &Value,
) -> String {
    json!({
        "@type": "searchChatMessages",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": topic_value,
        "query": "",
        "sender_id": null,
        "from_message_id": from_message_id,
        "offset": 0,
        "limit": limit,
        "filter": filter,
    })
    .to_string()
}

/// Build a `searchChatMessages` page for the **export collection** lane. It mirrors the panel's own
/// request exactly (same filter, topic scope, `from_message_id` paging, blank query) but carries a
/// caller-allocated `@extra` token on the export collection prefix, so the reply is never claimed by
/// the panel coordinator. Pure; the host sends the returned JSON as-is.
#[must_use]
pub fn build_export_collect_request(
    extra: &str,
    chat_id: i64,
    topic_id: Option<i32>,
    from_message_id: i64,
    limit: i64,
    filter: &Value,
) -> String {
    let topic_value = match topic_id {
        Some(topic_id) => json!({"@type": "messageTopicForum", "forum_topic_id": topic_id}),
        None => Value::Null,
    };
    build_search_request(extra, chat_id, topic_value, from_message_id, limit, filter)
}

/// Parse a `foundChatMessages` reply belonging to the export collection lane into `(messages,
/// next_from_message_id, total_count)`. Malformed fields degrade safely: a missing/invalid cursor
/// becomes `0` (exhausted), a missing/invalid `total_count` becomes `None`.
#[must_use]
pub fn parse_export_collect_page(v: &Value) -> (Vec<Value>, i64, Option<i32>) {
    let messages = v
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let next_from = v
        .get("next_from_message_id")
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0)
        .unwrap_or(0);
    let total = v
        .get("total_count")
        .and_then(Value::as_i64)
        .and_then(|t| i32::try_from(t).ok())
        .filter(|t| *t >= 0);
    (messages, next_from, total)
}

/// The pinned `getChatMessageCounts` request body (`return_local: false`).
fn build_counts_request(
    extra: &str,
    chat_id: i64,
    topic_value: Value,
    filters: &[Value],
) -> String {
    json!({
        "@type": "getChatMessageCounts",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": topic_value,
        "filters": filters,
        "return_local": false,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: i64, chat_id: i64) -> Value {
        json!({"@type": "message", "id": id, "chat_id": chat_id, "date": 1, "content": {"@type": "messageText"}})
    }

    fn page(extra: &str, messages: Vec<Value>, total: i32, next_from: i64) -> Value {
        json!({
            "@type": "foundChatMessages",
            "@extra": extra,
            "total_count": total,
            "messages": messages,
            "next_from_message_id": next_from,
        })
    }

    fn counts(extra: &str, counts: Vec<i32>) -> Value {
        json!({
            "@type": "chatMessageCounts",
            "@extra": extra,
            "counts": counts,
        })
    }

    #[test]
    fn is_extra_prefix_hex() {
        assert!(is_shared_media_extra("fzhm0"));
        assert!(is_shared_media_extra("fzhm1a2b"));
        assert!(!is_shared_media_extra("fzhm")); // empty suffix
        assert!(!is_shared_media_extra("fzhs0")); // global-search prefix
        assert!(!is_shared_media_extra("fzg0")); // filing prefix
    }

    #[test]
    fn is_export_collect_extra_is_distinct() {
        assert!(is_export_collect_extra("fzmt0"));
        assert!(is_export_collect_extra("fzmt1a2b"));
        assert!(!is_export_collect_extra("fzmt")); // empty suffix
        // Never confused with the panel coordinator or the media-export download lane.
        assert!(!is_export_collect_extra("fzhm0"));
        assert!(!is_export_collect_extra("fzme0"));
        assert!(!is_export_collect_extra("fzmx0"));
    }

    #[test]
    fn export_collect_request_matches_pinned_schema() {
        let req = build_export_collect_request(
            "fzmt7",
            5,
            Some(7),
            42,
            PAGE_LIMIT,
            &MediaTab::PhotoAndVideo.filter_value(),
        );
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "searchChatMessages");
        assert_eq!(v["@extra"], "fzmt7");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 7);
        assert_eq!(v["query"], "");
        assert_eq!(v["sender_id"], Value::Null);
        assert_eq!(v["from_message_id"], 42);
        assert_eq!(v["offset"], 0);
        assert_eq!(v["limit"], PAGE_LIMIT);
        assert_eq!(v["filter"]["@type"], "searchMessagesFilterPhotoAndVideo");
    }

    #[test]
    fn export_collect_request_null_topic_when_none() {
        let req = build_export_collect_request(
            "fzmt8",
            5,
            None,
            0,
            PAGE_LIMIT,
            &MediaTab::File.filter_value(),
        );
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["topic_id"], Value::Null);
        assert_eq!(v["filter"]["@type"], "searchMessagesFilterDocument");
    }

    #[test]
    fn export_collect_page_parses_messages_cursor_and_total() {
        let reply = json!({
            "@type": "foundChatMessages",
            "@extra": "fzmt9",
            "total_count": 250,
            "messages": [msg(1, 5), msg(2, 5)],
            "next_from_message_id": 3,
        });
        let (messages, next_from, total) = parse_export_collect_page(&reply);
        assert_eq!(messages.len(), 2);
        assert_eq!(next_from, 3);
        assert_eq!(total, Some(250));
    }

    #[test]
    fn export_collect_page_degrades_safely() {
        let reply = json!({
            "@type": "foundChatMessages",
            "@extra": "fzmt9",
            "messages": [],
            "next_from_message_id": -5,
        });
        let (messages, next_from, total) = parse_export_collect_page(&reply);
        assert!(messages.is_empty());
        assert_eq!(next_from, 0);
        assert_eq!(total, None);
    }

    #[test]
    fn tab_filter_value_is_exposed_and_unique() {
        assert_eq!(
            MediaTab::PhotoAndVideo.filter_value()["@type"],
            "searchMessagesFilterPhotoAndVideo"
        );
        assert_eq!(
            MediaTab::Link.filter_value()["@type"],
            "searchMessagesFilterUrl"
        );
    }

    #[test]
    fn request_shapes_match_pinned_schema() {
        let mut sm = SharedMedia::new();
        sm.open(5, Some(7));
        let counts_req = sm.request_counts(Instant::now()).expect("counts request");
        let cv: Value = serde_json::from_str(&counts_req).unwrap();
        assert_eq!(cv["@type"], "getChatMessageCounts");
        assert_eq!(cv["chat_id"], 5);
        assert_eq!(cv["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(cv["topic_id"]["forum_topic_id"], 7);
        assert_eq!(cv["return_local"], false);
        let filters = cv["filters"].as_array().unwrap();
        assert_eq!(filters.len(), MediaTab::ALL.len());
        assert_eq!(filters[0]["@type"], "searchMessagesFilterPhotoAndVideo");
        assert_eq!(filters[1]["@type"], "searchMessagesFilterVideo");
        assert_eq!(filters[5]["@type"], "searchMessagesFilterVoiceNote");
        assert_eq!(filters[6]["@type"], "searchMessagesFilterAnimation");

        let load = sm.load_more(Instant::now()).expect("load request");
        let lv: Value = serde_json::from_str(&load).unwrap();
        assert_eq!(lv["@type"], "searchChatMessages");
        assert_eq!(lv["chat_id"], 5);
        assert_eq!(lv["topic_id"]["forum_topic_id"], 7);
        assert_eq!(lv["query"], "");
        assert_eq!(lv["sender_id"], Value::Null);
        assert_eq!(lv["from_message_id"], 0);
        assert_eq!(lv["offset"], 0);
        assert_eq!(lv["limit"], PAGE_LIMIT);
        assert_eq!(lv["filter"]["@type"], "searchMessagesFilterPhotoAndVideo");
        assert_eq!(sm.chat_id(), 5);
        assert_eq!(sm.topic_id(), Some(7));
        assert_eq!(sm.current_tab(), MediaTab::PhotoAndVideo);
    }

    #[test]
    fn open_without_topic_uses_null_topic_id() {
        let mut sm = SharedMedia::new();
        sm.open(9, None);
        let req = sm.load_more(Instant::now()).expect("load");
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["topic_id"], Value::Null);
        assert_eq!(sm.topic_id(), None);
    }

    #[test]
    fn counts_parse_into_per_tab_values() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        let counts_req = sm.request_counts(now).expect("counts");
        // While a count fetch is pending, a second request returns None.
        assert!(sm.request_counts(now).is_none());
        let extra = serde_json::from_str::<Value>(&counts_req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        // Counts are in MediaTab::ALL order.
        let vals = [12, 3, 7, 0, 45, 2, 999];
        let vals: Vec<i32> = vals.to_vec();
        sm.on_reply(&counts(&extra, vals), now);
        assert_eq!(sm.tab_count(MediaTab::PhotoAndVideo), Some(12));
        assert_eq!(sm.tab_count(MediaTab::Video), Some(3));
        assert_eq!(sm.tab_count(MediaTab::File), Some(7));
        assert_eq!(sm.tab_count(MediaTab::Link), Some(0));
        assert_eq!(sm.tab_count(MediaTab::Music), Some(45));
        assert_eq!(sm.tab_count(MediaTab::Voice), Some(2));
        assert_eq!(sm.tab_count(MediaTab::Gif), Some(999));
    }

    #[test]
    fn tab_switching_preserves_per_tab_results() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        // Load photos.
        let req = sm
            .load_more_tab(MediaTab::PhotoAndVideo, Instant::now())
            .expect("photos page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        sm.on_reply(&page(&extra, vec![msg(1, 5), msg(2, 5)], 10, 2), now);
        // Switch to files and load.
        sm.select_tab(MediaTab::File);
        let req = sm
            .load_more_tab(MediaTab::File, Instant::now())
            .expect("files page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        sm.on_reply(&page(&extra, vec![msg(3, 5)], 4, 3), now);
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 2);
        assert_eq!(sm.tab_messages(MediaTab::File).len(), 1);
        // Switching back preserves the photo results.
        sm.select_tab(MediaTab::PhotoAndVideo);
        assert_eq!(sm.current_tab(), MediaTab::PhotoAndVideo);
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 2);
        assert_eq!(
            sm.tab_count(MediaTab::File),
            None,
            "counts not fetched here"
        );
    }

    #[test]
    fn paging_uses_from_message_id_and_exhausts() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        let req = sm.load_more(Instant::now()).expect("first page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        sm.on_reply(&page(&extra, vec![msg(1, 5), msg(2, 5)], 10, 2), now);
        assert_eq!(sm.tab_total(MediaTab::PhotoAndVideo), Some(10));
        let more = sm.load_more(Instant::now()).expect("more");
        let v: Value = serde_json::from_str(&more).unwrap();
        assert_eq!(v["from_message_id"], 2, "next page resumes from the cursor");
        let extra2 = v["@extra"].as_str().unwrap().to_string();
        assert_ne!(extra, extra2);
        // Exhaustion: cursor 0 ends the tab.
        sm.on_reply(&page(&extra2, vec![msg(3, 5)], 10, 0), now);
        assert!(sm.tab_exhausted(MediaTab::PhotoAndVideo));
        assert!(!sm.has_more(MediaTab::PhotoAndVideo));
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 3);
        // Nothing more to page.
        assert!(sm.load_more(Instant::now()).is_none());
    }

    #[test]
    fn per_tab_cap_bounds_messages() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        let mut cursor = 0i64;
        loop {
            let req = sm.load_more(Instant::now()).expect("page");
            let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
                .as_str()
                .unwrap()
                .to_string();
            let messages: Vec<Value> = (0..PAGE_LIMIT).map(|k| msg(cursor + k + 1, 5)).collect();
            cursor += PAGE_LIMIT;
            let next = if cursor < MAX_PER_TAB as i64 + PAGE_LIMIT {
                cursor
            } else {
                0
            };
            sm.on_reply(&page(&extra, messages, 5000, next), now);
            if sm.tab_exhausted(MediaTab::PhotoAndVideo)
                || sm.tab_messages(MediaTab::PhotoAndVideo).len() >= MAX_PER_TAB
            {
                break;
            }
        }
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), MAX_PER_TAB);
        assert!(sm.tab_exhausted(MediaTab::PhotoAndVideo));
    }

    #[test]
    fn wrong_extra_and_stale_epoch_are_ignored() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        let req = sm.load_more(Instant::now()).expect("page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        // Wrong token: ignored, the tab keeps waiting for its own page.
        sm.on_reply(&page("fzhm999", vec![msg(1, 5)], 1, 1), now);
        assert!(sm.tab_messages(MediaTab::PhotoAndVideo).is_empty());
        assert!(sm.tab_loading(MediaTab::PhotoAndVideo));
        // Correct token: the page is applied.
        sm.on_reply(&page(&extra, vec![msg(1, 5)], 1, 1), now);
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 1);
        assert!(!sm.tab_loading(MediaTab::PhotoAndVideo));
        // A stale-chat reply (from a previous open, same token) is dropped.
        sm.open(6, None);
        sm.on_reply(&page(&extra, vec![msg(99, 6)], 99, 99), now);
        assert_eq!(
            sm.tab_messages(MediaTab::PhotoAndVideo).len(),
            0,
            "stale-chat reply discarded"
        );
    }

    #[test]
    fn timeout_surfaces_tab_error_and_retry_allowed() {
        let now = Instant::now();
        let mut sm = SharedMedia::new().with_ttl(Duration::from_secs(1));
        sm.open(5, None);
        let req = sm.load_more(Instant::now()).expect("page");
        let _ = req;
        let late = now + Duration::from_secs(2);
        sm.tick(late);
        assert!(!sm.tab_loading(MediaTab::PhotoAndVideo));
        assert!(sm.tab_error(MediaTab::PhotoAndVideo).is_some());
        // Retry allowed: load a fresh page.
        let req = sm.load_more(late).expect("retry page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        sm.on_reply(
            &page(&extra, vec![msg(1, 5)], 1, 0),
            late + Duration::from_millis(1),
        );
        assert!(sm.tab_error(MediaTab::PhotoAndVideo).is_none());
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 1);
        assert!(sm.tab_exhausted(MediaTab::PhotoAndVideo));
    }

    #[test]
    fn reset_auth_clears_tabs_and_counts() {
        let now = Instant::now();
        let mut sm = SharedMedia::new();
        sm.open(5, None);
        let req = sm.load_more(Instant::now()).expect("page");
        let extra = serde_json::from_str::<Value>(&req).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        sm.on_reply(&page(&extra, vec![msg(1, 5)], 1, 0), now);
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 1);
        let _ = sm.request_counts(now).expect("counts");
        sm.reset_auth();
        assert_eq!(sm.tab_messages(MediaTab::PhotoAndVideo).len(), 0);
        assert!(sm.tab_count(MediaTab::PhotoAndVideo).is_none());
        assert!(!sm.tab_exhausted(MediaTab::PhotoAndVideo));
        // A stale reply after reset is dropped.
        sm.on_reply(&page(&extra, vec![msg(5, 5)], 1, 5), now);
        assert!(sm.tab_messages(MediaTab::PhotoAndVideo).is_empty());
    }

    #[test]
    fn labels_are_query_free() {
        assert_eq!(MediaTab::PhotoAndVideo.label(), "Photos & videos");
        assert_eq!(MediaTab::Video.label(), "Videos");
        assert_eq!(MediaTab::File.label(), "Files");
        assert_eq!(MediaTab::Link.label(), "Links");
        assert_eq!(MediaTab::Music.label(), "Music");
        assert_eq!(MediaTab::Voice.label(), "Voice");
        assert_eq!(MediaTab::Gif.label(), "GIFs");
        assert_eq!(MediaTab::ALL.len(), 7);
    }
}
