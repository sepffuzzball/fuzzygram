//! Bounded, correlated coordinator for a chat's **scheduled-message queue**.
//!
//! It reads a chat's scheduled messages (`getChatScheduledMessages`), cancels one (`deleteMessages`
//! with `revoke:true`), reschedules one to an absolute date or "send now"
//! (`editMessageSchedulingState`), and edits the text of a scheduled message (`editMessageText`).
//! It is the stateful decision layer: it owns the chat/auth lifecycle, exact token correlation,
//! bounds, and the compose gate. It never talks to TDLib or renders anything — the lead's session
//! sends each [`Command::Send`] payload via its client, routes raw replies whose `@extra` begins
//! with [`TOKEN_PREFIX`] through [`ScheduledQueue::on_reply`], and reads the typed display snapshots
//! via [`ScheduledQueue::messages`].
//!
//! # Scope
//!
//! * **Compose gate is host-driven** — eligibility is decided by the host and passed as a `bool` to
//!   [`ScheduledQueue::register_chat`]; nothing here knows about chat classes. The convenience helper
//!   [`is_regular_private`] mirrors the historical "regular private chat only" gate, but the host is
//!   free to say *any* chat can compose. It is fail-closed: an ineligible chat is never read or
//!   edited.
//! * **Exact `fzsq` tokens** — every read/cancel/edit carries a unique `@extra` token (prefix
//!   [`TOKEN_PREFIX`]) recorded with the auth epoch it was issued under. A reply only applies when
//!   its token matches an outstanding request **and** that request's epoch is still current; stale
//!   or superseded replies are dropped. The lead routes replies whose `@extra` begins with this same
//!   prefix to [`ScheduledQueue::on_reply`]; because edits are correlated by exact token inside the
//!   same coordinator there is **no need for a separate `fzse` prefix** — the existing `fzsq` is
//!   reused for schedule edits.
//! * **Mutate only known, positive, exact server ids** — [`ScheduledQueue::request_cancel`],
//!   [`ScheduledQueue::request_reschedule`], [`ScheduledQueue::request_send_now`] and
//!   [`ScheduledQueue::request_edit_text`] all refuse to dispatch unless the id is `> 0` and is
//!   present in the chat's last **successful** scoped list. They never touch an id they have not seen.
//! * **No optimistic mutation** — issuing a cancel/reschedule/send-now/edit leaves the local list
//!   untouched. Only when the server acknowledges (an `ok`, or the `message` returned by
//!   `editMessageText`) does a re-read (`getChatScheduledMessages`) get issued so the count, order
//!   and text are re-synced from the server rather than trusted locally.
//! * **Reschedule window is bounded** — a new absolute schedule time must be strictly in the future
//!   and no more than 365 days ahead of the `now_unix` supplied by the caller (see
//!   [`validate_reschedule_date`]). A date outside the window refuses to dispatch.
//! * **Explicit confirmation is the caller's job** — the host's UI confirms before calling
//!   `request_cancel`; this module never pops a dialog.
//! * **Bounded** — per-chat message count, tracked-chat count, and in-flight read/cancel/edit counts
//!   are all capped ([`Config`]); timeouts, refresh and clear are all provided. No `Instant::now`
//!   is used: every deadline is derived from the `now` the caller passes in.
//!
//! Pinned schema (from `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! getChatScheduledMessages chat_id:int53 = Messages;
//! messages total_count:int32 messages:vector<message> = Messages;
//! deleteMessages chat_id:int53 message_ids:vector<int53> revoke:Bool = Ok;
//! editMessageSchedulingState chat_id:int53 message_id:int53 scheduling_state:MessageSchedulingState = Ok;
//! editMessageText chat_id:int53 message_id:int53 reply_markup:ReplyMarkup input_message_content:InputMessageContent = Message;
//! inputMessageText text:formattedText link_preview_options:linkPreviewOptions clear_draft:Bool = InputMessageContent;
//! messageSchedulingStateSendAtDate send_date:int32 repeat_period:int32 = MessageSchedulingState;
//! ```
//!
//! The doc comment on `messageSchedulingStateSendAtDate` / the edit function states: *"pass null to
//! send the message immediately"* — so "send now" is expressed as `editMessageSchedulingState` with
//! `scheduling_state: null`.
//!
//! The [`message`] object carries `id:int53`, `date:int32`, `content:MessageContent` and
//! `scheduling_state:MessageSchedulingState` (one of `messageSchedulingStateSendAtDate`,
//! `messageSchedulingStateSendWhenOnline`, `messageSchedulingStateSendWhenVideoProcessed`); the
//! schedule time is taken from `scheduling_state.send_date` (falling back to `date`) and
//! `content` is decoded into a safe text/stub for display.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

#[cfg(test)]
use crate::telegram::model::ChatKind;
use crate::telegram::rich_text::TextEntity;

/// Prefix for every `@extra` token this module generates. The lead should route raw replies whose
/// `@extra` begins with this prefix to [`ScheduledQueue::on_reply`] (or route everything, which is
/// also safe: foreign replies are ignored).
pub const TOKEN_PREFIX: &str = "fzsq";

/// Default cap on concurrently tracked chats (closed chats are evicted first).
pub const DEFAULT_MAX_TRACKED_CHATS: usize = 32;
/// Default cap on in-flight `getChatScheduledMessages` fetches.
pub const DEFAULT_MAX_PENDING_FETCHES: usize = 32;
/// Default cap on in-flight `deleteMessages` cancels.
pub const DEFAULT_MAX_PENDING_CANCELS: usize = 32;
/// Default cap on scheduled messages kept per chat.
pub const DEFAULT_MAX_MESSAGES: usize = 100;
/// Default per-text-field character cap.
pub const DEFAULT_MAX_TEXT_LEN: usize = 256;
/// Default timeout after which an outstanding read is treated as a failure.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Default timeout after which an outstanding cancel is treated as a failure.
pub const DEFAULT_CANCEL_TIMEOUT: Duration = Duration::from_secs(10);
/// Default timeout after which an outstanding schedule edit is treated as a failure.
pub const DEFAULT_EDIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum number of seconds into the future a scheduled message may be pushed (365 days).
pub const MAX_AHEAD_SECS: i64 = 365 * 86_400;

// ---------------------------------------------------------------- gate

/// The feature gate for the scheduled-queue UI: only a regular private (1:1 user) chat is eligible.
/// Secret chats, basic groups, supergroups/channels and unknown chats are not.
#[cfg(test)]
pub fn is_regular_private(kind: ChatKind) -> bool {
    matches!(kind, ChatKind::Private)
}

// ---------------------------------------------------------------- epoch

/// A monotonically advancing authentication epoch. Each time the app crosses a boundary that
/// invalidates in-flight work (re-login, connection reset) it must bump the epoch; a reply recorded
/// under an older epoch is discarded rather than applied to newer state.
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
    /// Maximum number of chats tracked at once (closed chats are evicted first).
    pub max_tracked_chats: usize,
    /// Maximum number of concurrent in-flight reads.
    pub max_pending_fetches: usize,
    /// Maximum number of concurrent in-flight cancels.
    pub max_pending_cancels: usize,
    /// Maximum scheduled messages kept per chat from a reply.
    pub max_messages: usize,
    /// Maximum characters kept from any free-form string (cut on a char boundary).
    pub max_text_len: usize,
    /// Timeout for a correlated read.
    pub fetch_timeout: Duration,
    /// Timeout for a correlated cancel.
    pub cancel_timeout: Duration,
    /// Timeout for a correlated schedule edit (reschedule / send-now / edit-text).
    pub edit_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_tracked_chats: DEFAULT_MAX_TRACKED_CHATS,
            max_pending_fetches: DEFAULT_MAX_PENDING_FETCHES,
            max_pending_cancels: DEFAULT_MAX_PENDING_CANCELS,
            max_messages: DEFAULT_MAX_MESSAGES,
            max_text_len: DEFAULT_MAX_TEXT_LEN,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            cancel_timeout: DEFAULT_CANCEL_TIMEOUT,
            edit_timeout: DEFAULT_EDIT_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------- display

/// When a scheduled message is due to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedTime {
    /// At a UTC Unix epoch (seconds).
    At(i64),
    /// As soon as the peer comes online.
    WhenOnline,
    /// Could not be determined.
    Unknown,
}

/// How to display a scheduled message's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedKind {
    /// Plain text (safe, length-capped).
    Text,
    /// Non-text content; display the embedded stub label instead of a raw payload.
    Other(&'static str),
    /// Content was unrecognized/absent.
    Unknown,
}

/// Which kind of schedule edit an in-flight op (or its outcome) corresponds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// `editMessageSchedulingState` with `messageSchedulingStateSendAtDate`.
    Reschedule,
    /// `editMessageSchedulingState` with a `null` scheduling state (send immediately).
    SendNow,
    /// `editMessageText` (rich text body replacement).
    EditText,
}

/// A typed, display-safe snapshot of one scheduled message.
///
/// `text` is always safe: for text it is the capped `formattedText.text`, and for non-text content
/// it is the stub label. `full_text` is the *complete* (uncapped) message text for `Text` kind,
/// retained so the host can prefill an "Edit text" form without ever truncating a long body.
/// `time` is typed and never raw JSON. `id` is the exact positive server message id, the only value
/// this module will ever cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledItem {
    pub id: i64,
    pub text: String,
    /// The complete, uncapped text of a `Text`-kind message (equal to `text` except that no
    /// length cap is applied). For non-text kinds this is the same stub label as `text`.
    pub full_text: String,
    pub time: SchedTime,
    pub kind: SchedKind,
    /// The rich-text entities of the message text (empty for non-text content), retained so the
    /// host can prefill an "Edit text" form via [`rich_text::to_markup`] and round-trip markup.
    pub entities: Vec<TextEntity>,
}

impl ScheduledItem {
    /// Whether the "Edit text" affordance should be offered for this message. It is only offered
    /// for text content (editing a photo/video scheduled message would send the stub label), so
    /// non-text and unknown kinds are not editable.
    #[must_use]
    pub fn editable_text(&self) -> bool {
        self.kind == SchedKind::Text
    }
}

// ---------------------------------------------------------------- outcomes

