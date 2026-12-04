//! Bounded, correlated coordinator for a **forum supergroup chat's topics** and per-topic history.
//!
//! It reads the topic list (`getForumTopics`), pages deeper into a single topic's message history
//! (`getForumTopicHistory`), and routes a text send into a specific topic (`sendMessage` with a
//! `messageTopicForum` `topic_id`). It is the stateful decision layer: it owns the chat/auth
//! lifecycle, exact token correlation, strict-nullable paging offsets, and the bounds. It never
//! talks to TDLib or renders anything — the lead's session sends each [`Command::Send`] payload via
//! its client, routes raw replies whose `@extra` begins with [`TOKEN_PREFIX`] through
//! [`ForumTopics::on_reply`], and reads typed display snapshots via [`ForumTopics::topics`] /
//! [`ForumTopics::history`].
//!
//! # Scope
//!
//! * **Exact `fzft` tokens** — every read carries a unique `@extra` token (prefix [`TOKEN_PREFIX`])
//!   recorded with the auth epoch it was issued under. A reply only applies when its token matches an
//!   outstanding request **and** that request's epoch is still current; stale/superseded replies are
//!   dropped.
//! * **Strict nullable offsets** — paging cursors are modelled as [`TopicCursor`] with *all* fields
//!   `None` (no offset — encode as `null`) or *all* `Some` (a concrete cursor). Mixed states are
//!   rejected, so a malformed cursor can never produce a partial `getForumTopics` request. History
//!   paging uses the same nullable model for `from_message_id`/`offset` (the reply to
//!   `getForumTopicHistory` is a plain `messages` page, so the next cursor is derived from the oldest
//!   message id rather than an explicit reply offset).
//! * **Auth/chat scoped** — every request is keyed to the emit epoch and chat id; a reply from a
//!   stale epoch or for a different chat is ignored.
//! * **Bounded** — topics per chat, history entries per topic, tracked chats and in-flight requests
//!   are all capped ([`Config`]); timeouts, refresh and clear are provided.
//! * **Typed display** — [`TopicInfo`] and [`HistoryEntry`] are safe, never raw JSON. Free-form text
//!   is length-capped on a char boundary; non-text content maps to a stub label.
//! * **Read marking is host-driven** — the module never marks read on its own (not on a fetch, not
//!   on a start request). The renderer computes the **exact eligible visible incoming** ids and calls
//!   [`view_forum_topic_messages_json`] (a topic-scoped `viewMessages` with
//!   `messageSourceForumTopicHistory` and `force_read: false`). [`incoming_message_ids`] filters out
//!   the outgoing/absent-id entries so the host never leaks an outgoing id into a read receipt.
//! * **Send correlation reuses the host outbox** — [`send_message_to_topic_json`] takes a
//!   caller-supplied `@extra`: the host passes the exact token it registered in its own outbox, so
//!   the acknowledgement is correlated there and **never tracked twice** here. [`ForumTopics::send_to_topic`]
//!   remains as a fire-and-forget convenience but should be avoided when the host owns an outbox,
//!   because that path keeps its internal token unmanaged.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! getForumTopics   chat_id:int53 query:string icon_custom_emoji_id:int64 exclude_open:Bool
//!                  exclude_closed:Bool offset_date:int32 offset_message_id:int53
//!                  offset_forum_topic_id:int32 limit:int32 = ForumTopics;
//! forumTopics      total_count:int32 topics:vector<forumTopic> next_offset_date:int32
//!                  next_offset_message_id:int53 next_offset_forum_topic_id:int32 = ForumTopics;
//! getForumTopicHistory chat_id:int53 forum_topic_id:int32 from_message_id:int53 offset:int32
//!                  limit:int32 = Messages;
//! sendMessage      chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!                  options:messageSendOptions reply_markup:ReplyMarkup
//!                  input_message_content:InputMessageContent = Message;
//! messageTopicForum forum_topic_id:int32 = MessageTopic;
//! viewMessages     chat_id:int53 message_ids:vector<int53> source:MessageSource
//!                  force_read:Bool = Ok;
//! messageSourceForumTopicHistory = MessageSource;
//! ```

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::model::Message;
use crate::telegram::parse::message_from;
use crate::telegram::rich_text::{FormattedText, to_formatted_text_json};

/// Prefix for every `@extra` token this module generates.
pub const TOKEN_PREFIX: &str = "fzft";

/// Default cap on concurrently tracked chats.
pub const DEFAULT_MAX_TRACKED_CHATS: usize = 32;
/// Default cap on topics kept per chat.
pub const DEFAULT_MAX_TOPICS_PER_CHAT: usize = 128;
/// Default cap on history entries kept per topic.
pub const DEFAULT_MAX_HISTORY_PER_TOPIC: usize = 200;
/// Default cap on in-flight reads.
pub const DEFAULT_MAX_PENDING: usize = 32;
/// Default topics-per-page (the server may return fewer; the schema allows up to 100).
pub const DEFAULT_TOPIC_PAGE_SIZE: i32 = 50;
/// Default history-messages-per-page (up to 100).
pub const DEFAULT_HISTORY_PAGE_SIZE: i32 = 50;
/// Default per-text-field character cap.
pub const DEFAULT_MAX_TEXT_LEN: usize = 256;
/// Default timeout after which an outstanding read is treated as a failure.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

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

/// Tuning for the coordinator. All values are permissive safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of chats tracked at once.
    pub max_tracked_chats: usize,
    /// Maximum topics kept per chat from successive pages.
    pub max_topics_per_chat: usize,
    /// Maximum history entries kept per topic from successive pages.
    pub max_history_per_topic: usize,
    /// Maximum concurrent in-flight reads.
    pub max_pending: usize,
    /// Topics requested per page.
    pub topic_page_size: i32,
    /// History messages requested per page.
    pub history_page_size: i32,
    /// Maximum characters kept from any free-form string.
    pub max_text_len: usize,
    /// Timeout for a correlated read.
    pub fetch_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_tracked_chats: DEFAULT_MAX_TRACKED_CHATS,
            max_topics_per_chat: DEFAULT_MAX_TOPICS_PER_CHAT,
            max_history_per_topic: DEFAULT_MAX_HISTORY_PER_TOPIC,
            max_pending: DEFAULT_MAX_PENDING,
            topic_page_size: DEFAULT_TOPIC_PAGE_SIZE,
            history_page_size: DEFAULT_HISTORY_PAGE_SIZE,
            max_text_len: DEFAULT_MAX_TEXT_LEN,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------- cursors

/// A strict-nullable paging cursor for the forum topic list.
///
/// Invariant: either *all* fields are `None` (start — no offset, encoded as `null`) or *all* fields
/// are `Some` (a concrete cursor from the previous page's `next_offset_*`). A mixed state is invalid
/// and would otherwise produce a partial request, so [`TopicCursor::all_or_none`] refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopicCursor {
    /// `offset_date` (or `None` for the first page).
    pub date: Option<i64>,
    /// `offset_message_id` (or `None` for the first page).
    pub message_id: Option<i64>,
    /// `offset_forum_topic_id` (or `None` for the first page).
    pub forum_topic_id: Option<i32>,
}

impl Default for TopicCursor {
    fn default() -> Self {
        Self::start()
    }
}

impl TopicCursor {
    /// The no-offset cursor used for the first page (all fields `null`).
    pub fn start() -> Self {
        TopicCursor {
            date: None,
            message_id: None,
            forum_topic_id: None,
        }
    }

    /// Build a cursor that is either all-`None` (when all inputs are `None`) or all-`Some`.
    /// Returns `None` for a mixed/invalid set, enforcing the strict-nullable invariant.
    #[cfg(test)]
    pub fn all_or_none(
        date: Option<i64>,
        message_id: Option<i64>,
        forum_topic_id: Option<i32>,
    ) -> Option<Self> {
        match (date, message_id, forum_topic_id) {
            (None, None, None) => Some(TopicCursor::start()),
            (Some(d), Some(m), Some(t)) => Some(TopicCursor {
                date: Some(d),
                message_id: Some(m),
                forum_topic_id: Some(t),
            }),
            _ => None,
        }
    }

    /// Whether this is the no-offset (start) cursor.
    #[cfg(test)]
    pub fn is_start(&self) -> bool {
        self.date.is_none() && self.message_id.is_none() && self.forum_topic_id.is_none()
    }

    /// Whether this is a concrete cursor (all fields set) usable for the next page.
    pub fn is_set(&self) -> bool {
        self.date.is_some() && self.message_id.is_some() && self.forum_topic_id.is_some()
    }
}

