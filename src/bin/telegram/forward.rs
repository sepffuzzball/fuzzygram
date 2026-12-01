//! Bounded, correlated **single-message native forwarding** for Telegram.
//!
//! This is a self-contained state machine + request builders. The session lane owns the
//! destination picker and the raw dispatch/outbox; this module never touches the session. A
//! forward is:
//!
//! * **Correlated** — every request carries a caller-supplied `@extra` under the distinct
//!   [`EXTRA_PREFIX`] namespace; replies are exact-matched to that token (and the account
//!   epoch), never by content or position.
//! * **Scoped** — each flow carries the source chat/message id *and* the auth/account epoch it
//!   was captured under. A reply or a confirm from a different epoch/chat is rejected
//!   ([`ForwardOutcome::Ignored`]), so a stale flow can never send into the wrong destination.
//! * **Gated** — a forward is offered only when the parsed `messageProperties.can_be_forwarded`
//!   is positively true; a missing/foreign object is a failed probe.
//! * **Fail-closed on protection** — [`parse_props`] marks a message protected whenever either
//!   protection flag is **missing or true**. There is no copy UI: the send is always a native
//!   attributed forward (`send_copy = false`), never a copy.
//! * **Validated** — the destination chat id and the source ids are checked against the int53
//!   range before a request is built, and the `forwardMessages` reply is accepted only for
//!   **exactly one** forwarded message whose `chat_id` equals the chosen destination.
//! * **Bounded** — every request has a deadline ([`DEFAULT_TTL`]); an expired flow is dropped
//!   and never lingers.
//! * **Never auto-retried** — a failed probe/send sets a sticky [`ForwardFlow::error`] and the
//!   flow goes idle; only a fresh `begin`/confirmation re-arms it.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Distinct `@extra` namespace dedicated to this coordinator. It is not claimed by any other
/// coordinator (`fzr`/`fzg`/`fza`/`fzdt`/`fzpin`/`fzds`/`fzip`/`fzra`/`fzpo`/`fzsp`/`fzpc`/
/// `fzf`/`fzq`), so probe and send replies route only here.
pub const EXTRA_PREFIX: &str = "fzfw";

/// Default time-to-live for a pending probe/send request before it is expired.
pub const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// Process-global counter shared by every forward flow, so a new account/flow never reuses an
/// `@extra` token from an older one. Exhaustion fails closed rather than wrapping and reusing.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocate a fresh correlated `@extra` token in the forward namespace. `None` only on counter
/// exhaustion (fail closed; the caller should not send).
pub fn fresh_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

/// Largest magnitude accepted for a TDLib `int53` id.
const INT53_MAX: i64 = (1_i64 << 53) - 1;

/// Whether a source chat/message id pair is a sane int53 target (nonzero chat, positive message).
pub fn valid_source(chat_id: i64, message_id: i64) -> bool {
    chat_id != 0
        && (-INT53_MAX..=INT53_MAX).contains(&chat_id)
        && (1..=INT53_MAX).contains(&message_id)
}

/// Whether a destination chat id is a sane int53 target (nonzero, in range).
pub fn valid_destination(chat_id: i64) -> bool {
    chat_id != 0 && (-INT53_MAX..=INT53_MAX).contains(&chat_id)
}

/// Whether an `@extra` belongs to this forward coordinator's namespace.
pub fn is_forward_extra(extra: &str) -> bool {
    extra
        .strip_prefix(EXTRA_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

// ------------------------------------------------------- picker quick sections

/// A forward-picker destination. The session owns the full `ChatInfo`/titles; the pure
/// sectioning logic only needs the chat id to enforce the write/priority rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dest {
    pub id: i64,
}

/// The top sections of the forward destination picker, in display order (Saved > Pinned >
/// Recent). Each entry is a chat id the session renders; ids never appear in a top section
/// more than once, and the full destination list below is left unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuickSections {
    /// The Saved Messages chat (own user id), if the own identity is known.
    pub saved: Option<i64>,
    /// Pinned Main-list chats that are writable destinations, in pinned order, capped.
    pub pinned: Vec<i64>,
    /// The most recently forwarded-to writable chats, most recent first, capped.
    pub recent: Vec<i64>,
}

/// The maximum number of pinned chats offered in the quick sections.
pub const MAX_PINNED_SECTIONS: usize = 10;
/// The maximum number of recent forwards offered in the quick sections.
pub const MAX_RECENT_SECTIONS: usize = 5;

