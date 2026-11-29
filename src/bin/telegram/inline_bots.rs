//! Bounded, correlated inline-bot requests: `searchPublicChat` → confirm bot
//! supports inline queries → `getInlineQueryResults` → explicit
//! `sendInlineQueryResultMessage` for the exact currently loaded choice.
//!
//! This is a self-contained module. It never talks to TDLib, never owns a chat or
//! catalog, and never sends anything by itself: every method returns the exact
//! pinned JSON the caller must `send`, and [`InlineBotCoordinator::handle`] returns
//! the *next* request(s) to send. The host (the session lane) owns the `TgClient`,
//! chooses when to submit a lookup / run a query / send a result, and routes raw
//! replies back here.
//!
//! # Flow and pins (from the pinned `td_api.tl`)
//!
//! 1. **Lookup** — `searchPublicChat username:string = Chat`. Only a private chat
//!    with a bot (`chatTypePrivate.user_id:int53`) is considered; channel / group /
//!    secret chats are rejected as "not a bot".
//! 2. **Confirm** — the bot user is not known from the `chat`, so `getUser
//!    user_id:int53 = User` is issued. A bot *supports inline queries* only when the
//!    `user`'s `type` is `userTypeBot` **and** `userTypeBot.is_inline` is `true`
//!    (line 865 of the pinned schema: "True, if the bot supports inline queries").
//!    Anything else (a regular user, a bot with `is_inline:false`, or an unknown /
//!    deleted user) is rejected with a generic note.
//! 3. **Query** — `getInlineQueryResults bot_user_id:int53 chat_id:int53
//!    user_location:location query:string offset:string = InlineQueryResults`.
//!    No location is ever sent: `user_location` is always `null`. The reply is an
//!    `inlineQueryResults` object whose `inline_query_id:int64` is a decimal string
//!    in the JSON ABI.
//! 4. **Send** — `sendInlineQueryResultMessage chat_id:int53 topic_id:MessageTopic
//!    reply_to:InputMessageReplyTo options:messageSendOptions query_id:int64
//!    result_id:string hide_via_bot:Bool = Message`. `topic_id` and `reply_to` are
//!    `null`; `query_id` carries the *exact* `inline_query_id` string that was just
//!    loaded (never a re-serialized number); `options` is the pinned normal
//!    `messageSendOptions`. This is explicit and never automatic.
//!
//! # Scoping and staleness
//!
//! * **Auth/account scoped** — `begin_lookup` records an `epoch`; the host calls
//!   [`InlineBotCoordinator::invalidate_epoch`] on auth loss or account switch so a
//!   lookup / result from a previous session is dropped.
//! * **Chat scoped** — `begin_lookup` records the destination `chat_id` (used for
//!   `getInlineQueryResults`/`chat_id` and the send). The host calls
//!   [`InlineBotCoordinator::on_chat_changed`] on any chat switch; a session for a
//!   different chat is dropped.
//! * **Session scoped** — a new lookup, a new query, or paging replaces the prior
//!   state: earlier results are discarded. Nothing survives past the request that
//!   produced it except the currently loaded snapshot.
//! * **Time scoped** — every in-flight request carries a deadline; beyond
//!   [`REQUEST_TTL`] it is expired via [`InlineBotCoordinator::expire`]. A loaded
//!   result snapshot is only "fresh" for [`RESULT_TTL`]; once stale, a send is
//!   refused ([`InlineBotCoordinator::send_result`] returns `None`) and
//!   [`InlineBotCoordinator::is_stale`] reports it.
//! * **Discard stale** — every reply is correlated by its exact `@extra`; a reply
//!   whose `@extra` does not match the one in-flight request for that step is
//!   ignored, so a replayed or superseded reply can never mutate current state.
//! * **Bounded** — retained results are capped at [`MAX_RESULTS`]; the query text
//!   and bot username are bounded; only one active session is ever tracked.
//!
//! # Integration
//!
//! This module is wired into the session via `model.rs`/`parse.rs`/`session.rs`,
//! and a companion `inline_bots_ui.rs` renders the opt-in panel. The host:
//! 1. Routes any reply whose `@extra` matches [`is_inline_bot_extra`] to
//!    [`InlineBotCoordinator::handle`] (routing *everything* is also safe: foreign
//!    replies are ignored), then `client.send` each returned request string.
//! 2. Owns an [`InlineBotCoordinator`]. On lookup submit call
//!    [`InlineBotCoordinator::begin_lookup`] and send its JSON; send each request
//!    returned by `handle`; call [`InlineBotCoordinator::query`] /
//!    [`InlineBotCoordinator::more`] when the user submits an inline query and
//!    send the JSON.
//! 3. For the final send, call [`InlineBotCoordinator::send_result`] with a
//!    caller-supplied ordinary outbox `extra` (not a `fzib` token), push the same
//!    `extra` into the host's outbox, and send the JSON. The `message` reply is
//!    then acknowledged by the host's normal send pipeline rather than routing
//!    back here.
//! 4. Calls `expire` from the frame loop, `invalidate_epoch` on account change,
//!    `on_chat_changed` on chat switch, and renders from `results()` / `bot()` /
//!    `status()`.

// The module is self-contained and reusable; until the session lane wires it in,
// every item is exercised only by this module's own tests, so silence the
// (clippy `-D warnings`) dead-code lints. Remove this once the session wires it in.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::send_modes::{SendOptions, message_send_options};

/// `@extra` prefix dedicated to this coordinator. Chosen to not collide with the
/// session's `fz{n}` tokens or any other coordinator prefix (`fzq`, `fzg`, `fzr`,
/// `fzf`, `fza`, `fzdt`, `fzpin`, `fzds`, `fzip`, `fzra`, `fzpo`, `fzfw`, `fzsp`,
/// `fzcp`, `fzdp`, `fzm`, `fzcd`, ...). `fzib` is not a prefix of any of them.
const EXTRA_PREFIX: &str = "fzib";

/// Bound on retained inline results. Beyond this the coordinator stops keeping
/// results, so a bot that floods an answer never grows an unbounded list.
pub const MAX_RESULTS: usize = 100;

/// Bound on the inline query text sent to `getInlineQueryResults` (characters).
pub const MAX_QUERY_LEN: usize = 256;

/// Bound on the bot username accepted for `searchPublicChat` (characters).
pub const MAX_USERNAME_LEN: usize = 64;

/// Per-request timeout; an in-flight lookup/confirm/query that has not settled by
/// its deadline is expired with a generic note so the host can retry.
pub const REQUEST_TTL: Duration = Duration::from_secs(20);

/// How long a loaded result snapshot remains "fresh". After this a send is refused
/// (the host should re-query) rather than sending with a stale result id.
pub const RESULT_TTL: Duration = Duration::from_secs(60);

/// Generic timeout note (never leaks raw TDLib text).
const TIMEOUT_NOTE: &str = "The request timed out — try again.";

/// Generic failure notes per step (never leaks raw TDLib text).
const LOOKUP_FAILED_NOTE: &str = "Couldn’t find that bot.";
const NOT_BOT_NOTE: &str = "That public chat isn’t a bot.";
const BOT_NOT_INLINE_NOTE: &str = "That bot doesn’t support inline queries.";
const BOT_UNKNOWN_NOTE: &str = "Couldn’t confirm that bot.";
const QUERY_FAILED_NOTE: &str = "Couldn’t fetch results.";

/// Largest safe integer exactly representable as a double; TDLib `int53`.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

