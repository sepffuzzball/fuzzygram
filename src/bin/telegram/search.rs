//! In-conversation message search over `searchChatMessages`.
//!
//! The coordinator owns a single bounded in-chat search: it builds the correlated
//! `searchChatMessages` request, validates every result against the exact pinned
//! `FoundChatMessages` schema (int53 chat/message ids), and ignores stale/foreign
//! replies. It never marks results read and never issues a request unless the caller
//! explicitly submits (there is no implicit network traffic).
//!
//! Searches may be constrained by a [`MessageFilter`]. Each filter maps to the exact
//! pinned `SearchMessagesFilter` object only where the schema supports an exact match
//! (`All` -> `null`, photos/videos -> `searchMessagesFilterPhotoAndVideo`, files ->
//! `searchMessagesFilterDocument`, links -> `searchMessagesFilterUrl`). The one
//! composite filter — voice and audio — has no single schema type, so it is expressed
//! as two correlated sub-requests (`searchMessagesFilterVoiceNote` +
//! `searchMessagesFilterAudio`) that are merged and de-duplicated into one result set.
//!
//! A blank query is only accepted for the media filters (where it means "all of that
//! kind"); for the `All`/text filter a blank query cancels, preserving the established
//! "no implicit network traffic" rule.
//!
//! The caller owns the session/UI and is responsible for cancelling on chat switch or
//! auth loss; this coordinator exposes `cancel`/`expire` for exactly that. It exposes
//! only generic outcomes — no raw TDLib error text leaks to the user.

use std::collections::HashSet;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::model::{
    ContentKind, Message, SearchPage, SearchReply, unread_reaction_state_from,
};
use crate::telegram::rich;

/// Monotonic `@extra` prefix dedicated to this coordinator, distinct from the
/// session's `fz{n}` tokens and the `fzg`/`fzr` filing/resend prefixes.
const EXTRA_PREFIX: &str = "fzq";

/// Max messages requested per search page.
const SEARCH_LIMIT: i64 = 30;
const MAX_SEARCH_RESULTS: usize = 300;

/// Bound on how long a search may remain in flight before it is surfaced as timed out.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Generic timeout note (never leaks raw TDLib text).
const SEARCH_TIMEOUT_NOTE: &str = "Search timed out — try again.";

/// Generic failure note for a page-less (error/malformed) reply (never leaks TDLib text).
const SEARCH_FAILED_NOTE: &str = "Search failed.";

/// Process-global counter so a search token is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn alloc_token() -> Option<u64> {
    crate::telegram::atomic_token::alloc_next(&NEXT_TOKEN)
}

/// Whether an `@extra` was allocated by this search coordinator.
#[must_use]
pub fn is_search_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|byte| byte.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// Largest safe integer exactly representable as a double; TDLib `int53`.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

/// Strict numeric `int53`: JSON number only, within the safe-integer range.
fn int53_at(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// Text or a safe content-kind label; never raw TDLib internals beyond the `@type`.
fn content_text(content: &Value) -> (String, ContentKind) {
    match type_str(content) {
        Some("messageText") => {
            let text = content
                .get("text")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (text, ContentKind::Text)
        }
        Some("messageRichMessage") => {
            let text = content
                .get("message")
                .and_then(rich::RichDocument::parse_rich_message)
                .map(|doc| doc.plain_text())
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| "Rich message preview unavailable".to_owned());
            (text, ContentKind::Text)
        }
        Some("messageSticker") => ("Sticker".into(), ContentKind::NonText),
        Some("messageAnimation") => ("GIF".into(), ContentKind::NonText),
        Some("messagePhoto") => ("Photo".into(), ContentKind::NonText),
        Some("messageVideo") => ("Video".into(), ContentKind::NonText),
        _ => ("Unsupported message".into(), ContentKind::NonText),
    }
}