/// Build the prioritized top sections of the forward picker.
///
/// * `all` is the full writable destination list (already filtered to known-writable chats).
/// * `saved_chat` is the Saved Messages chat id (`Some` only when the own user id is known).
/// * `pinned` is the pinned Main-list chat ids **in pinned order**.
/// * `recent` is the session-scoped recent forward destinations, **most recent first**.
///
/// Rules:
/// * Saved is offered whenever `saved_chat` is `Some`, independent of `all` (a not-yet-loaded
///   Saved Messages chat is resolved via `createPrivateChat` before forwarding).
/// * Pinned and Recent are filtered to chats that are actually in `all` (writable), and each
///   is deduped against the sections above it with priority Saved > Pinned > Recent.
/// * Pinned is capped at [`MAX_PINNED_SECTIONS`]; Recent is capped at [`MAX_RECENT_SECTIONS`].
pub fn quick_sections(
    all: &[Dest],
    saved_chat: Option<i64>,
    pinned: &[i64],
    recent: &[i64],
) -> QuickSections {
    let mut out = QuickSections {
        saved: saved_chat,
        ..Default::default()
    };

    let in_all = |id: i64| all.iter().any(|d| d.id == id);
    let mut used = std::collections::HashSet::new();
    if let Some(saved) = out.saved {
        used.insert(saved);
    }

    // Pinned: only writable (in `all`), deduped against Saved, in pinned order, capped.
    for &id in pinned {
        if out.pinned.len() >= MAX_PINNED_SECTIONS {
            break;
        }
        if used.contains(&id) || !in_all(id) {
            continue;
        }
        used.insert(id);
        out.pinned.push(id);
    }

    // Recent: only writable, deduped against Saved + Pinned, most recent first, capped.
    for &id in recent {
        if out.recent.len() >= MAX_RECENT_SECTIONS {
            break;
        }
        if used.contains(&id) || !in_all(id) {
            continue;
        }
        used.insert(id);
        out.recent.push(id);
    }

    out
}

// ----------------------------------------------------- menu availability

/// Whether the "Forward to Saved Messages" menu item may be offered.
///
/// Mirrors the gates on the ordinary "Forward..." affordance (`message_id > 0`, not a secret
/// chat) plus the extra requirements that the own identity is known, the message's content is
/// not protected (forwardability of protected content is refused by the probe), and the current
/// chat is not Saved Messages itself.
#[must_use]
pub fn saved_forward_available(
    message_id: i64,
    secret: bool,
    protected: bool,
    own_id_known: bool,
    in_saved_chat: bool,
) -> bool {
    message_id > 0 && !secret && !protected && own_id_known && !in_saved_chat
}

/// Whether the "Remind me..." menu item may be offered.
///
/// Same forward gates as above (`message_id > 0`, not a secret chat, not protected content)
/// plus the own identity being known. Unlike "Forward to Saved Messages", it stays available
/// inside Saved Messages.
#[must_use]
pub fn remind_available(
    message_id: i64,
    secret: bool,
    protected: bool,
    own_id_known: bool,
) -> bool {
    message_id > 0 && !secret && !protected && own_id_known
}

/// Whether a protected (non-forwardable) or secret message must hide the direct-forward
/// menu items. A `can_forward` of `false` (e.g. a refusal already probed, or a protected
/// message that cannot be forwarded) hides both items.
#[must_use]
pub fn direct_forward_gated(secret: bool, can_forward: bool) -> bool {
    secret || !can_forward
}

/// Correlated source identity (chat + message) and the auth/account epoch the action was
/// captured under. Exact chat/target correlation derives from these plus the `@extra`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    pub chat_id: i64,
    pub message_id: i64,
    /// Auth/account epoch when the forward was requested; a reply or confirm from a different
    /// epoch is rejected as stale.
    pub epoch: u64,
}

impl Source {
    /// Whether the ids are a sane int53 source.
    pub fn validate(&self) -> bool {
        valid_source(self.chat_id, self.message_id)
    }
}

/// The subset of `messageProperties` this flow consumes. Unknown switches are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ForwardProps {
    /// `messageProperties.can_be_forwarded`; the gate to offering a forwarding flow.
    pub can_be_forwarded: bool,
    /// Fail-closed protection state: true when either protection flag is missing **or** true.
    /// A protected message is always forwarded with attribution (`send_copy = false`).
    pub protected: bool,
}

impl ForwardProps {
    /// Whether the message may be forwarded at all.
    pub fn can_forward(&self) -> bool {
        self.can_be_forwarded
    }
}

fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(Value::as_bool)
}