/// A TDLib `error` object (code + message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdError {
    pub code: i32,
    pub message: String,
}

/// Why a scheduled-list fetch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    /// A correlated TDLib `error` object.
    Error(TdError),
    /// A correlated reply did not arrive within the fetch timeout.
    Timeout,
    /// A correlated reply whose `@type` was not `messages` / `error`.
    Unrecognized(String),
    /// A correlated reply that was not valid JSON or lacked a required field.
    Malformed(String),
}

/// The explicit lifecycle of a chat's scheduled list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListStatus {
    /// No read has been issued yet for this chat in the current epoch.
    NotLoaded,
    /// A read is in flight.
    Pending,
    /// A read succeeded (possibly empty). Only from this state may an id be cancelled.
    Success,
    /// The read failed; the previous list is discarded.
    Failed(FetchFailure),
}

/// The decoded result of a correlated `getChatScheduledMessages` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    /// A valid `messages` payload (possibly zero entries). `truncated` reports that the server
    /// returned more than the configured per-chat bound.
    Messages {
        messages: Vec<ScheduledItem>,
        total_count: i32,
        truncated: bool,
    },
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A reply not for this request (token mismatch) or an unrecognized `@type`.
    Unrecognized(String),
    /// The payload was not valid JSON or did not have the required shape.
    Malformed(String),
}

/// The decoded result of a correlated `deleteMessages` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The delete was acknowledged (`ok`).
    Ok,
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A reply not for this request or an unrecognized `@type`.
    Unrecognized(String),
    /// The payload was not valid JSON.
    Malformed(String),
}

// ---------------------------------------------------------------- commands

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// The chat's list changed; re-read [`ScheduledQueue::messages`].
    ListUpdated { chat_id: i64 },
    /// A cancel was acknowledged; the id was removed and a refresh issued.
    Cancelled { chat_id: i64, message_id: i64 },
    /// A cancel failed (or timed out); the id stays in the list.
    CancelFailed {
        chat_id: i64,
        message_id: i64,
        code: i32,
        message: String,
    },
    /// A fetch failed; the list is empty and the queue should be hidden/retried.
    FetchFailed { chat_id: i64, failure: FetchFailure },
    /// A schedule edit was acknowledged; the host should re-read [`ScheduledQueue::messages`] (a
    /// refresh is also issued by the coordinator when eligible).
    Edited {
        chat_id: i64,
        message_id: i64,
        kind: EditKind,
    },
    /// A schedule edit failed (or timed out); no local state was changed.
    EditFailed {
        chat_id: i64,
        message_id: i64,
        kind: EditKind,
        code: i32,
        message: String,
    },
}

// ---------------------------------------------------------------- builders

/// The pinned `getChatScheduledMessages` request body with an exact correlation `extra`.
pub fn get_scheduled_json(chat_id: i64, extra: &str) -> String {
    json!({
        "@type": "getChatScheduledMessages",
        "chat_id": chat_id,
        "@extra": extra,
    })
    .to_string()
}

/// The pinned `deleteMessages` request body that revokes `message_ids` (one-time delete).
pub fn delete_message_json(chat_id: i64, message_ids: &[i64], extra: &str) -> String {
    json!({
        "@type": "deleteMessages",
        "chat_id": chat_id,
        "message_ids": message_ids,
        "revoke": true,
        "@extra": extra,
    })
    .to_string()
}

/// The pinned `editMessageSchedulingState` request body.
///
/// `scheduling_state` is the exact `MessageSchedulingState` object, or `null` to send the message
/// immediately (per the schema doc: *"pass null to send the message immediately"*). For a
/// reschedule it must be `messageSchedulingStateSendAtDate`; the caller never passes a state for a
/// `messageSchedulingStateSendWhenVideoProcessed` message (the schema requires `null` there).
pub fn edit_scheduling_state_json(
    chat_id: i64,
    message_id: i64,
    scheduling_state: Value,
    extra: &str,
) -> String {
    json!({
        "@type": "editMessageSchedulingState",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "scheduling_state": scheduling_state,
    })
    .to_string()
}

/// The exact `messageSchedulingStateSendAtDate` scheduling-state object for a reschedule.
pub fn schedule_at_date_state(send_date: i64) -> Value {
    json!({
        "@type": "messageSchedulingStateSendAtDate",
        "send_date": send_date,
        "repeat_period": 0,
    })
}

/// The pinned `editMessageText` request body with the caller-supplied `formattedText` value.
///
/// `formatted_text` is the complete `formattedText` object (e.g. `{"@type":"formattedText",
/// "text": "...", "entities": [..]}`) so the host can pass rich text verbatim. `reply_markup` is
/// `null` (preserve the current one), and `link_preview_options`/`clear_draft` are the exact
/// `inputMessageText` defaults.
pub fn edit_message_text_json(
    chat_id: i64,
    message_id: i64,
    formatted_text: Value,
    extra: &str,
) -> String {
    json!({
        "@type": "editMessageText",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "reply_markup": null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": formatted_text,
            "link_preview_options": null,
            "clear_draft": false,
        },
    })
    .to_string()
}

// ---------------------------------------------------------------- parsers

/// Decode a raw reply into a [`FetchOutcome`]. `token` is the exact `@extra` the request used; a
/// reply whose `@extra` differs (when `token` is non-empty) is reported as `Unrecognized`, never
/// applied. `max_messages`/`max_text_len` bound the decode.
pub fn parse_messages(
    raw: &str,
    token: &str,
    max_messages: usize,
    max_text_len: usize,
) -> FetchOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return FetchOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !token.is_empty() && v.get("@extra").and_then(Value::as_str) != Some(token) {
        return FetchOutcome::Unrecognized(format!("expected @extra {token:?}"));
    }
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "error" => FetchOutcome::Error(parse_td_error(&v)),
        "messages" => {
            let total_count = v
                .get("total_count")
                .and_then(Value::as_i64)
                .map(|c| c.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
                .unwrap_or(0);
            let raw_messages = v.get("messages").and_then(Value::as_array);
            let raw_messages = match raw_messages {
                Some(a) => a,
                None => return FetchOutcome::Malformed("messages is not an array".to_string()),
            };
            let truncated = raw_messages.len() > max_messages;
            let mut messages = Vec::with_capacity(raw_messages.len().min(max_messages));
            for item in raw_messages.iter().take(max_messages) {
                if let Some(s) = parse_message(item, max_text_len) {
                    messages.push(s);
                }
            }
            FetchOutcome::Messages {
                messages,
                total_count,
                truncated,
            }
        }
        other => FetchOutcome::Unrecognized(other.to_string()),
    }
}

/// Decode a raw `deleteMessages` reply into a [`CancelOutcome`]. Only `ok`/`error` are recognized.
pub fn parse_cancel_reply(raw: &str, token: &str) -> CancelOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return CancelOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !token.is_empty() && v.get("@extra").and_then(Value::as_str) != Some(token) {
        return CancelOutcome::Unrecognized(format!("expected @extra {token:?}"));
    }
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "ok" => CancelOutcome::Ok,
        "error" => CancelOutcome::Error(parse_td_error(&v)),
        other => CancelOutcome::Unrecognized(other.to_string()),
    }
}

/// The decoded result of a correlated schedule-edit reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
    /// The edit was acknowledged. For `editMessageSchedulingState` this is an `ok`; for
    /// `editMessageText` it is the edited `message`. Either means the mutation succeeded.
    Ok,
    /// A correlated TDLib `error`.
    Error(TdError),
    /// A reply not for this request or an unrecognized `@type`.
    Unrecognized(String),
    /// The payload was not valid JSON.
    Malformed(String),
}

/// Decode a raw `editMessageSchedulingState` / `editMessageText` reply into an [`EditOutcome`].
/// Only `ok` (scheduling) and `message` (edit text) are recognized as success; anything else fails
/// closed. `token` is the exact `@extra` the request used; a mismatch is reported as `Unrecognized`.
pub fn parse_edit_reply(raw: &str, token: &str) -> EditOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return EditOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !token.is_empty() && v.get("@extra").and_then(Value::as_str) != Some(token) {
        return EditOutcome::Unrecognized(format!("expected @extra {token:?}"));
    }
    match v.get("@type").and_then(Value::as_str).unwrap_or("") {
        "ok" | "message" => EditOutcome::Ok,
        "error" => EditOutcome::Error(parse_td_error(&v)),
        other => EditOutcome::Unrecognized(other.to_string()),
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

fn parse_message(v: &Value, max_text_len: usize) -> Option<ScheduledItem> {
    let id = v.get("id").and_then(Value::as_i64)?;
    let time = parse_sched_time(v);
    let (text, full_text, kind, entities) = parse_content(v.get("content"), max_text_len);
    Some(ScheduledItem {
        id,
        text,
        full_text,
        time,
        kind,
        entities,
    })
}

fn parse_sched_time(v: &Value) -> SchedTime {
    let st = v.get("scheduling_state");
    let from_state = match st {
        Some(s) if s.is_object() => match s.get("@type").and_then(Value::as_str).unwrap_or("") {
            "messageSchedulingStateSendAtDate" => s
                .get("send_date")
                .and_then(Value::as_i64)
                .map(SchedTime::At)
                .unwrap_or(SchedTime::Unknown),
            "messageSchedulingStateSendWhenOnline" => SchedTime::WhenOnline,
            "messageSchedulingStateSendWhenVideoProcessed" => s
                .get("send_date")
                .and_then(Value::as_i64)
                .map(SchedTime::At)
                .unwrap_or(SchedTime::Unknown),
            _ => SchedTime::Unknown,
        },
        _ => SchedTime::Unknown,
    };
    match from_state {
        // Fall back to the message `date` only when no explicit schedule time was found.
        SchedTime::Unknown => v
            .get("date")
            .and_then(Value::as_i64)
            .map(SchedTime::At)
            .unwrap_or(SchedTime::Unknown),
        other => other,
    }
}

fn parse_content(
    content: Option<&Value>,
    max_text_len: usize,
) -> (String, String, SchedKind, Vec<TextEntity>) {
    let Some(content) = content else {
        return (String::new(), String::new(), SchedKind::Unknown, Vec::new());
    };
    let ct = content.get("@type").and_then(Value::as_str).unwrap_or("");
    if ct == "messageText" {
        let text = content
            .get("text")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        // The rich-text entities are carried so the host can prefill an "Edit text" form and
        // round-trip markup. Malformed entities are simply dropped (empty vector).
        let entities = content
            .get("text")
            .and_then(crate::telegram::rich_text::parse_formatted_text)
            .map(|ft| ft.entities)
            .unwrap_or_default();
        (
            truncate_chars(text, max_text_len),
            // The full, uncapped text is kept for editing; the capped `text` above is display-only.
            text.to_string(),
            SchedKind::Text,
            entities,
        )
    } else {
        let stub = stub_label(ct);
        (
            stub.to_string(),
            stub.to_string(),
            SchedKind::Other(stub),
            Vec::new(),
        )
    }
}

/// A safe human stub for non-text content. Unknown types fall back to a generic "message".
fn stub_label(content_type: &str) -> &'static str {
    match content_type {
        "messagePhoto" => "📷 Photo",
        "messageVideo" => "🎬 Video",
        "messageAnimation" => "🎞️ Animation",
        "messageDocument" => "📄 Document",
        "messageAudio" => "🎵 Audio",
        "messageVoiceNote" => "🎤 Voice message",
        "messageVideoNote" => "🎬 Video note",
        "messageSticker" => "💟 Sticker",
        "messagePoll" => "📊 Poll",
        "messageLocation" => "📍 Location",
        "messageVenue" => "📍 Venue",
        "messageLiveLocation" => "📍 Live location",
        "messageContact" => "👤 Contact",
        "messageGame" => "🎮 Game",
        "messageAnimatedEmoji" => "😀 Animated emoji",
        "messageDice" => "🎲 Dice",
        "messageExpiredPhoto" => "📷 Expired photo",
        "messageExpiredVideo" => "🎬 Expired video",
        "messageExpiredVoiceNote" => "🎤 Expired voice message",
        "messageExpiredVideoNote" => "🎬 Expired video note",
        _ => "📎 Message",
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars).collect();
    format!("{truncated}…")
}