/// Parse one search-result `message`, dropping any whose chat/message id is not a valid
/// in-range numeric int53 (fail closed on malformed ids).
fn search_message(v: &Value) -> Option<Message> {
    let chat_id = int53_at(v, "chat_id")?;
    let id = int53_at(v, "id").filter(|id| *id > 0)?;
    let is_outgoing = v
        .get("is_outgoing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (mut text, content_kind) = v
        .get("content")
        .map(content_text)
        .unwrap_or_else(|| (String::new(), ContentKind::NonText));
    // Calls and stories cannot be described by `content_text` alone (they need the
    // message-level `is_outgoing` / `via_mention`); use the shared readable label so
    // search results never show a raw `@type`.
    if let Some(content) = v.get("content")
        && let Some(special) = crate::telegram::parse::content_friendly_label(content, is_outgoing)
    {
        text = special;
    }
    Some(Message {
        id,
        chat_id,
        is_outgoing,
        date: v.get("date").and_then(Value::as_i64).unwrap_or(0),
        text,
        plain_text: false,
        reply_to: None,
        sender: None,
        sender_chat: None,
        content_kind,
        media: None,
        document: None,
        media_album_id: 0,
        content_file_id: None,
        media_gate: Default::default(),
        reactions: None,
        unread_reaction_state: unread_reaction_state_from(v),
        poll: None,
        custom_emoji: Vec::new(),
        service_notice: None,
        topic_id: None,
        entities: Vec::new(),
        edit_date: 0,
        forward_origin: None,
        views: None,
        forwards: None,
        reply_count: None,
        author_signature: String::new(),
        via_bot_user_id: 0,
        story: None,
        speech: None,
    })
}

/// Parse a correlated `searchChatMessages` reply into a typed [`SearchReply`]. A
/// `foundChatMessages` page is parsed with strict int53 validation; anything else
/// (notably an `error`) yields a page-less reply so the coordinator surfaces a generic
/// error.
pub fn parse_search_reply(v: &Value) -> Option<SearchReply> {
    let extra = v.get("@extra").and_then(Value::as_str)?.to_string();
    let page = (|| {
        if type_str(v) != Some("foundChatMessages") {
            return None;
        }
        let messages = v
            .get("messages")
            .and_then(Value::as_array)?
            .iter()
            .take(SEARCH_LIMIT as usize)
            .filter_map(search_message)
            .collect();
        let next_from = int53_at(v, "next_from_message_id").filter(|id| *id >= 0)?;
        let total = v
            .get("total_count")
            .and_then(Value::as_i64)
            .and_then(|t| i32::try_from(t).ok())
            .filter(|t| *t >= 0);
        Some(SearchPage {
            messages,
            next_from,
            total,
        })
    })();
    Some(SearchReply { extra, page })
}

/// Builds the `searchChatMessages` JSON request for a page, carrying the exact pinned
/// `filter` object (or `null` for all messages).
fn build_request(
    extra: &str,
    chat_id: i64,
    query: &str,
    from_message_id: i64,
    limit: i64,
    filter: &Value,
) -> String {
    json!({
        "@type": "searchChatMessages",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": null,
        "query": query,
        "sender_id": null,
        "from_message_id": from_message_id,
        "offset": 0,
        "limit": limit,
        "filter": filter,
    })
    .to_string()
}

/// A typed restriction on an in-chat message search.
///
/// Each variant maps to the exact pinned `SearchMessagesFilter` object wherever the
/// schema supports an exact match; the composite [`MessageFilter::VoiceAndAudio`]
/// variant maps to two objects (voice note + audio) and therefore drives two
/// correlated sub-requests that are merged into one result set. `All` serializes as
/// `null` (the pinned schema's "search for all messages" path).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageFilter {
    /// No type restriction: searches content by query. A blank query cancels.
    #[default]
    All,
    /// Photos and videos (`searchMessagesFilterPhotoAndVideo`).
    PhotoAndVideo,
    /// Documents / files (`searchMessagesFilterDocument`).
    Documents,
    /// Messages containing URLs (`searchMessagesFilterUrl`).
    Links,
    /// Voice notes and audio (`searchMessagesFilterVoiceNote` + `searchMessagesFilterAudio`).
    VoiceAndAudio,
}

impl MessageFilter {
    /// The exact concrete `SearchMessagesFilter` JSON value(s) this filter maps to,
    /// in request order. `All` maps to `[null]`; `VoiceAndAudio` maps to two objects.
    fn to_filter_values(self) -> Vec<Value> {
        match self {
            MessageFilter::All => vec![Value::Null],
            MessageFilter::PhotoAndVideo => {
                vec![json!({"@type": "searchMessagesFilterPhotoAndVideo"})]
            }
            MessageFilter::Documents => vec![json!({"@type": "searchMessagesFilterDocument"})],
            MessageFilter::Links => vec![json!({"@type": "searchMessagesFilterUrl"})],
            MessageFilter::VoiceAndAudio => vec![
                json!({"@type": "searchMessagesFilterVoiceNote"}),
                json!({"@type": "searchMessagesFilterAudio"}),
            ],
        }
    }