/// Parse an int64/int53 value that TDLib may emit as a JSON number or a JSON string.
fn value_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Parse the forward-relevant fields from a `messageProperties` object. Returns `None` when the
/// object is missing/foreign (the flow reports a failed probe). `can_be_forwarded` must be
/// positively present. Protection **fails closed**: a message is protected unless *both*
/// protection flags are present **and** false.
pub fn parse_props(value: &Value) -> Option<ForwardProps> {
    let can_be_forwarded = bool_at(value, "can_be_forwarded")?;
    let protected = bool_at(value, "has_protected_content_by_current_user") != Some(false)
        || bool_at(value, "has_protected_content_by_other_user") != Some(false);
    Some(ForwardProps {
        can_be_forwarded,
        protected,
    })
}

/// The `getMessageProperties` request JSON (with `@extra`) used to probe forwardability.
pub fn build_props_request(source: &Source, extra: &str) -> String {
    serde_json::json!({
        "@type": "getMessageProperties",
        "@extra": extra,
        "chat_id": source.chat_id,
        "message_id": source.message_id,
    })
    .to_string()
}

/// The `forwardMessages` request JSON (with `@extra`) for a single message, always a native
/// attributed forward (`send_copy = false`; no copy UI). `options` is null (default send
/// options); `topic_id` null; `remove_caption` false.
pub fn build_forward_request(source: &Source, destination: i64, extra: &str) -> String {
    build_forward_request_full(source, destination, extra, &Value::Null, false)
}

/// The `forwardMessages` request JSON (with `@extra`) with caller-supplied `options` and
/// `send_copy`. `topic_id` null and `remove_caption` false, matching the existing
/// single-message conventions. `options` must already be a `messageSendOptions` value
/// (or null); the scheduled reminder path supplies a scheduling state here.
pub fn build_forward_request_full(
    source: &Source,
    destination: i64,
    extra: &str,
    options: &Value,
    send_copy: bool,
) -> String {
    serde_json::json!({
        "@type": "forwardMessages",
        "@extra": extra,
        "chat_id": destination,
        "topic_id": null,
        "from_chat_id": source.chat_id,
        "message_ids": [source.message_id],
        "options": options,
        "send_copy": send_copy,
        "remove_caption": false,
    })
    .to_string()
}

/// Outcome of handling a reply/confirm. The host maps these onto UI state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardOutcome {
    /// The call did not belong to the active flow (wrong `@extra`, wrong epoch, or nothing
    /// in flight).
    Ignored,
    /// `getMessageProperties` resolved positively and the message is forwardable: await a
    /// destination and an explicit confirmation.
    Ready,
    /// `getMessageProperties` resolved but `can_be_forwarded` is false: no forward offered.
    NotForwardable,
    /// The `forwardMessages` reply confirmed exactly one forwarded message into the chosen
    /// destination. `permanent` is true only when the message has no `sending_state` (already
    /// concrete); when false the host keeps the outbox entry `Sending` until
    /// `updateMessageSendSucceeded` arrives.
    Sent {
        message_id: i64,
        chat_id: i64,
        permanent: bool,
    },
    /// A probe or a send failed (including timeout); the host shows a manual Retry. Never
    /// auto-retried.
    Failed(String),
}

/// Bounded, correlated forward state. The host drives it step by step; it never auto-retries.
#[derive(Debug)]
pub struct ForwardFlow {
    source: Option<Source>,
    props: Option<ForwardProps>,
    props_extra: Option<String>,
    send_extra: Option<String>,
    destination: Option<i64>,
    error: Option<String>,
    ttl: Duration,
    deadline: Option<Instant>,
}

impl Default for ForwardFlow {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardFlow {
    pub fn new() -> Self {
        Self {
            source: None,
            props: None,
            props_extra: None,
            send_extra: None,
            destination: None,
            error: None,
            ttl: DEFAULT_TTL,
            deadline: None,
        }
    }

    /// Configures the request time-to-live (tests use a short TTL).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Resets the flow to an idle state (no source, no error, no in-flight request).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn source(&self) -> Option<Source> {
        self.source
    }

    pub fn props(&self) -> Option<ForwardProps> {
        self.props
    }

    pub fn destination(&self) -> Option<i64> {
        self.destination
    }

    /// The correlated send `@extra`, if a `forwardMessages` request is in flight. The host uses
    /// it to bind/drop the matching outbox entry.
    pub fn send_extra(&self) -> Option<&str> {
        self.send_extra.as_deref()
    }

    /// The sticky error note, if any. Never cleared until a fresh `begin`/reset.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the flow is currently probing or sending (so a stale reply is never accepted and
    /// a duplicate request is never issued).
    pub fn in_flight(&self) -> bool {
        self.props_extra.is_some() || self.send_extra.is_some()
    }

    /// Whether the source is parsed, forwardable, and awaiting an explicit confirmation (no
    /// request in flight).
    pub fn ready(&self) -> bool {
        !self.in_flight() && self.props.is_some_and(|p| p.can_be_forwarded)
    }