/// Format a UTC Unix epoch as `YYYY-MM-DD HH:MM:SS`. `None` for an out-of-range epoch. Pure `std`.
pub fn format_utc(epoch: i64) -> Option<String> {
    let secs = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    if !((i64::MIN / 146_097)..=(i64::MAX / 146_097)).contains(&secs) {
        return None;
    }
    let (year, month, day) = civil_from_days(secs);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
    ))
}

/// Inverse of the civil-from-days conversion. Hinnant's public-domain algorithm.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// Inverse of [`civil_from_days`]: days since the Unix epoch for a proleptic-Gregorian civil date.
/// Hinnant's public-domain algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Validate a reschedule `send_date` (UTC Unix seconds) against `now_unix`: it must be strictly in
/// the future and no more than [`MAX_AHEAD_SECS`] (365 days) ahead. Returns an `Err` with a human
/// reason otherwise. Pure; no state and no clock.
pub fn validate_reschedule_date(send_date: i64, now_unix: i64) -> Result<(), String> {
    if send_date <= now_unix {
        return Err("schedule time is in the past".to_string());
    }
    if send_date > now_unix + MAX_AHEAD_SECS {
        return Err("schedule time is more than 365 days ahead".to_string());
    }
    Ok(())
}

/// Format a UTC Unix epoch plus a local `utc_offset_secs` into a local wall-clock `YYYY-MM-DD HH:MM`
/// string (the picker's field shape). `None` when the epoch is out of the representable range.
pub fn format_local(epoch: i64, utc_offset_secs: i64) -> Option<String> {
    let local = epoch + utc_offset_secs;
    let secs = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    if !((i64::MIN / 146_097)..=(i64::MAX / 146_097)).contains(&secs) {
        return None;
    }
    let (year, month, day) = civil_from_days(secs);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}"
    ))
}

/// Parse a local wall-clock datetime `"YYYY-MM-DD HH:MM"` into a UTC Unix epoch (seconds). The
/// wall-clock value is interpreted as local time given `utc_offset_secs`, so the result is
/// `wall_clock_seconds - utc_offset_secs`. Rejects malformed strings, out-of-range hours/minutes and
/// impossible dates. Pure; no state and no clock.
pub fn parse_local_datetime(input: &str, utc_offset_secs: i64) -> Result<i64, String> {
    let input = input.trim();
    let (date, time) = input
        .split_once(' ')
        .ok_or("expected \"YYYY-MM-DD HH:MM\"")?;
    let mut date_parts = date.trim().split('-');
    let y = parse_date_component(date_parts.next(), "year")?;
    let m = parse_date_component(date_parts.next(), "month")?;
    let d = parse_date_component(date_parts.next(), "day")?;
    if date_parts.next().is_some() {
        return Err("expected \"YYYY-MM-DD HH:MM\"".to_string());
    }
    let mut time_parts = time.trim().split(':');
    let hh = parse_date_component(time_parts.next(), "hour")?;
    let mm = parse_date_component(time_parts.next(), "minute")?;
    if time_parts.next().is_some() {
        return Err("expected \"YYYY-MM-DD HH:MM\"".to_string());
    }
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
        return Err("time out of range".to_string());
    }
    if !(1..=12).contains(&m) || !(1..=days_in_month(y, m)).contains(&d) {
        return Err("date out of range".to_string());
    }
    let days = days_from_civil(y, m, d);
    Ok(days * 86_400 + hh * 3_600 + mm * 60 - utc_offset_secs)
}