    /// Whether a blank query is meaningful for this filter. Media filters search purely
    /// by content kind and so a blank query is valid ("all photos", "all voice notes");
    /// the `All`/text filter requires a non-blank query and otherwise cancels.
    fn allows_blank_query(self) -> bool {
        !matches!(self, MessageFilter::All)
    }

    /// A short, human-readable label for UI (never an internal id).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            MessageFilter::All => "All",
            MessageFilter::PhotoAndVideo => "Photos & videos",
            MessageFilter::Documents => "Files",
            MessageFilter::Links => "Links",
            MessageFilter::VoiceAndAudio => "Voice & audio",
        }
    }
}

/// A single correlated sub-request belonging to an active search. A search may hold
/// several sub-requests (one per concrete filter object) — for example two for a voice
/// + audio search — each with its own exact `@extra`, deadline, cursor and error.
struct SubRequest {
    extra: String,
    /// The exact `SearchMessagesFilter` value this sub-request was built with; reused
    /// verbatim when paging so a later page never drifts to a different filter.
    filter_value: Value,
    loading: bool,
    total: Option<i32>,
    next_from: i64,
    requested_from: i64,
    error: Option<String>,
    deadline: Instant,
}

/// One active, bounded in-chat search. Results are merged and de-duplicated across all
/// sub-requests, and every accepted hit is validated to the same chat id.
struct Active {
    chat_id: i64,
    query: String,
    filter: MessageFilter,
    subs: Vec<SubRequest>,
    results: Vec<Message>,
}

/// A pure state machine driving one in-chat `searchChatMessages` at a time.
pub struct SearchCoordinator {
    active: Option<Active>,
    ttl: Duration,
    limit: i64,
}