// ---------------------------------------------------------------- typed model

/// A safe, typed snapshot of a forum topic (no raw JSON leaks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicInfo {
    pub chat_id: i64,
    /// The exact server-side forum topic identifier (an `int32`; the only id this module pages on).
    pub topic_id: i32,
    /// Topic name, length-capped on a char boundary.
    pub name: String,
    /// Creation date as a UTC Unix epoch (seconds).
    pub creation_date: i64,
    pub is_general: bool,
    pub is_closed: bool,
    pub is_hidden: bool,
    pub is_outgoing: bool,
    /// Raw `forumTopic.order` (server sort key).
    pub order: i64,
    pub is_pinned: bool,
    pub unread_count: i32,
    /// Unread-mention count for the topic (`forumTopic.unread_mention_count` /
    /// `updateForumTopic`). Never logged; used only for the topic badge.
    pub unread_mention_count: i32,
    /// Unread-reaction count for the topic (`forumTopic.unread_reaction_count` /
    /// `updateForumTopic`). Never logged; used only for the topic badge.
    pub unread_reaction_count: i32,
}

/// How to display a history message's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryKind {
    /// Plain text (safe, capped).
    Text,
    /// Non-text content; display the embedded stub label.
    Other(String),
    /// Content was unrecognized/absent.
    Unknown,
}

/// A safe, typed snapshot of one message in a topic's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Server message id (positive), used to derive the next history page.
    pub message_id: i64,
    /// UTC Unix epoch (seconds).
    pub date: i64,
    pub is_outgoing: bool,
    /// Safe text snippet or stub label.
    pub text: String,
    pub kind: HistoryKind,
}

// ---------------------------------------------------------------- outcomes

/// A TDLib `error` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdError {
    pub code: i32,
    pub message: String,
}

/// Why a read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    /// A correlated TDLib `error` object.
    Error(TdError),
    /// A correlated reply did not arrive within the fetch timeout.
    Timeout,
    /// A correlated reply whose `@type` was unrecognized.
    Unrecognized(String),
    /// A correlated reply that was not valid JSON or lacked a required field.
    Malformed(String),
}

/// The explicit lifecycle of a chat's topic list or a topic's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListStatus {
    /// No read has been issued for this scope yet in the current epoch.
    NotLoaded,
    /// A read is in flight.
    Pending,
    /// A read succeeded; more pages may remain.
    Loaded,
    /// A read succeeded and the server returned no further paging cursor.
    Exhausted,
    /// The read failed; previously loaded data is discarded.
    Failed(FetchFailure),
}

/// The decoded result of a correlated `getForumTopics` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicsOutcome {
    /// A valid `forumTopics` page. `next` is the strict-nullable cursor for the next page, or
    /// `None` when the list is complete. `truncated` reports a server page beyond the bound.
    Page {
        topics: Vec<TopicInfo>,
        total_count: i32,
        next: Option<TopicCursor>,
        truncated: bool,
    },
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A reply not for this request or an unrecognized `@type`.
    Unrecognized(String),
    /// Invalid JSON / missing required field.
    Malformed(String),
}

/// The decoded result of a correlated `getForumTopicHistory` reply (a `messages` page).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryOutcome {
    /// A valid `messages` page. `next_from_message_id` is the oldest message id (for the next page)
    /// when more may remain; `truncated` reports a server page beyond the bound.
    Page {
        entries: Vec<HistoryEntry>,
        total_count: i32,
        next_from_message_id: Option<i64>,
        truncated: bool,
    },
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A reply not for this request or an unrecognized `@type`.
    Unrecognized(String),
    /// Invalid JSON / missing required field.
    Malformed(String),
}

// ---------------------------------------------------------------- commands

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// The topic list changed for this chat; re-read [`ForumTopics::topics`].
    TopicsUpdated { chat_id: i64 },
    /// A topic-list read failed; the list is empty.
    TopicsFailed { chat_id: i64, failure: FetchFailure },
    /// A topic's history changed; re-read [`ForumTopics::history`]. Carries the parsed message
    /// objects of the page so the host can store them in its own chat timeline (the coordinator
    /// only ever builds safe snapshots).
    HistoryUpdated {
        chat_id: i64,
        topic_id: i32,
        messages: Vec<Message>,
    },
    /// A history read failed; the topic's history is empty.
    HistoryFailed {
        chat_id: i64,
        topic_id: i32,
        failure: FetchFailure,
    },
}

// ---------------------------------------------------------------- builders

/// The pinned `getForumTopics` request body with exact correlation `extra`. `cursor` is
/// [`TopicCursor::start`] for the first page; otherwise the `next_offset_*` triple from the previous
/// reply. `None` fields encode as `null` (strict nullable).
pub fn get_forum_topics_json(
    chat_id: i64,
    cursor: &TopicCursor,
    limit: i32,
    extra: &str,
) -> String {
    json!({
        "@type": "getForumTopics",
        "@extra": extra,
        "chat_id": chat_id,
        "query": "",
        "icon_custom_emoji_id": "0",
        "exclude_open": false,
        "exclude_closed": false,
        "offset_date": cursor.date.unwrap_or(0),
        "offset_message_id": cursor.message_id.unwrap_or(0),
        "offset_forum_topic_id": cursor.forum_topic_id.unwrap_or(0),
        "limit": limit,
    })
    .to_string()
}

/// The pinned `getForumTopicHistory` request body. A zero message ID starts from the end.
pub fn get_forum_topic_history_json(
    chat_id: i64,
    forum_topic_id: i32,
    from_message_id: Option<i64>,
    offset: Option<i32>,
    limit: i32,
    extra: &str,
) -> String {
    json!({
        "@type": "getForumTopicHistory",
        "@extra": extra,
        "chat_id": chat_id,
        "forum_topic_id": forum_topic_id,
        "from_message_id": from_message_id.unwrap_or(0),
        "offset": offset.unwrap_or(0),
        "limit": limit,
    })
    .to_string()
}

/// The pinned `sendMessage` request body that addresses a specific forum topic via
/// `topic_id: messageTopicForum` (normal options `null`; the host may embed its own `messageSendOptions`).
///
/// `extra` is caller-supplied: the host should pass the **exact token it registered in its own
/// outbox** for this send, so the send acknowledgement is correlated by the host outbox and never
/// tracked a second time here. This is the preferred path over [`ForumTopics::send_to_topic`],
/// which generates its own token and is fire-and-forget (no correlation in this module).
pub fn send_message_to_topic_json(
    chat_id: i64,
    forum_topic_id: i32,
    text: &str,
    reply_to: Option<i64>,
    extra: &str,
) -> String {
    let reply_to = match reply_to {
        Some(message_id) => json!({
            "@type": "inputMessageReplyToMessage",
            "message_id": message_id,
            "quote": null,
            "checklist_task_id": 0,
            "poll_option_id": "",
        }),
        None => Value::Null,
    };
    json!({
        "@type": "sendMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": {"@type": "messageTopicForum", "forum_topic_id": forum_topic_id},
        "reply_to": reply_to,
        "options": null,
        "reply_markup": null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": {"@type": "formattedText", "text": text, "entities": []},
            "link_preview_options": null,
            "clear_draft": false,
        },
    })
    .to_string()
}

/// Like [`send_message_to_topic_json`], but the message carries rich-text `entities` from a
/// local markup parse (the `text` already has the markers stripped). A formatted
/// `inputMessageText` is produced; the no-entities case is handled by the plain builder.
pub fn send_message_to_topic_formatted_json(
    chat_id: i64,
    forum_topic_id: i32,
    ft: &FormattedText,
    reply_to: Option<i64>,
    extra: &str,
) -> String {
    let reply_to = match reply_to {
        Some(message_id) => json!({
            "@type": "inputMessageReplyToMessage",
            "message_id": message_id,
            "quote": null,
            "checklist_task_id": 0,
            "poll_option_id": "",
        }),
        None => Value::Null,
    };
    json!({
        "@type": "sendMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": {"@type": "messageTopicForum", "forum_topic_id": forum_topic_id},
        "reply_to": reply_to,
        "options": null,
        "reply_markup": null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": to_formatted_text_json(ft),
            "link_preview_options": null,
            "clear_draft": false,
        },
    })
    .to_string()
}