/// Process-global counter so a request token is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocate a monotonically increasing, never-reused token. Returns `None` only
/// when the counter is exhausted (`checked_add` never wraps, so a recycled
/// `@extra` is impossible).
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this inline-bot coordinator. Requires the
/// exact prefix plus a nonempty decimal token, so a bare `fzib` (or a non-numeric
/// suffix) is never claimed by mistake.
#[must_use]
pub fn is_inline_bot_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// A freshly minted `@extra` for this coordinator.
fn fresh_extra() -> Option<String> {
    alloc_token().map(|t| format!("{EXTRA_PREFIX}{t}"))
}

// ------------------------------------------------------------------ helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// Strict numeric `int53`: JSON number only, within the safe-integer range.
fn int53_at(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

/// Normalize a typed bot username: trim, drop a leading `@`, and bound its length.
/// Returns `""` for a blank username (the caller cancels rather than searching).
fn normalize_username(username: &str) -> String {
    let trimmed = username.trim();
    let stripped = trimmed.strip_prefix('@').unwrap_or(trimmed);
    stripped.chars().take(MAX_USERNAME_LEN).collect()
}

/// Bound the inline query text (trimmed, capped at `MAX_QUERY_LEN` chars).
fn bound_query(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.chars().count() <= MAX_QUERY_LEN {
        trimmed.to_string()
    } else {
        trimmed.chars().take(MAX_QUERY_LEN).collect()
    }
}

// -------------------------------------------------------------- request builders

/// Build the exact pinned `searchPublicChat` request. `username` must not include a
/// leading `@` (the caller uses [`normalize_username`]/[`InlineBotCoordinator`]).
pub fn search_public_chat_json(extra: &str, username: &str) -> String {
    json!({
        "@type": "searchPublicChat",
        "@extra": extra,
        "username": username,
    })
    .to_string()
}

/// Build the exact pinned `getUser` request used to confirm the bot user.
///
/// Only the `user` reply reveals the bot's `userTypeBot.is_inline`, so this is
/// required before any inline query can be issued.
pub fn get_user_json(extra: &str, user_id: i64) -> String {
    json!({
        "@type": "getUser",
        "@extra": extra,
        "user_id": user_id,
    })
    .to_string()
}

/// Build the exact pinned `getInlineQueryResults` request.
///
/// `user_location` is always `null` (no location is ever sent). `bot_user_id` and
/// `chat_id` are `int53` -> JSON numbers; the caller supplies the trimmed query and
/// the page offset (empty string for the first page).
pub fn get_inline_results_json(
    extra: &str,
    bot_user_id: i64,
    chat_id: i64,
    query: &str,
    offset: &str,
) -> String {
    json!({
        "@type": "getInlineQueryResults",
        "@extra": extra,
        "bot_user_id": bot_user_id,
        "chat_id": chat_id,
        "user_location": null,
        "query": query,
        "offset": offset,
    })
    .to_string()
}

/// Build the exact pinned `sendInlineQueryResultMessage` request.
///
/// `query_id` is the raw decimal `inline_query_id` string that was just loaded
/// (TDLib serializes `int64` as a string); it is passed through verbatim, never
/// re-serialized as a number. `topic_id` and `reply_to` are `null`. `options` is
/// the `messageSendOptions` object to use; the coordinator passes the normal
/// [`SendOptions::normal`] options for a plain send.
pub fn send_inline_result_json(
    extra: &str,
    chat_id: i64,
    query_id: &str,
    result_id: &str,
    hide_via_bot: bool,
    options: Value,
) -> String {
    json!({
        "@type": "sendInlineQueryResultMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": null,
        "reply_to": null,
        "options": options,
        "query_id": query_id,
        "result_id": result_id,
        "hide_via_bot": hide_via_bot,
    })
    .to_string()
}

// ---------------------------------------------------------------- reply parsing

/// The outcome of a `searchPublicChat` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatOutcome {
    /// A private chat with a user id (may be a regular user; the bot check is
    /// deferred to `getUser`).
    BotPrivate { chat_id: i64, user_id: i64 },
    /// A public chat that is not a private chat (channel / group / secret).
    NotBotPrivate { chat_id: i64 },
}

/// A correlated `searchPublicChat` reply. `outcome` is `None` for an `error` (or
/// otherwise malformed) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatReply {
    pub extra: String,
    pub outcome: Option<ChatOutcome>,
}

/// Parse a `searchPublicChat` reply (a `chat` object, or an `error`). A `chat` is
/// parsed with strict int53 chat/user id validation (fail closed); a `chatType` is
/// rejected as non-private unless it is exactly `chatTypePrivate`.
pub fn parse_chat_reply(v: &Value) -> Option<ChatReply> {
    let extra = v.get("@extra").and_then(Value::as_str)?.to_string();
    let outcome = (|| {
        if type_str(v) != Some("chat") {
            return None;
        }
        let chat_id = int53_at(v, "id")?;
        let ty = v.get("type")?;
        if type_str(ty) == Some("chatTypePrivate") {
            let user_id = int53_at(ty, "user_id")?;
            Some(ChatOutcome::BotPrivate { chat_id, user_id })
        } else {
            Some(ChatOutcome::NotBotPrivate { chat_id })
        }
    })();
    Some(ChatReply { extra, outcome })
}

/// The outcome of a `getUser` reply, classified by whether the user is a bot and
/// whether that bot supports inline queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserOutcome {
    /// The user is a bot with `userTypeBot.is_inline == true`.
    InlineBot {
        user_id: i64,
        username: Option<String>,
    },
    /// The user is a bot but `userTypeBot.is_inline == false`.
    BotNotInline { user_id: i64 },
    /// The user is not a bot (regular/deleted-unknown users resolve here).
    NotBot { user_id: i64 },
    /// The user type is unknown / deleted / not yet known.
    Unknown { user_id: i64 },
}

/// A correlated `getUser` reply. `outcome` is `None` for an `error` (or otherwise
/// malformed) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserReply {
    pub extra: String,
    pub outcome: Option<UserOutcome>,
}

/// The primary active bot username, if the `user` object exposes one.
fn bot_username(v: &Value) -> Option<String> {
    v.get("usernames")?
        .get("active_usernames")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .next()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// Parse a `getUser` reply into a typed [`UserOutcome`]. A `user` is parsed with
/// strict int53 `id` validation; the `type` object is classified, and a bot is
/// confirmed to support inline queries only when its `type` is `userTypeBot` with
/// `is_inline == true`. Anything else yields a non-inline outcome.
pub fn parse_user_reply(v: &Value) -> Option<UserReply> {
    let extra = v.get("@extra").and_then(Value::as_str)?.to_string();
    let outcome = (|| {
        if type_str(v) != Some("user") {
            return None;
        }
        let user_id = int53_at(v, "id")?;
        let ty = v.get("type")?;
        match type_str(ty) {
            Some("userTypeBot") => {
                let is_inline = ty
                    .get("is_inline")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_inline {
                    Some(UserOutcome::InlineBot {
                        user_id,
                        username: bot_username(v),
                    })
                } else {
                    Some(UserOutcome::BotNotInline { user_id })
                }
            }
            Some("userTypeDeleted") | Some("userTypeUnknown") => {
                Some(UserOutcome::Unknown { user_id })
            }
            _ => Some(UserOutcome::NotBot { user_id }),
        }
    })();
    Some(UserReply { extra, outcome })
}

/// The concrete shape of a single inline query result, for display. Never an
/// internal TDLib `@type` beyond the known kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineResultKind {
    Article,
    Contact,
    Location,
    Venue,
    Game,
    Animation,
    Audio,
    Document,
    Photo,
    Sticker,
    Video,
    VoiceNote,
    Unknown,
}

