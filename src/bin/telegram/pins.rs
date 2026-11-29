//! Pinned-message browsing coordinator (read + optional pin/unpin).
//!
//! This is a display/session slice: it never hides or shows anything optimistically. It
//! resolves the **latest pinned message** for the currently selected (accessible) chat via
//! TDLib's `getChatPinnedMessage`, correlated by a unique `fzpin` `@extra`, scoped to the
//! authenticated epoch and a bounded deadline. It reacts to actual pinned changes
//! (`updateMessageIsPinned`) by triggering a schema-based refresh (never a blind optimistic
//! update), and — where it can validate server permissions — offers an explicit, confirmed
//! pin/unpin that is only ever applied on the server's own confirmation.
//!
//! Pinned browsing is **not** gated on chat kind: it works for private chats, groups,
//! supergroups, channels and bots alike. Only the currently selected chat is tracked, so the
//! state stays bounded to one.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix dedicated to this coordinator, distinct from `fz`, `fzg`, `fzr`,
/// `fzq`, `fza`, `fzf`, `fzdt`, and `fzpreview` (which also starts with `fz`/`fzp` but not
/// with the more specific `fzpin`).
const EXTRA_PREFIX: &str = "fzpin";

/// Default time-to-live for a fetch/verify/mutation before it is dropped.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Process-global counter so a token is never recycled across coordinator instances.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this pinned-message coordinator.
#[must_use]
pub fn is_pins_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Typed snapshot of the latest pinned message in the selected chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedInfo {
    pub chat_id: i64,
    pub message_id: i64,
    /// Bounded human snippet for the banner; may be empty for media-only content.
    pub snippet: String,
    /// `None` until `messageProperties.can_be_pinned` is positively observed.
    pub can_unpin: Option<bool>,
}

struct PendingFetch {
    extra: String,
    epoch: u64,
    chat_id: i64,
    deadline: Instant,
}

struct PendingVerify {
    extra: String,
    epoch: u64,
    message_id: i64,
    pin_chat: Option<i64>,
    deadline: Instant,
}

struct PendingMutation {
    extra: String,
    epoch: u64,
    chat_id: i64,
    /// `true` pins, `false` unpins.
    pinning: bool,
    deadline: Instant,
}

/// Bounded state machine: tracks only the currently selected chat's pinned banner.
pub struct PinsCoordinator {
    selected_chat: Option<i64>,
    epoch: u64,
    pinned: Option<PinnedInfo>,
    fetch: Option<PendingFetch>,
    verify: Option<PendingVerify>,
    mutation: Option<PendingMutation>,
    last_error: Option<String>,
    ttl: Duration,
    refresh_pending: bool,
}