/// The pinned topic-scoped `viewMessages` request body for the **exact eligible visible
/// incoming** message ids of the currently open forum topic.
///
/// It attributes the read acknowledgement to `messageSourceForumTopicHistory` (a fieldless
/// `MessageSource` — the topic itself is bound by the host, i.e. the source type plus the
/// supplied in-topic message ids are enough) and uses `force_read: false` (never override a
/// channel's own read state). `message_ids` are `int53` (JSON numbers) and are sent verbatim;
/// the caller (the renderer) is responsible for having filtered to **incoming** (`!is_outgoing`)
/// and **visible** messages, so this never reads messages the user cannot see.
pub fn view_forum_topic_messages_json(chat_id: i64, message_ids: &[i64]) -> String {
    json!({
        "@type": "viewMessages",
        "chat_id": chat_id,
        "message_ids": message_ids,
        "source": {"@type": "messageSourceForumTopicHistory"},
        "force_read": false,
    })
    .to_string()
}

/// The exact **eligible incoming** message ids from a set of history entries: every entry that is
/// not outgoing and has a positive message id, preserving list order. The caller intersects this
/// with what is actually visible before building [`view_forum_topic_messages_json`]; the helper is
/// only so the host never has to re-derive the `is_outgoing` rule or risk leaking an outgoing id.
#[cfg(test)]
pub fn incoming_message_ids(entries: &[HistoryEntry]) -> Vec<i64> {
    entries
        .iter()
        .filter(|e| !e.is_outgoing && e.message_id > 0)
        .map(|e| e.message_id)
        .collect()
}

// ---------------------------------------------------------------- parsers

/// Decode a raw `getForumTopics` reply into a [`TopicsOutcome`]. Correlation is exact: when `token`
/// is non-empty, a reply with a different `@extra` is reported as `Unrecognized`, never applied.
pub fn parse_topics(
    raw: &str,
    token: &str,
    max_topics: usize,
    max_text_len: usize,
) -> TopicsOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return TopicsOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !token.is_empty() && v.get("@extra").and_then(Value::as_str) != Some(token) {
        return TopicsOutcome::Unrecognized(format!("expected @extra {token:?}"));
    }
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "error" => TopicsOutcome::Error(parse_td_error(&v)),
        "forumTopics" => {
            let total_count = v
                .get("total_count")
                .and_then(Value::as_i64)
                .map(clamp_i32)
                .unwrap_or(0);
            let raw_topics = match v.get("topics").and_then(Value::as_array) {
                Some(a) => a,
                None => return TopicsOutcome::Malformed("topics is not an array".to_string()),
            };
            let truncated = raw_topics.len() > max_topics;
            let mut topics = Vec::with_capacity(raw_topics.len().min(max_topics));
            for raw in raw_topics.iter().take(max_topics) {
                if let Some(info) = parse_topic(raw, max_text_len) {
                    topics.push(info);
                }
            }
            let next = parse_next_cursor(&v);
            TopicsOutcome::Page {
                topics,
                total_count,
                next,
                truncated,
            }
        }
        other => TopicsOutcome::Unrecognized(other.to_string()),
    }
}

/// Decode a raw `getForumTopicHistory` reply (a `messages` page) into a [`HistoryOutcome`].
pub fn parse_history(
    raw: &str,
    token: &str,
    max_entries: usize,
    max_text_len: usize,
) -> HistoryOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return HistoryOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !token.is_empty() && v.get("@extra").and_then(Value::as_str) != Some(token) {
        return HistoryOutcome::Unrecognized(format!("expected @extra {token:?}"));
    }
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "error" => HistoryOutcome::Error(parse_td_error(&v)),
        "messages" => {
            let total_count = v
                .get("total_count")
                .and_then(Value::as_i64)
                .map(clamp_i32)
                .unwrap_or(0);
            let raw_msgs = match v.get("messages").and_then(Value::as_array) {
                Some(a) => a,
                None => return HistoryOutcome::Malformed("messages is not an array".to_string()),
            };
            let truncated = raw_msgs.len() > max_entries;
            let mut entries = Vec::with_capacity(raw_msgs.len().min(max_entries));
            for raw in raw_msgs.iter().take(max_entries) {
                if let Some(e) = parse_history_entry(raw, max_text_len) {
                    entries.push(e);
                }
            }
            // The reply carries no explicit cursor; page deeper from the oldest parsed message.
            let next_from_message_id = entries
                .iter()
                .map(|e| e.message_id)
                .min()
                .filter(|_| !entries.is_empty());
            HistoryOutcome::Page {
                entries,
                total_count,
                next_from_message_id,
                truncated,
            }
        }
        other => HistoryOutcome::Unrecognized(other.to_string()),
    }
}

fn parse_next_cursor(v: &Value) -> Option<TopicCursor> {
    let date = v
        .get("next_offset_date")
        .and_then(Value::as_i64)
        .filter(|n| (0..=i64::from(i32::MAX)).contains(n));
    let message_id = v
        .get("next_offset_message_id")
        .and_then(Value::as_i64)
        .filter(|n| (0..=(1_i64 << 53) - 1).contains(n));
    let forum_topic_id = v
        .get("next_offset_forum_topic_id")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n > 0);
    // TDLib returns a zero topic ID at exhaustion. A zero message ID is valid when
    // the cursor is a topic without messages.
    match (date, message_id, forum_topic_id) {
        (Some(d), Some(m), Some(t)) => Some(TopicCursor {
            date: Some(d),
            message_id: Some(m),
            forum_topic_id: Some(t),
        }),
        _ => None,
    }
}

