//! Safe resend of a saved GIF/sticker entry into a selected, send-capable chat.
//!
//! This is the reverse of [`crate::telegram::filing`]: instead of capturing a chat
//! message into the catalog, it re-verifies a saved entry from its catalog source
//! provenance and sends it back as the original Telegram content type.
//!
//! Every send is re-checked from the live source:
//!   1. a fresh `getMessage` (exact source) is parsed and checked for matching
//!      kind + durable unique id + message-level eligibility + not-secret, and the
//!      **current** transient TDLib `file.id` (an `inputFileId`) is read from the
//!      reply — never a persisted or content-guessed id;
//!   2. a correlated `getMessageProperties` must be permissive (can_be_saved and
//!      no protection flags);
//!   3. only then is a native `sendMessage` JSON built with the nested
//!      `inputAnimation` / `inputSticker` content, using the actual source
//!      duration/dimensions/emoji (or the documented zero/empty defaults).
//!
//! The coordinator holds no catalog, owns no connection, and reports generic
//! outcomes only (never raw RPC text). A capture is cancelled by the caller on
//! epoch/auth/chat change or an observed source edit/delete; the coordinator never
//! retries a send automatically.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fuzzygram::TelegramMessageSource;
use serde_json::{Value, json};

use super::favorites::{FavoritesEntry, StickerFormat};
use super::media::{self, MediaKind, MediaParse, MediaSource, SaveProperties};
use super::model::{ChatInfo, ChatKind, UserInfo, UserKind};

/// Monotonic `@extra` prefix dedicated to this coordinator, kept distinct from the
/// session's `fz{n}` and filing's `fzg` tokens.
const EXTRA_PREFIX: &str = "fzr";

/// Prefix for the final `sendMessage` request. It deliberately differs from
/// `EXTRA_PREFIX` so the send ack routes through the session's normal reply/outbox
/// correlation instead of being re-routed to this coordinator.
const SEND_EXTRA_PREFIX: &str = "fzs";

/// Default time-to-live for a pending resend before it is expired.
const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// A stable, non-persistent `sending_id` for the `sendMessage` options.
const SENDING_ID: i64 = 0;

/// Process-global counter shared by every `ResendCoordinator` instance, so a new
/// account instance never reuses an `@extra` token from an older one. Exhaustion
/// fails closed rather than wrapping and reusing tokens.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this resend coordinator.
pub fn is_resend_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// How a chat classifies for resend. Private human chats (including Saved Messages
/// when the self peer is known regular) are allowed; groups/forums/secret/bot
/// peers/supergroups are withheld, so TDLib still enforces any server permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendClass {
    /// A private chat whose peer is a known regular user.
    Allowed,
    Secret,
    GroupOrChannel,
    /// Private but the peer user is not known to be regular yet.
    NeedRegularPeer,
    BotPeer,
    DeletedPeer,
    UnknownKind,
}

/// Classifies a chat for the resend affordance. `users` must carry the peer
/// identities; an unknown/absent peer is conservatively withheld.
pub fn send_class(chat: &ChatInfo, users: &BTreeMap<i64, UserInfo>) -> SendClass {
    match chat.kind {
        ChatKind::Private => match chat.user_id.and_then(|uid| users.get(&uid).map(|u| u.kind)) {
            Some(UserKind::Regular) => SendClass::Allowed,
            Some(UserKind::Bot | UserKind::RestrictedBot) => SendClass::BotPeer,
            Some(UserKind::Deleted) => SendClass::DeletedPeer,
            Some(UserKind::Unknown) | None => SendClass::NeedRegularPeer,
        },
        ChatKind::Secret { .. } => SendClass::Secret,
        ChatKind::BasicGroup | ChatKind::Supergroup { .. } => SendClass::GroupOrChannel,
        ChatKind::Unknown => SendClass::UnknownKind,
    }
}

/// Whether the selected chat can receive a resend (a known regular private peer).
/// Deliberately not inferred from the content-gating `chat_visible`.
pub fn send_capable(chat: &ChatInfo, users: &BTreeMap<i64, UserInfo>) -> bool {
    send_class(chat, users) == SendClass::Allowed
}

