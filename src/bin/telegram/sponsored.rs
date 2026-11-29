#![allow(dead_code)]
// Public API for the future sponsored integration; the binary crate does not call it yet (see document.rs for the same pattern).

//! Standalone, typed handling of TDLib sponsored messages.
//!
//! This module owns only the sponsored-message slice of the app: building the
//! `getChatSponsoredMessages` impression request and interpreting its reply,
//! plus the `clickChatSponsoredMessage` / `reportChatSponsoredMessage` /
//! `viewMessages` helpers and a safe destination (placement) classifier.
//! It deliberately does **not** touch the session, parse dispatch, or UI — the
//! future sponsored integration owns rendering and the gate that decides when a
//! chat is eligible. Nothing here grants or removes bot access, and sponsored
//! media is never dropped: a sponsored message whose content is an
//! animation/photo/video keeps its media kind and file id.
//!
//! The schema this is pinned against is the project's pinned `td_api.tl`
//! (see `/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! getChatSponsoredMessages chat_id:int53 = SponsoredMessages;
//! sponsoredMessages messages:vector<sponsoredMessage> messages_between:int32 = SponsoredMessages;
//! sponsoredMessage message_id:int53 is_recommended:Bool can_be_reported:Bool
//!     content:MessageContent sponsor:advertisementSponsor title:string button_text:string
//!     accent_color_id:int32 background_custom_emoji_id:int64 additional_info:string = SponsoredMessage;
//! advertisementSponsor url:string photo:photo info:string = AdvertisementSponsor;
//! clickChatSponsoredMessage chat_id:int53 message_id:int53 is_media_click:Bool from_fullscreen:Bool = Ok;
//! reportChatSponsoredMessage chat_id:int53 message_id:int53 option_id:bytes = ReportSponsoredResult;
//! viewMessages chat_id:int53 message_ids:vector<int53> source:MessageSource force_read:Bool = Ok;
//! ```
//!
//! # Correctness contract
//!
//! * **Typed** — a reply is decoded into [`SponsoredMessage`]/[`SponsoredMessages`]
//!   or one of the [`SponsoredOutcome`] alternatives; no loose `Value` escapes.
//! * **Bounded** — [`Bounds`] caps how many messages are kept and how many
//!   characters any text field may hold, so a huge or hostile reply cannot
//!   allocate without limit. Truncation is reported, never silent.
//! * **Exact-correlated per auth epoch / chat / token** — the impression request
//!   is stamped with an [`AuthEpoch`], a chat id and a unique `@extra` token
//!   ([`SponsoredRequest`]). Only a reply carrying the exact same token and the
//!   same epoch is accepted; a reply for another token, another epoch, or an
//!   unrelated update is ignored and the outstanding request is preserved.
//!   The [`SponsoredTracker`] enforces this statefully.
//! * **Distinct outcomes** — a successful reply with zero messages
//!   ([`SponsoredOutcome::Empty`]) is never confused with an error, an
//!   unrecognized/foreign reply ([`SponsoredOutcome::Unknown`]), a malformed
//!   payload ([`SponsoredOutcome::Malformed`]), or a reply that carries ads
//!   ([`SponsoredOutcome::Messages`]).

use serde_json::{Map, Value, json};

use crate::telegram::base64;
use crate::telegram::model::ChatKind;

/// Standalone sponsored-media identity/readiness adapter. Declared here (rather
/// than in `mod.rs`) so this lane does not touch the module registry.
#[path = "sponsored_media.rs"]
pub mod sponsored_media;

/// Bounded sponsored GIF/video download + frame-readiness adapter. Also declared
/// here so this lane owns the whole sponsored slice in one module namespace.
#[path = "sponsored_playback.rs"]
pub mod sponsored_playback;

// ---------------------------------------------------------------- bounds

/// Hard limits applied while decoding a reply so a hostile or oversized
/// response can never allocate without bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// Maximum number of sponsored messages kept from a reply. Extra messages
    /// are dropped and reported via `SponsoredMessages::truncated`.
    pub max_messages: usize,
    /// Maximum number of characters kept from any free-form text field
    /// (title, button text, sponsor url/info, caption, additional info).
    /// Strings longer than this are cut *on a char boundary* and reported.
    pub max_text_len: usize,
}

/// Default decoding bounds.
pub const DEFAULT_MAX_MESSAGES: usize = 64;
/// Default per-text-field character cap.
pub const DEFAULT_MAX_TEXT_LEN: usize = 512;

impl Default for Bounds {
    fn default() -> Self {
        Bounds {
            max_messages: DEFAULT_MAX_MESSAGES,
            max_text_len: DEFAULT_MAX_TEXT_LEN,
        }
    }
}

// ---------------------------------------------------------- correlation

/// A monotonically advancing authentication epoch. Each time the app crosses a
/// boundary that invalidates in-flight work (a fresh connection, a re-login,
/// a token reset) it must bump the epoch; a reply recorded under an older epoch
/// is then discarded by the tracker rather than applied to newer state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AuthEpoch(pub u64);

impl AuthEpoch {
    /// The next epoch after this one.
    pub fn next(self) -> Self {
        AuthEpoch(self.0.wrapping_add(1))
    }
}

/// The exact context an impression request was issued under. A reply is only
/// accepted if it carries the same `@extra` token; the epoch and chat id are
/// retained so the tracker can also refuse replies that arrive after the epoch
/// advanced or from a request for a different chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsoredRequest {
    pub epoch: AuthEpoch,
    pub chat_id: i64,
    /// Correlation token placed in `@extra`. Must be unique per in-flight
    /// request; the app's `TgClient::fresh_extra()` is the intended source.
    pub token: String,
}

impl SponsoredRequest {
    pub fn new(epoch: AuthEpoch, chat_id: i64, token: impl Into<String>) -> Self {
        SponsoredRequest {
            epoch,
            chat_id,
            token: token.into(),
        }
    }

    /// The `getChatSponsoredMessages` request body. `@extra` is set only when a
    /// non-empty token was supplied (an empty token disables correlation).
    pub fn to_json(&self) -> String {
        sponsored_request_json(self.chat_id, &self.token)
    }
}

/// Build the `getChatSponsoredMessages` request for `chat_id`. When `token` is
/// non-empty it is placed in `@extra` so the reply can be exactly correlated.
pub fn sponsored_request_json(chat_id: i64, token: &str) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("getChatSponsoredMessages"));
    if !token.is_empty() {
        obj.insert("@extra".to_string(), json!(token));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    Value::Object(obj).to_string()
}

// -------------------------------------------------- typed sponsored types
//
// These mirror the pinned schema. All numeric fields are decoded as `i64` (the
// parser accepts either a JSON number or a string, as TDLib may emit either);
// `accent_color_id` is an int32 and is widened to `i32` where it stays in range.