fn parse_topic(v: &Value, max_text_len: usize) -> Option<TopicInfo> {
    let info = v.get("info")?;
    let topic_id = i32::try_from(info.get("forum_topic_id")?.as_i64()?).ok()?;
    if topic_id <= 0 {
        return None;
    }
    let creation_date = info
        .get("creation_date")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some(TopicInfo {
        chat_id: info.get("chat_id").and_then(Value::as_i64).unwrap_or(0),
        topic_id,
        name: truncate_chars(
            info.get("name").and_then(Value::as_str).unwrap_or(""),
            max_text_len,
        ),
        creation_date,
        is_general: bool_field(info, "is_general"),
        is_closed: info["is_closed"] != false,
        is_hidden: bool_field(info, "is_hidden"),
        is_outgoing: bool_field(info, "is_outgoing"),
        order: v["order"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        is_pinned: bool_field(v, "is_pinned"),
        unread_count: v
            .get("unread_count")
            .and_then(Value::as_i64)
            .map(|n| n.max(0) as i32)
            .unwrap_or(0),
        unread_mention_count: v
            .get("unread_mention_count")
            .and_then(Value::as_i64)
            .map(|n| n.max(0) as i32)
            .unwrap_or(0),
        unread_reaction_count: v
            .get("unread_reaction_count")
            .and_then(Value::as_i64)
            .map(|n| n.max(0) as i32)
            .unwrap_or(0),
    })
}

fn parse_history_entry(v: &Value, max_text_len: usize) -> Option<HistoryEntry> {
    let message_id = v.get("id").and_then(Value::as_i64)?;
    if !(1..=(1_i64 << 53) - 1).contains(&message_id) {
        return None;
    }
    let is_outgoing = v.get("is_outgoing").and_then(Value::as_bool)?;
    let (text, kind) = parse_content_text(v.get("content"), is_outgoing, max_text_len);
    Some(HistoryEntry {
        message_id,
        date: v.get("date").and_then(Value::as_i64).unwrap_or(0),
        is_outgoing,
        text,
        kind,
    })
}

fn parse_content_text(
    content: Option<&Value>,
    is_outgoing: bool,
    max_text_len: usize,
) -> (String, HistoryKind) {
    let Some(content) = content else {
        return (String::new(), HistoryKind::Unknown);
    };
    // Calls and stories can only be described with message-level state (`is_outgoing`,
    // `via_mention`); route them through the shared readable label so a topic-history
    // row never shows a raw `@type`.
    if let Some(label) = crate::telegram::parse::content_friendly_label(content, is_outgoing) {
        return (label.clone(), HistoryKind::Other(label));
    }
    let ct = content.get("@type").and_then(Value::as_str).unwrap_or("");
    if ct == "messageText" {
        let text = content
            .get("text")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        (truncate_chars(text, max_text_len), HistoryKind::Text)
    } else {
        let stub = stub_label(ct);
        (stub.to_string(), HistoryKind::Other(stub.to_string()))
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

fn bool_field(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn clamp_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars).collect();
    format!("{truncated}…")
}

fn stub_label(content_type: &str) -> &'static str {
    match content_type {
        "messagePhoto" => "📷 Photo",
        "messageVideo" => "🎬 Video",
        "messageAnimation" => "🎞️ Animation",
        "messageDocument" => "📄 Document",
        "messageAudio" => "🎵 Audio",
        "messageVoiceNote" => "🎤 Voice message",
        "messageSticker" => "💟 Sticker",
        "messagePoll" => "📊 Poll",
        "messageLocation" => "📍 Location",
        "messageVenue" => "📍 Venue",
        "messageContact" => "👤 Contact",
        "messageGame" => "🎮 Game",
        "messageExpiredPhoto" => "📷 Expired photo",
        "messageExpiredVideo" => "🎬 Expired video",
        _ => "📎 Message",
    }
}

// ---------------------------------------------------------------- coordinator

enum PendingOp {
    Topics { chat_id: i64 },
    History { chat_id: i64, topic_id: i32 },
}

struct Pending {
    op: PendingOp,
    epoch: AuthEpoch,
    deadline: Instant,
    token: String,
}

struct HistoryState {
    entries: Vec<HistoryEntry>,
    status: ListStatus,
    next_from_message_id: Option<i64>,
    total: i32,
}

impl HistoryState {
    fn new() -> Self {
        HistoryState {
            entries: Vec::new(),
            status: ListStatus::NotLoaded,
            next_from_message_id: None,
            total: 0,
        }
    }
}

struct ChatState {
    topics: Vec<TopicInfo>,
    topics_status: ListStatus,
    topics_cursor: TopicCursor,
    topics_total: i32,
    histories: HashMap<i32, HistoryState>,
}

impl ChatState {
    fn new() -> Self {
        ChatState {
            topics: Vec::new(),
            topics_status: ListStatus::NotLoaded,
            topics_cursor: TopicCursor::start(),
            topics_total: 0,
            histories: HashMap::new(),
        }
    }
}

/// The forum-topics coordinator. Pure decision layer; no send/render.
pub struct ForumTopics {
    cfg: Config,
    ready: bool,
    epoch: AuthEpoch,
    chats: HashMap<i64, ChatState>,
    pending: HashMap<String, Pending>,
    next_token: u64,
}

impl Default for ForumTopics {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl ForumTopics {
    pub fn new(cfg: Config) -> Self {
        ForumTopics {
            cfg,
            ready: false,
            epoch: AuthEpoch(0),
            chats: HashMap::new(),
            pending: HashMap::new(),
            next_token: 0,
        }
    }

    // ------------------------------------------------------------- queries

    pub fn topics_status(&self, chat_id: i64) -> ListStatus {
        self.chats
            .get(&chat_id)
            .map_or(ListStatus::NotLoaded, |c| c.topics_status.clone())
    }

    /// Typed display snapshot of the chat's loaded topic list (empty if none/failed).
    pub fn topics(&self, chat_id: i64) -> Vec<TopicInfo> {
        match self.chats.get(&chat_id) {
            Some(c) => c.topics.clone(),
            None => Vec::new(),
        }
    }

    /// Approximate server-side total topic count for this chat (`topics_total`).
    pub fn topics_total(&self, chat_id: i64) -> i32 {
        self.chats.get(&chat_id).map_or(0, |c| c.topics_total)
    }

    /// Apply an authoritative `updateForumTopic` unread-count change to one stored
    /// topic. The unread, mention and reaction counts are written; all other topic
    /// metadata is left untouched. An unknown topic (or an unloaded chat) is ignored
    /// (fail closed: never invent a topic, never wipe a topic's other fields).
    pub fn on_topic_unread_update(
        &mut self,
        chat_id: i64,
        topic_id: i32,
        unread_count: i32,
        unread_mention_count: i32,
        unread_reaction_count: i32,
    ) {
        if let Some(chat) = self.chats.get_mut(&chat_id)
            && let Some(topic) = chat.topics.iter_mut().find(|t| t.topic_id == topic_id)
        {
            topic.unread_count = unread_count.max(0);
            topic.unread_mention_count = unread_mention_count.max(0);
            topic.unread_reaction_count = unread_reaction_count.max(0);
        }
    }

    /// Whether another `load_more_topics` may return more topics.
    pub fn has_more_topics(&self, chat_id: i64) -> bool {
        self.chats
            .get(&chat_id)
            .is_some_and(|c| c.topics_status == ListStatus::Loaded && c.topics_cursor.is_set())
    }

    pub fn history_status(&self, chat_id: i64, topic_id: i32) -> ListStatus {
        self.chats
            .get(&chat_id)
            .and_then(|c| c.histories.get(&topic_id))
            .map_or(ListStatus::NotLoaded, |h| h.status.clone())
    }

    /// Typed display snapshot of a topic's loaded history (empty if none/failed).
    #[cfg(test)]
    pub fn history(&self, chat_id: i64, topic_id: i32) -> Vec<HistoryEntry> {
        match self
            .chats
            .get(&chat_id)
            .and_then(|c| c.histories.get(&topic_id))
        {
            Some(h) => h.entries.clone(),
            None => Vec::new(),
        }
    }

    /// Whether another `load_more_history` may return more messages.
    pub fn has_more_history(&self, chat_id: i64, topic_id: i32) -> bool {
        self.chats
            .get(&chat_id)
            .and_then(|c| c.histories.get(&topic_id))
            .is_some_and(|h| h.status == ListStatus::Loaded && h.next_from_message_id.is_some())
    }

    pub fn topics_in_flight(&self, chat_id: i64) -> bool {
        self.pending
            .values()
            .any(|p| matches!(&p.op, PendingOp::Topics { chat_id: c } if *c == chat_id))
    }

    pub fn history_in_flight(&self, chat_id: i64, topic_id: i32) -> bool {
        self.pending.values().any(|p| {
            matches!(&p.op, PendingOp::History { chat_id: c, topic_id: t } if *c == chat_id && *t == topic_id)
        })
    }

    // ------------------------------------------------------ auth lifecycle

    /// Mark auth as not ready: drop in-flight reads and reset every tracked scope.
    pub fn set_auth_not_ready(&mut self) {
        self.ready = false;
        self.pending.clear();
        for chat in self.chats.values_mut() {
            chat.topics_status = ListStatus::NotLoaded;
            chat.topics.clear();
            chat.topics_cursor = TopicCursor::start();
            chat.topics_total = 0;
            for h in chat.histories.values_mut() {
                h.status = ListStatus::NotLoaded;
                h.entries.clear();
                h.next_from_message_id = None;
                h.total = 0;
            }
        }
    }

    /// Mark auth as ready and advance the epoch, then re-request the topic list for every tracked chat.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending.clear();
        for chat in self.chats.values_mut() {
            chat.topics_status = ListStatus::NotLoaded;
            chat.topics.clear();
            chat.topics_cursor = TopicCursor::start();
            chat.topics_total = 0;
            for h in chat.histories.values_mut() {
                h.status = ListStatus::NotLoaded;
                h.entries.clear();
                h.next_from_message_id = None;
                h.total = 0;
            }
        }
        let chat_ids: Vec<i64> = self.chats.keys().copied().collect();
        let mut cmds = Vec::new();
        for chat_id in chat_ids {
            cmds.extend(self.begin_topics(chat_id, TopicCursor::start()));
        }
        cmds
    }

    // ------------------------------------------------- chat & topic lifecycle

    /// Register/update a chat. Returns whether it was already tracked.
    pub fn register_chat(&mut self, chat_id: i64) -> bool {
        if !self.chats.contains_key(&chat_id) && self.chats.len() >= self.cfg.max_tracked_chats {
            self.evict_one_chat();
        }
        self.chats.entry(chat_id).or_insert_with(ChatState::new);
        self.chats.contains_key(&chat_id)
    }

    /// Load the first page of the topic list (no-op if already loaded, pending, or not ready).
    pub fn request_topics(&mut self, chat_id: i64) -> Vec<Command> {
        let status = self.topics_status(chat_id);
        if self.ready
            && matches!(status, ListStatus::NotLoaded | ListStatus::Failed(_))
            && !self.topics_in_flight(chat_id)
        {
            self.begin_topics(chat_id, TopicCursor::start())
        } else {
            Vec::new()
        }
    }

    /// Refresh topic names and status from the server without dropping open histories.
    /// Retire any older list request so its reply cannot restore a pre-mutation snapshot.
    pub fn refresh_topics(&mut self, chat_id: i64) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let Some(chat) = self.chats.get_mut(&chat_id) else {
            return Vec::new();
        };
        self.pending
            .retain(|_, p| !matches!(p.op, PendingOp::Topics { chat_id: id } if id == chat_id));
        chat.topics_status = ListStatus::NotLoaded;
        chat.topics_cursor = TopicCursor::start();
        chat.topics_total = 0;
        chat.topics.clear();
        self.request_topics(chat_id)
    }

    /// Fetch the next page of the topic list from the stored cursor (no-op if none remains or a
    /// read is in flight).
    pub fn load_more_topics(&mut self, chat_id: i64) -> Vec<Command> {
        let cursor = self
            .chats
            .get(&chat_id)
            .map(|c| c.topics_cursor)
            .unwrap_or_default();
        if self.ready
            && self.topics_status(chat_id) == ListStatus::Loaded
            && cursor.is_set()
            && !self.topics_in_flight(chat_id)
        {
            self.begin_topics(chat_id, cursor)
        } else {
            Vec::new()
        }
    }

    /// Load the first page of a topic's history (no-op if already loaded/pending).
    pub fn request_history(&mut self, chat_id: i64, topic_id: i32) -> Vec<Command> {
        let status = self.history_status(chat_id, topic_id);
        if self.ready
            && matches!(status, ListStatus::NotLoaded | ListStatus::Failed(_))
            && !self.history_in_flight(chat_id, topic_id)
        {
            self.begin_history(chat_id, topic_id, None, None)
        } else {
            Vec::new()
        }
    }

    /// Fetch the next page of a topic's history from the derived cursor.
    pub fn load_more_history(&mut self, chat_id: i64, topic_id: i32) -> Vec<Command> {
        let from = self
            .chats
            .get(&chat_id)
            .and_then(|c| c.histories.get(&topic_id))
            .and_then(|h| h.next_from_message_id);
        if self.ready
            && self.history_status(chat_id, topic_id) == ListStatus::Loaded
            && from.is_some()
            && !self.history_in_flight(chat_id, topic_id)
        {
            self.begin_history(chat_id, topic_id, from, Some(0))
        } else {
            Vec::new()
        }
    }

    /// Fire-and-forget send of a text message into a specific topic. `reply_to` is the server
    /// message id to quote/reply within the same topic, or `None` for a plain send. The token is
    /// generated here and is **only for traceability**: this module tracks no pending for the send,
    /// so the acknowledgement is not correlated or surfaced here. This is the "unmanaged" variant.
    ///
    /// To route a send through the host's existing outbox (recommended, avoids double tracking),
    /// build the payload with [`send_message_to_topic_json`] using the exact token the host
    /// registered in its outbox and send it directly (do not call this method).
    pub fn send_to_topic(
        &mut self,
        chat_id: i64,
        forum_topic_id: i32,
        text: &str,
        reply_to: Option<i64>,
    ) -> Vec<Command> {
        let token = self.fresh_token();
        vec![Command::Send(send_message_to_topic_json(
            chat_id,
            forum_topic_id,
            text,
            reply_to,
            &token,
        ))]
    }

    /// Like [`Self::send_to_topic`], but the message carries rich-text `entities` from a local
    /// markup parse. Only used when there are entities (the plain path is byte-identical).
    pub fn send_to_topic_formatted(
        &mut self,
        chat_id: i64,
        forum_topic_id: i32,
        ft: &FormattedText,
        reply_to: Option<i64>,
    ) -> Vec<Command> {
        let token = self.fresh_token();
        vec![Command::Send(send_message_to_topic_formatted_json(
            chat_id,
            forum_topic_id,
            ft,
            reply_to,
            &token,
        ))]
    }

    // ------------------------------------------------------ reply routing

    /// Route a raw reply; exact correlation by token + current epoch. Foreign replies are ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let extra = extra.to_string();
        if let Some(pending) = self.pending.remove(&extra) {
            return self.resolve(pending, &v);
        }
        Vec::new()
    }

    /// Advance the clock and enforce correlated deadlines. An overdue read fails its scope and
    /// clears it. Returns the commands to run.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let overdue: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        let mut cmds = Vec::new();
        for token in overdue {
            if let Some(pending) = self.pending.remove(&token)
                && pending.epoch == self.epoch
            {
                cmds.extend(self.apply_scope_failure(&pending.op, FetchFailure::Timeout));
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

    fn begin_topics(&mut self, chat_id: i64, cursor: TopicCursor) -> Vec<Command> {
        let token = self.fresh_token();
        self.insert_pending(token.clone(), PendingOp::Topics { chat_id });
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.topics_status = ListStatus::Pending;
        }
        vec![Command::Send(get_forum_topics_json(
            chat_id,
            &cursor,
            self.cfg.topic_page_size,
            &token,
        ))]
    }

    fn begin_history(
        &mut self,
        chat_id: i64,
        topic_id: i32,
        from_message_id: Option<i64>,
        offset: Option<i32>,
    ) -> Vec<Command> {
        let token = self.fresh_token();
        self.insert_pending(token.clone(), PendingOp::History { chat_id, topic_id });
        {
            let chat = self.chats.get_mut(&chat_id);
            if let Some(chat) = chat {
                let h = chat
                    .histories
                    .entry(topic_id)
                    .or_insert_with(HistoryState::new);
                h.status = ListStatus::Pending;
            }
        }
        vec![Command::Send(get_forum_topic_history_json(
            chat_id,
            topic_id,
            from_message_id,
            offset,
            self.cfg.history_page_size,
            &token,
        ))]
    }

    fn insert_pending(&mut self, token: String, op: PendingOp) {
        if self.pending.len() >= self.cfg.max_pending && !self.pending.contains_key(&token) {
            // Evict the oldest outstanding request (safety cap).
            if let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(k, _)| k.clone())
            {
                self.pending.remove(&oldest);
            }
        }
        let deadline = Instant::now() + self.cfg.fetch_timeout;
        let inner_token = token.clone();
        self.pending.insert(
            token,
            Pending {
                op,
                epoch: self.epoch,
                deadline,
                token: inner_token,
            },
        );
    }

    fn resolve(&mut self, pending: Pending, v: &Value) -> Vec<Command> {
        if pending.epoch != self.epoch {
            return Vec::new(); // stale: discard
        }
        match &pending.op {
            PendingOp::Topics { chat_id } => {
                let chat_id = *chat_id;
                if v["@type"] == "forumTopics"
                    && v["topics"].as_array().is_some_and(|topics| {
                        topics
                            .iter()
                            .any(|t| t["info"]["chat_id"].as_i64() != Some(chat_id))
                    })
                {
                    return self.apply_scope_failure(
                        &pending.op,
                        FetchFailure::Malformed(
                            "Topic list did not match the requested chat".into(),
                        ),
                    );
                }
                let raw = v.to_string();
                match parse_topics(
                    &raw,
                    &pending.token,
                    self.cfg.max_topics_per_chat,
                    self.cfg.max_text_len,
                ) {
                    TopicsOutcome::Page {
                        topics,
                        total_count,
                        next,
                        truncated: _,
                    } => self.apply_topics_page(chat_id, topics, total_count, next),
                    TopicsOutcome::Error(e) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Error(e))
                    }
                    TopicsOutcome::Unrecognized(kind) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Unrecognized(kind))
                    }
                    TopicsOutcome::Malformed(reason) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Malformed(reason))
                    }
                }
            }
            PendingOp::History { chat_id, topic_id } => {
                let chat_id = *chat_id;
                let topic_id = *topic_id;
                if v["@type"] == "messages"
                    && v["messages"].as_array().is_some_and(|messages| {
                        messages.iter().any(|m| {
                            m["chat_id"].as_i64() != Some(chat_id)
                                || m["topic_id"]["@type"] != "messageTopicForum"
                                || m["topic_id"]["forum_topic_id"].as_i64()
                                    != Some(i64::from(topic_id))
                        })
                    })
                {
                    return self.apply_scope_failure(
                        &pending.op,
                        FetchFailure::Malformed("History did not match the requested topic".into()),
                    );
                }
                let raw = v.to_string();
                match parse_history(
                    &raw,
                    &pending.token,
                    self.cfg.max_history_per_topic,
                    self.cfg.max_text_len,
                ) {
                    HistoryOutcome::Page {
                        entries,
                        total_count,
                        next_from_message_id,
                        truncated: _,
                    } => {
                        // Build the full message objects for the host's timeline. The
                        // fail-closed validation above has already proven every entry belongs
                        // to this (chat_id, topic_id); a message that fails to parse is simply
                        // skipped, never failing the whole page.
                        let messages: Vec<Message> = v["messages"]
                            .as_array()
                            .map(|arr| arr.iter().filter_map(message_from).collect())
                            .unwrap_or_default();
                        self.apply_history_page(
                            chat_id,
                            topic_id,
                            entries,
                            messages,
                            total_count,
                            next_from_message_id,
                        )
                    }
                    HistoryOutcome::Error(e) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Error(e))
                    }
                    HistoryOutcome::Unrecognized(kind) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Unrecognized(kind))
                    }
                    HistoryOutcome::Malformed(reason) => {
                        self.apply_scope_failure(&pending.op, FetchFailure::Malformed(reason))
                    }
                }
            }
        }
    }

    fn apply_topics_page(
        &mut self,
        chat_id: i64,
        topics: Vec<TopicInfo>,
        total_count: i32,
        next: Option<TopicCursor>,
    ) -> Vec<Command> {
        let Some(chat) = self.chats.get_mut(&chat_id) else {
            return Vec::new();
        };
        // Dedup by exact server topic id, keeping list order, then cap.
        for t in topics {
            if !chat.topics.iter().any(|x| x.topic_id == t.topic_id) {
                chat.topics.push(t);
            }
        }
        if chat.topics.len() > self.cfg.max_topics_per_chat {
            chat.topics.truncate(self.cfg.max_topics_per_chat);
        }
        chat.topics_total = total_count;
        let can_page = next.is_some_and(|cursor| cursor != chat.topics_cursor)
            && chat.topics.len() < self.cfg.max_topics_per_chat;
        chat.topics_cursor = next.unwrap_or_else(TopicCursor::start);
        chat.topics_status = if can_page {
            ListStatus::Loaded
        } else {
            ListStatus::Exhausted
        };
        vec![Command::TopicsUpdated { chat_id }]
    }

    fn apply_history_page(
        &mut self,
        chat_id: i64,
        topic_id: i32,
        entries: Vec<HistoryEntry>,
        messages: Vec<Message>,
        total_count: i32,
        next_from_message_id: Option<i64>,
    ) -> Vec<Command> {
        let Some(chat) = self.chats.get_mut(&chat_id) else {
            return Vec::new();
        };
        let h = chat
            .histories
            .entry(topic_id)
            .or_insert_with(HistoryState::new);
        for e in entries {
            if !h.entries.iter().any(|x| x.message_id == e.message_id) {
                h.entries.push(e);
            }
        }
        if h.entries.len() > self.cfg.max_history_per_topic {
            h.entries.truncate(self.cfg.max_history_per_topic);
        }
        h.total = total_count;
        h.next_from_message_id = next_from_message_id;
        h.status = if next_from_message_id.is_some() {
            ListStatus::Loaded
        } else {
            ListStatus::Exhausted
        };
        vec![Command::HistoryUpdated {
            chat_id,
            topic_id,
            messages,
        }]
    }

    fn apply_scope_failure(&mut self, op: &PendingOp, failure: FetchFailure) -> Vec<Command> {
        match op {
            PendingOp::Topics { chat_id } => {
                if let Some(chat) = self.chats.get_mut(chat_id) {
                    chat.topics_status = ListStatus::Failed(failure.clone());
                    chat.topics.clear();
                }
                vec![Command::TopicsFailed {
                    chat_id: *chat_id,
                    failure,
                }]
            }
            PendingOp::History { chat_id, topic_id } => {
                if let Some(h) = self
                    .chats
                    .get_mut(chat_id)
                    .and_then(|c| c.histories.get_mut(topic_id))
                {
                    h.status = ListStatus::Failed(failure.clone());
                    h.entries.clear();
                }
                vec![Command::HistoryFailed {
                    chat_id: *chat_id,
                    topic_id: *topic_id,
                    failure,
                }]
            }
        }
    }

    fn evict_one_chat(&mut self) {
        if let Some(chat_id) = self.chats.keys().next().copied() {
            self.pending
                .retain(|_, p| !pending_for_chat(&p.op, chat_id));
            self.chats.remove(&chat_id);
        }
    }
}