/// Outcome of a resend step; the single action/result enum for wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResendOutcome {
    /// A JSON RPC request the caller must send now (`getMessage` /
    /// `getMessageProperties`).
    Request(String),
    /// The verified native `sendMessage` JSON, plus the `@extra` used to correlate
    /// delivery and the target chat.
    Send {
        json: String,
        extra: String,
        chat_id: i64,
    },
    /// The source/kind/id did not match, or access was denied (secret, expiring,
    /// can_be_saved false, protected, missing file id, invalid input).
    Denied,
    /// The matching reply arrived after the deadline.
    Expired,
    /// The reply did not belong to the active resend (stale/replayed/duplicate).
    Ignored,
}

/// The in-flight state of a single resend intent. It carries the full deterministic
/// provenance candidate list (bounded by the catalog, up to 32) plus the index of the
/// candidate currently being verified. A definitive denial for one candidate advances
/// to the next; exhaustion with no usable candidate is a terminal `Denied`.
struct ResendPlan {
    target_chat: i64,
    /// Deterministic candidate sources, tried in order. Ordered by chat id then
    /// message id by the catalog; never reordered or de-duplicated here.
    candidates: Vec<TelegramMessageSource>,
    /// Index of the candidate currently being verified.
    index: usize,
    kind: MediaKind,
    unique_id: String,
    message_extra: String,
    props_extra: Option<String>,
    media: Option<media::Media>,
    file_id: Option<i64>,
    deadline: Instant,
}

/// A pure state machine driving the verify-then-send flow for one resend at a time.
pub struct ResendCoordinator {
    plan: Option<ResendPlan>,
    ttl: Duration,
}

impl ResendCoordinator {
    /// Builds a resend coordinator with the default time-to-live.
    pub fn new() -> Self {
        Self {
            plan: None,
            ttl: DEFAULT_TTL,
        }
    }