/// The content of a sponsored message. Per the schema, only `messageText`,
/// `messageAnimation`, `messagePhoto` and `messageVideo` are valid; anything
/// else is preserved as [`SponsoredContent::Other`] so media is never dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SponsoredContent {
    /// `messageText`: the plain text.
    Text { plain_text: String },
    /// `messageAnimation`: the cached animation.
    Animation {
        /// The underlying `file.id` of the animation, if one was present.
        file_id: Option<i64>,
        /// The `file.id` of the animation thumbnail/cover, if one was present.
        /// This is a *separate* file from the full animation: the thumbnail is
        /// raster-able before the animation itself is downloaded.
        thumbnail_file_id: Option<i64>,
        caption: String,
    },
    /// `messagePhoto`: the cached photo.
    Photo {
        /// The `file.id` of the largest photo size, if one was present.
        file_id: Option<i64>,
        /// The `file.id` of the smallest distinct photo size, if one exists. Read
        /// readiness for this placeholder is tracked separately from the full
        /// photo file.
        thumbnail_file_id: Option<i64>,
        caption: String,
    },
    /// `messageVideo`: the cached video.
    Video {
        /// The underlying `file.id` of the video, if one was present.
        file_id: Option<i64>,
        /// The `file.id` of the video thumbnail/cover, if one was present.
        thumbnail_file_id: Option<i64>,
        caption: String,
    },
    /// An unrecognized content type (kept verbatim, never dropped).
    Other { kind: String },
}

impl SponsoredContent {
    /// The TDLib `@type` name for this content.
    pub fn kind_name(&self) -> &'static str {
        match self {
            SponsoredContent::Text { .. } => "messageText",
            SponsoredContent::Animation { .. } => "messageAnimation",
            SponsoredContent::Photo { .. } => "messagePhoto",
            SponsoredContent::Video { .. } => "messageVideo",
            SponsoredContent::Other { .. } => "other",
        }
    }

    /// The media file id for animation/photo/video content, if one was found.
    pub fn media_file_id(&self) -> Option<i64> {
        match self {
            SponsoredContent::Animation { file_id, .. }
            | SponsoredContent::Photo { file_id, .. }
            | SponsoredContent::Video { file_id, .. } => *file_id,
            SponsoredContent::Text { .. } | SponsoredContent::Other { .. } => None,
        }
    }

    /// The display-thumbnail (placeholder cover) file id for media content, if a
    /// distinct one exists. This is intentionally separate from the full media
    /// file id: a placeholder may be ready while the full media is still
    /// downloading, and vice versa.
    pub fn thumbnail_file_id(&self) -> Option<i64> {
        match self {
            SponsoredContent::Animation {
                thumbnail_file_id, ..
            }
            | SponsoredContent::Photo {
                thumbnail_file_id, ..
            }
            | SponsoredContent::Video {
                thumbnail_file_id, ..
            } => *thumbnail_file_id,
            SponsoredContent::Text { .. } | SponsoredContent::Other { .. } => None,
        }
    }

    /// True if this is a media-bearing content type (animation/photo/video).
    pub fn is_media(&self) -> bool {
        self.media_file_id().is_some()
            || matches!(
                self,
                SponsoredContent::Animation { .. }
                    | SponsoredContent::Photo { .. }
                    | SponsoredContent::Video { .. }
            )
    }
}

/// Information about the sponsor of an advertisement (`advertisementSponsor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sponsor {
    /// Sponsor URL opened when the advertisement is clicked.
    pub url: String,
    /// `file.id` of the largest sponsor photo size, if one is present. `photo`
    /// may legitimately be null in the schema; that maps to `None`.
    pub photo_file_id: Option<i64>,
    /// Additional optional information about the sponsor.
    pub info: String,
}

/// A fully typed, bounded sponsored message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsoredMessage {
    /// Message identifier; unique within the chat among ordinary and sponsored.
    pub message_id: i64,
    /// True if the message must be labeled "recommended" instead of "sponsored".
    pub is_recommended: bool,
    /// True if the message can be reported via `reportChatSponsoredMessage`.
    pub can_be_reported: bool,
    pub content: SponsoredContent,
    pub sponsor: Sponsor,
    pub title: String,
    /// Text for the message action button.
    pub button_text: String,
    /// Identifier of the accent color for title, button text and background.
    pub accent_color_id: i32,
    /// Identifier of a custom emoji for the message background; 0 if none.
    pub background_custom_emoji_id: i64,
    /// Additional information shown along with the message (empty if none).
    pub additional_info: String,
    /// True if any text field was truncated to the bounds, or the message was
    /// otherwise reduced. The decoder never silently loses data.
    pub truncated: bool,
}

impl SponsoredMessage {
    /// The recommendation label: "recommended" when `is_recommended`, otherwise
    /// "sponsored".
    pub fn label(&self) -> &'static str {
        if self.is_recommended {
            "recommended"
        } else {
            "sponsored"
        }
    }

    /// The media file id of the content, if this message carries media.
    pub fn media_file_id(&self) -> Option<i64> {
        self.content.media_file_id()
    }

    /// The sponsor photo file id, if present.
    pub fn sponsor_photo_file_id(&self) -> Option<i64> {
        self.sponsor.photo_file_id
    }
}

/// The typed result of a `getChatSponsoredMessages` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsoredMessages {
    /// Bounded list of sponsored messages (at most `Bounds.max_messages`).
    pub messages: Vec<SponsoredMessage>,
    /// Minimum number of messages between shown sponsored messages, or 0 if
    /// only one must be shown after all ordinary messages. Clamped to `>= 0`.
    pub messages_between: i32,
    /// True if messages were dropped (bound exceeded or malformed entries
    /// skipped) or any contained message/string was truncated.
    pub truncated: bool,
}

impl SponsoredMessages {
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Number of messages that must be labeled "recommended".
    pub fn recommended_count(&self) -> usize {
        self.messages.iter().filter(|m| m.is_recommended).count()
    }

    /// Number of messages that carry media content.
    pub fn media_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.content.is_media())
            .count()
    }
}

// --------------------------------------------------------------- outcomes

/// An error returned by TDLib for a correlated request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsoredError {
    pub code: i32,
    pub message: String,
}

/// The outcome of interpreting a raw reply in the context of a request.
///
/// The variants are intentionally distinct so that a successful **empty**
/// result can never be mistaken for an error, an unexpected/foreign message, a
/// malformed payload, or a non-empty ad set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SponsoredOutcome {
    /// The reply was correlated and carried at least one parsed message.
    Messages(SponsoredMessages),
    /// The reply was correlated and was a successful `sponsoredMessages` with
    /// zero entries. (A *valid* empty result, distinct from any failure.)
    Empty,
    /// A correlated TDLib `error` object.
    Error(SponsoredError),
    /// A reply that is not for this request (foreign `@extra`, no pending
    /// request, an unseen `@type`) or a stale epoch. Carries a reason.
    Unknown(String),
    /// The payload was not valid JSON or did not have the required shape.
    /// Carries a reason.
    Malformed(String),
}

impl SponsoredOutcome {
    /// True for any successful outcome (empty or non-empty).
    pub fn is_success(&self) -> bool {
        matches!(
            self,
            SponsoredOutcome::Messages(_) | SponsoredOutcome::Empty
        )
    }

    /// True only for a successful result with zero ads.
    pub fn is_empty(&self) -> bool {
        matches!(self, SponsoredOutcome::Empty)
    }

    /// The parsed ad set, if this is a `Messages` outcome.
    pub fn as_messages(&self) -> Option<&SponsoredMessages> {
        match self {
            SponsoredOutcome::Messages(m) => Some(m),
            _ => None,
        }
    }

    /// Number of parsed messages, or 0 for any non-`Messages` outcome.
    pub fn message_count(&self) -> usize {
        match self {
            SponsoredOutcome::Messages(m) => m.len(),
            _ => 0,
        }
    }
}

// ---------------------------------------------------------- request/state