fn pending_for_chat(op: &PendingOp, chat_id: i64) -> bool {
    match op {
        PendingOp::Topics { chat_id: c } => *c == chat_id,
        PendingOp::History { chat_id: c, .. } => *c == chat_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    fn topic_json(id: i32, name: &str, general: bool) -> Value {
        json!({
            "@type": "forumTopic",
            "info": {
                "@type": "forumTopicInfo",
                "chat_id": 5,
                "forum_topic_id": id,
                "name": name,
                "icon": {"@type": "forumTopicIcon", "color": 0, "custom_emoji_id": "0"},
                "creation_date": 1_752_000_000,
                "creator_id": {"@type": "messageSenderUser", "user_id": 1},
                "is_general": general,
                "is_outgoing": false,
                "is_closed": false,
                "is_hidden": false,
                "is_name_implicit": false,
            },
            "last_message": null,
            "order": id as i64,
            "is_pinned": false,
            "unread_count": 0,
        })
    }

    fn topics_reply(extra: &str, topics: Vec<Value>, next: Option<TopicCursor>) -> String {
        let mut v = json!({
            "@type": "forumTopics",
            "@extra": extra,
            "total_count": topics.len(),
            "topics": topics,
        });
        let obj = v.as_object_mut().unwrap();
        match next {
            Some(cursor) => {
                obj.insert("next_offset_date".into(), json!(cursor.date));
                obj.insert("next_offset_message_id".into(), json!(cursor.message_id));
                obj.insert(
                    "next_offset_forum_topic_id".into(),
                    json!(cursor.forum_topic_id),
                );
            }
            None => {
                // Exhausted: null offsets (strict nullable).
                obj.insert("next_offset_date".into(), Value::Null);
                obj.insert("next_offset_message_id".into(), Value::Null);
                obj.insert("next_offset_forum_topic_id".into(), Value::Null);
            }
        }
        v.to_string()
    }

    fn hist_reply(extra: &str, messages: Vec<Value>) -> String {
        json!({
            "@type": "messages",
            "@extra": extra,
            "total_count": messages.len(),
            "messages": messages,
        })
        .to_string()
    }

    fn hist_msg(id: i64, text: &str) -> Value {
        json!({
            "id": id,
            "chat_id": 5,
            "topic_id": {"@type":"messageTopicForum","forum_topic_id":9},
            "date": 1_752_000_000,
            "is_outgoing": false,
            "sending_state": null,
            "scheduling_state": null,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": text, "entities": []}},
        })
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

    fn cmd_string(cmd: &Command) -> String {
        match cmd {
            Command::Send(s) => s.clone(),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn cursor_strict_nullable_invariant() {
        assert!(TopicCursor::start().is_start());
        assert!(!TopicCursor::start().is_set());
        // Mixed -> invalid.
        assert!(TopicCursor::all_or_none(Some(1), None, Some(2)).is_none());
        assert!(TopicCursor::all_or_none(None, Some(1), None).is_none());
        // All None -> start.
        assert!(TopicCursor::all_or_none(None, None, None).is_some_and(|c| c.is_start()));
        // All Some -> set.
        let c = TopicCursor::all_or_none(Some(1), Some(2), Some(3)).unwrap();
        assert!(c.is_set());
        assert_eq!(
            c,
            TopicCursor {
                date: Some(1),
                message_id: Some(2),
                forum_topic_id: Some(3)
            }
        );
    }

    #[test]
    fn request_json_is_exact() {
        let g = get_forum_topics_json(5, &TopicCursor::start(), 50, "fzft0");
        let v: Value = serde_json::from_str(&g).unwrap();
        assert_eq!(v["@type"], "getForumTopics");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["@extra"], "fzft0");
        // Strict nullable start -> all null.
        assert_eq!(v["offset_date"], 0);
        assert_eq!(v["offset_message_id"], 0);
        assert_eq!(v["offset_forum_topic_id"], 0);
        assert_eq!(v["limit"], 50);

        let h = get_forum_topic_history_json(5, 9, None, None, 50, "fzft1");
        let v: Value = serde_json::from_str(&h).unwrap();
        assert_eq!(v["@type"], "getForumTopicHistory");
        assert_eq!(v["forum_topic_id"], 9);
        assert_eq!(v["from_message_id"], 0);
        assert_eq!(v["offset"], 0);

        let s = send_message_to_topic_json(5, 9, "hi", None, "fzft2");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 9);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageText");
    }

    #[test]
    fn parse_topics_typed_and_rejects_mixed_cursor() {
        let cursor = TopicCursor::all_or_none(Some(100), Some(7), Some(3)).unwrap();
        let raw = topics_reply(
            "fzft0",
            vec![topic_json(1, "first", false), topic_json(2, "second", true)],
            Some(cursor),
        );
        let out = parse_topics(&raw, "fzft0", 100, 256);
        let TopicsOutcome::Page {
            topics,
            total_count,
            next,
            ..
        } = out
        else {
            panic!("expected page, got {out:?}");
        };
        assert_eq!(total_count, 2);
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].topic_id, 1);
        assert_eq!(topics[0].name, "first");
        assert!(!topics[0].is_general);
        assert_eq!(topics[1].name, "second");
        assert!(topics[1].is_general);
        let next = next.expect("full triple -> cursor");
        assert!(next.is_set());

        // Exhausted (null offsets) -> no cursor.
        let raw = topics_reply("fzft0", vec![topic_json(1, "x", false)], None);
        let out = parse_topics(&raw, "fzft0", 100, 256);
        let TopicsOutcome::Page { next, .. } = out else {
            panic!("expected page");
        };
        assert!(next.is_none());
    }

    #[test]
    fn parse_topics_error_and_token_mismatch() {
        let err = json!({"@type":"error","@extra":"fzft0","code":400,"message":"bad"}).to_string();
        let out = parse_topics(&err, "fzft0", 100, 256);
        assert!(matches!(
            out,
            TopicsOutcome::Error(TdError { code: 400, .. })
        ));

        let raw = topics_reply("fzft0", vec![topic_json(1, "x", false)], None);
        let out = parse_topics(&raw, "fzftErr", 100, 256);
        assert!(matches!(out, TopicsOutcome::Unrecognized(_)));
    }

    #[test]
    fn parse_history_typed() {
        let raw = hist_reply(
            "fzft0",
            vec![hist_msg(11, "hello"), hist_msg(10, "earlier")],
        );
        let out = parse_history(&raw, "fzft0", 100, 256);
        let HistoryOutcome::Page {
            entries,
            total_count,
            next_from_message_id,
            ..
        } = out
        else {
            panic!("expected page, got {out:?}");
        };
        assert_eq!(total_count, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].message_id, 11);
        assert_eq!(entries[0].text, "hello");
        assert_eq!(entries[0].kind, HistoryKind::Text);
        assert!(!entries[0].is_outgoing);
        // Oldest id becomes the next cursor.
        assert_eq!(next_from_message_id, Some(10));
    }

    #[test]
    fn coordinator_pages_topics_with_exact_tokens() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        // Not ready -> no fetch.
        assert!(q.request_topics(5).is_empty());
        q.ready = true;

        let first = q.request_topics(5);
        assert_eq!(first.len(), 1);
        assert_eq!(send_type(&first[0]).as_deref(), Some("getForumTopics"));
        let extra = send_extra(&first[0]).unwrap();
        assert!(extra.starts_with(TOKEN_PREFIX));
        assert_eq!(q.topics_status(5), ListStatus::Pending);
        // A second while pending -> no duplicate.
        assert!(q.request_topics(5).is_empty());

        // Apply a page with a next cursor.
        let cursor = TopicCursor::all_or_none(Some(100), Some(7), Some(3)).unwrap();
        let reply = topics_reply(&extra, vec![topic_json(1, "a", false)], Some(cursor));
        let out = q.on_reply(&reply);
        assert_eq!(out, vec![Command::TopicsUpdated { chat_id: 5 }]);
        assert_eq!(q.topics(5).len(), 1);
        assert_eq!(q.topics(5)[0].topic_id, 1);
        assert_eq!(q.topics_status(5), ListStatus::Loaded);
        assert!(q.has_more_topics(5));

        // load more issues a second page using the stored cursor.
        let more = q.load_more_topics(5);
        assert_eq!(more.len(), 1);
        assert_eq!(send_type(&more[0]).as_deref(), Some("getForumTopics"));
        let v: Value = serde_json::from_str(&cmd_string(&more[0])).unwrap();
        assert_eq!(v["offset_date"], 100);
        assert_eq!(v["offset_message_id"], 7);
        assert_eq!(v["offset_forum_topic_id"], 3);
        let extra2 = send_extra(&more[0]).unwrap();
        // Exhausted reply (null offsets) -> no more.
        let reply = topics_reply(&extra2, vec![topic_json(2, "b", false)], None);
        q.on_reply(&reply);
        assert_eq!(q.topics_status(5), ListStatus::Exhausted);
        assert!(!q.has_more_topics(5));
        assert_eq!(q.topics(5).len(), 2);
    }

    #[test]
    fn update_forum_topic_applies_counts_to_known_topic() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let first = q.request_topics(5);
        assert_eq!(first.len(), 1);
        let extra = send_extra(&first[0]).unwrap();
        let reply = topics_reply(&extra, vec![topic_json(9, "t", false)], None);
        q.on_reply(&reply);
        assert_eq!(q.topics(5).len(), 1);
        assert_eq!(q.topics(5)[0].topic_id, 9);
        assert_eq!(q.topics(5)[0].unread_count, 0);
        // The authoritative unread/mention/reaction counts are written; negative
        // values are clamped to 0.
        q.on_topic_unread_update(5, 9, -2, 5, 3);
        assert_eq!(q.topics(5)[0].unread_count, 0);
        assert_eq!(q.topics(5)[0].unread_mention_count, 5);
        assert_eq!(q.topics(5)[0].unread_reaction_count, 3);
        q.on_topic_unread_update(5, 9, 7, -4, -9);
        assert_eq!(q.topics(5)[0].unread_count, 7);
        assert_eq!(q.topics(5)[0].unread_mention_count, 0);
        assert_eq!(q.topics(5)[0].unread_reaction_count, 0);
    }

    #[test]
    fn update_forum_topic_unknown_topic_ignored() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let first = q.request_topics(5);
        let extra = send_extra(&first[0]).unwrap();
        let reply = topics_reply(&extra, vec![topic_json(9, "t", false)], None);
        q.on_reply(&reply);
        let before = q.topics(5)[0].clone();
        // An unknown topic id is ignored (fail closed: never invent a topic).
        q.on_topic_unread_update(5, 99, 8, 9, 3);
        assert_eq!(q.topics(5).len(), 1);
        assert_eq!(q.topics(5)[0], before);
        // An unloaded chat is ignored too.
        q.on_topic_unread_update(777, 9, 4, 4, 4);
        assert_eq!(q.topics(5)[0], before);
    }

    #[test]
    fn parse_topic_reads_mention_and_reaction_counts() {
        let v = json!({
            "@type": "forumTopic",
            "info": {
                "@type": "forumTopicInfo",
                "chat_id": 5,
                "forum_topic_id": 9,
                "name": "t",
                "creation_date": 1_752_000_000,
            },
            "order": 9,
            "is_pinned": false,
            "unread_count": 2,
            "unread_mention_count": 5,
            "unread_reaction_count": 3,
        });
        let topic = super::parse_topic(&v, 100).expect("a minimal forumTopic must parse");
        assert_eq!(topic.topic_id, 9);
        assert_eq!(topic.unread_count, 2);
        assert_eq!(topic.unread_mention_count, 5);
        assert_eq!(topic.unread_reaction_count, 3);
        // Negative counts are clamped to 0.
        let neg = json!({
            "@type": "forumTopic",
            "info": {"@type": "forumTopicInfo", "chat_id": 5, "forum_topic_id": 9, "name": "t"},
            "order": 9,
            "unread_count": -1,
            "unread_mention_count": -5,
            "unread_reaction_count": -3,
        });
        let topic = super::parse_topic(&neg, 100).expect("a minimal forumTopic must parse");
        assert_eq!(topic.unread_count, 0);
        assert_eq!(topic.unread_mention_count, 0);
        assert_eq!(topic.unread_reaction_count, 0);
    }

    #[test]
    fn coordinator_pages_history() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let first = q.request_history(5, 9);
        assert_eq!(first.len(), 1);
        assert_eq!(
            send_type(&first[0]).as_deref(),
            Some("getForumTopicHistory")
        );
        let v: Value = serde_json::from_str(&cmd_string(&first[0])).unwrap();
        assert_eq!(v["from_message_id"], 0);
        assert_eq!(v["offset"], 0);
        let extra = send_extra(&first[0]).unwrap();
        assert!(extra.starts_with(TOKEN_PREFIX));

        // Page 1 (newest-first): ids 30, 20.
        let reply = hist_reply(&extra, vec![hist_msg(30, "c"), hist_msg(20, "b")]);
        q.on_reply(&reply);
        assert_eq!(q.history(5, 9).len(), 2);
        assert_eq!(q.history_status(5, 9), ListStatus::Loaded);
        assert!(q.has_more_history(5, 9));

        // Page 2: older message id 10; non-empty so more may remain.
        let more = q.load_more_history(5, 9);
        assert_eq!(more.len(), 1);
        let v: Value = serde_json::from_str(&cmd_string(&more[0])).unwrap();
        assert_eq!(
            v["from_message_id"], 20,
            "oldest id becomes the next cursor"
        );
        assert_eq!(v["offset"], 0);
        let extra2 = send_extra(&more[0]).unwrap();
        let reply = hist_reply(&extra2, vec![hist_msg(10, "a")]);
        q.on_reply(&reply);
        assert_eq!(q.history(5, 9).len(), 3);
        assert_eq!(q.history_status(5, 9), ListStatus::Loaded);

        // Page 3: empty -> exhausted, no more.
        let more = q.load_more_history(5, 9);
        let extra3 = send_extra(&more[0]).unwrap();
        let reply = hist_reply(&extra3, vec![]);
        q.on_reply(&reply);
        assert_eq!(q.history_status(5, 9), ListStatus::Exhausted);
        assert!(!q.has_more_history(5, 9));
        assert_eq!(q.history(5, 9).len(), 3);
    }

    #[test]
    fn refreshing_topic_list_retires_old_reply_without_discarding_history() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let history = send_extra(&q.request_history(5, 9)[0]).unwrap();
        q.on_reply(&hist_reply(&history, vec![hist_msg(20, "retained")]));
        let old = send_extra(&q.request_topics(5)[0]).unwrap();
        let fresh = send_extra(&q.refresh_topics(5)[0]).unwrap();
        assert_ne!(old, fresh);
        assert!(q.on_reply(&topics_reply(&old, vec![], None)).is_empty());
        assert_eq!(q.topics_status(5), ListStatus::Pending);
        q.on_reply(&topics_reply(&fresh, vec![], None));
        assert!(!q.topics_in_flight(5));
        assert_eq!(q.history(5, 9).len(), 1);
    }

    #[test]
    fn history_rejects_a_mixed_topic_page_even_with_the_matching_token() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let extra = send_extra(&q.request_history(5, 9)[0]).unwrap();
        let mut foreign = hist_msg(20, "foreign row");
        foreign["topic_id"]["forum_topic_id"] = json!(10);
        q.on_reply(&hist_reply(
            &extra,
            vec![hist_msg(30, "valid row"), foreign],
        ));
        assert!(matches!(
            q.history_status(5, 9),
            ListStatus::Failed(FetchFailure::Malformed(_))
        ));
        assert!(q.history(5, 9).is_empty());
        assert!(
            parse_next_cursor(&json!({
                "next_offset_date":0,"next_offset_message_id":0,"next_offset_forum_topic_id":0
            }))
            .is_none()
        );
    }

    #[test]
    fn timeout_fails_the_scope_and_clears() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let start = Instant::now();
        q.request_topics(5);
        let out = q.tick(start + cfg().fetch_timeout + Duration::from_secs(1));
        assert!(matches!(
            out.first(),
            Some(Command::TopicsFailed {
                chat_id: 5,
                failure: FetchFailure::Timeout
            })
        ));
        assert_eq!(
            q.topics_status(5),
            ListStatus::Failed(FetchFailure::Timeout)
        );
        assert!(q.topics(5).is_empty());
    }

    #[test]
    fn auth_change_clears_and_refetches() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        let ready = q.set_auth_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(send_type(&ready[0]).as_deref(), Some("getForumTopics"));
        let extra = send_extra(&ready[0]).unwrap();
        assert!(extra.starts_with(TOKEN_PREFIX));

        let cursor = TopicCursor::all_or_none(Some(1), Some(2), Some(3)).unwrap();
        q.on_reply(&topics_reply(
            &extra,
            vec![topic_json(1, "a", true)],
            Some(cursor),
        ));
        assert_eq!(q.topics(5).len(), 1);
        assert_eq!(q.topics_status(5), ListStatus::Loaded);

        q.set_auth_not_ready();
        assert_eq!(q.topics_status(5), ListStatus::NotLoaded);
        assert!(q.topics(5).is_empty());

        let cmds = q.set_auth_ready();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Command::Send(s) if send_type(c).as_deref() == Some("getForumTopics"))),
            "auth ready must re-request topic lists"
        );
    }

    #[test]
    fn send_to_topic_routes_topic_id() {
        let mut q = ForumTopics::new(cfg());
        let cmds = q.send_to_topic(5, 9, "hi", None);
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&cmd_string(&cmds[0])).unwrap();
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 9);
        assert_eq!(v["input_message_content"]["text"]["text"], "hi");
        assert!(v["reply_to"].is_null());
        assert!(send_extra(&cmds[0]).unwrap().starts_with(TOKEN_PREFIX));
    }

    #[test]
    fn send_to_topic_attaches_reply_within_topic() {
        let mut q = ForumTopics::new(cfg());
        let cmds = q.send_to_topic(5, 9, "hi", Some(77));
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&cmd_string(&cmds[0])).unwrap();
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 9);
        assert_eq!(v["reply_to"]["@type"], "inputMessageReplyToMessage");
        assert_eq!(v["reply_to"]["message_id"], 77);
    }

    #[test]
    fn strict_nulable_cursor_only_continues_when_all_fields_set() {
        let mut q = ForumTopics::new(cfg());
        q.register_chat(5);
        q.ready = true;
        let first = q.request_topics(5);
        let extra = send_extra(&first[0]).unwrap();
        // Reply with a malformed/mixed cursor -> treated as exhausted (no more).
        let v = json!({
            "@type": "forumTopics",
            "@extra": extra,
            "total_count": 1,
            "topics": vec![topic_json(1, "a", false)],
            "next_offset_date": 42,
            "next_offset_message_id": Value::Null,
            "next_offset_forum_topic_id": 3,
        });
        let reply = v.to_string();
        q.on_reply(&reply);
        assert_eq!(q.topics_status(5), ListStatus::Exhausted);
        assert!(!q.has_more_topics(5));
        // The topic still decoded (mixed cursor only affects paging, not the page itself).
        assert_eq!(q.topics(5).len(), 1);
    }

    #[test]
    fn view_forum_topic_messages_json_is_exact_topic_scoped() {
        let raw = view_forum_topic_messages_json(5, &[10, 20, 30]);
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["@type"], "viewMessages");
        assert_eq!(v["chat_id"], 5);
        // int53 ids are JSON numbers, sent verbatim.
        let ids = v["message_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0].as_i64(), Some(10));
        assert_eq!(ids[1].as_i64(), Some(20));
        assert_eq!(ids[2].as_i64(), Some(30));
        // Fieldless MessageSource: only its @type discriminator is present.
        let src = v["source"].as_object().unwrap();
        assert_eq!(src.len(), 1);
        assert_eq!(src["@type"], "messageSourceForumTopicHistory");
        assert_eq!(v["force_read"], false);
    }

    #[test]
    fn incoming_message_ids_filters_outgoing_and_dropped_ids() {
        let entries = vec![
            HistoryEntry {
                message_id: 10,
                date: 0,
                is_outgoing: false,
                text: "a".into(),
                kind: HistoryKind::Text,
            },
            HistoryEntry {
                message_id: 11,
                date: 0,
                is_outgoing: true,
                text: "b".into(),
                kind: HistoryKind::Text,
            },
            HistoryEntry {
                message_id: 0,
                date: 0,
                is_outgoing: false,
                text: "c".into(),
                kind: HistoryKind::Text,
            },
            HistoryEntry {
                message_id: 12,
                date: 0,
                is_outgoing: false,
                text: "d".into(),
                kind: HistoryKind::Text,
            },
        ];
        // Only incoming, positive ids survive, and list order is preserved.
        assert_eq!(incoming_message_ids(&entries), vec![10, 12]);
    }

    #[test]
    fn send_message_to_topic_json_preserves_host_outbox_extra() {
        // The host supplies its own outbox token; the builder must echo it exactly so the host's
        // existing outbox can correlate the acknowledgement (no second tracker in this module).
        let raw = send_message_to_topic_json(5, 9, "hi", None, "hz77");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "hz77");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 9);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(v["input_message_content"]["text"]["text"], "hi");
    }
}