    /// Whether the message is currently forwardable (used to gate the context-menu affordance
    /// once probed).
    pub fn forwardable(&self) -> bool {
        self.props.is_some_and(|p| p.can_be_forwarded)
    }

    /// The deadline for the next expiry pass, if a request is in flight.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Begin a probe. Returns the `getMessageProperties` JSON to send, or `None` if one is
    /// already in flight (no storm / no duplicate), the source ids are invalid, or the token
    /// cannot be allocated. Clears any previous error. Sets the request deadline.
    pub fn begin(&mut self, source: Source, extra: &str) -> Option<String> {
        if self.in_flight() || !source.validate() {
            return None;
        }
        self.source = Some(source);
        self.props = None;
        self.destination = None;
        self.error = None;
        self.props_extra = Some(extra.to_string());
        self.deadline = Some(Instant::now() + self.ttl);
        Some(build_props_request(&source, extra))
    }

    /// Confirm a forward to `destination` (an existing chat). Returns the `forwardMessages` JSON
    /// to send, or `None` when not ready / already sending / stale epoch / invalid destination
    /// (no duplicate, no cross-epoch, no mis-targeted send). Always a native attributed forward.
    pub fn confirm(&mut self, destination: i64, extra: &str, epoch: u64) -> Option<String> {
        self.confirm_with(destination, extra, epoch, &Value::Null, false)
    }

    /// Confirm a forward to `destination` with caller-supplied `options` and `send_copy`.
    /// Same gates as [`Self::confirm`]; used by the scheduled reminder flow which sends a copy
    /// (not a native forward) with a scheduling state in `options`.
    pub fn confirm_with(
        &mut self,
        destination: i64,
        extra: &str,
        epoch: u64,
        options: &Value,
        send_copy: bool,
    ) -> Option<String> {
        if self.send_extra.is_some() || !self.ready() || !valid_destination(destination) {
            return None;
        }
        let source = self.source?;
        if source.epoch != epoch {
            // A previous epoch's flow must not send into the current account.
            return None;
        }
        self.destination = Some(destination);
        self.send_extra = Some(extra.to_string());
        self.deadline = Some(Instant::now() + self.ttl);
        Some(build_forward_request_full(
            &source,
            destination,
            extra,
            options,
            send_copy,
        ))
    }

    /// Handle one raw reply/error. `now` is the host clock, used to expire a request whose
    /// deadline has passed; `epoch` is the **current** auth/account epoch the host is running
    /// under, so a reply from a previous account is rejected. An exact `@extra` + epoch match is
    /// required; everything else is [`ForwardOutcome::Ignored`].
    pub fn handle(&mut self, value: &Value, now: Instant, epoch: u64) -> ForwardOutcome {
        let extra = value.get("@extra").and_then(Value::as_str).unwrap_or("");
        let is_props = self.props_extra.as_deref() == Some(extra);
        let is_send = self.send_extra.as_deref() == Some(extra);
        if !is_props && !is_send {
            return ForwardOutcome::Ignored;
        }
        if self.source.is_none_or(|s| s.epoch != epoch) {
            // A reply correlated to a flow captured under a previous account epoch must not
            // mutate the current flow.
            return ForwardOutcome::Ignored;
        }
        if self.deadline.is_some_and(|d| d <= now) {
            self.props_extra = None;
            self.send_extra = None;
            self.destination = None;
            self.error = Some("Forward timed out — try again.".to_string());
            return ForwardOutcome::Failed(self.error().unwrap_or("").to_string());
        }
        match value.get("@type").and_then(Value::as_str) {
            Some("messageProperties") if is_props => self.on_properties(value),
            Some("error") if is_props => {
                self.props_extra = None;
                self.fail("Couldn’t load the message’s forward properties.")
            }
            Some("messages") if is_send => self.on_messages(value),
            Some("error") if is_send => {
                self.send_extra = None;
                self.fail("Couldn’t forward the message.")
            }
            _ => ForwardOutcome::Ignored,
        }
    }