fn parse_date_component(s: Option<&str>, what: &str) -> Result<i64, String> {
    s.and_then(|x| x.parse::<i64>().ok())
        .ok_or_else(|| format!("expected a numeric {what}"))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

// ---------------------------------------------------------------- coordinator

struct ChatState {
    eligible: bool,
    open: bool,
    status: ListStatus,
    items: Vec<ScheduledItem>,
}

impl ChatState {
    fn new(eligible: bool) -> Self {
        ChatState {
            eligible,
            open: false,
            status: ListStatus::NotLoaded,
            items: Vec::new(),
        }
    }
}

struct PendingFetch {
    chat_id: i64,
    epoch: AuthEpoch,
    deadline: Instant,
    token: String,
}

struct PendingCancel {
    chat_id: i64,
    message_id: i64,
    epoch: AuthEpoch,
    deadline: Instant,
    token: String,
}

struct PendingEdit {
    chat_id: i64,
    message_id: i64,
    kind: EditKind,
    epoch: AuthEpoch,
    deadline: Instant,
    token: String,
}

/// The scheduled-queue coordinator. All inputs are applied through public methods, each returning
/// the [`Command`]s the change implies. It is neither send- nor render-aware.
pub struct ScheduledQueue {
    cfg: Config,
    ready: bool,
    epoch: AuthEpoch,
    chats: HashMap<i64, ChatState>,
    pending_fetches: HashMap<String, PendingFetch>,
    pending_cancels: HashMap<String, PendingCancel>,
    pending_edits: HashMap<String, PendingEdit>,
    next_token: u64,
}

impl Default for ScheduledQueue {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl ScheduledQueue {
    pub fn new(cfg: Config) -> Self {
        ScheduledQueue {
            cfg,
            ready: false,
            epoch: AuthEpoch(0),
            chats: HashMap::new(),
            pending_fetches: HashMap::new(),
            pending_cancels: HashMap::new(),
            pending_edits: HashMap::new(),
            next_token: 0,
        }
    }

    // ------------------------------------------------------------- queries

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn pending_cancel_count(&self) -> usize {
        self.pending_cancels.len()
    }

    #[cfg(test)]
    pub fn pending_edit_count(&self) -> usize {
        self.pending_edits.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_fetches
            .values()
            .map(|f| f.deadline)
            .chain(self.pending_cancels.values().map(|c| c.deadline))
            .chain(self.pending_edits.values().map(|e| e.deadline))
            .min()
    }

    pub fn is_eligible(&self, chat_id: i64) -> bool {
        self.chats.get(&chat_id).is_some_and(|c| c.eligible)
    }

    pub fn status(&self, chat_id: i64) -> ListStatus {
        self.chats
            .get(&chat_id)
            .map_or(ListStatus::NotLoaded, |c| c.status.clone())
    }

    pub fn fetch_in_flight(&self, chat_id: i64) -> bool {
        self.pending_fetches.values().any(|f| f.chat_id == chat_id)
    }

    /// Whether **any** per-message mutation (cancel, send-now, reschedule or edit) is in flight for
    /// this exact message. All such mutations are mutually exclusive: while one is pending, no other
    /// cancel/reschedule/send-now/edit may be dispatched for the same message, and the UI row is
    /// disabled. This is the single gate.
    pub fn mutation_in_flight(&self, chat_id: i64, message_id: i64) -> bool {
        self.pending_cancels
            .values()
            .any(|c| c.chat_id == chat_id && c.message_id == message_id)
            || self
                .pending_edits
                .values()
                .any(|e| e.chat_id == chat_id && e.message_id == message_id)
    }

    /// A typed display snapshot of the chat's last successful list (empty if none/failed).
    pub fn messages(&self, chat_id: i64) -> Vec<ScheduledItem> {
        match self.chats.get(&chat_id) {
            Some(c) => c.items.clone(),
            None => Vec::new(),
        }
    }

    /// Whether `message_id` may be cancelled: it is the exact positive server id of a message in
    /// the chat's last **successful** list.
    pub fn is_cancellable(&self, chat_id: i64, message_id: i64) -> bool {
        message_id > 0
            && self.chats.get(&chat_id).is_some_and(|c| {
                c.status == ListStatus::Success && c.items.iter().any(|i| i.id == message_id)
            })
    }

    // ------------------------------------------------------ auth lifecycle

    /// Mark auth as not ready. In-flight reads/cancels are dropped and every tracked chat is reset
    /// ([`ListStatus::NotLoaded`], empty list) so nothing from a previous session leaks in.
    pub fn set_auth_not_ready(&mut self) {
        self.ready = false;
        self.pending_fetches.clear();
        self.pending_cancels.clear();
        self.pending_edits.clear();
        for chat in self.chats.values_mut() {
            chat.status = ListStatus::NotLoaded;
            chat.items.clear();
        }
    }

    /// Mark auth as ready and advance to a new epoch, discarding all prior state and re-issuing a
    /// read for every open, eligible chat. Returns the request commands to send.
    pub fn set_auth_ready(&mut self, now: Instant) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending_fetches.clear();
        self.pending_cancels.clear();
        self.pending_edits.clear();
        for chat in self.chats.values_mut() {
            chat.status = ListStatus::NotLoaded;
            chat.items.clear();
        }
        let open_eligible: Vec<i64> = self
            .chats
            .iter()
            .filter(|(_, c)| c.open && c.eligible)
            .map(|(id, _)| *id)
            .collect();
        let mut cmds = Vec::new();
        for chat_id in open_eligible {
            cmds.extend(self.begin_fetch(chat_id, now));
        }
        cmds
    }

    // ------------------------------------------------------ chat lifecycle

    /// Register/update a chat. `eligible` is the host's regular-private gate result
    /// ([`is_regular_private`]). Returns the recorded eligibility.
    pub fn register_chat(&mut self, chat_id: i64, eligible: bool) -> bool {
        if !self.chats.contains_key(&chat_id) && self.chats.len() >= self.cfg.max_tracked_chats {
            self.evict_one_chat();
        }
        self.chats
            .entry(chat_id)
            .or_insert_with(|| ChatState::new(eligible))
            .eligible = eligible;
        eligible
    }

    /// Forget a chat entirely (e.g. it was removed). In-flight reads/cancels/edits for it are dropped.
    pub fn unregister_chat(&mut self, chat_id: i64) {
        self.pending_fetches.retain(|_, f| f.chat_id != chat_id);
        self.pending_cancels.retain(|_, c| c.chat_id != chat_id);
        self.pending_edits.retain(|_, e| e.chat_id != chat_id);
        self.chats.remove(&chat_id);
    }

    /// Notify that a chat was opened. If ready and eligible and no read is in flight, issues a read
    /// (a re-open refreshes the queue). Returns the request commands to send.
    pub fn on_chat_opened(&mut self, chat_id: i64, now: Instant) -> Vec<Command> {
        let eligible = {
            let chat = self
                .chats
                .entry(chat_id)
                .or_insert_with(|| ChatState::new(false));
            chat.open = true;
            chat.eligible
        };
        if self.ready && eligible && !self.fetch_in_flight(chat_id) {
            self.begin_fetch(chat_id, now)
        } else {
            Vec::new()
        }
    }

    /// Force a re-read of the chat's queue. Returns the request commands to send (empty if a read
    /// is already in flight or the chat is not ready/eligible).
    pub fn refresh(&mut self, chat_id: i64, now: Instant) -> Vec<Command> {
        if self.ready && self.is_eligible(chat_id) && !self.fetch_in_flight(chat_id) {
            self.begin_fetch(chat_id, now)
        } else {
            Vec::new()
        }
    }

    /// Request cancellation of one scheduled message. This is the **confirm-the-user-first** entry
    /// point: it never modifies the list (no optimistic removal). It only dispatches when `id` is a
    /// positive exact server id present in the chat's last successful list; otherwise it is a no-op.
    pub fn request_cancel(&mut self, chat_id: i64, message_id: i64, now: Instant) -> Vec<Command> {
        if !self.is_cancellable(chat_id, message_id) {
            return Vec::new();
        }
        if self.mutation_in_flight(chat_id, message_id) {
            return Vec::new();
        }
        let token = self.fresh_token();
        let deadline = now + self.cfg.cancel_timeout;
        self.insert_cancel(
            token.clone(),
            PendingCancel {
                chat_id,
                message_id,
                epoch: self.epoch,
                deadline,
                token: token.clone(),
            },
        );
        vec![Command::Send(delete_message_json(
            chat_id,
            &[message_id],
            &token,
        ))]
    }

    /// Reschedule a scheduled message to an absolute UTC Unix `send_date` (seconds).
    ///
    /// Refuses to dispatch when the date is not strictly in the future and no more than 365 days
    /// ahead of `now_unix` (see [`validate_reschedule_date`]), when the message id is not known, or
    /// when an edit is already in flight for it. Never mutates the local list; a successful ack
    /// triggers a re-read instead.
    pub fn request_reschedule(
        &mut self,
        chat_id: i64,
        message_id: i64,
        send_date: i64,
        now_unix: i64,
        now: Instant,
    ) -> Vec<Command> {
        if validate_reschedule_date(send_date, now_unix).is_err() {
            return Vec::new();
        }
        if !self.is_cancellable(chat_id, message_id) || self.mutation_in_flight(chat_id, message_id)
        {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.begin_ordered_edit(
            chat_id,
            message_id,
            EditKind::Reschedule,
            edit_scheduling_state_json(
                chat_id,
                message_id,
                schedule_at_date_state(send_date),
                &token,
            ),
            token,
            now,
        )
    }

    /// "Send now": request `editMessageSchedulingState` with a `null` scheduling state.
    ///
    /// Per the schema doc comment this sends the message immediately. Refuses when the id is not
    /// known or an edit is already in flight. Never mutates the local list; a successful ack
    /// triggers a re-read instead.
    pub fn request_send_now(
        &mut self,
        chat_id: i64,
        message_id: i64,
        now: Instant,
    ) -> Vec<Command> {
        if !self.is_cancellable(chat_id, message_id) || self.mutation_in_flight(chat_id, message_id)
        {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.begin_ordered_edit(
            chat_id,
            message_id,
            EditKind::SendNow,
            edit_scheduling_state_json(chat_id, message_id, Value::Null, &token),
            token,
            now,
        )
    }

    /// Replace the body of a scheduled message via `editMessageText`.
    ///
    /// `formatted_text` is the complete caller-supplied `formattedText` value (rich text supported).
    /// Refuses when the id is not known or an edit is already in flight. Never mutates the local
    /// list; a successful ack triggers a re-read instead.
    pub fn request_edit_text(
        &mut self,
        chat_id: i64,
        message_id: i64,
        formatted_text: Value,
        now: Instant,
    ) -> Vec<Command> {
        if !self.is_cancellable(chat_id, message_id) || self.mutation_in_flight(chat_id, message_id)
        {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.begin_ordered_edit(
            chat_id,
            message_id,
            EditKind::EditText,
            edit_message_text_json(chat_id, message_id, formatted_text, &token),
            token,
            now,
        )
    }

    /// Insert the pending edit record and return the request command. Purely internal: the payload
    /// already carries the exact `token`.
    fn begin_ordered_edit(
        &mut self,
        chat_id: i64,
        message_id: i64,
        kind: EditKind,
        payload: String,
        token: String,
        now: Instant,
    ) -> Vec<Command> {
        let deadline = now + self.cfg.edit_timeout;
        self.insert_edit(
            token.clone(),
            PendingEdit {
                chat_id,
                message_id,
                kind,
                epoch: self.epoch,
                deadline,
                token: token.clone(),
            },
        );
        vec![Command::Send(payload)]
    }

    // ------------------------------------------------------ reply routing

    /// Route a raw TDLib reply. Correlation is exact: only a reply whose `@extra` matches an
    /// outstanding read/cancel/edit issued under the current epoch is applied; everything else is
    /// ignored. `now` is the current instant, used only for deadline enforcement on a late reply.
    pub fn on_reply(&mut self, raw: &str, now: Instant) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let extra = extra.to_string();
        if let Some(fetch) = self.pending_fetches.remove(&extra) {
            return self.resolve_fetch(fetch, &v, now);
        }
        if let Some(cancel) = self.pending_cancels.remove(&extra) {
            return self.resolve_cancel(cancel, &v, now);
        }
        if let Some(edit) = self.pending_edits.remove(&extra) {
            return self.resolve_edit(edit, &v, now);
        }
        Vec::new()
    }

    /// Advance the clock and enforce correlated deadlines. An overdue read fails the chat (timeout)
    /// and clears it; an overdue cancel is dropped as a failure. Returns the commands to run.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();

        let overdue_fetch: Vec<String> = self
            .pending_fetches
            .iter()
            .filter(|(_, f)| f.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_fetch {
            if let Some(f) = self.pending_fetches.remove(&token)
                && f.epoch == self.epoch
            {
                cmds.extend(self.apply_fetch_failure(f.chat_id, FetchFailure::Timeout));
            }
        }

        let overdue_cancel: Vec<String> = self
            .pending_cancels
            .iter()
            .filter(|(_, c)| c.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_cancel {
            if let Some(c) = self.pending_cancels.remove(&token)
                && c.epoch == self.epoch
            {
                cmds.push(Command::CancelFailed {
                    chat_id: c.chat_id,
                    message_id: c.message_id,
                    code: -1,
                    message: "cancel timed out".to_string(),
                });
            }
        }

        let overdue_edit: Vec<String> = self
            .pending_edits
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_edit {
            if let Some(e) = self.pending_edits.remove(&token)
                && e.epoch == self.epoch
            {
                cmds.push(Command::EditFailed {
                    chat_id: e.chat_id,
                    message_id: e.message_id,
                    kind: e.kind,
                    code: -1,
                    message: "edit timed out".to_string(),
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

    fn insert_fetch(&mut self, token: String, fetch: PendingFetch) {
        if self.pending_fetches.len() >= self.cfg.max_pending_fetches
            && !self.pending_fetches.contains_key(&token)
            && let Some(oldest) = self
                .pending_fetches
                .iter()
                .min_by_key(|(_, f)| f.deadline)
                .map(|(k, _)| k.clone())
        {
            self.pending_fetches.remove(&oldest);
        }
        self.pending_fetches.insert(token, fetch);
    }

    fn insert_cancel(&mut self, token: String, cancel: PendingCancel) {
        if self.pending_cancels.len() >= self.cfg.max_pending_cancels
            && !self.pending_cancels.contains_key(&token)
            && let Some(oldest) = self
                .pending_cancels
                .iter()
                .min_by_key(|(_, c)| c.deadline)
                .map(|(k, _)| k.clone())
        {
            self.pending_cancels.remove(&oldest);
        }
        self.pending_cancels.insert(token, cancel);
    }

    fn insert_edit(&mut self, token: String, edit: PendingEdit) {
        if self.pending_edits.len() >= self.cfg.max_pending_cancels
            && !self.pending_edits.contains_key(&token)
            && let Some(oldest) = self
                .pending_edits
                .iter()
                .min_by_key(|(_, e)| e.deadline)
                .map(|(k, _)| k.clone())
        {
            self.pending_edits.remove(&oldest);
        }
        self.pending_edits.insert(token, edit);
    }

    fn begin_fetch(&mut self, chat_id: i64, now: Instant) -> Vec<Command> {
        let token = self.fresh_token();
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = ListStatus::Pending;
        }
        self.insert_fetch(
            token.clone(),
            PendingFetch {
                chat_id,
                epoch: self.epoch,
                deadline: now + self.cfg.fetch_timeout,
                token: token.clone(),
            },
        );
        vec![Command::Send(get_scheduled_json(chat_id, &token))]
    }

    fn resolve_fetch(&mut self, fetch: PendingFetch, v: &Value, now: Instant) -> Vec<Command> {
        if fetch.epoch != self.epoch {
            // Stale request: discard, do not apply.
            return Vec::new();
        }
        if fetch.deadline <= now {
            return self.apply_fetch_failure(fetch.chat_id, FetchFailure::Timeout);
        }
        if v["@type"] == "messages"
            && !v["messages"].as_array().is_some_and(|rows| {
                let mut seen = std::collections::HashSet::new();
                rows.iter().take(self.cfg.max_messages).all(|row| {
                    row["@type"] == "message"
                        && row["chat_id"].as_i64() == Some(fetch.chat_id)
                        && row["id"].as_i64().is_some_and(|id| {
                            (1..=(1_i64 << 53) - 1).contains(&id) && seen.insert(id)
                        })
                        && matches!(
                            row["scheduling_state"]["@type"].as_str(),
                            Some(
                                "messageSchedulingStateSendAtDate"
                                    | "messageSchedulingStateSendWhenOnline"
                                    | "messageSchedulingStateSendWhenVideoProcessed"
                            )
                        )
                })
            })
        {
            return self.apply_fetch_failure(
                fetch.chat_id,
                FetchFailure::Malformed("Invalid scheduled messages".to_string()),
            );
        }
        let raw = v.to_string();
        match parse_messages(
            &raw,
            &fetch.token,
            self.cfg.max_messages,
            self.cfg.max_text_len,
        ) {
            FetchOutcome::Messages { messages, .. } => self.apply_success(fetch.chat_id, messages),
            FetchOutcome::Error(e) => {
                self.apply_fetch_failure(fetch.chat_id, FetchFailure::Error(e))
            }
            FetchOutcome::Unrecognized(kind) => {
                self.apply_fetch_failure(fetch.chat_id, FetchFailure::Unrecognized(kind))
            }
            FetchOutcome::Malformed(reason) => {
                self.apply_fetch_failure(fetch.chat_id, FetchFailure::Malformed(reason))
            }
        }
    }

    fn resolve_cancel(&mut self, cancel: PendingCancel, v: &Value, now: Instant) -> Vec<Command> {
        if cancel.epoch != self.epoch {
            return Vec::new();
        }
        if cancel.deadline <= now {
            return vec![Command::CancelFailed {
                chat_id: cancel.chat_id,
                message_id: cancel.message_id,
                code: -1,
                message: "cancel timed out".to_string(),
            }];
        }
        let raw = v.to_string();
        match parse_cancel_reply(&raw, &cancel.token) {
            CancelOutcome::Ok => {
                // Authoritative ack: remove the id (not optimistically) and refresh the list so the
                // count/order is re-synced from the server rather than trusted locally.
                if let Some(chat) = self.chats.get_mut(&cancel.chat_id) {
                    chat.items.retain(|i| i.id != cancel.message_id);
                }
                let mut cmds = vec![Command::Cancelled {
                    chat_id: cancel.chat_id,
                    message_id: cancel.message_id,
                }];
                if self.ready
                    && self.is_eligible(cancel.chat_id)
                    && !self.fetch_in_flight(cancel.chat_id)
                {
                    cmds.extend(self.begin_fetch(cancel.chat_id, now));
                }
                cmds
            }
            CancelOutcome::Error(e) => vec![Command::CancelFailed {
                chat_id: cancel.chat_id,
                message_id: cancel.message_id,
                code: e.code,
                message: e.message,
            }],
            CancelOutcome::Unrecognized(other) => vec![Command::CancelFailed {
                chat_id: cancel.chat_id,
                message_id: cancel.message_id,
                code: -1,
                message: format!("unrecognized cancel reply: {other}"),
            }],
            CancelOutcome::Malformed(reason) => vec![Command::CancelFailed {
                chat_id: cancel.chat_id,
                message_id: cancel.message_id,
                code: -1,
                message: format!("malformed cancel reply: {reason}"),
            }],
        }
    }

    fn resolve_edit(&mut self, edit: PendingEdit, v: &Value, now: Instant) -> Vec<Command> {
        if edit.epoch != self.epoch {
            // Stale request: discard, do not apply.
            return Vec::new();
        }
        if edit.deadline <= now {
            return vec![Command::EditFailed {
                chat_id: edit.chat_id,
                message_id: edit.message_id,
                kind: edit.kind,
                code: -1,
                message: "edit timed out".to_string(),
            }];
        }
        let raw = v.to_string();
        match parse_edit_reply(&raw, &edit.token) {
            EditOutcome::Ok => {
                // Authoritative ack. No optimistic mutation: we never touch the local list here;
                // instead we re-read it so the count/order/text come from the server. This covers
                // "send now" (the message leaves), reschedule (the time changes) and edit-text (the
                // body changes) uniformly.
                let mut cmds = vec![Command::Edited {
                    chat_id: edit.chat_id,
                    message_id: edit.message_id,
                    kind: edit.kind,
                }];
                if self.ready
                    && self.is_eligible(edit.chat_id)
                    && !self.fetch_in_flight(edit.chat_id)
                {
                    cmds.extend(self.begin_fetch(edit.chat_id, now));
                }
                cmds
            }
            EditOutcome::Error(e) => vec![Command::EditFailed {
                chat_id: edit.chat_id,
                message_id: edit.message_id,
                kind: edit.kind,
                code: e.code,
                message: e.message,
            }],
            EditOutcome::Unrecognized(other) => vec![Command::EditFailed {
                chat_id: edit.chat_id,
                message_id: edit.message_id,
                kind: edit.kind,
                code: -1,
                message: format!("unrecognized edit reply: {other}"),
            }],
            EditOutcome::Malformed(reason) => vec![Command::EditFailed {
                chat_id: edit.chat_id,
                message_id: edit.message_id,
                kind: edit.kind,
                code: -1,
                message: format!("malformed edit reply: {reason}"),
            }],
        }
    }

    fn apply_success(&mut self, chat_id: i64, messages: Vec<ScheduledItem>) -> Vec<Command> {
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = ListStatus::Success;
            chat.items = messages;
        }
        vec![Command::ListUpdated { chat_id }]
    }

    fn apply_fetch_failure(&mut self, chat_id: i64, failure: FetchFailure) -> Vec<Command> {
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = ListStatus::Failed(failure.clone());
            chat.items.clear();
        }
        vec![Command::FetchFailed { chat_id, failure }]
    }

    fn evict_one_chat(&mut self) {
        // Prefer a closed chat; otherwise the oldest-inserted chat.
        let target = self
            .chats
            .iter()
            .find(|(_, c)| !c.open)
            .map(|(id, _)| *id)
            .or_else(|| self.chats.keys().next().copied());
        if let Some(chat_id) = target {
            self.pending_fetches.retain(|_, f| f.chat_id != chat_id);
            self.pending_cancels.retain(|_, c| c.chat_id != chat_id);
            self.pending_edits.retain(|_, e| e.chat_id != chat_id);
            self.chats.remove(&chat_id);
        }
    }
}

// ---------------------------------------------------------------- reschedule UI

/// A typed user intent produced by [`reschedule_ui`]; the host performs it against the coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescheduleAction {
    /// No action this frame.
    None,
    /// Apply the chosen absolute UTC Unix `send_date`.
    Apply { send_date: i64 },
    /// Send the message now (`editMessageSchedulingState` with a null scheduling state).
    SendNow,
}

/// Transient egui state for the reschedule form (one instance per message being rescheduled).
#[derive(Debug, Clone, Default)]
pub struct RescheduleUiState {
    /// `YYYY-MM-DD` local wall-clock date field.
    pub date: String,
    /// `HH:MM` local wall-clock time field.
    pub time: String,
}

impl RescheduleUiState {
    /// Initialize the date/time fields from an existing schedule timestamp.
    #[must_use]
    pub fn from_ts(ts: i64, utc_offset_secs: i64) -> Self {
        match format_local(ts, utc_offset_secs) {
            Some(f) => {
                let (date, time) = f.split_once(' ').unwrap_or((f.as_str(), "00:00"));
                Self {
                    date: date.to_string(),
                    time: time.to_string(),
                }
            }
            None => Self::default(),
        }
    }

    fn set_datetime(&mut self, ts: i64, utc_offset_secs: i64) {
        if let Some((date, time)) = format_local(ts, utc_offset_secs).and_then(|f| {
            f.split_once(' ')
                .map(|(d, t)| (d.to_string(), t.to_string()))
        }) {
            self.date = date;
            self.time = time;
        }
    }
}

/// Render the egui reschedule form.
///
/// `utc_offset_secs` is the local UTC offset used for the wall-clock fields; `now_unix` is the
/// current UTC Unix epoch (whose instant is owned by the host) used only for the quick presets and to
/// prefill empty fields. The form is **read-only about the coordinator**: it returns a typed
/// [`RescheduleAction`] that the host then applies via [`ScheduledQueue::request_reschedule`] /
/// [`ScheduledQueue::request_send_now`]. Nothing is sent here.
pub fn reschedule_ui(
    ui: &mut egui::Ui,
    state: &mut RescheduleUiState,
    utc_offset_secs: i64,
    now_unix: i64,
) -> RescheduleAction {
    let mut action = RescheduleAction::None;

    ui.horizontal(|ui| {
        ui.label("Schedule:");
        ui.add(
            egui::TextEdit::singleline(&mut state.date)
                .hint_text("YYYY-MM-DD")
                .desired_width(110.0),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.time)
                .hint_text("HH:MM")
                .desired_width(60.0),
        );
    });

    ui.horizontal(|ui| {
        if ui
            .button("+1 h")
            .on_hover_text("Set the schedule to one hour from now")
            .clicked()
        {
            state.set_datetime(now_unix + 3_600, utc_offset_secs);
        }
        if ui
            .button("Tomorrow 09:00")
            .on_hover_text("Set the schedule to tomorrow at 09:00 local")
            .clicked()
        {
            let local_now = now_unix + utc_offset_secs;
            let local_days = local_now.div_euclid(86_400);
            let tomorrow_09_local = (local_days + 1) * 86_400 + 9 * 3_600;
            state.set_datetime(tomorrow_09_local - utc_offset_secs, utc_offset_secs);
        }
        if ui.button("Now").clicked() {
            state.set_datetime(now_unix, utc_offset_secs);
        }
    });

    let full = format!("{} {}", state.date.trim(), state.time.trim());
    let parsed = parse_local_datetime(&full, utc_offset_secs);

    ui.horizontal(|ui| {
        if ui
            .add_enabled(parsed.is_ok(), egui::Button::new("Apply"))
            .on_hover_text("Reschedule to the chosen local date/time")
            .clicked()
            && let Ok(send_date) = parsed
        {
            action = RescheduleAction::Apply { send_date };
        }
        if ui
            .button("Send now")
            .on_hover_text("Send the scheduled message immediately")
            .clicked()
        {
            action = RescheduleAction::SendNow;
        }
    });

    if let Err(err) = parsed {
        ui.weak(err);
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::ChatKind;

    fn cfg() -> Config {
        Config::default()
    }

    fn chat_id(id: i64, eligible: bool) -> ScheduledQueue {
        let mut q = ScheduledQueue::new(cfg());
        q.register_chat(id, eligible);
        q
    }

    fn fetch_reply(extra: &str, messages: Vec<Value>) -> String {
        json!({
            "@type": "messages",
            "@extra": extra,
            "total_count": messages.len(),
            "messages": messages,
        })
        .to_string()
    }

    fn text_msg(id: i64, send_date: i64) -> Value {
        json!({
            "@type":"message",
            "chat_id":10,
            "id": id,
            "date": send_date,
            "scheduling_state": {"@type": "messageSchedulingStateSendAtDate", "send_date": send_date, "repeat_period": 0},
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hello", "entities": []}},
        })
    }

    fn photo_msg(id: i64) -> Value {
        json!({
            "@type":"message",
            "chat_id":10,
            "id": id,
            "date": 1_752_000_000,
            "scheduling_state": {"@type": "messageSchedulingStateSendWhenOnline"},
            "content": {"@type": "messagePhoto", "caption": {"@type": "formattedText", "text": "cap", "entities": []}},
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

    #[test]
    fn gate_only_regular_private() {
        assert!(is_regular_private(ChatKind::Private));
        assert!(!is_regular_private(ChatKind::Secret {
            secret_chat_id: 0,
            user_id: 0,
        }));
        assert!(!is_regular_private(ChatKind::BasicGroup));
        assert!(!is_regular_private(ChatKind::Supergroup {
            is_channel: false
        }));
        assert!(!is_regular_private(ChatKind::Unknown));
    }

    #[test]
    fn request_json_is_exact() {
        let g = get_scheduled_json(5, "fzsq0");
        let v: Value = serde_json::from_str(&g).unwrap();
        assert_eq!(v["@type"], "getChatScheduledMessages");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["@extra"], "fzsq0");

        let d = delete_message_json(5, &[7], "fzsq0");
        let v: Value = serde_json::from_str(&d).unwrap();
        assert_eq!(v["@type"], "deleteMessages");
        assert_eq!(v["message_ids"], json!([7]));
        assert_eq!(v["revoke"], true);
        assert_eq!(v["@extra"], "fzsq0");
    }

    #[test]
    fn parse_messages_decodes_text_and_other_stub() {
        let raw = fetch_reply("fzsq0", vec![text_msg(11, 1_752_000_100), photo_msg(12)]);
        let out = parse_messages(&raw, "fzsq0", 100, 256);
        let FetchOutcome::Messages {
            messages,
            total_count,
            ..
        } = out
        else {
            panic!("expected messages, got {out:?}");
        };
        assert_eq!(total_count, 2);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, 11);
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[0].kind, SchedKind::Text);
        assert_eq!(messages[0].time, SchedTime::At(1_752_000_100));
        assert_eq!(messages[1].id, 12);
        assert_eq!(messages[1].kind, SchedKind::Other("📷 Photo"));
        assert_eq!(messages[1].time, SchedTime::WhenOnline);
    }

    #[test]
    fn parse_messages_bounds_truncation_and_errors() {
        // Too many messages -> truncated.
        let msgs: Vec<Value> = (1..=5).map(|i| text_msg(i, 1_752_000_000)).collect();
        let raw = fetch_reply("fzsq0", msgs);
        let out = parse_messages(&raw, "fzsq0", 3, 256);
        let FetchOutcome::Messages {
            messages,
            truncated,
            ..
        } = out
        else {
            panic!("expected messages");
        };
        assert_eq!(messages.len(), 3);
        assert!(truncated);

        // Token mismatch -> unrecognized, never applied.
        let out = parse_messages(&raw, "fzsqX", 3, 256);
        assert!(matches!(out, FetchOutcome::Unrecognized(_)));

        // Correlated error.
        let err = json!({"@type":"error","@extra":"fzsq0","code":500,"message":"boom"}).to_string();
        let out = parse_messages(&err, "fzsq0", 3, 256);
        assert!(
            matches!(out, FetchOutcome::Error(TdError { code: 500, message }) if message == "boom")
        );

        // Malformed JSON.
        let out = parse_messages("{", "fzsq0", 3, 256);
        assert!(matches!(out, FetchOutcome::Malformed(_)));
    }

    #[test]
    fn text_is_capped_on_char_boundary() {
        let long = "x".repeat(300);
        let raw = fetch_reply(
            "fzsq0",
            vec![json!({
                "id": 1,
                "date": 1_752_000_000,
                "scheduling_state": {"@type": "messageSchedulingStateSendWhenOnline"},
                "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": long, "entities": []}},
            })],
        );
        let out = parse_messages(&raw, "fzsq0", 100, 64);
        let FetchOutcome::Messages { messages, .. } = out else {
            panic!("expected messages");
        };
        assert_eq!(messages[0].text.chars().count(), 65); // 64 chars + ellipsis
        assert!(messages[0].text.ends_with('…'));
    }

    /// Editing a scheduled message must use the full, uncapped text plus the retained entities —
    /// never the display-capped `text` (which would silently cut a long body and drop entities).
    #[test]
    fn scheduled_edit_uses_full_text_and_entities() {
        let long = format!("{} tail", "x".repeat(300));
        let raw = fetch_reply(
            "fzsq0",
            vec![json!({
                "id": 1,
                "date": 1_752_000_000,
                "scheduling_state": {"@type": "messageSchedulingStateSendWhenOnline"},
                "content": {"@type": "messageText", "text": {
                    "@type": "formattedText",
                    "text": long,
                    "entities": [{"@type":"textEntity","offset":0,"length":5,
                        "type":{"@type":"textEntityTypeBold"}}],
                }},
            })],
        );
        let out = parse_messages(&raw, "fzsq0", 100, 64);
        let FetchOutcome::Messages { messages, .. } = out else {
            panic!("expected messages");
        };
        let item = &messages[0];
        // Display text is still capped for the list, but the edit path gets the complete body.
        assert_eq!(item.text.chars().count(), 65, "display text stays capped");
        assert_eq!(item.full_text, long, "the edit source is never truncated");
        assert!(
            !item.entities.is_empty(),
            "the bold entity must be retained for editing"
        );
        // Round-tripping the full text + entities yields markup that preserves the bold marker.
        let ft = crate::telegram::rich_text::FormattedText {
            text: item.full_text.clone(),
            entities: item.entities.clone(),
        };
        let markup = crate::telegram::rich_text::to_markup(&ft);
        assert!(
            markup.contains("**"),
            "the full text + entities must round-trip to bold markup"
        );
        assert!(item.editable_text(), "text content is editable");
    }

    /// The "Edit text" affordance is only offered for text content, never for a photo/video stub.
    #[test]
    fn edit_only_offered_for_text_content() {
        let raw = fetch_reply("fzsq0", vec![photo_msg(12)]);
        let out = parse_messages(&raw, "fzsq0", 100, 256);
        let FetchOutcome::Messages { messages, .. } = out else {
            panic!("expected messages");
        };
        assert!(
            !messages[0].editable_text(),
            "a photo scheduled message must not offer an Edit-text affordance"
        );
    }

    #[test]
    fn fetch_only_when_ready_eligible_and_open() {
        let now = Instant::now();
        let mut q = ScheduledQueue::new(cfg());
        q.register_chat(10, true);
        assert!(
            q.on_chat_opened(10, now).is_empty(),
            "not ready -> no fetch"
        );

        q.set_auth_ready(now);
        // Ineligible: no fetch.
        let mut q2 = ScheduledQueue::new(cfg());
        q2.register_chat(11, false);
        q2.set_auth_ready(now);
        assert!(q2.on_chat_opened(11, now).is_empty());

        q.register_chat(12, true);
        let cmds = q.on_chat_opened(12, now);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            send_type(&cmds[0]).as_deref(),
            Some("getChatScheduledMessages")
        );
        assert!(send_extra(&cmds[0]).unwrap().starts_with(TOKEN_PREFIX));
        assert_eq!(q.status(12), ListStatus::Pending);
    }

    #[test]
    fn exact_correlation_applies_only_matching_token() {
        let now = Instant::now();
        let mut q = ScheduledQueue::new(cfg());
        q.register_chat(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now); // token is fzsq0 (deterministic first token)
        let extra = "fzsq0";

        // Foreign token ignored.
        assert!(
            q.on_reply(
                &fetch_reply("other", vec![text_msg(100, 1_752_000_000)]),
                now
            )
            .is_empty()
        );
        assert!(q.messages(10).is_empty());

        // Correct token applies.
        let out = q.on_reply(&fetch_reply(extra, vec![text_msg(100, 1_752_000_000)]), now);
        assert_eq!(out, vec![Command::ListUpdated { chat_id: 10 }]);
        assert_eq!(q.messages(10).len(), 1);
        assert_eq!(q.messages(10)[0].id, 100);
        assert_eq!(q.status(10), ListStatus::Success);
        assert!(q.is_cancellable(10, 100));

        // Duplicate token no longer pending -> ignored.
        assert!(
            q.on_reply(&fetch_reply(extra, vec![text_msg(200, 1_752_000_000)]), now)
                .is_empty()
        );
        assert_eq!(q.messages(10).len(), 1);
    }

    #[test]
    fn cancel_only_known_positive_server_id() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);

        // Unknown id -> no-op.
        assert!(q.request_cancel(10, 999, now).is_empty());
        // Non-positive -> no-op.
        assert!(q.request_cancel(10, 0, now).is_empty());
        assert!(q.request_cancel(10, -5, now).is_empty());
        // Not loaded (no success) -> no-op. Use a fresh chat.
        let mut q2 = chat_id(11, true);
        q2.set_auth_ready(now);
        q2.on_chat_opened(11, now);
        assert!(
            q2.request_cancel(11, 7, now).is_empty(),
            "no successful list yet -> not cancellable"
        );

        // Known positive id -> issues deleteMessages, list untouched.
        let cmds = q.request_cancel(10, 7, now);
        assert_eq!(cmds.len(), 1);
        assert_eq!(send_type(&cmds[0]).as_deref(), Some("deleteMessages"));
        let extra = send_extra(&cmds[0]).unwrap();
        assert!(extra.starts_with(TOKEN_PREFIX));
        assert_eq!(q.messages(10).len(), 1, "not optimistically removed");
        // Duplicate in-flight -> no second request.
        assert_eq!(q.request_cancel(10, 7, now).len(), 0);
    }

    #[test]
    fn cancel_ok_removes_and_refreshes_but_error_keeps() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);
        let cmds = q.request_cancel(10, 7, now);
        let extra = send_extra(&cmds[0]).unwrap();

        // ok ack -> Cancelled + a refresh (new getChatScheduledMessages).
        let out = q.on_reply(&json!({"@type":"ok","@extra":extra}).to_string(), now);
        assert!(matches!(
            out.first(),
            Some(Command::Cancelled {
                chat_id: 10,
                message_id: 7
            })
        ));
        assert!(
            out.iter().any(|c| matches!(c, Command::Send(s) if send_type(c).as_deref() == Some("getChatScheduledMessages"))),
            "ok must trigger a refresh"
        );
        assert_eq!(q.messages(10).len(), 0, "id removed only on ack");
        assert!(!q.is_cancellable(10, 7));

        // error ack -> CancelFailed, id retained.
        let mut q2 = chat_id(20, true);
        q2.set_auth_ready(now);
        q2.on_chat_opened(20, now);
        let mut message = text_msg(9, 1_752_000_000);
        message["chat_id"] = 20.into();
        q2.on_reply(&fetch_reply("fzsq0", vec![message]), now);
        let cmds = q2.request_cancel(20, 9, now);
        let extra = send_extra(&cmds[0]).unwrap();
        let out = q2.on_reply(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"bad"}).to_string(),
            now,
        );
        assert!(matches!(
            out.first(),
            Some(Command::CancelFailed {
                chat_id: 20,
                message_id: 9,
                code: 400,
                ..
            })
        ));
        assert_eq!(q2.messages(20).len(), 1, "failed cancel keeps the id");
    }

    #[test]
    fn fetch_timeout_fails_and_clears_the_chat() {
        let mut q = chat_id(10, true);
        let start = Instant::now();
        q.set_auth_ready(start);
        let cmds = q.on_chat_opened(10, start);
        assert_eq!(cmds.len(), 1);
        // Not yet overdue: still pending.
        q.tick(start + cfg().fetch_timeout - Duration::from_secs(1));
        assert_eq!(q.status(10), ListStatus::Pending);
        // Overdue: fails and clears, never leaves a stale list.
        q.tick(start + cfg().fetch_timeout + Duration::from_secs(1));
        assert!(matches!(
            q.status(10),
            ListStatus::Failed(FetchFailure::Timeout)
        ));
        assert!(q.messages(10).is_empty());
    }

    #[test]
    fn cancel_timeout_reports_failure_and_keeps_the_id() {
        let mut q = chat_id(10, true);
        let start = Instant::now();
        q.set_auth_ready(start);
        q.on_chat_opened(10, start);
        q.on_reply(
            &fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]),
            start,
        );
        let cmds = q.request_cancel(10, 7, start);
        assert_eq!(cmds.len(), 1);
        let out = q.tick(start + cfg().cancel_timeout + Duration::from_secs(1));
        assert!(matches!(
            out.first(),
            Some(Command::CancelFailed {
                chat_id: 10,
                message_id: 7,
                code: -1,
                ..
            })
        ));
        assert_eq!(q.messages(10).len(), 1, "timed-out cancel keeps the id");
        assert!(q.is_cancellable(10, 7));
    }

    #[test]
    fn auth_change_clears_state_and_refetches_open_eligible() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(1, 0)]), now);
        assert_eq!(q.messages(10).len(), 1);

        q.set_auth_not_ready();
        assert!(!q.is_ready());
        assert_eq!(q.status(10), ListStatus::NotLoaded);
        assert!(q.messages(10).is_empty());

        let cmds = q.set_auth_ready(now);
        // Open + eligible chat is refetched.
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Command::Send(s) if send_type(c).as_deref() == Some("getChatScheduledMessages")))
        );
    }

    #[test]
    fn format_utc_is_stable() {
        assert_eq!(format_utc(0).as_deref(), Some("1970-01-01 00:00:00"));
        assert!(format_utc(1_752_000_000).is_some());
    }

    fn send_str(cmd: &Command) -> String {
        match cmd {
            Command::Send(s) => s.clone(),
            other => panic!("expected a Send command, got {other:?}"),
        }
    }

    // ------------------------------------------------------------ edit requests

    #[test]
    fn edit_request_json_is_exact() {
        let s = edit_scheduling_state_json(5, 7, schedule_at_date_state(1_752_000_100), "fzsq1");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "editMessageSchedulingState");
        assert_eq!(v["@extra"], "fzsq1");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 7);
        assert_eq!(
            v["scheduling_state"]["@type"],
            "messageSchedulingStateSendAtDate"
        );
        assert_eq!(v["scheduling_state"]["send_date"], 1_752_000_100);
        assert_eq!(v["scheduling_state"]["repeat_period"], 0);

        // "Send now" is expressed as a null scheduling state (per the schema doc comment).
        let s = edit_scheduling_state_json(5, 7, Value::Null, "fzsq2");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "editMessageSchedulingState");
        assert_eq!(v["scheduling_state"], Value::Null);

        let t = edit_message_text_json(
            5,
            7,
            json!({"@type":"formattedText","text":"hi","entities":[]}),
            "fzsq3",
        );
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["@type"], "editMessageText");
        assert_eq!(v["@extra"], "fzsq3");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 7);
        assert_eq!(v["reply_markup"], Value::Null);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(v["input_message_content"]["text"]["@type"], "formattedText");
        assert_eq!(v["input_message_content"]["text"]["text"], "hi");
        assert_eq!(
            v["input_message_content"]["link_preview_options"],
            Value::Null
        );
        assert_eq!(v["input_message_content"]["clear_draft"], false);
    }

    #[test]
    fn parse_edit_reply_shapes() {
        assert_eq!(
            parse_edit_reply(&json!({"@type":"ok","@extra":"fzsq0"}).to_string(), "fzsq0"),
            EditOutcome::Ok
        );
        // editMessageText replies with a `message` object; it is also a success.
        assert_eq!(
            parse_edit_reply(
                &json!({"@type":"message","@extra":"fzsq0","id":7}).to_string(),
                "fzsq0"
            ),
            EditOutcome::Ok
        );
        assert!(matches!(
            parse_edit_reply(
                &json!({"@type":"error","@extra":"fzsq0","code":500,"message":"x"}).to_string(),
                "fzsq0"
            ),
            EditOutcome::Error(TdError { code: 500, .. })
        ));
        assert!(matches!(
            parse_edit_reply(&json!({"@type":"ok","@extra":"other"}).to_string(), "fzsq0"),
            EditOutcome::Unrecognized(_)
        ));
        assert!(matches!(
            parse_edit_reply("{", "fzsq0"),
            EditOutcome::Malformed(_)
        ));
    }

    // ------------------------------------------------------------ date helpers

    #[test]
    fn local_datetime_round_trips_with_offset() {
        assert_eq!(parse_local_datetime("1970-01-01 00:00", 0), Ok(0));
        // Local +2h: a wall clock of 02:00 maps back to UTC 00:00.
        assert_eq!(parse_local_datetime("1970-01-01 02:00", 7_200), Ok(0));
        // Round-trip through format_local with a negative (west-of-UTC) offset.
        let ts = parse_local_datetime("2030-06-15 09:30", -3_600).unwrap();
        assert_eq!(
            format_local(ts, -3_600).as_deref(),
            Some("2030-06-15 09:30")
        );
        // format_local reverses the offset: UTC 0 at +2h shows 02:00 local.
        assert_eq!(format_local(0, 7_200).as_deref(), Some("1970-01-01 02:00"));
    }

    #[test]
    fn local_datetime_rejects_malformed_and_out_of_range() {
        assert!(parse_local_datetime("1970-13-01 00:00", 0).is_err());
        assert!(parse_local_datetime("1970-01-01 25:00", 0).is_err());
        assert!(parse_local_datetime("1970-01-01 00:61", 0).is_err());
        assert!(parse_local_datetime("1970/01/01 00:00", 0).is_err());
        assert!(parse_local_datetime("1970-01-01", 0).is_err());
        assert!(parse_local_datetime("1970-02-30 00:00", 0).is_err()); // not a leap day
        assert!(parse_local_datetime("2024-02-29 12:00", 0).is_ok()); // leap day
    }

    #[test]
    fn reschedule_window_rejects_past_and_far_future() {
        let now_unix = 1_752_000_000;
        assert!(validate_reschedule_date(now_unix + 1, now_unix).is_ok());
        assert!(validate_reschedule_date(now_unix + MAX_AHEAD_SECS, now_unix).is_ok());
        assert!(
            validate_reschedule_date(now_unix, now_unix).is_err(),
            "exactly now is not strictly in the future"
        );
        assert!(validate_reschedule_date(now_unix - 1, now_unix).is_err());
        assert!(validate_reschedule_date(now_unix + MAX_AHEAD_SECS + 1, now_unix).is_err());
    }

    // ------------------------------------------------------------ coordinator

    #[test]
    fn reschedule_rejects_invalid_date_without_dispatch() {
        let now = Instant::now();
        let now_unix = 1_752_000_000;
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, now_unix)]), now);

        assert_eq!(
            q.request_reschedule(10, 7, now_unix, now_unix, now).len(),
            0
        );
        assert_eq!(
            q.request_reschedule(10, 7, now_unix - 1, now_unix, now)
                .len(),
            0
        );
        assert_eq!(
            q.request_reschedule(10, 7, now_unix + MAX_AHEAD_SECS + 1, now_unix, now)
                .len(),
            0
        );
        assert_eq!(q.pending_edit_count(), 0, "no op issued for invalid dates");
        assert_eq!(
            q.request_reschedule(10, 7, now_unix + 100, now_unix, now)
                .len(),
            1,
            "a valid future date dispatches"
        );
        assert_eq!(q.pending_edit_count(), 1);
    }

    #[test]
    fn edit_ack_refetches_without_optimistic_mutation() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);

        let cmds = q.request_reschedule(10, 7, 1_752_000_100, 1_752_000_000, now);
        assert_eq!(cmds.len(), 1);
        let extra = send_extra(&cmds[0]).unwrap();
        assert!(
            extra.starts_with(TOKEN_PREFIX),
            "reuses the fzsq token prefix"
        );

        // Wrong @extra -> ignored; the edit stays in flight and nothing is mutated.
        let out = q.on_reply(&json!({"@type":"ok","@extra":"other"}).to_string(), now);
        assert!(out.is_empty());
        assert_eq!(q.messages(10).len(), 1, "no optimistic removal");
        assert!(q.mutation_in_flight(10, 7));

        // Correct ok ack -> Edited + a refetch; local list untouched (still [7]).
        let out = q.on_reply(&json!({"@type":"ok","@extra":extra}).to_string(), now);
        assert!(matches!(
            out.first(),
            Some(Command::Edited {
                chat_id: 10,
                message_id: 7,
                kind: EditKind::Reschedule
            })
        ));
        assert!(
            out.iter().any(|c| matches!(c, Command::Send(s) if send_type(c).as_deref() == Some("getChatScheduledMessages"))),
            "a success must trigger a re-read"
        );
        assert_eq!(
            q.messages(10).len(),
            1,
            "list is only replaced by the re-read reply"
        );
        assert!(!q.mutation_in_flight(10, 7));

        // A late duplicate reply (token already resolved) is ignored.
        assert!(
            q.on_reply(&json!({"@type":"ok","@extra":extra}).to_string(), now)
                .is_empty()
        );
    }

    /// While any per-message mutation is in flight, a second cancel/send-now/reschedule/edit for
    /// the same message dispatches nothing (they are mutually exclusive), while a different message
    /// may still mutate.
    #[test]
    fn per_message_mutation_gate_is_mutually_exclusive() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(
            &fetch_reply(
                "fzsq0",
                vec![text_msg(7, 1_752_000_000), text_msg(8, 1_752_000_010)],
            ),
            now,
        );
        // A send-now edit is dispatched for message 7: that row goes pending.
        let cmds = q.request_send_now(10, 7, now);
        assert_eq!(cmds.len(), 1, "the first send-now must dispatch");
        assert!(q.mutation_in_flight(10, 7));
        // A second mutation for the same message must send nothing.
        assert!(
            q.request_cancel(10, 7, now).is_empty(),
            "cancel is a no-op while a mutation is pending"
        );
        assert!(
            q.request_send_now(10, 7, now).is_empty(),
            "send-now is a no-op while pending"
        );
        assert!(
            q.request_edit_text(
                10,
                7,
                json!({"@type":"formattedText","text":"x","entities":[]}),
                now
            )
            .is_empty(),
            "edit is a no-op while pending"
        );
        assert!(
            q.request_reschedule(10, 7, 1_752_000_200, 1_752_000_100, now)
                .is_empty(),
            "reschedule is a no-op while pending"
        );
        // A different message is still allowed to mutate.
        let cmds8 = q.request_cancel(10, 8, now);
        assert_eq!(
            cmds8.len(),
            1,
            "a different message may mutate while another is pending"
        );
        assert!(q.mutation_in_flight(10, 8));
        // Once the send-now ack resolves, the same message may mutate again.
        let edit_extra = send_extra(&cmds[0]).unwrap();
        let out = q.on_reply(&json!({"@type":"ok","@extra":edit_extra}).to_string(), now);
        assert!(
            !q.mutation_in_flight(10, 7),
            "an ack releases the per-message gate"
        );
        // The edit ack triggers a re-read (never an optimistic mutation); restore the list so
        // the message is cancellable again, then a reschedule may dispatch.
        let refetch_extra = out
            .iter()
            .find_map(send_extra)
            .expect("an edit ack must issue a re-read");
        q.on_reply(
            &fetch_reply(
                &refetch_extra,
                vec![text_msg(7, 1_752_000_000), text_msg(8, 1_752_000_010)],
            ),
            now,
        );
        let again = q.request_reschedule(10, 7, 1_752_000_200, 1_752_000_100, now);
        assert_eq!(again.len(), 1, "after ack the message may mutate again");
    }

    #[test]
    fn edit_timeout_reports_failure_and_keeps_id() {
        let mut q = chat_id(10, true);
        let start = Instant::now();
        q.set_auth_ready(start);
        q.on_chat_opened(10, start);
        q.on_reply(
            &fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]),
            start,
        );
        let _ = q.request_reschedule(10, 7, 1_752_000_100, 1_752_000_000, start);
        let out = q.tick(start + cfg().edit_timeout + Duration::from_secs(1));
        assert!(matches!(
            out.first(),
            Some(Command::EditFailed {
                chat_id: 10,
                message_id: 7,
                kind: EditKind::Reschedule,
                code: -1,
                ..
            })
        ));
        assert_eq!(q.messages(10).len(), 1, "timed-out edit keeps the id");
        assert!(q.is_cancellable(10, 7));
    }

    #[test]
    fn auth_reset_discards_stale_edit_reply() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);
        let cmds = q.request_reschedule(10, 7, 1_752_000_100, 1_752_000_000, now);
        let extra = send_extra(&cmds[0]).unwrap();

        // Auth reset drops the in-flight edit; a late ack must be ignored.
        q.set_auth_not_ready();
        assert!(
            q.on_reply(&json!({"@type":"ok","@extra":extra}).to_string(), now)
                .is_empty()
        );
        assert_eq!(q.pending_edit_count(), 0);
        assert_eq!(q.status(10), ListStatus::NotLoaded);
    }

    #[test]
    fn send_now_dispatches_null_scheduling_state() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);

        let cmds = q.request_send_now(10, 7, now);
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&send_str(&cmds[0])).unwrap();
        assert_eq!(v["@type"], "editMessageSchedulingState");
        assert_eq!(v["scheduling_state"], Value::Null);
    }

    #[test]
    fn edit_text_dispatches_input_message_text() {
        let now = Instant::now();
        let mut q = chat_id(11, true);
        q.set_auth_ready(now);
        q.on_chat_opened(11, now);
        let mut message = text_msg(7, 1_752_000_000);
        message["chat_id"] = 11.into();
        q.on_reply(&fetch_reply("fzsq0", vec![message]), now);

        let formatted = json!({
            "@type": "formattedText",
            "text": "rich",
            "entities": [{"@type":"textEntity","offset":0,"length":4,"type":{"@type":"textEntityTypeBold"}}],
        });
        let cmds = q.request_edit_text(11, 7, formatted.clone(), now);
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&send_str(&cmds[0])).unwrap();
        assert_eq!(v["@type"], "editMessageText");
        assert_eq!(v["message_id"], 7);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(v["input_message_content"]["text"], formatted);
    }

    #[test]
    fn refetch_after_successful_edit_replaces_list() {
        let now = Instant::now();
        let mut q = chat_id(10, true);
        q.set_auth_ready(now);
        q.on_chat_opened(10, now);
        q.on_reply(&fetch_reply("fzsq0", vec![text_msg(7, 1_752_000_000)]), now);

        let cmds = q.request_send_now(10, 7, now);
        let extra = send_extra(&cmds[0]).unwrap();
        let out = q.on_reply(&json!({"@type":"ok","@extra":extra}).to_string(), now);
        // The ack includes a re-read; extract its exact token so we can answer it.
        let refetch_extra = out
            .iter()
            .find_map(|c| match c {
                Command::Send(s) => {
                    let v: Value = serde_json::from_str(s).unwrap();
                    (v["@type"] == "getChatScheduledMessages")
                        .then(|| v["@extra"].as_str().unwrap().to_string())
                }
                _ => None,
            })
            .expect("a success must issue a re-read");
        let r = q.on_reply(&fetch_reply(&refetch_extra, vec![]).to_string(), now);
        assert!(matches!(
            r.first(),
            Some(Command::ListUpdated { chat_id: 10 })
        ));
        assert!(
            q.messages(10).is_empty(),
            "the re-read replaces the stale list"
        );
    }

    // ------------------------------------------------------------ egui smoke

    #[test]
    fn reschedule_ui_smoke() {
        let ctx = egui::Context::default();
        let mut state = RescheduleUiState::from_ts(1_752_000_000, 0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(420.0, 320.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let action = reschedule_ui(ui, &mut state, 0, 1_752_000_000);
                assert_eq!(action, RescheduleAction::None, "no click -> no action");
            });
        });
        // The state is prefilled from the schedule timestamp (UTC offset 0).
        assert_eq!(state.date, "2025-07-08");
        assert_eq!(state.time, "18:40");
        assert!(!state.time.is_empty());
    }
}