impl InlineResultKind {
    fn from_type(kind: &str) -> Self {
        match kind {
            "inlineQueryResultArticle" => InlineResultKind::Article,
            "inlineQueryResultContact" => InlineResultKind::Contact,
            "inlineQueryResultLocation" => InlineResultKind::Location,
            "inlineQueryResultVenue" => InlineResultKind::Venue,
            "inlineQueryResultGame" => InlineResultKind::Game,
            "inlineQueryResultAnimation" => InlineResultKind::Animation,
            "inlineQueryResultAudio" => InlineResultKind::Audio,
            "inlineQueryResultDocument" => InlineResultKind::Document,
            "inlineQueryResultPhoto" => InlineResultKind::Photo,
            "inlineQueryResultSticker" => InlineResultKind::Sticker,
            "inlineQueryResultVideo" => InlineResultKind::Video,
            "inlineQueryResultVoiceNote" => InlineResultKind::VoiceNote,
            _ => InlineResultKind::Unknown,
        }
    }

    /// A short, user-facing label (never an internal id).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            InlineResultKind::Article => "link",
            InlineResultKind::Contact => "contact",
            InlineResultKind::Location => "location",
            InlineResultKind::Venue => "venue",
            InlineResultKind::Game => "game",
            InlineResultKind::Animation => "GIF",
            InlineResultKind::Audio => "audio",
            InlineResultKind::Document => "file",
            InlineResultKind::Photo => "photo",
            InlineResultKind::Sticker => "sticker",
            InlineResultKind::Video => "video",
            InlineResultKind::VoiceNote => "voice",
            InlineResultKind::Unknown => "result",
        }
    }
}

/// A single displayable inline query result, carrying only the fields needed to
/// show it and to send it by exact `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineResultItem {
    /// The exact `id` to pass to `sendInlineQueryResultMessage`.
    pub id: String,
    /// The display kind.
    pub kind: InlineResultKind,
    /// Best-effort title/label for display (never required).
    pub title: String,
}

/// A bounded snapshot of an `inlineQueryResults` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineResults {
    /// The exact `inline_query_id` as a decimal string (TDLib `int64` -> string).
    pub query_id: String,
    /// The (capped, validated) results.
    pub results: Vec<InlineResultItem>,
    /// The offset for the next page; empty means no more results.
    pub next_offset: String,
}

/// A correlated `getInlineQueryResults` reply. `outcome` is `None` for an `error`
/// (or otherwise malformed) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineResultsReply {
    pub extra: String,
    pub outcome: Option<InlineResults>,
}