    /// Sets the time-to-live for a pending resend.
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Starts a resend of `unique_id` from the deterministic provenance candidate
    /// list (ordered by the catalog) into `target_chat`. Emits the `getMessage` JSON
    /// for the first candidate, or `Denied` when there is nothing to try or a resend
    /// is already in flight. The destination is frozen here and re-verified at
    /// dispatch by the caller (via `target_chat`). The overall deadline is set once
    /// for the whole intent and is never extended by a fallback.
    pub fn begin(
        &mut self,
        target_chat: i64,
        candidates: Vec<TelegramMessageSource>,
        kind: MediaKind,
        unique_id: &str,
    ) -> ResendOutcome {
        if unique_id.is_empty() || self.plan.is_some() {
            return ResendOutcome::Denied;
        }
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|source| source.validate().is_ok())
            .collect();
        if candidates.is_empty() {
            return ResendOutcome::Denied;
        }
        let Some(token) = alloc_token() else {
            return ResendOutcome::Denied;
        };
        let plan = ResendPlan {
            target_chat,
            candidates,
            index: 0,
            kind,
            unique_id: unique_id.to_string(),
            message_extra: format!("{EXTRA_PREFIX}{token}"),
            props_extra: None,
            media: None,
            file_id: None,
            deadline: Instant::now() + self.ttl,
        };
        let source = plan.candidates[0];
        let json = get_message_json(source, &plan.message_extra);
        self.plan = Some(plan);
        ResendOutcome::Request(json)
    }

    /// Processes one already-parsed reply. Only an exact pending `@extra` is
    /// accepted; stale/replayed replies are `Ignored`. A correlated reply of an
    /// unexpected type, or the matching deadline passing, is a hard terminal state.
    pub fn handle(&mut self, value: &Value, now: Instant) -> ResendOutcome {
        let Some(extra) = value
            .get("@extra")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return ResendOutcome::Ignored;
        };
        let Some(plan) = self.plan.as_ref() else {
            return ResendOutcome::Ignored;
        };
        let is_message = plan.props_extra.is_none() && extra == plan.message_extra;
        let is_props = plan.props_extra.as_deref() == Some(extra.as_str());
        if !is_message && !is_props {
            return ResendOutcome::Ignored;
        }
        if plan.deadline <= now {
            self.plan = None;
            return ResendOutcome::Expired;
        }
        match type_str(value) {
            // The pinned TDLib reports these source lookup failures as 400.
            // Leave unknown, rate-limit, and transport errors terminal.
            Some("error")
                if value["code"].as_i64() == Some(400)
                    && matches!(
                        value["message"].as_str(),
                        Some("Message not found" | "Chat not found")
                    ) =>
            {
                self.advance()
            }
            Some("error") => {
                self.plan = None;
                ResendOutcome::Denied
            }
            Some("message") if is_message => self.on_message(value),
            Some("messageProperties") if is_props => self.on_properties(value),
            _ => {
                self.plan = None;
                ResendOutcome::Denied
            }
        }
    }

    /// Cancels the active resend (if any). Returns whether something was cleared.
    pub fn cancel(&mut self) -> bool {
        let had = self.plan.is_some();
        self.plan = None;
        had
    }

    /// Whether a resend is in flight.
    pub fn is_active(&self) -> bool {
        self.plan.is_some()
    }

    /// The destination chat of the active resend, if any.
    pub fn target_chat(&self) -> Option<i64> {
        self.plan.as_ref().map(|p| p.target_chat)
    }

    /// The provenance source currently being verified, if any. As fallback advances
    /// through candidates, this tracks the candidate being tested so an edit/delete of
    /// that exact source cancels the intent.
    pub fn source(&self) -> Option<(i64, i64)> {
        self.plan.as_ref().map(|p| {
            let source = p.candidates[p.index];
            (source.chat_id, source.message_id)
        })
    }

    /// The active resend's deadline, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.plan.as_ref().map(|p| p.deadline)
    }

    /// Drops the active resend if its deadline has passed. Returns whether it was
    /// dropped; surface the outcome generically (expiry should not block a retry).
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.plan.as_ref().is_some_and(|p| p.deadline <= now) {
            self.plan = None;
            true
        } else {
            false
        }
    }

    fn on_message(&mut self, value: &Value) -> ResendOutcome {
        let parsed = match media::parse_media(value) {
            MediaParse::Media(m) => m,
            _ => return self.advance(),
        };
        let signals = media::parse_save_signals(value);
        let hold = match self.plan.as_ref() {
            Some(p) => p,
            None => return ResendOutcome::Ignored,
        };
        let candidate = hold.candidates[hold.index];
        let expected = MediaSource {
            chat_id: candidate.chat_id,
            message_id: candidate.message_id,
        };
        let source_ok = parsed.source() == expected && signals.source == parsed.source();
        let kind_ok = parsed.kind() == hold.kind;
        let id_ok = parsed.file_ref().unique_id.as_deref() == Some(hold.unique_id.as_str());
        let eligible = signals.message_eligible() && !parsed.is_secret();
        let file_id = parsed.file_ref().file_id;
        if !(source_ok
            && kind_ok
            && id_ok
            && eligible
            && file_id.is_some()
            && parsed.file_ref().transient_id().is_some())
        {
            return self.advance();
        }
        let file_id = file_id.expect("checked above");
        let Some(token) = alloc_token() else {
            self.plan = None;
            return ResendOutcome::Denied;
        };
        let props_extra = format!("{EXTRA_PREFIX}{token}");
        let (chat_id, message_id) = {
            let p = self.plan.as_ref().expect("active");
            let source = p.candidates[p.index];
            (source.chat_id, source.message_id)
        };
        let plan = self.plan.as_mut().expect("active");
        plan.props_extra = Some(props_extra.clone());
        plan.media = Some(parsed);
        plan.file_id = Some(file_id);
        ResendOutcome::Request(
            json!({
                "@type": "getMessageProperties",
                "chat_id": chat_id,
                "message_id": message_id,
                "@extra": props_extra,
            })
            .to_string(),
        )
    }

    fn on_properties(&mut self, value: &Value) -> ResendOutcome {
        let props: SaveProperties = media::parse_save_properties(value);
        if !props.allows_reuse() {
            // This candidate is unusable (e.g. protected content); try the next.
            return self.advance();
        }
        let Some(plan) = self.plan.take() else {
            return ResendOutcome::Ignored;
        };
        let Some(ref media) = plan.media else {
            return ResendOutcome::Denied;
        };
        let Some(file_id) = plan.file_id else {
            return ResendOutcome::Denied;
        };
        let Some(token) = alloc_token() else {
            return ResendOutcome::Denied;
        };
        let send_extra = format!("{SEND_EXTRA_PREFIX}{token}");
        let json = build_send_json(&plan, media, file_id, &send_extra);
        ResendOutcome::Send {
            json,
            extra: send_extra,
            chat_id: plan.target_chat,
        }
    }

    /// Advances to the next provenance candidate, returning a fresh `getMessage`
    /// request, or `Denied` when the candidate list is exhausted. Called only on a
    /// definitive source denial during verification (mismatch/protected/secret/
    /// ineligible/missing file id) — never after dispatch and never on a deadline
    /// expiry or an unrelated stale reply. The single overall deadline is untouched.
    fn advance(&mut self) -> ResendOutcome {
        let Some(plan) = self.plan.as_mut() else {
            return ResendOutcome::Ignored;
        };
        if plan.index + 1 >= plan.candidates.len() {
            self.plan = None;
            return ResendOutcome::Denied;
        }
        let Some(token) = alloc_token() else {
            self.plan = None;
            return ResendOutcome::Denied;
        };
        plan.index += 1;
        plan.message_extra = format!("{EXTRA_PREFIX}{token}");
        plan.props_extra = None;
        plan.media = None;
        plan.file_id = None;
        let source = plan.candidates[plan.index];
        ResendOutcome::Request(get_message_json(source, &plan.message_extra))
    }
}