impl PinsCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self {
            selected_chat: None,
            epoch: 0,
            pinned: None,
            fetch: None,
            verify: None,
            mutation: None,
            last_error: None,
            ttl: DEFAULT_TTL,
            refresh_pending: false,
        }
    }

    /// Sets a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Start watching `chat_id` for its pinned banner. Replaces any previous state for the
    /// previously selected chat. Returns the `getChatPinnedMessage` JSON to send, or `None`
    /// when a token could not be allocated.
    pub fn begin_fetch(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<String> {
        self.selected_chat = Some(chat_id);
        self.epoch = epoch;
        self.pinned = None;
        self.verify = None;
        self.mutation = None;
        self.last_error = None;
        self.refresh_pending = false;
        self.fetch = None;
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = get_chat_pinned_message_json(&extra, chat_id);
        self.fetch = Some(PendingFetch {
            extra,
            epoch,
            chat_id,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Process one reply for the selected chat. Returns `Some(json)` when a follow-up request
    /// (verify permissions, or a post-mutation refresh) must be sent, else `None`.
    pub fn handle(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<String> {
        let v = serde_json::from_str::<Value>(raw).ok()?;
        let extra = v.get("@extra")?.as_str()?;
        if let Some(f) = &self.fetch
            && f.extra == extra
            && f.epoch == epoch
        {
            let f = self.fetch.take().expect("checked above");
            if std::mem::take(&mut self.refresh_pending) {
                return self.on_pinned_changed(f.chat_id, 0, false, now);
            }
            return (f.deadline > now)
                .then(|| self.on_fetch(&v, f.chat_id))
                .flatten();
        }
        if let Some(p) = &self.verify
            && p.extra == extra
            && p.epoch == epoch
        {
            let p = self.verify.take().expect("checked above");
            if p.deadline <= now {
                return None;
            }
            return self.on_verify(&v, p, now);
        }
        if let Some(m) = &self.mutation
            && m.extra == extra
            && m.epoch == epoch
        {
            let m = self.mutation.take().expect("checked above");
            if m.deadline <= now {
                return None;
            }
            return self.on_mutation(&v, m);
        }
        None
    }

    /// A `/updateMessageIsPinned` change arrived. Refresh the selected chat's banner if the
    /// update concerns it (schema-based refresh — never optimistic). Returns a refresh request
    /// to send, or `None` when a fetch is already in flight (it will pick up the latest state).
    pub fn on_pinned_changed(
        &mut self,
        chat_id: i64,
        _message_id: i64,
        _is_pinned: bool,
        now: Instant,
    ) -> Option<String> {
        if self.selected_chat != Some(chat_id) {
            return None;
        }
        if self.fetch.is_some()
            || self.mutation.is_some()
            || self.verify.as_ref().is_some_and(|v| v.pin_chat.is_some())
        {
            self.refresh_pending = true;
            return None;
        }
        self.refresh_pending = false;
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = get_chat_pinned_message_json(&extra, chat_id);
        self.fetch = Some(PendingFetch {
            extra,
            epoch: self.epoch,
            chat_id,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Check the exact message after explicit confirmation, before sending a pin.
    pub fn pin(
        &mut self,
        chat_id: i64,
        message_id: i64,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if self.selected_chat != Some(chat_id)
            || self.epoch != epoch
            || self.is_busy()
            || !(1..(1_i64 << 53)).contains(&message_id)
            || self
                .pinned
                .as_ref()
                .is_some_and(|p| p.message_id == message_id)
        {
            return None;
        }
        self.last_error = None;
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = get_message_properties_json(&extra, chat_id, message_id);
        self.verify = Some(PendingVerify {
            extra,
            epoch,
            message_id,
            pin_chat: Some(chat_id),
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Send an `unpinChatMessage` for `message_id` (bounded one mutation at a time).
    pub fn unpin(
        &mut self,
        chat_id: i64,
        message_id: i64,
        epoch: u64,
        now: Instant,
    ) -> Option<String> {
        if !self.pinned.as_ref().is_some_and(|p| {
            p.chat_id == chat_id && p.message_id == message_id && p.can_unpin == Some(true)
        }) {
            return None;
        }
        self.mutate(chat_id, false, epoch, now)
            .map(|extra| unpin_chat_message_json(&extra, chat_id, message_id))
    }

    fn mutate(&mut self, chat_id: i64, pinning: bool, epoch: u64, now: Instant) -> Option<String> {
        if self.selected_chat != Some(chat_id) || self.epoch != epoch || self.is_busy() {
            return None;
        }
        self.last_error = None;
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        self.mutation = Some(PendingMutation {
            extra: extra.clone(),
            epoch,
            chat_id,
            pinning,
            deadline: now + self.ttl,
        });
        Some(extra)
    }

    /// The latest snapshot for the selected chat (banner rendering), or `None`.
    #[must_use]
    pub fn snapshot(&self) -> Option<&PinnedInfo> {
        self.pinned.as_ref()
    }

    /// The last mutation failure note, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Whether any fetch/verify/mutation is outstanding.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.fetch.is_some() || self.verify.is_some() || self.mutation.is_some()
    }

    /// Drop any outstanding step whose deadline passed. A timed-out mutation surfaces a
    /// generic note (no optimistic state); a timed-out fetch/verify is silently dropped.
    pub fn expire(&mut self, now: Instant) {
        if self.fetch.as_ref().is_some_and(|f| f.deadline <= now) {
            self.fetch = None;
        }
        if self.verify.as_ref().is_some_and(|p| p.deadline <= now) {
            self.verify = None;
        }
        if let Some(m) = self.mutation.as_ref()
            && m.deadline <= now
        {
            let action = if m.pinning { "Pin" } else { "Unpin" };
            self.mutation = None;
            self.last_error = Some(format!("{action} timed out."));
        }
    }

    /// The earliest outstanding deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.fetch.as_ref().map(|f| f.deadline),
            self.verify.as_ref().map(|p| p.deadline),
            self.mutation.as_ref().map(|m| m.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn on_fetch(&mut self, v: &Value, wanted_chat: i64) -> Option<String> {
        match v.get("@type").and_then(Value::as_str) {
            Some("message") => {
                let chat_id = v.get("chat_id").and_then(Value::as_i64)?;
                let message_id = v.get("id").and_then(Value::as_i64)?;
                // Scoped: only accept a message for the chat we asked for.
                if chat_id != wanted_chat || message_id <= 0 || message_id >= (1_i64 << 53) {
                    return None;
                }
                self.pinned = Some(PinnedInfo {
                    chat_id,
                    message_id,
                    snippet: message_snippet(v),
                    can_unpin: None,
                });
                // Verify server permission so the "Unpin" affordance is only offered when
                // the account can actually pin/unpin this message.
                let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
                let json = get_message_properties_json(&extra, chat_id, message_id);
                self.verify = Some(PendingVerify {
                    extra,
                    epoch: self.epoch,
                    message_id,
                    pin_chat: None,
                    deadline: Instant::now() + self.ttl,
                });
                Some(json)
            }
            Some("error") if v.get("code").and_then(Value::as_i64) == Some(404) => {
                self.pinned = None;
                None
            }
            Some("error") => {
                self.last_error = Some("Couldn't refresh the pinned message.".into());
                None
            }
            _ => None,
        }
    }

    fn on_verify(&mut self, v: &Value, pending: PendingVerify, now: Instant) -> Option<String> {
        let permission = (v.get("@type").and_then(Value::as_str) == Some("messageProperties"))
            .then(|| v.get("can_be_pinned").and_then(Value::as_bool))
            .flatten();
        if let Some(chat_id) = pending.pin_chat {
            if permission != Some(true) {
                self.last_error = Some("Telegram did not allow pinning this message.".into());
                return if self.refresh_pending {
                    self.on_pinned_changed(chat_id, pending.message_id, false, now)
                } else {
                    None
                };
            }
            return self.mutate(chat_id, true, pending.epoch, now).map(|extra| {
                pin_chat_message_json(&extra, chat_id, pending.message_id, false, false)
            });
        }
        if let Some(can_unpin) = permission
            && let Some(p) = self.pinned.as_mut()
            && p.message_id == pending.message_id
        {
            p.can_unpin = Some(can_unpin);
        }
        // A malformed/error verify simply leaves `can_unpin` unknown (button hidden).
        None
    }

    fn on_mutation(&mut self, v: &Value, pending: PendingMutation) -> Option<String> {
        match v.get("@type").and_then(Value::as_str) {
            Some("ok") => {
                self.last_error = None;
                // Reconcile with the server: never optimistically hide/show. Re-fetch the
                // latest pinned message for the chat the mutation was on.
                self.on_pinned_changed(pending.chat_id, 0, false, Instant::now())
            }
            Some("error") => {
                let action = if pending.pinning { "Pin" } else { "Unpin" };
                self.last_error = Some(format!("{action} failed."));
                if self.refresh_pending {
                    self.on_pinned_changed(pending.chat_id, 0, false, Instant::now())
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

impl Default for PinsCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// A short, bounded human snippet for a message, for the banner. Media-only content falls
/// back to a readable content label (never the raw URL or object).
fn message_snippet(v: &Value) -> String {
    let content = match v.get("content") {
        Some(c) => c,
        None => return String::new(),
    };
    let ty = content.get("@type").and_then(Value::as_str);
    if ty == Some("messageText")
        && let Some(text) = content
            .get("text")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        return text
            .trim()
            .chars()
            .take(140)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
    }
    match ty {
        Some("messagePhoto") => "Photo",
        Some("messageVideo") => "Video",
        Some("messageAnimation") => "GIF",
        Some("messageSticker") => "Sticker",
        Some("messageDocument") => "File",
        Some("messageVoiceNote") => "Voice message",
        Some("messageAudio") => "Audio",
        Some("messagePoll") => "Poll",
        _ => "Message",
    }
    .into()
}

fn get_chat_pinned_message_json(extra: &str, chat_id: i64) -> String {
    json!({
        "@type": "getChatPinnedMessage",
        "@extra": extra,
        "chat_id": chat_id,
    })
    .to_string()
}

fn get_message_properties_json(extra: &str, chat_id: i64, message_id: i64) -> String {
    json!({
        "@type": "getMessageProperties",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
    })
    .to_string()
}

fn pin_chat_message_json(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    disable_notification: bool,
    only_for_self: bool,
) -> String {
    json!({
        "@type": "pinChatMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "disable_notification": disable_notification,
        "only_for_self": only_for_self,
    })
    .to_string()
}

fn unpin_chat_message_json(extra: &str, chat_id: i64, message_id: i64) -> String {
    json!({
        "@type": "unpinChatMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CHAT: i64 = 5;
    const EPOCH: u64 = 7;

    fn start(c: &mut PinsCoordinator, chat: i64, now: Instant) -> String {
        match c.begin_fetch(chat, EPOCH, now) {
            Some(json) => json,
            None => panic!("pins begin_fetch returned None"),
        }
    }

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn prefixed_extra_is_recognized() {
        assert!(is_pins_extra("fzpin0"));
        assert!(is_pins_extra("fzpin123"));
        assert!(
            !is_pins_extra("fzpreview:0:1"),
            "must not collide with preview"
        );
        assert!(!is_pins_extra("fz0"));
        assert!(!is_pins_extra(""));
    }

    #[test]
    fn banner_snippets_are_single_line_and_media_use_readable_labels() {
        let text = json!({"content": {"@type": "messageText", "text": {"text": "Line 1\nLine 2"}}});
        assert_eq!(message_snippet(&text), "Line 1 Line 2");
        let poll = json!({"content": {"@type": "messagePoll"}});
        assert_eq!(message_snippet(&poll), "Poll");
        let unknown = json!({"content": {"@type": "messageFutureType"}});
        assert_eq!(message_snippet(&unknown), "Message");
    }

    #[test]
    fn begin_fetch_sends_for_selected_chat_and_marks_busy() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatPinnedMessage");
        assert_eq!(v["chat_id"], CHAT);
        assert!(is_pins_extra(v["@extra"].as_str().unwrap()));
        assert!(c.is_busy());
        assert!(c.snapshot().is_none());
    }

    #[test]
    fn fetch_reply_sets_snapshot_then_requests_permission_verify() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        let extra = extra_of(&json);
        let reply = json!({
            "@type":"message","@extra":extra,"id":99,"chat_id":CHAT,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"pinned note"}},
        });
        let follow = c.handle(&reply.to_string(), EPOCH, now);
        let follow = follow.expect("a verify must follow");
        let v: Value = serde_json::from_str(&follow).unwrap();
        assert_eq!(v["@type"], "getMessageProperties");
        assert_eq!(v["message_id"], 99);
        let snap = c.snapshot().expect("snapshot");
        assert_eq!(snap.message_id, 99);
        assert_eq!(snap.snippet, "pinned note");
        assert_eq!(snap.can_unpin, None);
    }

    #[test]
    fn permission_verify_sets_can_unpin() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        let extra = extra_of(&json);
        let reply = json!({
            "@type":"message","@extra":extra,"id":99,"chat_id":CHAT,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let follow = c.handle(&reply.to_string(), EPOCH, now).unwrap();
        let verify_extra = extra_of(&follow);
        let props = json!({
            "@type":"messageProperties","@extra":verify_extra,"can_be_pinned":true,
        });
        c.handle(&props.to_string(), EPOCH, now);
        assert_eq!(c.snapshot().unwrap().can_unpin, Some(true));
    }

    #[test]
    fn unpin_mutation_reconciles_with_a_refresh() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        let extra = extra_of(&json);
        let reply = json!({
            "@type":"message","@extra":extra,"id":99,"chat_id":CHAT,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let verify = c.handle(&reply.to_string(), EPOCH, now).unwrap();
        c.handle(
            &json!({"@type":"messageProperties","@extra":extra_of(&verify),"can_be_pinned":true})
                .to_string(),
            EPOCH,
            now,
        );
        let unpin_json = c.unpin(CHAT, 99, EPOCH, now).expect("unpin request");
        let v: Value = serde_json::from_str(&unpin_json).unwrap();
        assert_eq!(v["@type"], "unpinChatMessage");
        let unpin_extra = extra_of(&unpin_json);
        let ok = json!({"@type":"ok","@extra":unpin_extra});
        let refresh = c
            .handle(&ok.to_string(), EPOCH, now)
            .expect("refresh after ok");
        let rv: Value = serde_json::from_str(&refresh).unwrap();
        assert_eq!(rv["@type"], "getChatPinnedMessage");
    }

    #[test]
    fn error_reply_surfaces_note_without_optimistic_change() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        let extra = extra_of(&json);
        let reply = json!({
            "@type":"message","@extra":extra,"id":99,"chat_id":CHAT,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let verify = c.handle(&reply.to_string(), EPOCH, now).unwrap();
        c.handle(
            &json!({"@type":"messageProperties","@extra":extra_of(&verify),"can_be_pinned":true})
                .to_string(),
            EPOCH,
            now,
        );
        let unpin_json = c.unpin(CHAT, 99, EPOCH, now).unwrap();
        let unpin_extra = extra_of(&unpin_json);
        let err = json!({"@type":"error","@extra":unpin_extra,"code":400,"message":"denied"});
        assert!(c.handle(&err.to_string(), EPOCH, now).is_none());
        assert_eq!(c.last_error(), Some("Unpin failed."));
        // Existing snapshot is untouched (no optimistic clearing).
        assert_eq!(c.snapshot().unwrap().message_id, 99);
    }

    #[test]
    fn pin_requires_exact_fresh_permission_with_no_optimistic_banner() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let fetch = start(&mut c, CHAT, now);
        c.handle(
            &json!({"@type":"error","@extra":extra_of(&fetch),"code":404}).to_string(),
            EPOCH,
            now,
        );
        let verify = c.pin(CHAT, 42, EPOCH, now).unwrap();
        let wire: Value = serde_json::from_str(&verify).unwrap();
        assert_eq!(wire["@type"], "getMessageProperties");
        assert_eq!(wire["message_id"], 42);
        assert!(
            c.handle(
                &json!({"@type":"messageProperties","@extra":"wrong","can_be_pinned":true})
                    .to_string(),
                EPOCH,
                now,
            )
            .is_none()
        );
        assert!(c.on_pinned_changed(CHAT, 98, true, now).is_none());
        let mutation = c.handle(
            &json!({"@type":"messageProperties","@extra":extra_of(&verify),"can_be_pinned":true}).to_string(),
            EPOCH,
            now,
        ).unwrap();
        let wire: Value = serde_json::from_str(&mutation).unwrap();
        assert_eq!(wire["@type"], "pinChatMessage");
        assert_eq!(wire["message_id"], 42);
        assert!(c.snapshot().is_none());
    }

    #[test]
    fn update_in_selected_chat_triggers_refresh_but_foreign_chat_is_ignored() {
        let mut c = PinsCoordinator::new();
        let now = Instant::now();
        let json = start(&mut c, CHAT, now);
        // A foreign-chat update is always ignored, even with no fetch in flight.
        assert!(c.on_pinned_changed(999, 1, true, now).is_none());
        // An update during the fetch queues a fresh request.
        assert!(c.on_pinned_changed(CHAT, 99, true, now).is_none());
        // Resolve the fetch (clears it, leaving only the permission verify in flight).
        let extra = extra_of(&json);
        let reply = json!({
            "@type":"message","@extra":extra,"id":99,"chat_id":CHAT,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let refresh = c
            .handle(&reply.to_string(), EPOCH, now)
            .expect("refresh for selected chat");
        let v: Value = serde_json::from_str(&refresh).unwrap();
        assert_eq!(v["@type"], "getChatPinnedMessage");
    }

    #[test]
    fn expire_drops_timed_out_mutation_and_notes_it() {
        let mut c = PinsCoordinator::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        let fetch = start(&mut c, CHAT, now);
        let verify = c
            .handle(
                &json!({"@type":"message","@extra":extra_of(&fetch),"id":99,"chat_id":CHAT})
                    .to_string(),
                EPOCH,
                now,
            )
            .unwrap();
        c.handle(
            &json!({"@type":"messageProperties","@extra":extra_of(&verify),"can_be_pinned":true})
                .to_string(),
            EPOCH,
            now,
        );
        assert!(c.unpin(CHAT, 99, EPOCH, now).is_some());
        let late = now + Duration::from_secs(2);
        c.expire(late);
        assert_eq!(c.last_error(), Some("Unpin timed out."));
        assert!(!c.is_busy());
    }
}