/// Parses a raw reply against an expected request context. Purely functional:
/// it checks that the reply's `@extra` matches `request.token` (when a token
/// was set) and then decodes the payload. World-less, so the caller is
/// responsible for its own correlation state; the [`SponsoredTracker`] is the
/// stateful convenience wrapper around this.
///
/// Returns [`SponsoredOutcome::Unknown`] both for a token mismatch and for an
/// unrecognized `@type`; use [`SponsoredTracker`] if you need to distinguish
/// "not my reply, keep waiting" from "my reply, but unrecognizable".
pub fn parse_response(raw: &str, request: &SponsoredRequest, bounds: Bounds) -> SponsoredOutcome {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return SponsoredOutcome::Malformed(format!("invalid JSON: {e}")),
    };
    if !request.token.is_empty() {
        let extra = v.get("@extra").and_then(Value::as_str);
        if extra != Some(request.token.as_str()) {
            return SponsoredOutcome::Unknown(format!("expected @extra {:?}", extra));
        }
    }
    parse_sponsored_value(&v, &bounds)
}

/// A stateful gatekeeper that ensures a reply is only ever accepted for the
/// exact request it belongs to (auth epoch + chat id + token).
///
/// A reply is consumed (and the outstanding request cleared) only when its
/// `@extra` matches the pending token and the pending epoch is still current.
/// A reply for a different token, or one received after the epoch advanced, is
/// ignored and the pending request is preserved (except for a stale epoch,
/// which is discarded).
#[derive(Debug, Default)]
pub struct SponsoredTracker {
    pending: Option<SponsoredRequest>,
}

impl SponsoredTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The currently outstanding request, if any.
    pub fn pending(&self) -> Option<&SponsoredRequest> {
        self.pending.as_ref()
    }

    pub fn is_in_flight(&self) -> bool {
        self.pending.is_some()
    }

    /// Record a new outstanding request. Any previous pending request is
    /// superseded: because each `begin` uses a fresh token, a reply to the old
    /// request will no longer match and is ignored.
    pub fn begin(
        &mut self,
        epoch: AuthEpoch,
        chat_id: i64,
        token: impl Into<String>,
    ) -> SponsoredRequest {
        let request = SponsoredRequest::new(epoch, chat_id, token);
        self.pending = Some(request.clone());
        request
    }

    /// Drop the outstanding request without a reply (e.g. on epoch change).
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Interpret `raw` in the context of the outstanding request.
    ///
    /// * A reply whose token does **not** match the pending token, or arrives
    ///   when nothing is pending, returns `Unknown` and leaves the pending
    ///   request untouched (it may still come).
    /// * A reply whose recorded epoch differs from `current_epoch` is stale: the
    ///   pending request is discarded and `Unknown` is returned.
    /// * A reply that cannot be parsed as JSON is `Malformed`; the pending
    ///   request is cancelled (fail closed) rather than left hanging.
    /// * Otherwise the reply is correlated and the pending request is cleared,
    ///   and the decoded [`SponsoredOutcome`] is returned.
    pub fn resolve(
        &mut self,
        raw: &str,
        current_epoch: AuthEpoch,
        bounds: Bounds,
    ) -> SponsoredOutcome {
        let Some(pending) = self.pending.as_ref() else {
            return SponsoredOutcome::Unknown("no outstanding request".to_string());
        };
        if pending.epoch != current_epoch {
            self.pending = None;
            return SponsoredOutcome::Unknown("stale auth epoch".to_string());
        }
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                // Junk cannot be correlated; do not hang the request.
                self.pending = None;
                return SponsoredOutcome::Malformed(format!("invalid JSON: {e}"));
            }
        };
        if !pending.token.is_empty() {
            let extra = v.get("@extra").and_then(Value::as_str);
            if extra != Some(pending.token.as_str()) {
                return SponsoredOutcome::Unknown(format!("expected @extra {:?}", extra));
            }
        }
        // Correlated: consume the request and decode.
        let _request = self.pending.take();
        parse_sponsored_value(&v, &bounds)
    }
}

// ------------------------------------------------------ action JSON helpers

/// Build a `clickChatSponsoredMessage` request. `extra`, when non-empty, is
/// placed in `@extra` for optional correlation with the `ok` reply.
pub fn click_json(
    chat_id: i64,
    message_id: i64,
    is_media_click: bool,
    from_fullscreen: bool,
    extra: Option<&str>,
) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("clickChatSponsoredMessage"));
    if let Some(e) = extra.filter(|e| !e.is_empty()) {
        obj.insert("@extra".to_string(), json!(e));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("message_id".to_string(), json!(message_id));
    obj.insert("is_media_click".to_string(), json!(is_media_click));
    obj.insert("from_fullscreen".to_string(), json!(from_fullscreen));
    Value::Object(obj).to_string()
}

/// Build a `reportChatSponsoredMessage` request. `option_id` is the base64
/// encoded option id (`bytes` in TDLib is base64 text); pass an empty slice for
/// the initial request without a chosen option.
pub fn report_json(chat_id: i64, message_id: i64, option_id: &[u8], extra: Option<&str>) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("reportChatSponsoredMessage"));
    if let Some(e) = extra.filter(|e| !e.is_empty()) {
        obj.insert("@extra".to_string(), json!(e));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("message_id".to_string(), json!(message_id));
    obj.insert("option_id".to_string(), json!(base64::encode(option_id)));
    Value::Object(obj).to_string()
}

/// A schema-valid `MessageSource` for a `viewMessages` request. Sponsored
/// messages are marked as viewed only when the full text is on screen, and the
/// source is used by TDLib to attribute the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageSource {
    ChatHistory,
    MessageThreadHistory,
    ForumTopicHistory,
    DirectMessagesChatTopicHistory,
    HistoryPreview,
    ChatList,
    Search,
    ChatEventLog,
    Notification,
    Screenshot,
    Other,
}

impl MessageSource {
    fn type_name(&self) -> &'static str {
        match self {
            MessageSource::ChatHistory => "messageSourceChatHistory",
            MessageSource::MessageThreadHistory => "messageSourceMessageThreadHistory",
            MessageSource::ForumTopicHistory => "messageSourceForumTopicHistory",
            MessageSource::DirectMessagesChatTopicHistory => {
                "messageSourceDirectMessagesChatTopicHistory"
            }
            MessageSource::HistoryPreview => "messageSourceHistoryPreview",
            MessageSource::ChatList => "messageSourceChatList",
            MessageSource::Search => "messageSourceSearch",
            MessageSource::ChatEventLog => "messageSourceChatEventLog",
            MessageSource::Notification => "messageSourceNotification",
            MessageSource::Screenshot => "messageSourceScreenshot",
            MessageSource::Other => "messageSourceOther",
        }
    }
}

/// Build a `viewMessages` request to mark a sponsored (or ordinary) message as
/// viewed. `source` is the view source; `None` sends `null` so TDLib guesses
/// from the chat open state (the schema's recommended default).
pub fn view_json(
    chat_id: i64,
    message_ids: &[i64],
    source: Option<MessageSource>,
    force_read: bool,
    extra: Option<&str>,
) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("viewMessages"));
    if let Some(e) = extra.filter(|e| !e.is_empty()) {
        obj.insert("@extra".to_string(), json!(e));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert(
        "message_ids".to_string(),
        Value::Array(message_ids.iter().map(|id| json!(id)).collect()),
    );
    obj.insert(
        "source".to_string(),
        match source {
            Some(s) => json!({"@type": s.type_name()}),
            None => Value::Null,
        },
    );
    obj.insert("force_read".to_string(), json!(force_read));
    Value::Object(obj).to_string()
}