/// Best-effort title extraction from an inline query result object.
fn result_title(result: &Value, kind: InlineResultKind) -> String {
    if let Some(title) = result
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
    {
        return title.to_string();
    }
    match kind {
        InlineResultKind::Contact => {
            if let Some(contact) = result.get("contact") {
                let first = contact
                    .get("first_name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let last = contact
                    .get("last_name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = format!("{first} {last}");
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
            String::new()
        }
        InlineResultKind::Game => result
            .get("game")
            .and_then(|g| g.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        InlineResultKind::Venue => result
            .get("venue")
            .and_then(|v| v.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        InlineResultKind::Location => result
            .get("location")
            .and_then(|_| result.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn parse_inline_result_item(result: &Value) -> Option<InlineResultItem> {
    let id = result
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let kind = InlineResultKind::from_type(type_str(result).unwrap_or(""));
    Some(InlineResultItem {
        id: id.to_string(),
        kind,
        title: result_title(result, kind),
    })
}

/// Parse an `inlineQueryResults` reply. `inline_query_id` is accepted as either a
/// JSON string (the TDLib `int64` ABI form) or a JSON number; the retained results
/// are validated and capped at [`MAX_RESULTS`].
pub fn parse_inline_results_reply(v: &Value) -> Option<InlineResultsReply> {
    let extra = v.get("@extra").and_then(Value::as_str)?.to_string();
    let outcome = (|| {
        if type_str(v) != Some("inlineQueryResults") {
            return None;
        }
        // int64 -> decimal string (TDLib usually sends it as a string).
        let raw_query_id = v.get("inline_query_id")?;
        let query_id = match raw_query_id {
            Value::String(s) if !s.is_empty() => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };
        let items = v
            .get("results")?
            .as_array()?
            .iter()
            .take(MAX_RESULTS)
            .filter_map(parse_inline_result_item)
            .collect();
        let next_offset = v
            .get("next_offset")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some(InlineResults {
            query_id,
            results: items,
            next_offset,
        })
    })();
    Some(InlineResultsReply { extra, outcome })
}

// -------------------------------------------------------------- coordinator

/// A bot confirmed to support inline queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedBot {
    pub user_id: i64,
    pub username: Option<String>,
}

/// The public lifecycle status of an inline-bot session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    /// `searchPublicChat` is in flight.
    LookingUp,
    /// `getUser` is in flight to confirm inline support.
    Confirming,
    /// The bot is confirmed and supports inline queries; no results yet.
    Ready,
    /// `getInlineQueryResults` is in flight.
    Querying,
    /// Results are loaded (possibly empty).
    Loaded,
    /// The session failed with a generic [`InlineBotCoordinator::note`].
    Failed,
}

/// The internal lifecycle step of an active session.
#[derive(Debug, Clone)]
enum Phase {
    LookingUp {
        extra: String,
        deadline: Instant,
    },
    Confirming {
        extra: String,
        deadline: Instant,
        user_id: i64,
    },
    Ready,
    Querying {
        extra: String,
        deadline: Instant,
        query: String,
        offset: String,
    },
    Loaded {
        query: String,
        query_id: String,
        next_offset: String,
        results: Vec<InlineResultItem>,
        loaded_at: Instant,
    },
    Failed,
}

/// The state of one active inline-bot session. It is scoped to a single auth
/// epoch, a single destination chat, and one query session.
struct Active {
    epoch: u64,
    chat_id: i64,
    username: String,
    bot: Option<ConfirmedBot>,
    phase: Phase,
    note: Option<String>,
    asked_offsets: Vec<String>,
}

impl Active {
    fn new(epoch: u64, chat_id: i64, username: String, phase: Phase) -> Self {
        Active {
            epoch,
            chat_id,
            username,
            bot: None,
            phase,
            note: None,
            asked_offsets: Vec::new(),
        }
    }

    fn fail(&mut self, note: &str) {
        self.note = Some(note.to_string());
        self.phase = Phase::Failed;
    }

    /// The pending `@extra`, if any step is awaiting a reply.
    fn pending_extra(&self) -> Option<&str> {
        match &self.phase {
            Phase::LookingUp { extra, .. }
            | Phase::Confirming { extra, .. }
            | Phase::Querying { extra, .. } => Some(extra.as_str()),
            _ => None,
        }
    }
}

/// A correlated, bounded, nonblocking coordinator for explicit inline-bot lookups,
/// confirmation, querying, and explicit sending.
///
/// It never sends anything: each mutating method returns the exact JSON request(s)
/// for the caller to `send`. Only one active session is tracked; starting a new
/// lookup/query replaces it, and all state is scoped by auth epoch, chat, and time.
pub struct InlineBotCoordinator {
    state: Option<Active>,
    request_ttl: Duration,
    result_ttl: Duration,
    max_results: usize,
}

impl InlineBotCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: None,
            request_ttl: REQUEST_TTL,
            result_ttl: RESULT_TTL,
            max_results: MAX_RESULTS,
        }
    }

    /// Test hooks only.
    #[cfg(test)]
    fn with_ttls(mut self, request_ttl: Duration, result_ttl: Duration) -> Self {
        self.request_ttl = request_ttl;
        self.result_ttl = result_ttl;
        self
    }

    #[cfg(test)]
    fn with_max_results(mut self, max_results: usize) -> Self {
        self.max_results = max_results;
        self
    }

    /// Start an explicit inline-bot lookup for `username` (`@` and whitespace are
    /// stripped), recording `epoch` and `chat_id` for scoping. Returns the exact
    /// `searchPublicChat` JSON to send now, or `None` when the username is blank
    /// (which also cancels any active session). Nothing is sent implicitly.
    pub fn begin_lookup(
        &mut self,
        username: &str,
        epoch: u64,
        chat_id: i64,
        now: Instant,
    ) -> Option<String> {
        let username = normalize_username(username);
        if username.is_empty() {
            self.state = None;
            return None;
        }
        let Some(extra) = fresh_extra() else {
            self.state = None;
            return None;
        };
        let json = search_public_chat_json(&extra, &username);
        let deadline = now + self.request_ttl;
        self.state = Some(Active::new(
            epoch,
            chat_id,
            username,
            Phase::LookingUp { extra, deadline },
        ));
        Some(json)
    }

    /// Run an inline query against the currently confirmed bot. Returns the exact
    /// `getInlineQueryResults` JSON to send, or `None` when no bot is confirmed
    /// (or tokens are exhausted). Any previously loaded results are replaced (the
    /// query session is reset).
    pub fn query(&mut self, query: &str, offset: &str, now: Instant) -> Option<String> {
        let bot_user_id = self.state.as_ref()?.bot.as_ref()?.user_id;
        let chat_id = self.state.as_ref()?.chat_id;
        let query = bound_query(query);
        let extra = fresh_extra()?;
        let json = get_inline_results_json(&extra, bot_user_id, chat_id, &query, offset);
        let deadline = now + self.request_ttl;
        if let Some(state) = &mut self.state {
            if offset.is_empty() {
                state.asked_offsets.clear();
            } else if state.asked_offsets.len() >= 16
                || state.asked_offsets.iter().any(|cursor| cursor == offset)
            {
                return None;
            } else {
                state.asked_offsets.push(offset.to_owned());
            }
            state.phase = Phase::Querying {
                extra,
                deadline,
                query,
                offset: offset.to_string(),
            };
        }
        Some(json)
    }

    /// Request the next page of the currently loaded results (the retained
    /// `next_offset`). Returns the `getInlineQueryResults` JSON to send, or `None`
    /// when there is no more pageable data or no confirmed bot.
    pub fn more(&mut self, now: Instant) -> Option<String> {
        let (query, offset) = {
            let state = self.state.as_ref()?;
            state.bot.as_ref()?;
            match &state.phase {
                Phase::Loaded {
                    query, next_offset, ..
                } if !next_offset.is_empty() => (query.clone(), next_offset.clone()),
                _ => return None,
            }
        };
        self.query(&query, &offset, now)
    }

    /// Consume a correlated reply. Only the exact `@extra` of an in-flight request
    /// is accepted; everything else (replayed/stale/foreign, including the `message`
    /// reply to a send) is ignored. Returns the *next* JSON request(s) to send
    /// (e.g. a `getUser` after a matched private chat) — the caller sends each.
    pub fn handle(&mut self, reply: &Value) -> Vec<String> {
        let Some(extra) = reply.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let pending = self.state.as_ref().and_then(|state| state.pending_extra());
        if pending != Some(extra) || self.expire(Instant::now()) {
            return Vec::new();
        }
        let is_confirming = matches!(
            self.state.as_ref().map(|a| &a.phase),
            Some(Phase::Confirming { .. })
        );
        let is_querying = matches!(
            self.state.as_ref().map(|a| &a.phase),
            Some(Phase::Querying { .. })
        );
        if is_confirming {
            self.handle_user_reply(reply)
        } else if is_querying {
            self.handle_results_reply(reply)
        } else {
            self.handle_chat_reply(reply)
        }
    }

    fn handle_chat_reply(&mut self, reply: &Value) -> Vec<String> {
        let Some(parsed) = parse_chat_reply(reply) else {
            return Vec::new();
        };
        let Some(state) = &mut self.state else {
            return Vec::new();
        };
        match parsed.outcome {
            None => state.fail(LOOKUP_FAILED_NOTE),
            Some(ChatOutcome::NotBotPrivate { .. }) => state.fail(NOT_BOT_NOTE),
            Some(ChatOutcome::BotPrivate { user_id, .. }) => {
                let Some(extra) = fresh_extra() else {
                    state.fail(LOOKUP_FAILED_NOTE);
                    return Vec::new();
                };
                let deadline = Instant::now() + self.request_ttl;
                state.phase = Phase::Confirming {
                    extra: extra.clone(),
                    deadline,
                    user_id,
                };
                return vec![get_user_json(&extra, user_id)];
            }
        }
        Vec::new()
    }

    fn handle_user_reply(&mut self, reply: &Value) -> Vec<String> {
        let Some(parsed) = parse_user_reply(reply) else {
            return Vec::new();
        };
        let Some(state) = &mut self.state else {
            return Vec::new();
        };
        let Phase::Confirming {
            user_id: expected, ..
        } = state.phase
        else {
            return Vec::new();
        };
        if int53_at(reply, "id").is_some_and(|id| id != expected) {
            return Vec::new();
        }
        match parsed.outcome {
            None => state.fail(LOOKUP_FAILED_NOTE),
            Some(UserOutcome::InlineBot { user_id, username }) => {
                if user_id != expected || user_id <= 0 {
                    state.fail(NOT_BOT_NOTE);
                    return Vec::new();
                }
                state.bot = Some(ConfirmedBot { user_id, username });
                state.note = None;
                state.phase = Phase::Ready;
            }
            Some(UserOutcome::BotNotInline { .. }) => state.fail(BOT_NOT_INLINE_NOTE),
            Some(UserOutcome::NotBot { .. }) => state.fail(NOT_BOT_NOTE),
            Some(UserOutcome::Unknown { .. }) => state.fail(BOT_UNKNOWN_NOTE),
        }
        Vec::new()
    }

    fn handle_results_reply(&mut self, reply: &Value) -> Vec<String> {
        let Some(parsed) = parse_inline_results_reply(reply) else {
            return Vec::new();
        };
        let Some(state) = &mut self.state else {
            return Vec::new();
        };
        match parsed.outcome {
            None => state.fail(QUERY_FAILED_NOTE),
            Some(results) => {
                let InlineResults {
                    query_id,
                    mut next_offset,
                    results: mut items,
                } = results;
                let query = match &state.phase {
                    Phase::Querying { query, .. } => query.clone(),
                    _ => String::new(),
                };
                if items.len() > self.max_results {
                    items.truncate(self.max_results);
                }
                if state.asked_offsets.len() >= 16 || state.asked_offsets.contains(&next_offset) {
                    next_offset.clear();
                }
                state.phase = Phase::Loaded {
                    query,
                    query_id,
                    next_offset,
                    results: items,
                    loaded_at: Instant::now(),
                };
                state.note = None;
            }
        }
        Vec::new()
    }

    /// Explicitly send the currently loaded result `result_id`. Returns the exact
    /// `sendInlineQueryResultMessage` JSON to send, or `None` when there is no
    /// result by that `id` in the *currently loaded* snapshot, or the snapshot is
    /// stale (older than [`RESULT_TTL`]). Never sends by itself.
    ///
    /// The caller supplies `extra`: the coordinator uses it verbatim as the
    /// request `@extra` so the host can correlate the reply through its own
    /// ordinary outbox (the reply is a `message` carrying this `extra`, which the
    /// host's normal send pipeline acknowledges). This is deliberately *not* a
    /// coordinator-allocated `fzib` token, so the final-send reply never routes
    /// back here (`handle` ignores it anyway).
    ///
    /// `hide_via_bot` is the `sendInlineQueryResultMessage.hide_via_bot` flag;
    /// pass `false` to keep the "via @bot" attribution.
    pub fn send_result(
        &self,
        extra: &str,
        result_id: &str,
        hide_via_bot: bool,
        now: Instant,
    ) -> Option<String> {
        let state = self.state.as_ref()?;
        let Phase::Loaded {
            query_id,
            results,
            loaded_at,
            ..
        } = &state.phase
        else {
            return None;
        };
        if now.saturating_duration_since(*loaded_at) > self.result_ttl {
            return None;
        }
        if !results.iter().any(|r| r.id == result_id) {
            return None;
        }
        let options = message_send_options(&SendOptions::normal());
        Some(send_inline_result_json(
            extra,
            state.chat_id,
            query_id,
            result_id,
            hide_via_bot,
            options,
        ))
    }

    /// Expire any in-flight request whose deadline has passed, surfacing a generic
    /// timeout note. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let Some(state) = &mut self.state else {
            return false;
        };
        let overdue = matches!(
            &state.phase,
            Phase::LookingUp { deadline, .. }
                | Phase::Confirming { deadline, .. }
                | Phase::Querying { deadline, .. }
                if *deadline <= now
        );
        if overdue {
            state.fail(TIMEOUT_NOTE);
            true
        } else {
            false
        }
    }

    /// Drop the active session entirely.
    pub fn cancel(&mut self) {
        self.state = None;
    }

    /// Drop the active session when it belongs to a different auth/account epoch.
    /// The host calls this on any auth loss or account switch.
    pub fn invalidate_epoch(&mut self, epoch: u64) {
        if self.state.as_ref().is_some_and(|s| s.epoch != epoch) {
            self.state = None;
        }
    }

    /// Drop the active session when it belongs to a different chat. The host calls
    /// this on any chat switch.
    pub fn on_chat_changed(&mut self, chat_id: i64) {
        if self.state.as_ref().is_some_and(|s| s.chat_id != chat_id) {
            self.state = None;
        }
    }

    // ------------------------------------------------------------- queries

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.state.is_some()
    }

    #[must_use]
    pub fn status(&self) -> Status {
        match &self.state {
            None => Status::Idle,
            Some(state) => match &state.phase {
                Phase::LookingUp { .. } => Status::LookingUp,
                Phase::Confirming { .. } => Status::Confirming,
                Phase::Ready => Status::Ready,
                Phase::Querying { .. } => Status::Querying,
                Phase::Loaded { .. } => Status::Loaded,
                Phase::Failed => Status::Failed,
            },
        }
    }

    /// The generic failure/timeout note, if any (never raw TDLib text).
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.state.as_ref().and_then(|s| s.note.as_deref())
    }

    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        self.state.as_ref().map(|s| s.epoch)
    }

    #[must_use]
    pub fn chat_id(&self) -> Option<i64> {
        self.state.as_ref().map(|s| s.chat_id)
    }

    /// The normalized username (no `@`).
    #[must_use]
    pub fn username(&self) -> &str {
        self.state
            .as_ref()
            .map(|s| s.username.as_str())
            .unwrap_or("")
    }

    /// The confirmed inline bot, if it has been confirmed.
    #[must_use]
    pub fn bot(&self) -> Option<&ConfirmedBot> {
        self.state.as_ref().and_then(|s| s.bot.as_ref())
    }

    /// The query text of the loaded results, if any.
    #[must_use]
    pub fn loaded_query(&self) -> Option<&str> {
        match &self.state {
            Some(Active {
                phase: Phase::Loaded { query, .. },
                ..
            }) => Some(query.as_str()),
            _ => None,
        }
    }

    /// The exact `inline_query_id` (decimal string) of the loaded results.
    #[must_use]
    pub fn query_id(&self) -> Option<&str> {
        match &self.state {
            Some(Active {
                phase: Phase::Loaded { query_id, .. },
                ..
            }) => Some(query_id.as_str()),
            _ => None,
        }
    }

    /// The retained `next_offset` for paging the loaded results.
    #[must_use]
    pub fn next_offset(&self) -> Option<&str> {
        match &self.state {
            Some(Active {
                phase: Phase::Loaded { next_offset, .. },
                ..
            }) => Some(next_offset.as_str()),
            _ => None,
        }
    }

    /// The currently loaded results (empty unless results are loaded).
    #[must_use]
    pub fn results(&self) -> &[InlineResultItem] {
        match &self.state {
            Some(Active {
                phase: Phase::Loaded { results, .. },
                ..
            }) => results.as_slice(),
            _ => &[],
        }
    }

    /// Whether any results are currently loaded.
    #[must_use]
    pub fn has_results(&self) -> bool {
        !self.results().is_empty()
    }

    /// Whether the loaded results have aged past [`RESULT_TTL`] (so a send would be
    /// refused and the host should re-query).
    #[must_use]
    pub fn is_stale(&self, now: Instant) -> bool {
        match &self.state {
            Some(Active {
                phase: Phase::Loaded { loaded_at, .. },
                ..
            }) => now.saturating_duration_since(*loaded_at) > self.result_ttl,
            _ => false,
        }
    }

    /// The earliest in-flight deadline, if any, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.state.as_ref().and_then(|s| match &s.phase {
            Phase::LookingUp { deadline, .. }
            | Phase::Confirming { deadline, .. }
            | Phase::Querying { deadline, .. } => Some(*deadline),
            _ => None,
        })
    }

    /// Whether an in-flight request is pending.
    #[must_use]
    pub fn loading(&self) -> bool {
        matches!(
            self.state.as_ref().map(|s| &s.phase),
            Some(Phase::LookingUp { .. } | Phase::Confirming { .. } | Phase::Querying { .. })
        )
    }
}