impl SearchCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            ttl: SEARCH_TIMEOUT,
            limit: SEARCH_LIMIT,
        }
    }

    /// Starts an unfiltered (`All`) text search for `query` in `chat_id`, replacing any
    /// previous one. Returns the JSON to send now, or `None` when the query is empty
    /// (which also cancels). A media-filtered search should use
    /// [`SearchCoordinator::begin_filtered`].
    #[cfg(test)]
    pub fn begin(&mut self, chat_id: i64, query: &str, now: Instant) -> Option<String> {
        self.begin_filtered(chat_id, query, MessageFilter::All, now)
            .into_iter()
            .next()
    }

    /// Starts a filtered search. Returns the JSON request(s) to send now — one per
    /// concrete filter object, so a [`MessageFilter::VoiceAndAudio`] search returns two
    /// requests that must both be sent. A blank query is permitted only when
    /// [`MessageFilter::allows_blank_query`] is true (media filters); otherwise it
    /// cancels any active search and returns an empty vec, so there is no implicit
    /// network traffic.
    pub fn begin_filtered(
        &mut self,
        chat_id: i64,
        query: &str,
        filter: MessageFilter,
        now: Instant,
    ) -> Vec<String> {
        let query = query.trim().to_string();
        if query.is_empty() && !filter.allows_blank_query() {
            self.active = None;
            return Vec::new();
        }
        let filters = filter.to_filter_values();
        let mut subs = Vec::with_capacity(filters.len());
        let mut reqs = Vec::with_capacity(filters.len());
        for f in &filters {
            let Some(token) = alloc_token() else {
                self.active = None;
                return Vec::new();
            };
            let extra = format!("{EXTRA_PREFIX}{token}");
            reqs.push(build_request(&extra, chat_id, &query, 0, self.limit, f));
            subs.push(SubRequest {
                extra,
                filter_value: f.clone(),
                loading: true,
                total: None,
                next_from: 0,
                requested_from: 0,
                error: None,
                deadline: now + self.ttl,
            });
        }
        self.active = Some(Active {
            chat_id,
            query,
            filter,
            subs,
            results: Vec::new(),
        });
        reqs
    }

    /// Requests the next (older) page of the first still-pageable sub-request, using its
    /// retained cursor. Returns the JSON to send, or `None` when nothing is pageable (or
    /// a page is already in flight). For a multi-sub-request search use
    /// [`SearchCoordinator::more_all`] to page every sub-request in one call.
    #[cfg(test)]
    pub fn more(&mut self, now: Instant) -> Option<String> {
        self.more_all(now).into_iter().next()
    }

    /// Requests the next (older) page for **every** sub-request that can still page. Each
    /// returned JSON reuses that sub-request's exact filter object and an exact cursor,
    /// so a later page can never drift to a different filter or chat. Returns one JSON
    /// per pageable sub-request; the caller must send each one.
    pub fn more_all(&mut self, now: Instant) -> Vec<String> {
        let Some(active) = &mut self.active else {
            return Vec::new();
        };
        let mut reqs = Vec::new();
        for sub in &mut active.subs {
            if sub.loading || sub.error.is_some() || sub.next_from == 0 {
                continue;
            }
            let Some(token) = alloc_token() else {
                break;
            };
            let extra = format!("{EXTRA_PREFIX}{token}");
            let from = sub.next_from;
            reqs.push(build_request(
                &extra,
                active.chat_id,
                &active.query,
                from,
                self.limit,
                &sub.filter_value,
            ));
            sub.extra = extra;
            sub.requested_from = from;
            sub.loading = true;
            sub.deadline = now + self.ttl;
        }
        reqs
    }

    /// Processes a correlated reply. Only the exact pending token of a live sub-request
    /// is accepted; anything else is ignored (stale/replayed). A page is validated
    /// (chat id match) and merged into the shared result set, de-duplicated by message
    /// id. A page-less reply surfaces a generic error for that sub-request. A reply that
    /// arrives after its deadline is treated as a timeout, exactly as before.
    pub fn handle(&mut self, reply: &SearchReply, now: Instant) {
        let Some(active) = &mut self.active else {
            return;
        };
        // Correlate by the exact `@extra`; only a live sub-request owns it.
        let Some(idx) = active.subs.iter().position(|s| s.extra == reply.extra) else {
            return;
        };
        let chat_id = active.chat_id;
        let sub = &mut active.subs[idx];
        if !sub.loading {
            return;
        }
        if sub.deadline <= now {
            sub.error = Some(SEARCH_TIMEOUT_NOTE.to_string());
            sub.loading = false;
            return;
        }
        match &reply.page {
            None => {
                sub.error = Some(SEARCH_FAILED_NOTE.to_string());
                sub.loading = false;
            }
            Some(page) => {
                let mut seen: HashSet<i64> = active.results.iter().map(|m| m.id).collect();
                for m in &page.messages {
                    if active.results.len() >= MAX_SEARCH_RESULTS {
                        break;
                    }
                    if m.chat_id != chat_id {
                        continue;
                    }
                    if seen.insert(m.id) {
                        active.results.push(m.clone());
                    }
                }
                active
                    .results
                    .sort_unstable_by_key(|m| std::cmp::Reverse(m.id));
                sub.total = page.total;
                sub.next_from = if active.results.len() >= MAX_SEARCH_RESULTS
                    || (sub.requested_from != 0 && page.next_from >= sub.requested_from)
                {
                    0
                } else {
                    page.next_from
                };
                sub.error = None;
                sub.loading = false;
            }
        }
    }

    /// Drops the active search entirely.
    pub fn cancel(&mut self) {
        self.active = None;
    }

    /// Expires any still-loading sub-request whose deadline passed, surfacing a generic
    /// note. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        let mut expired = false;
        for sub in &mut active.subs {
            if sub.loading && sub.deadline <= now {
                sub.error = Some(SEARCH_TIMEOUT_NOTE.to_string());
                sub.loading = false;
                expired = true;
            }
        }
        expired
    }

    /// The earliest live deadline among loading sub-requests, if any, for scheduling a
    /// repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active.as_ref().and_then(|a| {
            a.subs
                .iter()
                .filter(|s| s.loading)
                .map(|s| s.deadline)
                .min()
        })
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn query(&self) -> &str {
        self.active.as_ref().map(|a| a.query.as_str()).unwrap_or("")
    }

    /// The active filter, if a search is active.
    #[must_use]
    pub fn filter(&self) -> Option<MessageFilter> {
        self.active.as_ref().map(|a| a.filter)
    }

    #[must_use]
    pub fn chat_id(&self) -> Option<i64> {
        self.active.as_ref().map(|a| a.chat_id)
    }

    #[must_use]
    pub fn results(&self) -> &[Message] {
        self.active
            .as_ref()
            .map(|a| a.results.as_slice())
            .unwrap_or(&[])
    }

    /// Approximate total across all settled sub-requests (summed), or `None` when none
    /// has settled yet. For a single-filter search this is that filter's total, matching
    /// the prior behavior.
    #[must_use]
    pub fn total(&self) -> Option<i32> {
        let a = self.active.as_ref()?;
        let mut sum: i64 = 0;
        let mut any = false;
        for sub in &a.subs {
            if let Some(t) = sub.total {
                sum += i64::from(t);
                any = true;
            }
        }
        if any {
            Some(sum.min(i64::from(i32::MAX)) as i32)
        } else {
            None
        }
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.active
            .as_ref()
            .and_then(|a| a.subs.iter().find_map(|s| s.error.as_deref()))
    }

    #[must_use]
    pub fn loading(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.subs.iter().any(|s| s.loading))
    }

    #[must_use]
    pub fn has_more(&self) -> bool {
        self.active.as_ref().is_some_and(|a| {
            a.subs
                .iter()
                .any(|s| s.next_from != 0 && !s.loading && s.error.is_none())
        })
    }
}