// ------------------------------------------------- destination classification

/// A safe, typed classification of a chat's shape. The app's own
/// [`model::ChatKind`] is converted via [`From`] (see below) rather than by
/// string matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatClass {
    Private,
    BasicGroup,
    Supergroup { is_channel: bool },
    Secret,
    Unknown,
}

/// Where sponsored messages may be placed. TDLib serves sponsored messages only
/// for channel chats and chats with bots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsoredDestination {
    /// A channel chat: eligible regardless of bots.
    Channel,
    /// A chat that contains a bot: eligible under the "chats with bots" rule.
    BotChat,
    /// A plain group/private/secret chat without a bot: not eligible.
    NotEligible,
    /// The chat shape is not yet known: gate should fail closed.
    Unknown,
}

impl SponsoredDestination {
    /// Whether an impression may be requested for this destination. Returns
    /// `false` for `NotEligible` and for `Unknown` (fail closed); the future
    /// integration may override the `Unknown` case if it can prove eligibility.
    pub fn can_request(self) -> bool {
        matches!(
            self,
            SponsoredDestination::Channel | SponsoredDestination::BotChat
        )
    }
}

/// Classify a chat into a sponsored placement. This is a total function: every
/// input maps to a destination and nothing panics or url-decodes strings.
///
/// Rules (from the official TDLib documentation for `getChatSponsoredMessages`:
/// ["for channel chats and chats with bots only"],
/// <https://core.telegram.org/tdlib/docs/classtd_1_1td__api_1_1get_chat_sponsored_messages.html>):
/// * A channel supergroup is always `Channel`.
/// * Any chat carrying a bot is `BotChat`.
/// * A plain supergroup/group/private/secret chat with no bot is `NotEligible`.
/// * An unknown shape is `Unknown` (fail closed).
pub fn classify_destination(class: ChatClass, has_bot: bool) -> SponsoredDestination {
    match class {
        ChatClass::Supergroup { is_channel: true } => SponsoredDestination::Channel,
        ChatClass::Private
        | ChatClass::BasicGroup
        | ChatClass::Secret
        | ChatClass::Supergroup { is_channel: false } => {
            if has_bot {
                SponsoredDestination::BotChat
            } else {
                SponsoredDestination::NotEligible
            }
        }
        ChatClass::Unknown => SponsoredDestination::Unknown,
    }
}

/// Map the connected slice's own [`ChatKind`] into a [`ChatClass`]. This is the
/// only place the sponsor slice touches the app's model types; it exists purely
/// as a convenience so the future integration can classify a chat it already
/// knows without re-deriving the shape from strings.
impl From<ChatKind> for ChatClass {
    fn from(kind: ChatKind) -> Self {
        match kind {
            ChatKind::Private => ChatClass::Private,
            ChatKind::BasicGroup => ChatClass::BasicGroup,
            ChatKind::Supergroup { is_channel } => ChatClass::Supergroup { is_channel },
            ChatKind::Secret { .. } => ChatClass::Secret,
            ChatKind::Unknown => ChatClass::Unknown,
        }
    }
}

// --------------------------------------------------- internal decode helpers

fn parse_sponsored_value(v: &Value, bounds: &Bounds) -> SponsoredOutcome {
    let Some(kind) = type_str(v) else {
        return SponsoredOutcome::Malformed("missing @type".to_string());
    };
    match kind {
        "error" => {
            let code = i32_at(v, "code").unwrap_or(-1);
            let message = str_at(v, "message").unwrap_or("").to_string();
            SponsoredOutcome::Error(SponsoredError { code, message })
        }
        "sponsoredMessages" => {
            let Some(messages_between) = i32_at(v, "messages_between").filter(|gap| *gap >= 0)
            else {
                return SponsoredOutcome::Malformed(
                    "sponsoredMessages missing valid placement spacing".to_string(),
                );
            };
            let Some(messages_arr) = v.get("messages").and_then(Value::as_array) else {
                return SponsoredOutcome::Malformed(
                    "sponsoredMessages missing messages array".to_string(),
                );
            };
            let mut messages: Vec<SponsoredMessage> = Vec::new();
            let mut truncated = false;
            let mut invalid = 0usize;
            for item in messages_arr {
                match parse_sponsored_message(item, bounds) {
                    Some(m) => {
                        truncated |= m.truncated;
                        if messages.len() < bounds.max_messages {
                            messages.push(m);
                        } else {
                            truncated = true;
                        }
                    }
                    None => {
                        truncated = true;
                        invalid += 1;
                    }
                }
            }
            // If TDLib sent messages but we could not decode any of them, this is
            // not a "successful empty" — report it as malformed instead.
            if !messages_arr.is_empty() && messages.is_empty() && invalid > 0 {
                return SponsoredOutcome::Malformed(format!(
                    "{invalid} sponsored message(s) were not decodable"
                ));
            }
            let result = SponsoredMessages {
                messages,
                messages_between,
                truncated,
            };
            if result.is_empty() {
                SponsoredOutcome::Empty
            } else {
                SponsoredOutcome::Messages(result)
            }
        }
        other => SponsoredOutcome::Unknown(other.to_string()),
    }
}

fn parse_sponsored_message(v: &Value, bounds: &Bounds) -> Option<SponsoredMessage> {
    let message_id = i64_at(v, "message_id")?;
    let is_recommended = bool_at(v, "is_recommended").unwrap_or(false);
    let can_be_reported = bool_at(v, "can_be_reported").unwrap_or(false);

    let (content, content_truncated) = parse_content(v.get("content")?, bounds)?;
    let (sponsor, sponsor_truncated) = parse_sponsor(v.get("sponsor")?, bounds)?;

    let (title, t) = bounded_str(v, "title", bounds.max_text_len);
    let (button_text, t2) = bounded_str(v, "button_text", bounds.max_text_len);
    let (additional_info, t3) = bounded_str(v, "additional_info", bounds.max_text_len);

    Some(SponsoredMessage {
        message_id,
        is_recommended,
        can_be_reported,
        content,
        sponsor,
        title,
        button_text,
        accent_color_id: i32_at(v, "accent_color_id").unwrap_or(0),
        background_custom_emoji_id: i64_at(v, "background_custom_emoji_id").unwrap_or(0),
        additional_info,
        truncated: content_truncated | sponsor_truncated | t | t2 | t3,
    })
}