    /// Drop the active flow if its request deadline has passed. Returns whether something was
    /// dropped. The host calls this each frame; a Ready (no in-flight) flow is never dropped, so
    /// an open destination picker can stay open indefinitely until the user confirms/cancels.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.in_flight() && self.deadline.is_some_and(|d| d <= now) {
            self.props_extra = None;
            self.send_extra = None;
            self.destination = None;
            self.error = Some("Forward timed out — try again.".to_string());
            true
        } else {
            false
        }
    }

    fn on_properties(&mut self, value: &Value) -> ForwardOutcome {
        match parse_props(value) {
            Some(props) if props.can_be_forwarded => {
                self.props_extra = None;
                self.props = Some(props);
                self.error = None;
                ForwardOutcome::Ready
            }
            Some(props) => {
                self.props_extra = None;
                self.props = Some(props);
                self.error = Some("This message can’t be forwarded.".to_string());
                ForwardOutcome::NotForwardable
            }
            None => {
                self.props_extra = None;
                self.fail("Couldn’t read the message’s forward properties.")
            }
        }
    }

    fn on_messages(&mut self, value: &Value) -> ForwardOutcome {
        let Some(messages) = value.get("messages").and_then(Value::as_array) else {
            self.send_extra = None;
            return self.fail("Couldn’t forward the message.");
        };
        // Success only for exactly one concrete forwarded message into the chosen destination.
        if messages.len() != 1 {
            self.send_extra = None;
            return self.fail("Couldn’t forward the message.");
        }
        let msg = &messages[0];
        let Some(message_id) = msg.get("id").and_then(value_i64) else {
            self.send_extra = None;
            return self.fail("Couldn’t forward the message.");
        };
        let Some(chat_id) = msg.get("chat_id").and_then(value_i64) else {
            self.send_extra = None;
            return self.fail("Couldn’t forward the message.");
        };
        if self.destination != Some(chat_id) || !valid_source(chat_id, message_id) {
            self.send_extra = None;
            return self.fail("Couldn’t forward the message.");
        }
        // A message still in `sending_state` is temporary; the host must not claim delivery yet.
        let permanent = msg.get("sending_state").is_some_and(Value::is_null);
        self.send_extra = None;
        ForwardOutcome::Sent {
            message_id,
            chat_id,
            permanent,
        }
    }

    fn fail(&mut self, note: &str) -> ForwardOutcome {
        self.error = Some(note.to_string());
        ForwardOutcome::Failed(note.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(epoch: u64) -> Source {
        Source {
            chat_id: 5,
            message_id: 100,
            epoch,
        }
    }

    fn props(v: bool) -> ForwardProps {
        ForwardProps {
            can_be_forwarded: v,
            protected: false,
        }
    }

    fn props_reply(extra: &str, can: bool, cur: Option<bool>, other: Option<bool>) -> Value {
        let mut m = json!({ "@type": "messageProperties", "@extra": extra });
        if let Some(v) = cur {
            m["has_protected_content_by_current_user"] = json!(v);
        }
        if let Some(v) = other {
            m["has_protected_content_by_other_user"] = json!(v);
        }
        m["can_be_forwarded"] = json!(can);
        m
    }

    fn begin_ready(f: &mut ForwardFlow, epoch: u64) {
        let extra = "fzfw0";
        let req = f.begin(source(epoch), extra).expect("begin issues a probe");
        assert_eq!(req, build_props_request(&source(epoch), extra));
        let reply = props_reply(extra, true, Some(false), Some(false));
        assert_eq!(
            f.handle(&reply, Instant::now(), epoch),
            ForwardOutcome::Ready
        );
        assert!(f.ready());
    }

    #[test]
    fn parse_props_fails_closed_on_protection() {
        // Both protection flags present and false -> not protected.
        let v = json!({
            "@type": "messageProperties",
            "can_be_forwarded": true,
            "has_protected_content_by_current_user": false,
            "has_protected_content_by_other_user": false,
        });
        let p = parse_props(&v).expect("valid messageProperties parses");
        assert!(p.can_be_forwarded);
        assert!(!p.protected, "explicit non-protection is accepted");

        // Either flag true -> protected.
        let v = json!({
            "can_be_forwarded": true,
            "has_protected_content_by_current_user": false,
            "has_protected_content_by_other_user": true,
        });
        assert!(parse_props(&v).unwrap().protected);
        let v = json!({
            "can_be_forwarded": true,
            "has_protected_content_by_current_user": true,
            "has_protected_content_by_other_user": false,
        });
        assert!(parse_props(&v).unwrap().protected);

        // Either flag MISSING -> protected (fail closed).
        let v = json!({
            "can_be_forwarded": true,
            "has_protected_content_by_current_user": false,
        });
        assert!(
            parse_props(&v)
                .expect("missing other flag still parses")
                .protected
        );
        let v = json!({
            "can_be_forwarded": true,
            "has_protected_content_by_other_user": false,
        });
        assert!(
            parse_props(&v)
                .expect("missing current flag still parses")
                .protected
        );
        let v = json!({ "can_be_forwarded": true });
        assert!(
            parse_props(&v)
                .expect("flags absent still parses")
                .protected
        );

        // Missing can_be_forwarded -> rejected.
        assert!(parse_props(&json!({})).is_none(), "foreign object rejected");
    }

    #[test]
    fn validation_of_source_and_destination() {
        assert!(valid_source(5, 100));
        assert!(!valid_source(0, 100));
        assert!(!valid_source(5, 0));
        assert!(!valid_source(5, -1));
        assert!(valid_destination(-10));
        assert!(valid_destination(10));
        assert!(!valid_destination(0));
    }

    #[test]
    fn is_forward_extra_namespace_is_distinct() {
        assert!(is_forward_extra("fzfw0"));
        assert!(is_forward_extra("fzfw123"));
        assert!(!is_forward_extra("fzr0"));
        assert!(!is_forward_extra("fzg0"));
        assert!(!is_forward_extra("fzfw"));
        assert!(!is_forward_extra("fzfwx1"));
    }

    #[test]
    fn probe_is_correlated_and_does_not_storm() {
        let mut f = ForwardFlow::new();
        let src = source(1);
        let json = f.begin(src, "fzfw1").expect("first probe issues a request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getMessageProperties");
        assert_eq!(v["@extra"], "fzfw1");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 100);
        // A duplicate probe while in flight is suppressed.
        assert!(f.begin(src, "fzfw2").is_none());
        assert!(f.in_flight());
    }

    #[test]
    fn begin_rejects_invalid_source() {
        let mut f = ForwardFlow::new();
        assert!(
            f.begin(
                Source {
                    chat_id: 0,
                    message_id: 7,
                    epoch: 1
                },
                "fzfw1"
            )
            .is_none()
        );
    }

    #[test]
    fn props_reply_requires_exact_extra_and_epoch() {
        let mut f = ForwardFlow::new();
        f.begin(source(7), "fzfw1");
        // Wrong extra -> ignored.
        assert_eq!(
            f.handle(
                &props_reply("fzfw-x", true, Some(false), Some(false)),
                Instant::now(),
                7
            ),
            ForwardOutcome::Ignored
        );
        // Correct extra + current epoch -> Ready.
        assert_eq!(
            f.handle(
                &props_reply("fzfw1", true, Some(false), Some(false)),
                Instant::now(),
                7
            ),
            ForwardOutcome::Ready
        );
        assert!(f.ready());
    }

    #[test]
    fn not_forwardable_reports_and_stays_stuck_until_rebegin() {
        let mut f = ForwardFlow::new();
        f.begin(source(7), "fzfw1");
        assert_eq!(
            f.handle(
                &props_reply("fzfw1", false, Some(false), Some(false)),
                Instant::now(),
                7
            ),
            ForwardOutcome::NotForwardable
        );
        assert!(!f.ready());
        assert!(f.error().unwrap_or("").contains("can’t be forwarded"));
        // A new begin clears the error.
        f.begin(source(7), "fzfw2");
        assert!(f.error().is_none());
    }

    #[test]
    fn confirm_is_explicit_gated_and_non_duplicating() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        let json = f.confirm(10, "fzfw9", 7).expect("confirm issues a forward");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "forwardMessages");
        assert_eq!(v["@extra"], "fzfw9");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["from_chat_id"], 5);
        assert_eq!(v["message_ids"], json!([100]));
        assert_eq!(v["send_copy"], false, "native attributed forward only");
        assert!(v["options"].is_null());
        // A second confirm while the send is in flight is suppressed.
        assert!(f.confirm(11, "fzfw10", 7).is_none());
        // Cross-epoch confirm is suppressed.
        let mut f2 = ForwardFlow::new();
        begin_ready(&mut f2, 7);
        assert!(f2.confirm(10, "fzfw9", 8).is_none());
    }

    #[test]
    fn confirm_rejects_invalid_destination() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        assert!(f.confirm(0, "fzfw9", 7).is_none());
    }

    #[test]
    fn forward_reply_requires_exact_destination_and_one_message() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        // Wrong extra -> ignored.
        assert_eq!(
            f.handle(
                &json!({ "@type": "messages", "@extra": "fzfw-x", "messages": [] }),
                Instant::now(),
                7
            ),
            ForwardOutcome::Ignored
        );
        // Two forwarded messages -> failed (not exactly one).
        assert!(matches!(
            f.handle(
                &json!({
                    "@type":"messages", "@extra":"fzfw9",
                    "messages":[
                        {"id":1,"chat_id":10,"sending_state":{"@type":"messageSendingStatePending"}},
                        {"id":2,"chat_id":10,"sending_state":null},
                    ]
                }),
                Instant::now(),
                7
            ),
            ForwardOutcome::Failed(_)
        ));

        // Re-arm and confirm again for the single-message success case.
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        let reply = json!({
            "@type":"messages", "@extra":"fzfw9",
            "messages":[{"id":55,"chat_id":10,"sending_state":{"@type":"messageSendingStatePending"}}],
        });
        assert_eq!(
            f.handle(&reply, Instant::now(), 7),
            ForwardOutcome::Sent {
                message_id: 55,
                chat_id: 10,
                permanent: false
            }
        );
        assert!(
            !f.in_flight(),
            "flow cleared after a successful forward reply"
        );

        // Destination mismatch -> failed.
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        let bad = json!({
            "@type":"messages", "@extra":"fzfw9",
            "messages":[{"id":55,"chat_id":11,"sending_state":null}],
        });
        assert!(matches!(
            f.handle(&bad, Instant::now(), 7),
            ForwardOutcome::Failed(_)
        ));
    }

    #[test]
    fn temporary_reply_is_not_claimed_delivered() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        let reply = json!({
            "@type":"messages", "@extra":"fzfw9",
            "messages":[{"id":55,"chat_id":10,"sending_state":{"@type":"messageSendingStatePending"}}],
        });
        let out = f.handle(&reply, Instant::now(), 7);
        assert!(matches!(
            out,
            ForwardOutcome::Sent {
                permanent: false,
                ..
            }
        ));
    }

    #[test]
    fn concrete_reply_is_claimed_delivered() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        let reply = json!({
            "@type":"messages", "@extra":"fzfw9",
            "messages":[{"id":55,"chat_id":10,"sending_state":null}],
        });
        assert_eq!(
            f.handle(&reply, Instant::now(), 7),
            ForwardOutcome::Sent {
                message_id: 55,
                chat_id: 10,
                permanent: true
            }
        );
    }

    #[test]
    fn send_error_is_sticky_and_never_auto_retries() {
        let mut f = ForwardFlow::new();
        begin_ready(&mut f, 7);
        f.confirm(10, "fzfw9", 7);
        let err =
            json!({ "@type":"error", "@extra":"fzfw9", "code":400, "message":"Chat not found" });
        assert!(matches!(
            f.handle(&err, Instant::now(), 7),
            ForwardOutcome::Failed(_)
        ));
        assert!(f.error().unwrap_or("").contains("Couldn’t forward"));
        assert!(
            !f.in_flight(),
            "no automatic re-issue: flow is idle, error sticky"
        );
    }

    #[test]
    fn deadline_expires_in_flight_requests() {
        let mut f = ForwardFlow::new().with_ttl(Duration::from_secs(1));
        f.begin(source(7), "fzfw1");
        let late = Instant::now() + Duration::from_secs(2);
        // A late reply is expired by handle and clears in-flight state.
        assert!(matches!(
            f.handle(
                &props_reply("fzfw1", true, Some(false), Some(false)),
                late,
                7
            ),
            ForwardOutcome::Failed(_)
        ));
        assert!(!f.in_flight());

        // expire() alone also drops an in-flight request before it is handled.
        let mut g = ForwardFlow::new().with_ttl(Duration::from_secs(1));
        g.begin(source(7), "fzfw1");
        assert!(g.expire(late));
        assert!(!g.in_flight());
    }

    #[test]
    fn ready_flow_is_not_expired_by_the_picker() {
        let mut f = ForwardFlow::new().with_ttl(Duration::from_secs(1));
        begin_ready(&mut f, 7);
        let late = Instant::now() + Duration::from_secs(2);
        assert!(
            !f.expire(late),
            "a Ready flow waiting on the picker is not dropped"
        );
        assert!(f.ready());
    }

    // ------------------------------------------------------- quick sections

    fn dests(ids: &[i64]) -> Vec<Dest> {
        ids.iter().map(|&id| Dest { id }).collect()
    }

    #[test]
    fn quick_sections_prioritize_saved_over_pinned_over_recent() {
        let all = dests(&[1, 2, 3, 4]);
        let sections = quick_sections(&all, Some(2), &[2, 3], &[2, 3, 4]);
        // Saved wins: it must not be duplicated into pinned or recent.
        assert_eq!(sections.saved, Some(2));
        assert_eq!(sections.pinned, vec![3]);
        assert_eq!(sections.recent, vec![4]);
    }

    #[test]
    fn quick_sections_excludes_non_writable_chats() {
        // `all` does not contain 9, so neither Pinned nor Recent may offer it.
        let all = dests(&[1, 2]);
        let sections = quick_sections(&all, None, &[1, 9], &[9, 2]);
        assert_eq!(sections.pinned, vec![1]);
        assert_eq!(sections.recent, vec![2]);
    }

    #[test]
    fn quick_sections_unknown_own_id_has_no_saved() {
        let all = dests(&[1, 2]);
        let sections = quick_sections(&all, None, &[1], &[2]);
        assert_eq!(sections.saved, None);
    }

    #[test]
    fn quick_sections_caps_pinned_at_ten() {
        let all: Vec<Dest> = (0..12).map(|id| Dest { id }).collect();
        let pinned: Vec<i64> = (0..12).collect();
        let sections = quick_sections(&all, None, &pinned, &[]);
        assert_eq!(sections.pinned.len(), MAX_PINNED_SECTIONS);
        assert_eq!(sections.pinned, (0..10).collect::<Vec<i64>>());
    }

    #[test]
    fn quick_sections_caps_recent_at_five_and_preserves_order() {
        let all: Vec<Dest> = (0..8).map(|id| Dest { id }).collect();
        // Recent is most-recent-first; cap 5 must keep the first five.
        let recent: Vec<i64> = vec![7, 6, 5, 4, 3, 2, 1, 0];
        let sections = quick_sections(&all, None, &[], &recent);
        assert_eq!(sections.recent.len(), MAX_RECENT_SECTIONS);
        assert_eq!(sections.recent, vec![7, 6, 5, 4, 3]);
    }

    #[test]
    fn quick_sections_keeps_a_chat_in_at_most_one_top_section() {
        let all = dests(&[1, 2]);
        // Saved 1, pinned 1 (already used) -> recent 2.
        let sections = quick_sections(&all, Some(1), &[1], &[1, 2]);
        assert_eq!(sections.saved, Some(1));
        assert!(sections.pinned.is_empty());
        assert_eq!(sections.recent, vec![2]);
    }

    #[test]
    fn saved_section_is_offered_even_when_not_in_the_writable_list() {
        let all = dests(&[5]);
        let sections = quick_sections(&all, Some(7), &[], &[]);
        assert_eq!(sections.saved, Some(7));
        assert!(sections.pinned.is_empty());
        assert!(sections.recent.is_empty());
    }

    // ------------------------------------------------------- menu availability

    #[test]
    fn saved_forward_availability_gates() {
        // A normal message in a normal chat with a known identity: available.
        assert!(saved_forward_available(10, false, false, true, false));
        // Secret chat -> unavailable.
        assert!(!saved_forward_available(10, true, false, true, false));
        // Protected content -> unavailable (the probe would refuse it).
        assert!(!saved_forward_available(10, false, true, true, false));
        // Unknown own identity -> unavailable.
        assert!(!saved_forward_available(10, false, false, false, false));
        // In Saved Messages itself -> unavailable (nothing to forward into itself).
        assert!(!saved_forward_available(10, false, false, true, true));
        // Service/pending (non-positive) id -> unavailable.
        assert!(!saved_forward_available(0, false, false, true, false));
    }

    #[test]
    fn remind_availability_gates() {
        assert!(remind_available(10, false, false, true));
        assert!(!remind_available(10, true, false, true));
        assert!(!remind_available(10, false, true, true));
        assert!(!remind_available(10, false, false, false));
        assert!(!remind_available(0, false, false, true));
        // Remind is still available inside Saved Messages (a copy is scheduled there).
        assert!(remind_available(10, false, false, true));
    }

    #[test]
    fn direct_forward_gated_hides_on_secret_or_refused() {
        assert!(!direct_forward_gated(false, true));
        assert!(direct_forward_gated(true, true));
        assert!(direct_forward_gated(false, false));
    }

    // ------------------------------------------------------- request builders

    #[test]
    fn build_forward_request_is_unchanged_from_before() {
        let s = Source {
            chat_id: 5,
            message_id: 100,
            epoch: 1,
        };
        let json = build_forward_request(&s, 10, "fzfw0");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["send_copy"], false);
        assert!(v["options"].is_null());
        assert_eq!(v["remove_caption"], false);
    }

    #[test]
    fn build_forward_request_full_carries_options_and_send_copy() {
        let s = Source {
            chat_id: 5,
            message_id: 100,
            epoch: 1,
        };
        let options = json!({
            "@type": "messageSendOptions",
            "scheduling_state": {
                "@type": "messageSchedulingStateSendAtDate",
                "send_date": 1_752_123_456,
                "repeat_period": 0,
            }
        });
        let json = build_forward_request_full(&s, 10, "fzfw1", &options, true);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["send_copy"], true);
        assert_eq!(v["options"]["scheduling_state"]["send_date"], 1_752_123_456);
        assert_eq!(v["from_chat_id"], 5);
        assert_eq!(v["message_ids"], json!([100]));
    }
}