fn build_send_json(
    plan: &ResendPlan,
    media: &media::Media,
    file_id: i64,
    send_extra: &str,
) -> String {
    let content = match media {
        media::Media::Animation(a) => animation_content(file_id, a.width, a.height, a.duration),
        media::Media::Sticker(s) => {
            sticker_content(file_id, s.width, s.height, s.emoji.as_deref().unwrap_or(""))
        }
    };
    media_send_json(plan.target_chat, content, send_extra)
}

/// Build an ordinary Telegram send using a current account-list entry. The
/// caller must first re-resolve the tile in the current authenticated account's
/// favorites or selected installed pack and check the selected destination.
/// Local catalog entries must use the provenance-validation coordinator instead.
pub(super) fn cloud_drawer_send(
    target_chat: i64,
    entry: &FavoritesEntry,
) -> Option<(String, String)> {
    if target_chat == 0
        || target_chat.unsigned_abs() > 9_007_199_254_740_991
        || entry.unique_id.is_empty()
        || i32::try_from(entry.file_id).ok()? <= 0
        || !(0..=i32::MAX as i64).contains(&entry.width)
        || !(0..=i32::MAX as i64).contains(&entry.height)
        || !(0..=i32::MAX as i64).contains(&entry.duration)
    {
        return None;
    }
    let id = entry.file_id;
    let content = match entry.format {
        None => animation_content(id, entry.width, entry.height, entry.duration),
        Some(StickerFormat::Webp | StickerFormat::Tgs | StickerFormat::Webm) => sticker_content(
            id,
            entry.width,
            entry.height,
            entry.emoji.as_deref().unwrap_or(""),
        ),
        Some(StickerFormat::Other) => return None,
    };
    let extra = format!("{SEND_EXTRA_PREFIX}{}", alloc_token()?);
    let json = media_send_json(target_chat, content, &extra);
    Some((extra, json))
}

fn animation_content(file_id: i64, width: i64, height: i64, duration: i64) -> Value {
    json!({
        "@type": "inputMessageAnimation",
        "animation": {
            "@type": "inputAnimation",
            "animation": { "@type": "inputFileId", "id": file_id },
            "thumbnail": null,
            "added_sticker_file_ids": [],
            "duration": duration,
            "width": width,
            "height": height,
        },
        "caption": { "@type": "formattedText", "text": "", "entities": [] },
        "show_caption_above_media": false,
        "has_spoiler": false,
    })
}

fn sticker_content(file_id: i64, width: i64, height: i64, emoji: &str) -> Value {
    json!({
        "@type": "inputMessageSticker",
        "sticker": {
            "@type": "inputSticker",
            "sticker": { "@type": "inputFileId", "id": file_id },
            "thumbnail": null,
            "width": width,
            "height": height,
        },
        "emoji": emoji,
    })
}