fn parse_content(v: &Value, bounds: &Bounds) -> Option<(SponsoredContent, bool)> {
    let mut truncated = false;
    let kind = type_str(v)?;
    let content = match kind {
        "messageText" => {
            let plain = v
                .pointer("/text/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (plain, t) = truncate_str(plain, bounds.max_text_len);
            truncated |= t;
            SponsoredContent::Text { plain_text: plain }
        }
        "messageAnimation" => {
            let file_id = v.pointer("/animation/animation/id").and_then(val_i64);
            let thumbnail_file_id = v.pointer("/animation/thumbnail/file/id").and_then(val_i64);
            let (caption, t) = bounded_sub(v, "/caption/text", bounds.max_text_len);
            truncated |= t;
            SponsoredContent::Animation {
                file_id,
                thumbnail_file_id,
                caption,
            }
        }
        "messagePhoto" => {
            let file_id = v.get("photo").and_then(photo_file_id);
            let thumbnail_file_id = v.get("photo").and_then(photo_thumbnail_file_id);
            let (caption, t) = bounded_sub(v, "/caption/text", bounds.max_text_len);
            truncated |= t;
            SponsoredContent::Photo {
                file_id,
                thumbnail_file_id,
                caption,
            }
        }
        "messageVideo" => {
            let file_id = v.pointer("/video/video/id").and_then(val_i64);
            let thumbnail_file_id = v.pointer("/video/thumbnail/file/id").and_then(val_i64);
            let (caption, t) = bounded_sub(v, "/caption/text", bounds.max_text_len);
            truncated |= t;
            SponsoredContent::Video {
                file_id,
                thumbnail_file_id,
                caption,
            }
        }
        other => SponsoredContent::Other {
            kind: other.to_string(),
        },
    };
    Some((content, truncated))
}

fn parse_sponsor(v: &Value, bounds: &Bounds) -> Option<(Sponsor, bool)> {
    if v.is_null() {
        return None;
    }
    let mut truncated = false;
    let (url, t) = bounded_str(v, "url", bounds.max_text_len);
    truncated |= t;
    let (info, t) = bounded_str(v, "info", bounds.max_text_len);
    truncated |= t;
    let photo_file_id = v
        .get("photo")
        .filter(|p| !p.is_null())
        .and_then(photo_file_id);
    Some((
        Sponsor {
            url,
            photo_file_id,
            info,
        },
        truncated,
    ))
}

/// Extract the `file.id` of the largest (by area) photo size, scanning
/// `photo.sizes`. Sizes that are missing dimensions or a file id are skipped.
fn photo_file_id(v: &Value) -> Option<i64> {
    photo_sizes(v)
        .into_iter()
        .max_by_key(|(area, _)| *area)
        .map(|(_, id)| id)
}

/// Extract a distinct placeholder thumbnail `file.id` (the smallest photo size
/// that is not the full-size file), if one exists. `None` when there is only a
/// single photo size (no separate thumbnail to show) or no valid size.
fn photo_thumbnail_file_id(v: &Value) -> Option<i64> {
    let sizes = photo_sizes(v);
    let full = sizes
        .iter()
        .max_by_key(|(area, _)| *area)
        .map(|(_, id)| *id);
    let thumb = sizes
        .iter()
        .min_by_key(|(area, _)| *area)
        .map(|(_, id)| *id);
    match (full, thumb) {
        // Only report a placeholder when it is a genuinely distinct size/file.
        (Some(f), Some(t)) if f != t && sizes.len() >= 2 => Some(t),
        _ => None,
    }
}

/// Collect `(area, file_id)` for every valid photo size.
fn photo_sizes(v: &Value) -> Vec<(i64, i64)> {
    let Some(sizes) = v.get("sizes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for size in sizes {
        let (Some(w), Some(h), Some(id)) = (
            size.get("width").and_then(Value::as_u64),
            size.get("height").and_then(Value::as_u64),
            size.pointer("/photo/id").and_then(val_i64),
        ) else {
            continue;
        };
        let area = (w as i64).saturating_mul(h as i64);
        out.push((area, id));
    }
    out
}

// ------------------------------------------------- json value small helpers

/// Accepts an integer either as a JSON number or as a JSON string, as TDLib may
/// emit either for int64/int53 fields.
fn val_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn val_i32(value: &Value) -> Option<i32> {
    match value {
        Value::Number(n) => n.as_i64().and_then(|x| i32::try_from(x).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    val_i64(v.get(key)?)
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    val_i32(v.get(key)?)
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// Read a nested string field via a `/a/b` pointer, truncating to `max_chars`
/// and reporting whether it was cut.
fn bounded_sub(v: &Value, path: &str, max_chars: usize) -> (String, bool) {
    match v.pointer(path).and_then(Value::as_str) {
        Some(s) => truncate_str(s, max_chars),
        None => (String::new(), false),
    }
}

/// Read a top-level string field, truncating to `max_chars` and reporting
/// whether it was cut.
fn bounded_str(v: &Value, key: &str, max_chars: usize) -> (String, bool) {
    match v.get(key).and_then(Value::as_str) {
        Some(s) => truncate_str(s, max_chars),
        None => (String::new(), false),
    }
}

/// Truncate `value` to at most `max_chars` characters on a char boundary,
/// returning the bounded string and whether anything was dropped.
fn truncate_str(value: &str, max_chars: usize) -> (String, bool) {
    let mut chars = value.chars();
    let mut out = String::with_capacity(value.len().min(max_chars));
    for _ in 0..max_chars {
        match chars.next() {
            Some(c) => out.push(c),
            None => break,
        }
    }
    let truncated = chars.next().is_some();
    (out, truncated)
}

// ------------------------------------------------------------ report results

/// A single `reportOption` from the schema: `id:bytes text:string`. In TDLib
/// JSON the `bytes` `id` is base64 text; [`decode_option_id`] recovers the raw
/// bytes so a follow-up `reportChatSponsoredMessage` can resend the choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportOption {
    /// Base64-encoded option id as returned by TDLib (`id:bytes`).
    pub id_b64: String,
    /// Human-readable option text shown to the user.
    pub text: String,
}

/// The typed outcome of `reportChatSponsoredMessage` / `reportSponsoredChat`.
/// Mirrors the `ReportSponsoredResult` constructors in the pinned schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportSponsoredResult {
    /// The report was accepted.
    Ok,
    /// The message is too old or not found.
    Failed,
    /// The user must choose an option and resubmit the report with that id.
    OptionsRequired {
        title: String,
        options: Vec<ReportOption>,
    },
    /// Sponsored messages were hidden for the user in all chats.
    AdsHidden,
    /// The user asked to hide sponsored messages but Premium is required.
    PremiumRequired,
    /// An unrecognized result type (preserved, never dropped).
    Unknown(String),
}

impl ReportSponsoredResult {
    /// Parse a `ReportSponsoredResult` JSON value.
    pub fn parse(v: &Value) -> Option<Self> {
        let kind = v.get("@type")?.as_str()?;
        Some(match kind {
            "reportSponsoredResultOk" => ReportSponsoredResult::Ok,
            "reportSponsoredResultFailed" => ReportSponsoredResult::Failed,
            "reportSponsoredResultOptionRequired" => {
                let title = v
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let options = v
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(parse_report_option).collect())
                    .unwrap_or_default();
                ReportSponsoredResult::OptionsRequired { title, options }
            }
            "reportSponsoredResultAdsHidden" => ReportSponsoredResult::AdsHidden,
            "reportSponsoredResultPremiumRequired" => ReportSponsoredResult::PremiumRequired,
            other => ReportSponsoredResult::Unknown(other.to_string()),
        })
    }

    /// Parse a raw JSON reply string into a typed report result. Returns `None`
    /// only when the payload is not JSON or has no `@type`.
    pub fn parse_raw(raw: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(raw).ok()?;
        Self::parse(&v)
    }
}

fn parse_report_option(v: &Value) -> Option<ReportOption> {
    let text = v
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id_b64 = v
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(ReportOption { id_b64, text })
}

/// Decode the base64 option id carried by a [`ReportOption`], so the raw bytes
/// can be passed to [`report_json`] in a resubmitted report.
pub fn decode_option_id(id_b64: &str) -> Vec<u8> {
    base64_decode(id_b64)
}

/// Minimal standard base64 *decoder* (the inverse of `telegram::base64::encode`).
/// Whitespace is ignored, `=` (padding) stops decoding, and any invalid
/// character is treated as end-of-input. Options ids are well-formed, so this is
/// only a defensive fallback; it never panics.
fn base64_decode(input: &str) -> Vec<u8> {
    fn sextet(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut nbits: u32 = 0;
    for &b in input.as_bytes() {
        if b == b'=' {
            break;
        }
        if b == b'\n' || b == b'\r' || b == b' ' {
            continue;
        }
        let Some(v) = sextet(b) else {
            break;
        };
        acc = (acc << 6) | u32::from(v);
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
            acc &= (1u32 << nbits) - 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch(n: u64) -> AuthEpoch {
        AuthEpoch(n)
    }

    fn sponsored_value() -> Value {
        json!({
            "@type": "sponsoredMessages",
            "@extra": "tok-1",
            "messages": [
                {
                    "@type": "sponsoredMessage",
                    "message_id": 100,
                    "is_recommended": true,
                    "can_be_reported": true,
                    "content": {
                        "@type": "messagePhoto",
                        "photo": {
                            "@type": "photo",
                            "sizes": [
                                {"@type": "photoSize", "width": 100, "height": 100,
                                 "photo": {"@type": "file", "id": 11}}
                            ]
                        },
                        "caption": {"@type": "formattedText", "text": "cap", "entities": []}
                    },
                    "sponsor": {
                        "@type": "advertisementSponsor",
                        "url": "https://example.com",
                        "photo": {
                            "@type": "photo",
                            "sizes": [
                                {"@type": "photoSize", "width": 200, "height": 200,
                                 "photo": {"@type": "file", "id": 22}},
                                {"@type": "photoSize", "width": 50, "height": 50,
                                 "photo": {"@type": "file", "id": 23}}
                            ]
                        },
                        "info": "sponsor info"
                    },
                    "title": "T",
                    "button_text": "Open",
                    "accent_color_id": 7,
                    "background_custom_emoji_id": "999",
                    "additional_info": ""
                }
            ],
            "messages_between": 3
        })
    }

    #[test]
    fn request_json_has_type_extra_and_chat_id() {
        let req = SponsoredRequest::new(epoch(1), 42, "fz-deadbeef");
        let json = req.to_json();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatSponsoredMessages");
        assert_eq!(v["@extra"], "fz-deadbeef");
        assert_eq!(v["chat_id"], 42);
    }

    #[test]
    fn request_json_omits_extra_when_token_empty() {
        let json = sponsored_request_json(7, "");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatSponsoredMessages");
        assert!(v.get("@extra").is_none());
    }

    #[test]
    fn parses_nonempty_response_into_typed_messages() {
        let v = sponsored_value();
        let outcome = parse_sponsored_value(&v, &Bounds::default());
        let SponsoredOutcome::Messages(msgs) = outcome else {
            panic!("expected Messages, got {outcome:?}");
        };
        assert_eq!(msgs.messages_between, 3);
        assert_eq!(msgs.len(), 1);
        assert!(!msgs.truncated);
        let m = &msgs.messages[0];
        assert_eq!(m.message_id, 100);
        assert!(m.is_recommended);
        assert_eq!(m.label(), "recommended");
        assert!(m.can_be_reported);
        assert_eq!(m.title, "T");
        assert_eq!(m.button_text, "Open");
        assert_eq!(m.accent_color_id, 7);
        assert_eq!(m.background_custom_emoji_id, 999);
        assert_eq!(m.additional_info, "");
        assert!(!m.truncated);
        // Sponsor + media ids are preserved (sponsored media is not dropped).
        assert_eq!(m.sponsor.url, "https://example.com");
        assert_eq!(m.sponsor.info, "sponsor info");
        assert_eq!(m.sponsor.photo_file_id, Some(22)); // largest size wins
        assert_eq!(m.media_file_id(), Some(11));
        assert!(m.content.is_media());
        assert!(
            matches!(m.content, SponsoredContent::Photo { file_id: Some(11), ref caption, .. } if caption == "cap")
        );
    }

    #[test]
    fn distinguishes_successful_empty_from_others() {
        let empty = json!({
            "@type": "sponsoredMessages",
            "messages": [],
            "messages_between": 0
        });
        assert!(matches!(
            parse_sponsored_value(&empty, &Bounds::default()),
            SponsoredOutcome::Empty
        ));

        let err = json!({"@type":"error","code":500,"message":"boom"});
        assert_eq!(
            parse_sponsored_value(&err, &Bounds::default()),
            SponsoredOutcome::Error(SponsoredError {
                code: 500,
                message: "boom".into()
            })
        );

        let unknown = json!({"@type":"someOtherObject"});
        assert_eq!(
            parse_sponsored_value(&unknown, &Bounds::default()),
            SponsoredOutcome::Unknown("someOtherObject".into())
        );
    }

    #[test]
    fn all_malformed_messages_is_malformed_not_empty() {
        let v = json!({
            "@type": "sponsoredMessages",
            "messages": [
                {"@type": "sponsoredMessage", "title": "no message_id"},
                {"@type": "sponsoredMessage", "message_id": 1, "sponsor": {"@type": "advertisementSponsor"}}
            ],
            "messages_between": 0
        });
        let outcome = parse_sponsored_value(&v, &Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Malformed(_)));
        // And a truly empty, valid list is never malformed.
        let ok = json!({"@type":"sponsoredMessages","messages":[],"messages_between":0});
        assert!(matches!(
            parse_sponsored_value(&ok, &Bounds::default()),
            SponsoredOutcome::Empty
        ));
    }

    #[test]
    fn invalid_spacing_does_not_authorize_an_empty_roster() {
        let mut response = json!({"@type":"sponsoredMessages","messages":[]});
        assert!(matches!(
            parse_sponsored_value(&response, &Bounds::default()),
            SponsoredOutcome::Malformed(_)
        ));
        response["messages_between"] = json!(-1);
        assert!(matches!(
            parse_sponsored_value(&response, &Bounds::default()),
            SponsoredOutcome::Malformed(_)
        ));
    }

    #[test]
    fn skips_malformed_entries_but_keeps_valid_ones() {
        let v = json!({
            "@type": "sponsoredMessages",
            "messages": [
                {"@type": "sponsoredMessage", "title": "bad"},
                {"@type": "sponsoredMessage", "message_id": 1, "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi", "entities": []}}, "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""}, "title": "Good", "button_text": "b", "accent_color_id": 1, "background_custom_emoji_id": 0, "additional_info": "", "is_recommended": false, "can_be_reported": true}
            ],
            "messages_between": 1
        });
        let outcome = parse_sponsored_value(&v, &Bounds::default());
        let SponsoredOutcome::Messages(msgs) = outcome else {
            panic!("expected Messages, got {outcome:?}");
        };
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs.messages[0].title, "Good");
        assert!(msgs.truncated); // one entry was skipped
    }

    #[test]
    fn bounds_cap_messages_and_truncate_strings() {
        let many: Vec<Value> = (0..10)
            .map(|i| {
                json!({
                    "@type": "sponsoredMessage",
                    "message_id": i,
                    "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "x", "entities": []}},
                    "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
                    "title": "t",
                    "button_text": "b",
                    "accent_color_id": 0,
                    "background_custom_emoji_id": 0,
                    "additional_info": "",
                    "is_recommended": false,
                    "can_be_reported": true
                })
            })
            .collect();
        let v = Value::Array(many);

        // Build a sponsoredMessages with max_messages = 3.
        let sm = json!({"@type":"sponsoredMessages","messages": v, "messages_between": 0});
        let bounds = Bounds {
            max_messages: 3,
            max_text_len: 512,
        };
        let SponsoredOutcome::Messages(msgs) = parse_sponsored_value(&sm, &bounds) else {
            panic!("expected Messages");
        };
        assert_eq!(msgs.len(), 3);
        assert!(msgs.truncated); // 7 messages dropped

        // Long title truncated to max_text_len chars.
        let v2 = json!({
            "@type": "sponsoredMessage",
            "message_id": 1,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "x", "entities": []}},
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "abcdefghij",
            "button_text": "b",
            "accent_color_id": 0,
            "background_custom_emoji_id": 0,
            "additional_info": "",
            "is_recommended": false,
            "can_be_reported": true
        });
        let msg = parse_sponsored_message(
            &v2,
            &Bounds {
                max_messages: 3,
                max_text_len: 5,
            },
        )
        .unwrap();
        assert_eq!(msg.title, "abcde");
        assert!(msg.truncated);

        // max_text_len = 0 truncates everything and reports it.
        let msg = parse_sponsored_message(
            &v2,
            &Bounds {
                max_messages: 3,
                max_text_len: 0,
            },
        )
        .unwrap();
        assert_eq!(msg.title, "");
        assert!(msg.truncated);
    }

    #[test]
    fn truncation_stays_on_char_boundary() {
        let hi = "héllo"; // 2-byte é
        let (out, truncated) = truncate_str(hi, 3);
        assert_eq!(out, "hél");
        assert!(truncated);
        let (out, truncated) = truncate_str(hi, 5);
        assert_eq!(out, hi);
        assert!(!truncated);
        // 0 chars -> empty, still flagged as truncated.
        let (out, truncated) = truncate_str("x", 0);
        assert_eq!(out, "");
        assert!(truncated);
    }

    #[test]
    fn parse_response_correlates_by_token() {
        let request = SponsoredRequest::new(epoch(1), 42, "tok-1");
        let raw = sponsored_value().to_string();
        let outcome = parse_response(&raw, &request, Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Messages(_)));

        // Wrong token -> Unknown.
        let request2 = SponsoredRequest::new(epoch(1), 42, "other");
        let outcome = parse_response(&raw, &request2, Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Unknown(_)));

        // Empty token skips correlation.
        let request3 = SponsoredRequest::new(epoch(1), 42, "");
        let outcome = parse_response(&raw, &request3, Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Messages(_)));
    }

    #[test]
    fn tracker_respects_epoch_chat_and_token() {
        let mut tracker = SponsoredTracker::new();
        let request = tracker.begin(epoch(1), 42, "tok-1");
        assert_eq!(request.chat_id, 42);
        assert!(tracker.is_in_flight());

        // A reply for a different token is ignored; pending preserved.
        let foreign = json!({"@type":"sponsoredMessages","@extra":"other","messages":[],"messages_between":0}).to_string();
        let outcome = tracker.resolve(&foreign, epoch(1), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Unknown(_)));
        assert!(tracker.is_in_flight());

        // The correct reply is consumed and the tracker clears.
        let good = sponsored_value().to_string();
        let outcome = tracker.resolve(&good, epoch(1), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Messages(_)));
        assert!(!tracker.is_in_flight());
    }

    #[test]
    fn tracker_discards_stale_epoch() {
        let mut tracker = SponsoredTracker::new();
        tracker.begin(epoch(1), 42, "tok-1");
        let good = sponsored_value().to_string();
        let outcome = tracker.resolve(&good, epoch(2), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Unknown(r) if r == "stale auth epoch"));
        assert!(!tracker.is_in_flight());
    }

    #[test]
    fn tracker_without_pending_is_unknown() {
        let mut tracker = SponsoredTracker::new();
        let outcome = tracker.resolve("{}", epoch(1), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Unknown(_)));
        assert!(!tracker.is_in_flight());
    }

    #[test]
    fn tracker_returns_malformed_and_cancels_on_junk() {
        let mut tracker = SponsoredTracker::new();
        tracker.begin(epoch(1), 42, "tok-1");
        let outcome = tracker.resolve("not json", epoch(1), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Malformed(_)));
        assert!(!tracker.is_in_flight());
    }

    #[test]
    fn tracker_begins_with_fresh_token_supersedes_old() {
        let mut tracker = SponsoredTracker::new();
        tracker.begin(epoch(1), 1, "tok-a");
        tracker.begin(epoch(1), 2, "tok-b");
        // Reply for the superseded chat/token no longer matches.
        let old = json!({"@type":"sponsoredMessages","@extra":"tok-a","messages":[],"messages_between":0}).to_string();
        let outcome = tracker.resolve(&old, epoch(1), Bounds::default());
        assert!(matches!(outcome, SponsoredOutcome::Unknown(_)));
        assert!(tracker.is_in_flight());
    }

    #[test]
    fn parses_int64_as_string_too() {
        // TDLib may serialize int64/int53 as strings.
        let v = json!({
            "@type": "sponsoredMessage",
            "message_id": "9007199254740993",
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi", "entities": []}},
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t",
            "button_text": "b",
            "accent_color_id": "7",
            "background_custom_emoji_id": "0",
            "additional_info": "",
            "is_recommended": false,
            "can_be_reported": true
        });
        let msg = parse_sponsored_message(&v, &Bounds::default()).unwrap();
        assert_eq!(msg.message_id, 9007199254740993);
        assert_eq!(msg.accent_color_id, 7);
    }

    #[test]
    fn click_json_shape() {
        let s = click_json(42, 100, true, false, Some("e1"));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "clickChatSponsoredMessage");
        assert_eq!(v["@extra"], "e1");
        assert_eq!(v["chat_id"], 42);
        assert_eq!(v["message_id"], 100);
        assert_eq!(v["is_media_click"], true);
        assert_eq!(v["from_fullscreen"], false);
        // No extra -> omitted.
        let s = click_json(1, 2, false, true, None);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert!(v.get("@extra").is_none());
    }

    #[test]
    fn report_json_encodes_option_id_as_base64() {
        let s = report_json(42, 100, b"option", Some("e1"));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "reportChatSponsoredMessage");
        assert_eq!(v["@extra"], "e1");
        assert_eq!(v["option_id"], base64::encode(b"option"));
        // Empty option (initial request) -> empty base64 string.
        let s = report_json(42, 100, b"", Some("e1"));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["option_id"], "");
    }

    #[test]
    fn view_json_source_and_null() {
        let s = view_json(42, &[100, 200], Some(MessageSource::Other), true, None);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "viewMessages");
        assert_eq!(v["message_ids"], json!([100, 200]));
        assert_eq!(v["source"], json!({"@type": "messageSourceOther"}));
        assert_eq!(v["force_read"], true);

        let s = view_json(42, &[100], None, false, Some("e2"));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["source"], Value::Null);
        assert_eq!(v["@extra"], "e2");
    }

    #[test]
    fn destination_classification_is_total() {
        // Channels are always eligible.
        assert_eq!(
            classify_destination(ChatClass::Supergroup { is_channel: true }, false),
            SponsoredDestination::Channel
        );
        // Bot chats are eligible even when not a channel.
        assert_eq!(
            classify_destination(ChatClass::Private, true),
            SponsoredDestination::BotChat
        );
        assert_eq!(
            classify_destination(ChatClass::Supergroup { is_channel: false }, true),
            SponsoredDestination::BotChat
        );
        // No bot -> not eligible.
        assert_eq!(
            classify_destination(ChatClass::Private, false),
            SponsoredDestination::NotEligible
        );
        assert_eq!(
            classify_destination(ChatClass::BasicGroup, false),
            SponsoredDestination::NotEligible
        );
        assert_eq!(
            classify_destination(ChatClass::Secret, false),
            SponsoredDestination::NotEligible
        );
        // Unknown shape fails closed.
        assert_eq!(
            classify_destination(ChatClass::Unknown, false),
            SponsoredDestination::Unknown
        );
        assert!(!classify_destination(ChatClass::Unknown, false).can_request());
        assert!(SponsoredDestination::Channel.can_request());
        assert!(SponsoredDestination::BotChat.can_request());
        assert!(!SponsoredDestination::NotEligible.can_request());
    }

    #[test]
    fn chat_kind_converts_to_chat_class() {
        use crate::telegram::model::ChatKind;
        assert_eq!(ChatClass::from(ChatKind::Private), ChatClass::Private);
        assert_eq!(ChatClass::from(ChatKind::BasicGroup), ChatClass::BasicGroup);
        assert_eq!(
            ChatClass::from(ChatKind::Supergroup { is_channel: true }),
            ChatClass::Supergroup { is_channel: true }
        );
        assert_eq!(
            ChatClass::from(ChatKind::Supergroup { is_channel: false }),
            ChatClass::Supergroup { is_channel: false }
        );
        assert_eq!(
            ChatClass::from(ChatKind::Secret {
                secret_chat_id: 0,
                user_id: 0,
            }),
            ChatClass::Secret
        );
        assert_eq!(ChatClass::from(ChatKind::Unknown), ChatClass::Unknown);
        // A channel chat is eligible even without a bot.
        assert_eq!(
            classify_destination(ChatKind::Supergroup { is_channel: true }.into(), false),
            SponsoredDestination::Channel
        );
    }

    #[test]
    fn media_content_is_not_omitted() {
        // Animation and Video kinds are preserved with their file ids. The
        // schema nests the `file` as `animation.animation` / `video.video`.
        let animation = json!({
            "@type": "sponsoredMessage",
            "message_id": 1,
            "content": {
                "@type": "messageAnimation",
                "animation": {
                    "@type": "animation",
                    "animation": {"@type": "file", "id": 31},
                    "width": 100, "height": 100
                },
                "caption": {"@type": "formattedText", "text": "c", "entities": []}
            },
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t", "button_text": "b", "accent_color_id": 0,
            "background_custom_emoji_id": 0, "additional_info": "",
            "is_recommended": false, "can_be_reported": true
        });
        let msg = parse_sponsored_message(&animation, &Bounds::default()).unwrap();
        assert!(matches!(
            msg.content,
            SponsoredContent::Animation {
                file_id: Some(31),
                ..
            }
        ));
        assert_eq!(msg.media_file_id(), Some(31));
        assert!(msg.content.is_media());

        let video = json!({
            "@type": "sponsoredMessage",
            "message_id": 2,
            "content": {
                "@type": "messageVideo",
                "video": {
                    "@type": "video",
                    "video": {"@type": "file", "id": 41},
                    "width": 100, "height": 100, "duration": 1
                },
                "caption": {"@type": "formattedText", "text": "c", "entities": []}
            },
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t", "button_text": "b", "accent_color_id": 0,
            "background_custom_emoji_id": 0, "additional_info": "",
            "is_recommended": false, "can_be_reported": true
        });
        let msg = parse_sponsored_message(&video, &Bounds::default()).unwrap();
        assert!(matches!(
            msg.content,
            SponsoredContent::Video {
                file_id: Some(41),
                ..
            }
        ));
        assert_eq!(msg.media_file_id(), Some(41));
        assert!(msg.content.is_media());

        // An unrecognized content type is preserved, never dropped.
        let other = json!({
            "@type": "sponsoredMessage",
            "message_id": 3,
            "content": {"@type": "messagePoll"},
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t", "button_text": "b", "accent_color_id": 0,
            "background_custom_emoji_id": 0, "additional_info": "",
            "is_recommended": false, "can_be_reported": true
        });
        let msg = parse_sponsored_message(&other, &Bounds::default()).unwrap();
        assert!(
            matches!(msg.content, SponsoredContent::Other { ref kind } if kind == "messagePoll")
        );
        assert_eq!(msg.media_file_id(), None);
        assert!(!msg.content.is_media());
    }

    #[test]
    fn report_result_parse_is_typed() {
        let ok = json!({"@type": "reportSponsoredResultOk"});
        assert_eq!(
            ReportSponsoredResult::parse(&ok),
            Some(ReportSponsoredResult::Ok)
        );
        let failed = json!({"@type": "reportSponsoredResultFailed"});
        assert_eq!(
            ReportSponsoredResult::parse(&failed),
            Some(ReportSponsoredResult::Failed)
        );
        let opts = json!({
            "@type": "reportSponsoredResultOptionRequired",
            "title": "Why?",
            "options": [
                {"@type": "reportOption", "id": "MDE=", "text": "Abuse"},
                {"@type": "reportOption", "id": "", "text": "Other"}
            ]
        });
        match ReportSponsoredResult::parse(&opts).unwrap() {
            ReportSponsoredResult::OptionsRequired { title, options } => {
                assert_eq!(title, "Why?");
                assert_eq!(options.len(), 2);
                assert_eq!(options[0].id_b64, "MDE=");
                assert_eq!(options[0].text, "Abuse");
                assert_eq!(options[1].id_b64, "");
            }
            other => panic!("expected OptionsRequired, got {other:?}"),
        }
        let hidden = json!({"@type": "reportSponsoredResultAdsHidden"});
        assert_eq!(
            ReportSponsoredResult::parse(&hidden),
            Some(ReportSponsoredResult::AdsHidden)
        );
        let premium = json!({"@type": "reportSponsoredResultPremiumRequired"});
        assert_eq!(
            ReportSponsoredResult::parse(&premium),
            Some(ReportSponsoredResult::PremiumRequired)
        );
        let unknown = json!({"@type": "someNewResult"});
        assert_eq!(
            ReportSponsoredResult::parse(&unknown),
            Some(ReportSponsoredResult::Unknown("someNewResult".into()))
        );
        // A non-JSON payload -> None.
        assert_eq!(ReportSponsoredResult::parse_raw("not json"), None);
    }

    #[test]
    fn option_id_base64_roundtrips() {
        // Encode via the shared encoder, decode via the local decoder.
        let payload = b"a chosen option id";
        let encoded = base64::encode(payload);
        assert_eq!(decode_option_id(&encoded), payload);
        // Missing / empty -> empty bytes.
        assert_eq!(decode_option_id(""), Vec::<u8>::new());
        // A clear base64 vector.
        assert_eq!(decode_option_id("Zm9v"), b"foo".to_vec());
        // Whitespace is skipped; an invalid character stops decoding at that point.
        assert_eq!(decode_option_id("Zm9v \n !"), b"foo".to_vec());
        assert_eq!(decode_option_id("Zm9v !"), b"foo".to_vec());
    }
}