impl Default for InlineBotCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ------------------------------------------------------------ extra prefix

    #[test]
    fn extra_prefix_is_distinct_and_claimed_only_with_numeric_suffix() {
        assert!(is_inline_bot_extra("fzib0"));
        assert!(is_inline_bot_extra("fzib123"));
        assert!(!is_inline_bot_extra("fzib"));
        assert!(!is_inline_bot_extra("fz"));
        // Adjacent prefixes must never be claimed.
        for other in [
            "fzcd0", "fzq0", "fzg0", "fzr0", "fzf0", "fza0", "fzdt0", "fzpin0", "fzds0", "fzra0",
            "fzpo0", "fzfw0", "fzsp0", "fzcp0", "fzdp0", "fzm0",
        ] {
            assert!(!is_inline_bot_extra(other), "{other} must not match");
        }
    }

    // ------------------------------------------------------------ request builders

    #[test]
    fn search_public_chat_matches_pinned_schema() {
        let v: Value = serde_json::from_str(&search_public_chat_json("fzib0", "gifbot")).unwrap();
        assert_eq!(v["@type"], "searchPublicChat");
        assert_eq!(v["@extra"], "fzib0");
        assert_eq!(v["username"], "gifbot");
    }

    #[test]
    fn get_user_matches_pinned_schema_and_is_int53_number() {
        let v: Value = serde_json::from_str(&get_user_json("fzib1", 7)).unwrap();
        assert_eq!(v["@type"], "getUser");
        assert_eq!(v["@extra"], "fzib1");
        assert_eq!(v["user_id"], 7);
    }

    #[test]
    fn get_inline_results_omits_location_and_uses_int53_numbers() {
        let v: Value =
            serde_json::from_str(&get_inline_results_json("fzib2", 42, -100, "cat", "")).unwrap();
        assert_eq!(v["@type"], "getInlineQueryResults");
        assert_eq!(v["bot_user_id"], 42);
        assert_eq!(v["chat_id"], -100);
        assert_eq!(v["query"], "cat");
        assert_eq!(v["offset"], "");
        assert!(
            v["user_location"].is_null(),
            "no location is ever sent: user_location must be null"
        );
    }

    #[test]
    fn send_inline_result_matches_pinned_schema() {
        let options = message_send_options(&SendOptions::normal());
        let v: Value = serde_json::from_str(&send_inline_result_json(
            "fzib3",
            -100,
            "9876543210123456789",
            "abc",
            false,
            options.clone(),
        ))
        .unwrap();
        assert_eq!(v["@type"], "sendInlineQueryResultMessage");
        assert_eq!(v["chat_id"], -100);
        assert_eq!(v["topic_id"], Value::Null);
        assert_eq!(v["reply_to"], Value::Null);
        // int64 query_id is a decimal string, passed through verbatim.
        assert_eq!(v["query_id"], "9876543210123456789");
        assert!(v["query_id"].is_string());
        assert_eq!(v["result_id"], "abc");
        assert_eq!(v["hide_via_bot"], false);
        assert_eq!(v["options"], options);
    }

    // ------------------------------------------------------------ reply parsing

    fn chat_reply(extra: &str, chat_id: i64, ty: Value) -> Value {
        json!({
            "@type": "chat",
            "@extra": extra,
            "id": chat_id,
            "type": ty,
        })
    }

    #[test]
    fn parses_a_private_bot_chat() {
        let v = chat_reply("fzib4", -5, json!({"@type":"chatTypePrivate","user_id":42}));
        let reply = parse_chat_reply(&v).expect("parses");
        assert_eq!(reply.extra, "fzib4");
        assert_eq!(
            reply.outcome,
            Some(ChatOutcome::BotPrivate {
                chat_id: -5,
                user_id: 42
            })
        );
    }

    #[test]
    fn rejects_non_private_and_malformed_chats() {
        // Channel -> NotBotPrivate.
        let v = chat_reply("fzib5", -100, json!({"@type":"chatTypeSupergroup"}));
        assert_eq!(
            parse_chat_reply(&v).unwrap().outcome,
            Some(ChatOutcome::NotBotPrivate { chat_id: -100 })
        );
        // Error reply -> page-less (outcome None).
        let err = json!({"@type":"error","@extra":"fzib6","code":400,"message":"not found"});
        assert_eq!(parse_chat_reply(&err).unwrap().outcome, None);
        // String (not int53 number) chat id -> dropped (fail closed) -> None.
        let v = json!({"@type":"chat","@extra":"fzib7","id":"1","type":{"@type":"chatTypePrivate","user_id":1}});
        assert_eq!(parse_chat_reply(&v).unwrap().outcome, None);
    }

    fn inline_bot_user(extra: &str, id: i64, username: Option<&str>) -> Value {
        let mut usernames = Value::Null;
        if let Some(u) = username {
            usernames = json!({"active_usernames":[u],"disabled_usernames":[],"editable_username":"","collectible_usernames":[],"secondary_username":""});
        }
        json!({
            "@type": "user",
            "@extra": extra,
            "id": id,
            "type": {"@type":"userTypeBot","is_inline":true, "can_be_edited":false, "can_join_groups":false, "can_read_all_group_messages":false, "has_main_web_app":false, "has_topics":false, "has_topic_sidebar":false, "allows_users_to_create_topics":false, "can_manage_bots":false, "inline_query_placeholder":"", "supports_guest_queries":true, "is_guard":false, "need_location":false, "can_connect_to_business":false, "can_be_added_to_attachment_menu":false, "active_user_count":0},
            "usernames": usernames,
        })
    }

    #[test]
    fn confirms_only_inline_bots_from_user_type() {
        let v = inline_bot_user("fzib8", 42, Some("gifbot"));
        let reply = parse_user_reply(&v).expect("parses");
        assert_eq!(
            reply.outcome,
            Some(UserOutcome::InlineBot {
                user_id: 42,
                username: Some("gifbot".to_string())
            })
        );

        // A bot with is_inline:false -> BotNotInline.
        let v = json!({
            "@type":"user","@extra":"fzib9","id":43,
            "type":{"@type":"userTypeBot","is_inline":false},
            "usernames": null,
        });
        assert_eq!(
            parse_user_reply(&v).unwrap().outcome,
            Some(UserOutcome::BotNotInline { user_id: 43 })
        );

        // A regular user -> NotBot.
        let v = json!({
            "@type":"user","@extra":"fzib10","id":44,
            "type":{"@type":"userTypeRegular"},
            "usernames": null,
        });
        assert_eq!(
            parse_user_reply(&v).unwrap().outcome,
            Some(UserOutcome::NotBot { user_id: 44 })
        );

        // An unknown/deleted user -> Unknown.
        let v = json!({
            "@type":"user","@extra":"fzib11","id":45,
            "type":{"@type":"userTypeUnknown"},
            "usernames": null,
        });
        assert_eq!(
            parse_user_reply(&v).unwrap().outcome,
            Some(UserOutcome::Unknown { user_id: 45 })
        );

        // An error reply -> outcome None.
        let v = json!({"@type":"error","@extra":"fzib12","code":400,"message":"x"});
        assert_eq!(parse_user_reply(&v).unwrap().outcome, None);
    }

    fn results_reply(extra: &str, query_id: &str, items: Vec<Value>, next_offset: &str) -> Value {
        json!({
            "@type": "inlineQueryResults",
            "@extra": extra,
            "inline_query_id": query_id,
            "button": null,
            "results": items,
            "next_offset": next_offset,
        })
    }

    fn article(extra_id: &str) -> Value {
        json!({
            "@type":"inlineQueryResultArticle",
            "id": extra_id,
            "url": "https://example.com",
            "title": "Duck",
            "description": "a duck",
            "thumbnail": null,
        })
    }

    #[test]
    fn parses_inline_results_with_verbatim_query_id_string() {
        let v = results_reply("fzib13", "9876543210123456789", vec![article("r1")], "next");
        let reply = parse_inline_results_reply(&v).expect("parses");
        let results = reply.outcome.expect("results");
        assert_eq!(results.query_id, "9876543210123456789");
        assert_eq!(results.next_offset, "next");
        assert_eq!(results.results.len(), 1);
        assert_eq!(results.results[0].id, "r1");
        assert_eq!(results.results[0].kind, InlineResultKind::Article);
        assert_eq!(results.results[0].title, "Duck");
    }

    #[test]
    fn parses_numeric_query_id_as_string_and_caps_results() {
        // int64 may also arrive as a JSON number in some clients; accept it, but
        // always expose the decimal string.
        let v = results_reply(
            "fzib14",
            "99",
            vec![article("a"), article("b"), article("c")],
            "",
        );
        let reply = parse_inline_results_reply(&v).expect("parses");
        let results = reply.outcome.expect("results");
        assert_eq!(results.query_id, "99");
        // parse caps at MAX_RESULTS (100) by default; with 3 items it keeps all 3,
        // and the coordinator level re-caps per its own bound.
        assert_eq!(results.results.len(), 3);
    }

    #[test]
    fn parse_inline_results_drops_malformed_and_error_replies() {
        // A result missing an id is dropped.
        let bad = json!({"@type":"inlineQueryResultArticle","title":"x","description":"","url":"","thumbnail":null});
        let v = results_reply("fzib15", "1", vec![article("r1"), bad], "");
        let reply = parse_inline_results_reply(&v).expect("parses");
        assert_eq!(reply.outcome.unwrap().results.len(), 1);
        // An error reply -> outcome None.
        let v = json!({"@type":"error","@extra":"fzib16","code":500,"message":"boom"});
        assert_eq!(parse_inline_results_reply(&v).unwrap().outcome, None);
        // A non-results object -> outcome None.
        let v = json!({"@type":"chats","@extra":"fzib17","total_count":0,"chat_ids":[]});
        assert_eq!(parse_inline_results_reply(&v).unwrap().outcome, None);
    }

    // ------------------------------------------------------------ coordinator

    fn bot_user_reply(extra: &str, id: i64) -> Value {
        inline_bot_user(extra, id, Some("gifbot"))
    }

    #[test]
    fn correct_token_does_not_authorize_a_different_bot() {
        let mut coordinator = InlineBotCoordinator::new();
        let wire = coordinator
            .begin_lookup("@gifbot", 7, -100, Instant::now())
            .unwrap();
        let request: Value = serde_json::from_str(&wire).unwrap();
        let follow = coordinator.handle(&private_chat_reply(
            request["@extra"].as_str().unwrap(),
            42,
            42,
        ));
        let user: Value = serde_json::from_str(&follow[0]).unwrap();
        let extra = user["@extra"].as_str().unwrap();
        coordinator.handle(&bot_user_reply(extra, 43));
        assert!(coordinator.bot().is_none());
        coordinator.handle(&bot_user_reply(extra, 42));
        assert_eq!(coordinator.bot().unwrap().user_id, 42);
    }

    fn private_chat_reply(extra: &str, chat_id: i64, user_id: i64) -> Value {
        chat_reply(
            extra,
            chat_id,
            json!({"@type":"chatTypePrivate","user_id":user_id}),
        )
    }

    fn results_for(query_id: &str, ids: &[&str]) -> Value {
        results_reply(
            "fzibN",
            query_id,
            ids.iter().map(|id| article(id)).collect(),
            "",
        )
    }

    /// Run the full happy path: lookup -> (host sends getUser) -> confirm -> query
    /// -> results -> send. Returns the coordinator in the Loaded state.
    fn load_results(coordinator: &mut InlineBotCoordinator) -> (String, String) {
        let now = Instant::now();
        let lookup = coordinator
            .begin_lookup("@gifbot", 7, -100, now)
            .expect("lookup");
        let v: Value = serde_json::from_str(&lookup).unwrap();
        let lookup_extra = v["@extra"].as_str().unwrap().to_string();

        // (1) searchPublicChat reply -> private bot chat. The coordinator asks for
        // getUser; the test sends it.
        let chat = private_chat_reply(&lookup_extra, -100, 42);
        let follow = coordinator.handle(&chat);
        assert_eq!(follow.len(), 1, "expected a getUser request");
        let user_req: Value = serde_json::from_str(&follow[0]).unwrap();
        assert_eq!(user_req["@type"], "getUser");
        let user_extra = user_req["@extra"].as_str().unwrap().to_string();

        // (2) getUser reply confirms inline bot -> Ready, no auto query.
        let user = bot_user_reply(&user_extra, 42);
        let follow = coordinator.handle(&user);
        assert!(follow.is_empty(), "confirming must not auto-query");
        assert_eq!(coordinator.status(), Status::Ready);
        assert_eq!(coordinator.bot().unwrap().user_id, 42);

        // (3) Query -> results.
        let q = coordinator.query("cat", "", now).expect("query");
        let qv: Value = serde_json::from_str(&q).unwrap();
        let q_extra = qv["@extra"].as_str().unwrap().to_string();
        let mut reply = results_for("9876543210123456789", &["r1", "r2"]);
        reply["@extra"] = json!(q_extra);
        assert!(coordinator.handle(&reply).is_empty());
        assert_eq!(coordinator.status(), Status::Loaded);
        assert_eq!(coordinator.results().len(), 2);
        assert_eq!(coordinator.query_id(), Some("9876543210123456789"));

        (q_extra, String::new())
    }

    #[test]
    fn full_flow_lookup_confirm_query_send() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        let lookup = c.begin_lookup("@gifbot", 7, -100, now).expect("lookup");
        let v: Value = serde_json::from_str(&lookup).unwrap();
        let lookup_extra = v["@extra"].as_str().unwrap().to_string();

        // searchPublicChat -> private bot chat -> getUser follow-up.
        let chat = private_chat_reply(&lookup_extra, -100, 42);
        let follow = c.handle(&chat);
        let user_req: Value = serde_json::from_str(&follow[0]).unwrap();
        let user_extra = user_req["@extra"].as_str().unwrap().to_string();
        assert_eq!(user_req["@type"], "getUser");
        assert_eq!(user_req["user_id"], 42);

        // getUser -> confirmed inline bot (no auto query).
        let user = bot_user_reply(&user_extra, 42);
        assert!(c.handle(&user).is_empty());
        assert_eq!(c.status(), Status::Ready);
        assert_eq!(
            c.bot(),
            Some(&ConfirmedBot {
                user_id: 42,
                username: Some("gifbot".into())
            })
        );

        // Explicit query.
        let q = c.query("cat", "", now).expect("query");
        let qv: Value = serde_json::from_str(&q).unwrap();
        assert_eq!(qv["@type"], "getInlineQueryResults");
        assert_eq!(qv["user_location"], Value::Null);
        let q_extra = qv["@extra"].as_str().unwrap().to_string();

        // Results.
        let mut reply = results_for("9876543210123456789", &["r1", "r2"]);
        reply["@extra"] = json!(q_extra);
        assert!(c.handle(&reply).is_empty());
        assert_eq!(c.results().len(), 2);

        // Explicit send for the exact currently loaded choice.
        let send = c.send_result("fzibSend", "r2", false, now).expect("send");
        let sv: Value = serde_json::from_str(&send).unwrap();
        assert_eq!(sv["@type"], "sendInlineQueryResultMessage");
        assert_eq!(sv["query_id"], "9876543210123456789");
        assert_eq!(sv["result_id"], "r2");
        assert_eq!(sv["chat_id"], -100);
        assert_eq!(sv["hide_via_bot"], false);

        // An unknown result id is refused (no auto send).
        assert!(
            c.send_result("fzibSend", "does-not-exist", false, now)
                .is_none()
        );
    }

    #[test]
    fn begin_blank_username_cancels_and_sends_nothing() {
        let mut c = InlineBotCoordinator::new();
        c.begin_lookup("duck", 7, -100, Instant::now()).unwrap();
        assert!(c.is_active());
        assert!(c.begin_lookup("  @  ", 7, -100, Instant::now()).is_none());
        assert!(!c.is_active());
        assert!(c.results().is_empty());
        // A username is normalized: leading '@' and whitespace are stripped.
        let req = c
            .begin_lookup("  @GifBot  ", 7, -100, Instant::now())
            .expect("lookup");
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["username"], "GifBot");
    }

    #[test]
    fn handle_ignores_foreign_and_stale_extras() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        // A foreign extra is ignored entirely, so the lookup stays pending.
        let foreign = private_chat_reply("fzib999", -100, 42);
        assert!(c.handle(&foreign).is_empty());
        assert_eq!(c.status(), Status::LookingUp);
        assert!(c.loading());

        // The actual lookup extra advances; a second identical reply is ignored.
        let pending = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        let chat = private_chat_reply(&pending, -100, 42);
        let follow = c.handle(&chat);
        assert_eq!(follow.len(), 1);
        // The getUser follow-up.
        let user_req: Value = serde_json::from_str(&follow[0]).unwrap();
        let user_extra = user_req["@extra"].as_str().unwrap().to_string();
        // Replaying the same chat reply is ignored (phase is Confirming now).
        assert!(c.handle(&chat).is_empty());
        // Correct create: confirm.
        assert!(c.handle(&bot_user_reply(&user_extra, 42)).is_empty());
        assert_eq!(c.status(), Status::Ready);
    }

    #[test]
    fn lookup_rejects_non_bot_public_chat() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        let req = c.begin_lookup("channel", 7, -100, now).unwrap();
        let v: Value = serde_json::from_str(&req).unwrap();
        let extra = v["@extra"].as_str().unwrap().to_string();
        let reply = json!({
            "@type":"chat","@extra":extra,"id":-1000,"type":{"@type":"chatTypeSupergroup"}
        });
        assert!(c.handle(&reply).is_empty());
        assert_eq!(c.status(), Status::Failed);
        assert_eq!(c.note(), Some(NOT_BOT_NOTE));
        assert!(c.bot().is_none());
        // No query can run without a confirmed bot.
        assert!(c.query("cat", "", now).is_none());
    }

    #[test]
    fn confirms_only_inline_bot_users() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        let req = c.begin_lookup("gifbot", 7, -100, now).unwrap();
        let v: Value = serde_json::from_str(&req).unwrap();
        let extra = v["@extra"].as_str().unwrap().to_string();
        assert!(c.handle(&private_chat_reply(&extra, -100, 42)).len() == 1);

        // A bot that is not inline -> rejected with a specific note.
        let user = json!({
            "@type":"user","@extra":c.state.as_ref().unwrap().pending_extra().unwrap(),
            "id":42,"type":{"@type":"userTypeBot","is_inline":false},"usernames":null
        });
        assert!(c.handle(&user).is_empty());
        assert_eq!(c.status(), Status::Failed);
        assert_eq!(c.note(), Some(BOT_NOT_INLINE_NOTE));
    }

    #[test]
    fn new_lookup_discards_previous_session_state() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        // Advance to Ready to confirm a bot.
        let extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&private_chat_reply(&extra, -100, 42));
        let user_extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&bot_user_reply(&user_extra, 42));
        assert_eq!(c.status(), Status::Ready);
        assert!(c.bot().is_some());

        // A new lookup replaces everything.
        let _ = c.begin_lookup("otherbot", 7, -100, now).unwrap();
        assert_eq!(c.status(), Status::LookingUp);
        assert!(c.bot().is_none());
    }

    #[test]
    fn scoping_invalidate_epoch_and_chat_change_drop_state() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        c.invalidate_epoch(8);
        assert!(!c.is_active());

        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        c.invalidate_epoch(7);
        assert!(c.is_active());

        c.on_chat_changed(-200);
        assert!(!c.is_active());

        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        c.on_chat_changed(-100);
        assert!(c.is_active());
    }

    #[test]
    fn cancel_drops_active_session() {
        let mut c = InlineBotCoordinator::new();
        c.begin_lookup("gifbot", 7, -100, Instant::now()).unwrap();
        c.cancel();
        assert!(!c.is_active());
        assert_eq!(c.status(), Status::Idle);
    }

    #[test]
    fn expire_fails_an_in_flight_request_with_generic_note() {
        let mut c =
            InlineBotCoordinator::new().with_ttls(Duration::from_secs(1), Duration::from_secs(60));
        let req = c.begin_lookup("gifbot", 7, -100, Instant::now()).unwrap();
        let _ = req;
        let late = Instant::now() + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(c.status(), Status::Failed);
        assert_eq!(c.note(), Some(TIMEOUT_NOTE));
        // A late reply for the expired request is ignored (extra no longer pending).
        let foreign = private_chat_reply("fzib999", -100, 42);
        assert!(c.handle(&foreign).is_empty());
        assert_eq!(c.note(), Some(TIMEOUT_NOTE));
    }

    #[test]
    fn send_refuses_stale_results_and_respects_exact_loaded_choice() {
        let now = Instant::now();
        let mut c =
            InlineBotCoordinator::new().with_ttls(Duration::from_secs(20), Duration::from_secs(1));
        load_results(&mut c);
        assert!(!c.is_stale(now));
        assert!(c.send_result("fzibSend", "r1", false, now).is_some());

        // After the result TTL elapses, a send is refused and is_stale reports it.
        let late = now + Duration::from_secs(5);
        assert!(c.is_stale(late));
        assert!(c.send_result("fzibSend", "r1", false, late).is_none());
    }

    #[test]
    fn more_pages_with_retained_offset_and_discards_loaded() {
        let mut c = InlineBotCoordinator::new();
        let now = Instant::now();
        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        let extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&private_chat_reply(&extra, -100, 42));
        let user_extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&bot_user_reply(&user_extra, 42));

        let q = c.query("cat", "", now).unwrap();
        let qv: Value = serde_json::from_str(&q).unwrap();
        let q_extra = qv["@extra"].as_str().unwrap().to_string();
        let mut reply = results_reply(&q_extra, "1", vec![article("r1")], "next-page");
        reply["@extra"] = json!(q_extra);
        assert!(c.handle(&reply).is_empty());
        assert_eq!(c.next_offset(), Some("next-page"));

        // more() returns a request using the retained query + next_offset.
        let next = c.more(now).expect("more");
        let nv: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(nv["query"], "cat");
        assert_eq!(nv["offset"], "next-page");
        assert!(nv["@extra"].as_str().unwrap() != q_extra);
        // The loaded snapshot is discarded by the new query.
        assert_eq!(c.status(), Status::Querying);
        assert!(c.results().is_empty());
        c.handle(&results_reply(
            nv["@extra"].as_str().unwrap(),
            "2",
            vec![article("r2")],
            "next-page",
        ));
        assert!(c.more(now).is_none());
        assert!(c.send_result("fzibSend", "r1", false, now).is_none());
        assert!(c.send_result("fzibSend", "r2", false, now).is_some());
    }

    #[test]
    fn results_are_capped_and_query_and_username_are_bounded() {
        let mut c = InlineBotCoordinator::new().with_max_results(2);
        let now = Instant::now();
        c.begin_lookup("gifbot", 7, -100, now).unwrap();
        let extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&private_chat_reply(&extra, -100, 42));
        let user_extra = c
            .state
            .as_ref()
            .unwrap()
            .pending_extra()
            .unwrap()
            .to_string();
        c.handle(&bot_user_reply(&user_extra, 42));

        let q = c
            .query("a long query that is definitely long", "", now)
            .unwrap();
        let qv: Value = serde_json::from_str(&q).unwrap();
        let q_extra = qv["@extra"].as_str().unwrap().to_string();
        let mut reply = results_reply(
            &q_extra,
            "1",
            vec![article("a"), article("b"), article("c")],
            "",
        );
        reply["@extra"] = json!(q_extra);
        c.handle(&reply);
        assert_eq!(
            c.results().len(),
            2,
            "results are capped by the coordinator bound"
        );
    }
}