impl Default for SearchCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::UnreadReactionState;
    use serde_json::json;

    #[test]
    fn is_search_extra_prefix() {
        assert!(is_search_extra("fzq0"));
        assert!(is_search_extra("fzq123"));
        assert!(!is_search_extra("fzg0"));
        assert!(!is_search_extra("fzr0"));
        assert!(!is_search_extra("fz0"));
    }

    #[test]
    fn parse_found_page_with_int53_validation() {
        let v = json!({
            "@type": "foundChatMessages",
            "@extra": "fzq1",
            "total_count": 3,
            "next_from_message_id": 105,
            "messages": [
                {"@type":"message","id":100,"chat_id":5,"date":1,"is_outgoing":false,
                 "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi","entities":[]}}},
                {"@type":"message","id":101,"chat_id":5,"date":2,"is_outgoing":true,
                 "content":{"@type":"messageAnimation"}},
                // Out-of-range chat id is dropped (fail closed).
                {"@type":"message","id":102,"chat_id":9007199254740992i64,"date":3,"is_outgoing":false,
                 "content":{"@type":"messageText","text":{"@type":"formattedText","text":"x","entities":[]}}},
                // String id (not int53 number) is dropped.
                {"@type":"message","id":"103","chat_id":5,"date":4,"is_outgoing":false,
                 "content":{"@type":"messageText","text":{"@type":"formattedText","text":"y","entities":[]}}}
            ]
        });
        let reply = parse_search_reply(&v).expect("parses");
        assert_eq!(reply.extra, "fzq1");
        let page = reply.page.expect("a page");
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].text, "hi");
        assert_eq!(page.messages[1].content_kind, ContentKind::NonText);
        assert_eq!(page.next_from, 105);
        assert_eq!(page.total, Some(3));
    }

    #[test]
    fn parse_error_yields_page_less_reply() {
        let v = json!({"@type":"error","@extra":"fzq2","code":400,"message":"Search failed"});
        let reply = parse_search_reply(&v).expect("parses");
        assert_eq!(reply.extra, "fzq2");
        assert!(reply.page.is_none());
    }

    #[test]
    fn begin_builds_request_and_cancels_empty_query() {
        let mut s = SearchCoordinator::new();
        let json = s.begin(5, "  matches  ", Instant::now()).expect("request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "searchChatMessages");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["query"], "matches");
        assert_eq!(v["topic_id"], Value::Null);
        assert_eq!(v["sender_id"], Value::Null);
        assert_eq!(v["filter"], Value::Null);
        assert!(s.is_active());
        assert_eq!(s.query(), "matches");

        // An empty/whitespace query cancels and sends nothing.
        assert!(s.begin(5, "   ", Instant::now()).is_none());
        assert!(!s.is_active());
    }

    #[test]
    fn begin_all_only_accepts_non_blank_query() {
        let mut s = SearchCoordinator::new();
        // A blank query on the text/filter path cancels and sends nothing.
        assert!(
            s.begin_filtered(5, "  ", MessageFilter::All, Instant::now())
                .is_empty()
        );
        assert!(!s.is_active());
    }

    // ------------------------------------------------------------ message filters

    #[test]
    fn message_filter_maps_to_exact_pinned_types() {
        // Media filters map to the exact `SearchMessagesFilter` objects.
        let v: Value = serde_json::from_str(&format!(
            "{}",
            MessageFilter::PhotoAndVideo.to_filter_values()[0]
        ))
        .unwrap();
        assert_eq!(v["@type"], "searchMessagesFilterPhotoAndVideo");
        let v: Value = serde_json::from_str(&format!(
            "{}",
            MessageFilter::Documents.to_filter_values()[0]
        ))
        .unwrap();
        assert_eq!(v["@type"], "searchMessagesFilterDocument");
        let v: Value =
            serde_json::from_str(&format!("{}", MessageFilter::Links.to_filter_values()[0]))
                .unwrap();
        assert_eq!(v["@type"], "searchMessagesFilterUrl");
        // All maps to `null` (search for all messages).
        assert_eq!(MessageFilter::All.to_filter_values()[0], Value::Null);
    }

    #[test]
    fn voice_and_audio_is_two_distinct_sub_filters() {
        let vals = MessageFilter::VoiceAndAudio.to_filter_values();
        assert_eq!(vals.len(), 2);
        assert_eq!(vals[0]["@type"], "searchMessagesFilterVoiceNote");
        assert_eq!(vals[1]["@type"], "searchMessagesFilterAudio");
        // A blank query is allowed for media filters, so this is a valid search.
        assert!(MessageFilter::VoiceAndAudio.allows_blank_query());
        assert!(!MessageFilter::All.allows_blank_query());
    }

    #[test]
    fn blank_query_proceeds_for_media_filter_and_emits_exact_filter() {
        let mut s = SearchCoordinator::new();
        let reqs = s.begin_filtered(5, "   ", MessageFilter::PhotoAndVideo, Instant::now());
        assert_eq!(reqs.len(), 1, "media filter accepts a blank query");
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(v["query"], "");
        assert_eq!(v["filter"]["@type"], "searchMessagesFilterPhotoAndVideo");
    }

    #[test]
    fn begin_filtered_emits_one_request_per_sub_filter() {
        let mut s = SearchCoordinator::new();
        let reqs = s.begin_filtered(5, "duck", MessageFilter::VoiceAndAudio, Instant::now());
        assert_eq!(reqs.len(), 2);
        let v0: Value = serde_json::from_str(&reqs[0]).unwrap();
        let v1: Value = serde_json::from_str(&reqs[1]).unwrap();
        assert_eq!(v0["@type"], "searchChatMessages");
        assert_eq!(v1["@type"], "searchChatMessages");
        assert_ne!(
            v0["@extra"], v1["@extra"],
            "each sub-request is exactly correlated"
        );
        assert_eq!(v0["filter"]["@type"], "searchMessagesFilterVoiceNote");
        assert_eq!(v1["filter"]["@type"], "searchMessagesFilterAudio");
        assert_eq!(v0["query"], "duck");
        assert_eq!(v1["query"], "duck");
        assert!(s.is_active());
        assert!(s.loading());
    }

    fn filtered_reply(
        extra: &str,
        chat_id: i64,
        total: i32,
        next_from: i64,
        texts: &[&str],
    ) -> SearchReply {
        let messages = texts
            .iter()
            .enumerate()
            .map(|(i, t)| Message {
                id: (i as i64) + 1,
                chat_id,
                is_outgoing: false,
                date: (i as i64) + 1,
                text: (*t).into(),
                plain_text: false,
                reply_to: None,
                sender: None,
                sender_chat: None,
                content_kind: ContentKind::Text,
                media: None,
                document: None,
                media_album_id: 0,
                content_file_id: None,
                media_gate: Default::default(),
                reactions: None,
                unread_reaction_state: UnreadReactionState::Unknown,
                poll: None,
                custom_emoji: Vec::new(),
                service_notice: None,
                topic_id: None,
                entities: Vec::new(),
                edit_date: 0,
                forward_origin: None,
                views: None,
                forwards: None,
                reply_count: None,
                author_signature: String::new(),
                via_bot_user_id: 0,
                story: None,
                speech: None,
            })
            .collect();
        SearchReply {
            extra: extra.to_string(),
            page: Some(SearchPage {
                messages,
                next_from,
                total: Some(total),
            }),
        }
    }

    #[test]
    fn voice_and_audio_merges_and_dedupes_into_one_result_set() {
        let mut s = SearchCoordinator::new();
        let reqs = s.begin_filtered(5, "", MessageFilter::VoiceAndAudio, Instant::now());
        let v0: Value = serde_json::from_str(&reqs[0]).unwrap();
        let v1: Value = serde_json::from_str(&reqs[1]).unwrap();
        let voice_extra = v0["@extra"].as_str().unwrap();
        let audio_extra = v1["@extra"].as_str().unwrap();

        // Voice returns [1] and audio returns [1,2]; the duplicate id 1 is shown once.
        s.handle(
            &filtered_reply(voice_extra, 5, 3, 0, &["one", "two"]),
            Instant::now(),
        );
        s.handle(
            &filtered_reply(audio_extra, 5, 3, 0, &["one", "two", "three"]),
            Instant::now(),
        );
        assert!(!s.loading());
        assert_eq!(s.results().len(), 3);
        assert_eq!(s.results()[0].text, "three");
        assert_eq!(s.results()[1].text, "two");
        assert_eq!(s.results()[2].text, "one");
        assert_eq!(s.total(), Some(6), "totals are summed approximately");
        assert!(!s.has_more());
        assert_eq!(s.filter(), Some(MessageFilter::VoiceAndAudio));
    }

    #[test]
    fn more_all_pages_each_sub_with_its_own_correlated_extra() {
        let mut s = SearchCoordinator::new();
        let reqs = s.begin_filtered(5, "duck", MessageFilter::VoiceAndAudio, Instant::now());
        let v0: Value = serde_json::from_str(&reqs[0]).unwrap();
        let v1: Value = serde_json::from_str(&reqs[1]).unwrap();
        let voice_extra = v0["@extra"].as_str().unwrap();
        let audio_extra = v1["@extra"].as_str().unwrap();

        // First page of each returns a non-zero cursor.
        s.handle(
            &filtered_reply(voice_extra, 5, 1, 501, &["a"]),
            Instant::now(),
        );
        s.handle(
            &filtered_reply(audio_extra, 5, 1, 601, &["b"]),
            Instant::now(),
        );

        // Paging returns a request per sub-request, each using that sub's own exact
        // filter object and cursor.
        let next = s.more_all(Instant::now());
        assert_eq!(next.len(), 2);
        let n0: Value = serde_json::from_str(&next[0]).unwrap();
        let n1: Value = serde_json::from_str(&next[1]).unwrap();
        assert_eq!(n0["from_message_id"], 501);
        assert_eq!(n1["from_message_id"], 601);
        assert_eq!(n0["filter"]["@type"], "searchMessagesFilterVoiceNote");
        assert_eq!(n1["filter"]["@type"], "searchMessagesFilterAudio");
        assert_ne!(
            n0["@extra"], voice_extra,
            "each page uses a fresh correlated token"
        );
        assert_ne!(n1["@extra"], audio_extra);
        // `more` (the legacy single-request convenience) returns the first such request.
        assert_eq!(
            s.more(Instant::now()),
            None,
            "already loading: nothing to page"
        );
    }

    #[test]
    fn blank_query_media_filter_pages_with_same_filter() {
        let mut s = SearchCoordinator::new();
        let reqs = s.begin_filtered(5, "", MessageFilter::Links, Instant::now());
        assert_eq!(reqs.len(), 1);
        let extra: String = serde_json::from_str::<Value>(&reqs[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        // First page leaves a cursor; the follow-up page reuses the same filter object.
        s.handle(&filtered_reply(&extra, 5, 1, 25, &["link"]), Instant::now());
        let next = s.more_all(Instant::now());
        let n: Value = serde_json::from_str(&next[0]).unwrap();
        assert_eq!(n["from_message_id"], 25);
        assert_eq!(n["filter"]["@type"], "searchMessagesFilterUrl");
    }

    // ------------------------------------------------------------ legacy core behavior

    #[test]
    fn handle_ignores_stale_and_foreign_extra() {
        let mut s = SearchCoordinator::new();
        let _json = s.begin(5, "abc", Instant::now()).unwrap();
        let extra = s.active.as_ref().unwrap().subs[0].extra.clone();

        // Wrong extra (stale/foreign) is ignored entirely.
        let foreign = SearchReply {
            extra: "fzq999".to_string(),
            page: Some(SearchPage {
                messages: vec![],
                next_from: 0,
                total: Some(0),
            }),
        };
        s.handle(&foreign, Instant::now());
        assert_eq!(s.results().len(), 0);
        assert!(s.loading());

        // Correct extra with a page is accepted.
        let page = SearchReply {
            extra: extra.clone(),
            page: Some(SearchPage {
                messages: vec![Message {
                    id: 1,
                    chat_id: 5,
                    is_outgoing: false,
                    date: 1,
                    text: "hit".into(),
                    plain_text: false,
                    reply_to: None,
                    sender: None,
                    sender_chat: None,
                    content_kind: ContentKind::Text,
                    media: None,
                    document: None,
                    media_album_id: 0,
                    content_file_id: None,
                    media_gate: Default::default(),
                    reactions: None,
                    unread_reaction_state: UnreadReactionState::Unknown,
                    poll: None,
                    custom_emoji: Vec::new(),
                    service_notice: None,
                    topic_id: None,
                    entities: Vec::new(),
                    edit_date: 0,
                    forward_origin: None,
                    views: None,
                    forwards: None,
                    reply_count: None,
                    author_signature: String::new(),
                    via_bot_user_id: 0,
                    story: None,
                    speech: None,
                }],
                next_from: 0,
                total: Some(1),
            }),
        };
        s.handle(&page, Instant::now());
        assert!(!s.loading());
        assert_eq!(s.results().len(), 1);
        assert_eq!(s.total(), Some(1));
        assert!(!s.has_more());
    }

    #[test]
    fn handle_filters_to_chat_and_dedupes() {
        let mut s = SearchCoordinator::new();
        let _json = s.begin(5, "abc", Instant::now()).unwrap();
        let extra = s.active.as_ref().unwrap().subs[0].extra.clone();
        let msg = |id, chat| Message {
            id,
            chat_id: chat,
            is_outgoing: false,
            date: id,
            text: "t".into(),
            plain_text: false,
            reply_to: None,
            sender: None,
            sender_chat: None,
            content_kind: ContentKind::Text,
            media: None,
            document: None,
            media_album_id: 0,
            content_file_id: None,
            media_gate: Default::default(),
            reactions: None,
            unread_reaction_state: UnreadReactionState::Unknown,
            poll: None,
            custom_emoji: Vec::new(),
            service_notice: None,
            topic_id: None,
            entities: Vec::new(),
            edit_date: 0,
            forward_origin: None,
            views: None,
            forwards: None,
            reply_count: None,
            author_signature: String::new(),
            via_bot_user_id: 0,
            story: None,
            speech: None,
        };
        let page = SearchReply {
            extra,
            page: Some(SearchPage {
                messages: vec![msg(1, 5), msg(2, 6), msg(1, 5)],
                next_from: 5,
                total: Some(3),
            }),
        };
        s.handle(&page, Instant::now());
        // msg(2,6) dropped (wrong chat); duplicate msg(1,5) deduped.
        assert_eq!(s.results().len(), 1);
        assert!(s.has_more());
    }

    #[test]
    fn each_page_has_a_fresh_token_and_rejects_stale_replies() {
        let mut search = SearchCoordinator::new();
        let now = Instant::now();
        let first: Value = serde_json::from_str(&search.begin(5, "cat", now).unwrap()).unwrap();
        let reply = SearchReply {
            extra: first["@extra"].as_str().unwrap().into(),
            page: Some(SearchPage {
                messages: vec![],
                next_from: 501,
                total: Some(10),
            }),
        };
        search.handle(&reply, now);
        assert!(search.next_deadline().is_none());
        let second: Value = serde_json::from_str(&search.more(now).unwrap()).unwrap();
        assert_ne!(first["@extra"], second["@extra"]);
        assert_eq!(second["from_message_id"], 501);
        search.handle(&reply, now);
        assert!(search.loading());
        search.handle(
            &SearchReply {
                extra: second["@extra"].as_str().unwrap().into(),
                ..reply
            },
            now,
        );
        assert!(!search.loading());
        assert!(!search.has_more(), "a repeated cursor cannot page forever");
    }

    #[test]
    fn timeout_expires_and_deadline_rejected() {
        let mut s = SearchCoordinator::new().with_ttl(Duration::from_secs(1));
        let _json = s.begin(5, "abc", Instant::now()).unwrap();
        let extra = s.active.as_ref().unwrap().subs[0].extra.clone();
        let late = Instant::now() + Duration::from_secs(2);
        // Expiry surfaces a generic note via expire.
        assert!(s.expire(late));
        assert!(!s.loading());
        assert_eq!(s.error(), Some("Search timed out — try again."));

        // A stale reply arriving after expiry is handled (keeps the error, no panic).
        let page = SearchReply {
            extra,
            page: Some(SearchPage {
                messages: vec![],
                next_from: 0,
                total: Some(0),
            }),
        };
        s.handle(&page, late);
        assert_eq!(s.error(), Some("Search timed out — try again."));
    }

    #[test]
    fn cancel_drops_active_search() {
        let mut s = SearchCoordinator::new();
        s.begin(5, "abc", Instant::now()).unwrap();
        assert!(s.is_active());
        s.cancel();
        assert!(!s.is_active());
        assert!(s.results().is_empty());
    }

    #[cfg(test)]
    impl SearchCoordinator {
        fn with_ttl(mut self, ttl: Duration) -> Self {
            self.ttl = ttl;
            self
        }
    }
}