fn media_send_json(target_chat: i64, content: Value, send_extra: &str) -> String {
    json!({
        "@type": "sendMessage",
        "@extra": send_extra,
        "chat_id": target_chat,
        "topic_id": null,
        "reply_to": null,
        "options": {
            "@type": "messageSendOptions",
            "disable_notification": false,
            "from_background": false,
            "protect_content": false,
            "only_preview": false,
            "sending_id": SENDING_ID,
        },
        "reply_markup": null,
        "input_message_content": content,
    })
    .to_string()
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

/// Builds the correlated `getMessage` JSON for one candidate source.
fn get_message_json(source: TelegramMessageSource, extra: &str) -> String {
    json!({
        "@type": "getMessage",
        "chat_id": source.chat_id,
        "message_id": source.message_id,
        "@extra": extra,
    })
    .to_string()
}

impl Default for ResendCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::ChatPermissions;
    use serde_json::Value;
    use std::time::Duration;

    fn tg(chat: i64, msg: i64) -> TelegramMessageSource {
        TelegramMessageSource::new(chat, msg).unwrap()
    }

    fn anim_reply(
        chat: i64,
        msg: i64,
        uid: &str,
        extra: &str,
        can_be_saved: bool,
        is_secret: bool,
        expiring: bool,
    ) -> Value {
        json!({
            "@type": "message", "id": msg, "chat_id": chat, "date": 1,
            "is_outgoing": false,
            "can_be_saved": can_be_saved,
            "self_destruct_in": if expiring { 10.0 } else { 0.0 },
            "auto_delete_in": 0.0, "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageAnimation",
                "animation": {
                    "@type": "animation", "duration": 3, "width": 240, "height": 180,
                    "file_name": "a.gif", "mime_type": "image/gif", "has_stickers": false,
                    "animation": {
                        "@type": "file", "id": 42, "size": 1,
                        "local": { "@type": "localFile", "path": "/tmp/a" },
                        "remote": { "@type": "remoteFile", "id": "r", "unique_id": uid }
                    }
                },
                "is_secret": is_secret
            }
        })
    }

    fn sticker_reply(chat: i64, msg: i64, uid: &str, extra: &str) -> Value {
        json!({
            "@type": "message", "id": msg, "chat_id": chat, "date": 1,
            "is_outgoing": false,
            "can_be_saved": true,
            "self_destruct_in": 0.0, "auto_delete_in": 0.0, "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageSticker",
                "sticker": {
                    "@type": "sticker", "id": "1", "set_id": "1",
                    "width": 512, "height": 512, "emoji": "😀",
                    "format": { "@type": "stickerFormatWebp" },
                    "sticker": {
                        "@type": "file", "id": 7, "size": 1,
                        "local": { "@type": "localFile", "path": "/tmp/s" },
                        "remote": { "@type": "remoteFile", "id": "r7", "unique_id": uid }
                    }
                },
                "is_premium": false
            }
        })
    }

    fn props_reply(extra: &str, can_be_saved: bool, cur: bool, other: bool) -> Value {
        json!({
            "@type": "messageProperties", "@extra": extra,
            "can_be_saved": can_be_saved,
            "has_protected_content_by_current_user": cur,
            "has_protected_content_by_other_user": other,
        })
    }

    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn begin_anim(coord: &mut ResendCoordinator) -> (String, String) {
        match coord.begin(10, vec![tg(5, 100)], MediaKind::Animation, "uid-1") {
            ResendOutcome::Request(json) => {
                let extra = extra_of(&json);
                (json, extra)
            }
            other => panic!("expected Request, got {other:?}"),
        }
    }

    fn msg_then_props(coord: &mut ResendCoordinator) -> (String, String) {
        let (.., extra) = begin_anim(coord);
        let reply = anim_reply(5, 100, "uid-1", &extra, true, false, false);
        match coord.handle(&reply, Instant::now()) {
            ResendOutcome::Request(json) => {
                let props_extra = extra_of(&json);
                (json, props_extra)
            }
            other => panic!("expected properties Request, got {other:?}"),
        }
    }

    #[test]
    fn builds_native_animation_send_json() {
        let mut coord = ResendCoordinator::new();
        let (props_json, props_extra) = msg_then_props(&mut coord);
        assert_eq!(props_extra, extra_of(&props_json));
        let props = props_reply(&props_extra, true, false, false);
        let outcome = coord.handle(&props, Instant::now());
        let (json, extra, chat) = match outcome {
            ResendOutcome::Send {
                json,
                extra,
                chat_id,
            } => (json, extra, chat_id),
            other => panic!("expected Send, got {other:?}"),
        };
        assert_eq!(chat, 10);
        assert_eq!(extra_of(&json), extra);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["input_message_content"]["@type"], "inputMessageAnimation");
        assert_eq!(
            v["input_message_content"]["animation"]["@type"],
            "inputAnimation"
        );
        assert_eq!(
            v["input_message_content"]["animation"]["animation"]["@type"],
            "inputFileId"
        );
        assert_eq!(
            v["input_message_content"]["animation"]["animation"]["id"],
            42
        );
        assert_eq!(v["input_message_content"]["animation"]["width"], 240);
        assert_eq!(v["input_message_content"]["animation"]["height"], 180);
        assert_eq!(v["input_message_content"]["animation"]["duration"], 3);
        assert!(!coord.is_active(), "plan cleared after Send");
    }

    #[test]
    fn builds_native_sticker_send_json_with_emoji() {
        let mut coord = ResendCoordinator::new();
        match coord.begin(11, vec![tg(5, 200)], MediaKind::Sticker, "uid-9") {
            ResendOutcome::Request(json) => {
                let extra = extra_of(&json);
                let reply = sticker_reply(5, 200, "uid-9", &extra);
                let props_json = match coord.handle(&reply, Instant::now()) {
                    ResendOutcome::Request(j) => j,
                    other => panic!("expected props Request, got {other:?}"),
                };
                let pe = extra_of(&props_json);
                let props = props_reply(&pe, true, false, false);
                match coord.handle(&props, Instant::now()) {
                    ResendOutcome::Send { json, .. } => {
                        let v: Value = serde_json::from_str(&json).unwrap();
                        assert_eq!(v["input_message_content"]["@type"], "inputMessageSticker");
                        assert_eq!(
                            v["input_message_content"]["sticker"]["@type"],
                            "inputSticker"
                        );
                        assert_eq!(v["input_message_content"]["sticker"]["sticker"]["id"], 7);
                        assert_eq!(v["input_message_content"]["sticker"]["width"], 512);
                        assert_eq!(v["input_message_content"]["emoji"], "😀");
                    }
                    other => panic!("expected Send, got {other:?}"),
                }
            }
            other => panic!("expected Request, got {other:?}"),
        }
    }

    #[test]
    fn empty_emoji_defaults_to_empty_string() {
        let mut coord = ResendCoordinator::new();
        match coord.begin(11, vec![tg(5, 200)], MediaKind::Sticker, "uid-9") {
            ResendOutcome::Request(json) => {
                let extra = extra_of(&json);
                let mut reply = sticker_reply(5, 200, "uid-9", &extra);
                reply["content"]["sticker"]["emoji"] = Value::String(String::new());
                let props_json = match coord.handle(&reply, Instant::now()) {
                    ResendOutcome::Request(j) => j,
                    other => panic!("expected props Request, got {other:?}"),
                };
                let pe = extra_of(&props_json);
                let props = props_reply(&pe, true, false, false);
                match coord.handle(&props, Instant::now()) {
                    ResendOutcome::Send { json, .. } => {
                        let v: Value = serde_json::from_str(&json).unwrap();
                        assert_eq!(v["input_message_content"]["emoji"], "");
                    }
                    other => panic!("expected Send, got {other:?}"),
                }
            }
            other => panic!("expected Request, got {other:?}"),
        }
    }

    #[test]
    fn source_mismatch_denies() {
        let mut coord = ResendCoordinator::new();
        let (_, extra) = begin_anim(&mut coord);
        let reply = anim_reply(6, 100, "uid-1", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, Instant::now()), ResendOutcome::Denied);
        assert!(!coord.is_active());
    }

    #[test]
    fn falls_back_to_next_candidate_on_source_denial() {
        let mut coord = ResendCoordinator::new();
        let first = match coord.begin(
            10,
            vec![tg(5, 100), tg(6, 200)],
            MediaKind::Animation,
            "uid-1",
        ) {
            ResendOutcome::Request(j) => j,
            other => panic!("expected Request, got {other:?}"),
        };
        let v: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 100);
        let extra0 = v["@extra"].as_str().unwrap().to_string();

        // Candidate 0 is a definitive source denial (not savable).
        let deny = anim_reply(5, 100, "uid-1", &extra0, false, false, false);
        let second = match coord.handle(&deny, Instant::now()) {
            ResendOutcome::Request(j) => j,
            other => panic!("expected fallback Request, got {other:?}"),
        };
        let v2: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(
            v2["chat_id"], 6,
            "fallback must target the second candidate's chat"
        );
        assert_eq!(v2["message_id"], 200);
        let extra1 = v2["@extra"].as_str().unwrap().to_string();

        let ok = anim_reply(6, 200, "uid-1", &extra1, true, false, false);
        let props_json = match coord.handle(&ok, Instant::now()) {
            ResendOutcome::Request(j) => j,
            other => panic!("expected properties Request, got {other:?}"),
        };
        let pe = extra_of(&props_json);
        let props = props_reply(&pe, true, false, false);
        match coord.handle(&props, Instant::now()) {
            ResendOutcome::Send { chat_id, .. } => assert_eq!(chat_id, 10),
            other => panic!("expected Send, got {other:?}"),
        }
        assert!(!coord.is_active(), "plan cleared after Send");
    }

    #[test]
    fn all_candidates_deny_is_terminal() {
        let mut coord = ResendCoordinator::new();
        let first = match coord.begin(
            10,
            vec![tg(5, 100), tg(6, 200)],
            MediaKind::Animation,
            "uid-1",
        ) {
            ResendOutcome::Request(j) => j,
            other => panic!("expected Request, got {other:?}"),
        };
        let v: Value = serde_json::from_str(&first).unwrap();
        let extra0 = v["@extra"].as_str().unwrap().to_string();
        let deny0 = anim_reply(5, 100, "uid-1", &extra0, false, false, false);
        let second = match coord.handle(&deny0, Instant::now()) {
            ResendOutcome::Request(j) => j,
            other => panic!("expected fallback Request, got {other:?}"),
        };
        let v2: Value = serde_json::from_str(&second).unwrap();
        let extra1 = v2["@extra"].as_str().unwrap().to_string();
        let deny1 = anim_reply(6, 200, "uid-1", &extra1, false, false, false);
        assert_eq!(coord.handle(&deny1, Instant::now()), ResendOutcome::Denied);
        assert!(!coord.is_active());
    }

    #[test]
    fn only_known_source_lookup_errors_trigger_fallback() {
        for (code, message, fallback) in [
            (400, "Message not found", true),
            (400, "Chat not found", true),
            (400, "Another error", false),
            (429, "Message not found", false),
        ] {
            let mut coord = ResendCoordinator::new();
            let ResendOutcome::Request(first) = coord.begin(
                10,
                vec![tg(5, 100), tg(6, 200)],
                MediaKind::Animation,
                "uid-1",
            ) else {
                panic!("expected first lookup");
            };
            let error = json!({
                "@type": "error", "@extra": extra_of(&first), "code": code, "message": message,
            });
            let result = coord.handle(&error, Instant::now());
            if fallback {
                let ResendOutcome::Request(second) = result else {
                    panic!("expected second lookup");
                };
                let value: Value = serde_json::from_str(&second).unwrap();
                assert_eq!(value["message_id"], 200);
            } else {
                assert_eq!(result, ResendOutcome::Denied);
                assert!(!coord.is_active());
            }
        }
    }

    #[test]
    fn kind_mismatch_denies() {
        let mut coord = ResendCoordinator::new();
        let (_, extra) = begin_anim(&mut coord);
        // A sticker reply for an animation request.
        let reply = sticker_reply(5, 100, "uid-1", &extra);
        assert_eq!(coord.handle(&reply, Instant::now()), ResendOutcome::Denied);
    }

    #[test]
    fn unique_id_mismatch_denies() {
        let mut coord = ResendCoordinator::new();
        let (_, extra) = begin_anim(&mut coord);
        let reply = anim_reply(5, 100, "uid-other", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, Instant::now()), ResendOutcome::Denied);
    }

    #[test]
    fn secret_and_unsavable_and_expiring_deny() {
        for (can, secret, expiring) in [
            (true, true, false),
            (false, false, false),
            (true, false, true),
        ] {
            let mut coord = ResendCoordinator::new();
            let (_, extra) = begin_anim(&mut coord);
            let reply = anim_reply(5, 100, "uid-1", &extra, can, secret, expiring);
            assert_eq!(coord.handle(&reply, Instant::now()), ResendOutcome::Denied);
        }
    }

    #[test]
    fn protected_properties_deny() {
        let mut coord = ResendCoordinator::new();
        let (props_json, props_extra) = msg_then_props(&mut coord);
        let _ = props_json;
        let props = props_reply(&props_extra, true, true, false);
        assert_eq!(coord.handle(&props, Instant::now()), ResendOutcome::Denied);
    }

    #[test]
    fn stale_reply_is_ignored_and_cancel_clears() {
        let mut coord = ResendCoordinator::new();
        let (_, extra) = begin_anim(&mut coord);
        // Wrong extra -> Ignored.
        let foreign = anim_reply(5, 100, "uid-1", "fzr-unknown", true, false, false);
        assert_eq!(
            coord.handle(&foreign, Instant::now()),
            ResendOutcome::Ignored
        );
        assert!(coord.cancel());
        assert!(!coord.is_active());
        // After cancel, an unrelated reply is Ignored.
        let reply = anim_reply(5, 100, "uid-1", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, Instant::now()), ResendOutcome::Ignored);
    }

    #[test]
    fn deadline_expiry_returns_expired() {
        let mut coord = ResendCoordinator::new().with_ttl(Duration::from_secs(1));
        let (_, extra) = begin_anim(&mut coord);
        let reply = anim_reply(5, 100, "uid-1", &extra, true, false, false);
        let late = Instant::now() + Duration::from_secs(2);
        assert_eq!(coord.handle(&reply, late), ResendOutcome::Expired);
        assert!(!coord.is_active());
        assert!(coord.next_deadline().is_none());
    }

    #[test]
    fn send_class_gates_chats() {
        use std::collections::BTreeMap;
        let mut users = BTreeMap::new();
        users.insert(
            1,
            UserInfo {
                kind: UserKind::Regular,
                name: "Alex".into(),
                avatar: None,
                username: None,
                ..Default::default()
            },
        );
        users.insert(
            2,
            UserInfo {
                kind: UserKind::Bot,
                name: "Bot".into(),
                avatar: None,
                username: None,
                ..Default::default()
            },
        );

        let private = ChatInfo {
            is_translatable: false,
            id: 10,
            title: "Alex".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(1),
            kind: ChatKind::Private,
            supergroup_id: None,
            user_id: Some(1),
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(send_class(&private, &users), SendClass::Allowed);
        assert!(send_capable(&private, &users));

        let bot = ChatInfo {
            is_translatable: false,
            id: 11,
            title: "Bot".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(2),
            kind: ChatKind::Private,
            supergroup_id: None,
            user_id: Some(2),
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(send_class(&bot, &users), SendClass::BotPeer);
        assert!(!send_capable(&bot, &users));

        let unknown_peer = ChatInfo {
            is_translatable: false,
            id: 12,
            title: "?".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(3),
            kind: ChatKind::Private,
            supergroup_id: None,
            user_id: Some(99),
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(
            send_class(&unknown_peer, &users),
            SendClass::NeedRegularPeer
        );

        let group = ChatInfo {
            is_translatable: false,
            id: 20,
            title: "G".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(4),
            kind: ChatKind::BasicGroup,
            supergroup_id: None,
            user_id: None,
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(send_class(&group, &users), SendClass::GroupOrChannel);

        let channel = ChatInfo {
            is_translatable: false,
            id: 21,
            title: "C".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(5),
            kind: ChatKind::Supergroup { is_channel: true },
            supergroup_id: None,
            user_id: None,
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(send_class(&channel, &users), SendClass::GroupOrChannel);

        let secret = ChatInfo {
            is_translatable: false,
            id: 30,
            title: "S".into(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(6),
            kind: ChatKind::Secret {
                secret_chat_id: 1,
                user_id: 7,
            },
            supergroup_id: None,
            user_id: None,
            avatar: None,
            permissions: ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: None,
            video_chat: None,
            positions: Vec::new(),
        };
        assert_eq!(send_class(&secret, &users), SendClass::Secret);
        assert!(!send_capable(&secret, &users));
    }

    #[test]
    fn is_resend_extra_prefix() {
        assert!(is_resend_extra("fzr0"));
        assert!(is_resend_extra("fzr123"));
        assert!(!is_resend_extra("fzg0"));
        assert!(!is_resend_extra("fz0"));
        assert!(!is_resend_extra("fzra1"));
        assert!(!is_resend_extra("fzr"));
        assert!(!is_resend_extra("fzr18446744073709551616"));
    }
    #[test]
    fn cloud_drawer_uses_original_file_not_thumbnail() {
        let mut entry = FavoritesEntry {
            unique_id: "origin".into(),
            file_id: 73,
            width: 100,
            height: 100,
            duration: 0,
            format: Some(StickerFormat::Webm),
            emoji: Some("🙂".into()),
            name: None,
            display_file_id: Some(99),
        };
        let (token, request) = cloud_drawer_send(-10, &entry).unwrap();
        let json: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(json["@extra"], token);
        assert_eq!(json["chat_id"], -10);
        assert_eq!(
            json.pointer("/input_message_content/sticker/sticker/id"),
            Some(&json!(73))
        );
        entry.format = None;
        let (_, request) = cloud_drawer_send(-10, &entry).unwrap();
        let json: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(
            json.pointer("/input_message_content/animation/animation/id"),
            Some(&json!(73))
        );
        assert!(cloud_drawer_send(0, &entry).is_none());
        assert!(cloud_drawer_send(i64::MIN, &entry).is_none());
        entry.file_id = 0;
        assert!(cloud_drawer_send(-10, &entry).is_none());
    }
}
