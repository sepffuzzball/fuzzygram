//! Correlated reply / edit / delete actions on live timeline messages.
//!
//! This coordinator owns the request↔reply correlation for the three in-chat text
//! actions. It never touches the network directly: the caller sends the JSON the
//! coordinator returns and feeds any `fza`-tagged reply back via [`ActionsCoordinator::handle`].
//!
//! Lifecycle:
//!   1. [`ActionsCoordinator::begin`] issues a fresh exact `getMessageProperties` for
//!      `(chat_id, message_id)` and binds the intent to a correlate token. It validates
//!      nothing yet — the caller decides when to show/await the affordance.
//!   2. A matching `messageProperties` reply is parsed with strict fail-closed
//!      permissions. Only the exact token accepted; a stale/foreign reply is ignored.
//!   3. For edit/delete the caller later calls [`ActionsCoordinator::confirm_edit`] /
//!      [`ActionsCoordinator::confirm_delete`], which dispatch the action with a fresh
//!      token and bind the correlated reply (a `message`/`ok` success or an `error`).
//!      No optimistic disappearance: the timeline is only updated by the subsequent
//!      `updateMessageContent` / `updateDeleteMessages`.
//!
//! Outcomes are generic — never raw RPC text — and there are no automatic retries:
//! a denial, failure or expiry simply surfaces a note and leaves the user free to act
//! again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::model::{ActionPhase, ActionProps, MessageAction};

/// Monotonic `@extra` prefix dedicated to this coordinator, distinct from the session's
/// `fz{n}`, filing's `fzg`, resend's `fzr`, search's `fzq`.
const EXTRA_PREFIX: &str = "fza";

/// Default time-to-live for a pending verification or dispatch before it is expired.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Process-global counter so a token is never recycled across instances.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this actions coordinator.
#[must_use]
pub fn is_action_extra(extra: &str) -> bool {
    // The action lane emits `fza` + a decimal token. Requiring the tail to be non-empty
    // hex keeps the adjacent sign-in lane's `fzau…` tokens ("u" is not a hex digit)
    // from being mis-claimed, while still matching every genuine action token.
    extra
        .strip_prefix(EXTRA_PREFIX)
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Outcome of feeding one `fza`-tagged reply, or of an in-flight verify/dispath
/// resolution. Outcomes are generic; no raw RPC text ever surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionsOutcome {
    /// A `messageProperties` reply confirmed `can_be_replied`; the caller may show the
    /// reply banner (it is only cleared on a later deny/cancel).
    ReplyReady { chat_id: i64, message_id: i64 },
    /// A `messageProperties` reply confirmed `can_be_edited`; the caller enables save.
    EditReady { chat_id: i64, message_id: i64 },
    /// A `messageProperties` reply confirmed at least one delete scope; the caller shows
    /// the confirmed scope options (already filter to regular-private for "for me").
    DeleteReady {
        chat_id: i64,
        message_id: i64,
        can_self: bool,
        can_all: bool,
    },
    /// The `editMessageText` dispatch succeeded (a `message` reply).
    EditSuccess,
    /// The `deleteMessages` dispatch succeeded (an `ok` reply).
    DeleteSuccess,
    /// The permission check denied the action.
    Denied,
    /// The permission check never resolved within its deadline.
    VerifyExpired,
    /// A dispatch returned an `error` (or an unexpected reply type), so the mutation did
    /// not apply. The caller keeps the input for a manual retry.
    Failed,
    /// A dispatch never resolved within its deadline; no automatic reattempt is implied.
    DispatchExpired,
    /// The reply did not belong to any pending intent (stale/replayed/foreign).
    Ignored,
}

/// A pending `getMessageProperties` bind for one action intent.
struct PendingVerify {
    extra: String,
    chat_id: i64,
    message_id: i64,
    action: MessageAction,
    deadline: Instant,
}

/// A pending edit/delete dispatch awaiting its correlated reply.
struct PendingDispatch {
    extra: String,
    action: MessageAction,
    chat_id: i64,
    message_id: i64,
    deadline: Instant,
}

/// A pure state machine driving one verify + (optionally) one dispatch at a time.
pub struct ActionsCoordinator {
    verify: Option<PendingVerify>,
    dispatch: Option<PendingDispatch>,
    ttl: Duration,
}

impl ActionsCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self {
            verify: None,
            dispatch: None,
            ttl: DEFAULT_TTL,
        }
    }

    /// Sets a custom time-to-live (tests only).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Begins a permission check for `action` on the exact live message. Replaces any
    /// previous pending verification. Returns the `getMessageProperties` JSON to send, or
    /// `None` when a token could not be allocated (which the caller surfaces as denied).
    pub fn begin(
        &mut self,
        chat_id: i64,
        message_id: i64,
        action: MessageAction,
        now: Instant,
    ) -> Option<String> {
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = get_message_properties_json(&extra, chat_id, message_id);
        self.verify = Some(PendingVerify {
            extra,
            chat_id,
            message_id,
            action,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Dispatches an `editMessageText` for the exact message. `entities` are the original
    /// formatted-text entities (empty for the plain outgoing text this slice edits), passed
    /// through verbatim — offsets are never clamped or reapplied. Returns the JSON to send,
    /// or `None` when a token could not be allocated.
    pub fn confirm_edit(
        &mut self,
        chat_id: i64,
        message_id: i64,
        new_text: &str,
        entities: &[Value],
        now: Instant,
    ) -> Option<String> {
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = edit_message_text_json(&extra, chat_id, message_id, new_text, entities);
        self.dispatch = Some(PendingDispatch {
            extra,
            action: MessageAction::Edit,
            chat_id,
            message_id,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Dispatches a `deleteMessages` for the exact message with the given scope. Returns
    /// the JSON to send, or `None` when a token could not be allocated.
    pub fn confirm_delete(
        &mut self,
        chat_id: i64,
        message_id: i64,
        revoke: bool,
        now: Instant,
    ) -> Option<String> {
        let extra = format!("{EXTRA_PREFIX}{}", alloc_token()?);
        let json = delete_messages_json(&extra, chat_id, message_id, revoke);
        self.dispatch = Some(PendingDispatch {
            extra,
            action: MessageAction::Delete,
            chat_id,
            message_id,
            deadline: now + self.ttl,
        });
        Some(json)
    }

    /// Cancels any pending verification and dispatch.
    pub fn cancel(&mut self) {
        self.verify = None;
        self.dispatch = None;
    }

    /// Whether any intent is pending (a permission check or an in-flight dispatch).
    #[allow(dead_code)]
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.verify.is_some() || self.dispatch.is_some()
    }

    /// Drops any pending intent whose deadline passed. Returns the phase of whatever was
    /// dropped, so the caller can close a verify or leave the input for a manual retry.
    pub fn expire(&mut self, now: Instant) -> Option<ActionPhase> {
        let mut expired = None;
        if self.verify.as_ref().is_some_and(|p| p.deadline <= now) {
            self.verify = None;
            expired = Some(ActionPhase::Verify);
        }
        if self.dispatch.as_ref().is_some_and(|p| p.deadline <= now) {
            self.dispatch = None;
            expired = Some(ActionPhase::Dispatch);
        }
        expired
    }

    /// The earliest pending deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        match (&self.verify, &self.dispatch) {
            (Some(v), Some(d)) => Some(v.deadline.min(d.deadline)),
            (Some(v), None) => Some(v.deadline),
            (None, Some(d)) => Some(d.deadline),
            (None, None) => None,
        }
    }

    /// The action currently being verified, if any.
    #[allow(dead_code)]
    #[must_use]
    pub fn verifying_action(&self) -> Option<MessageAction> {
        self.verify.as_ref().map(|p| p.action)
    }

    /// Processes one `fza`-tagged reply. Only an exact pending token is accepted;
    /// anything else is `Ignored`. The pending intent is consumed on a definitive result
    /// (an accepted reply, an error, or a deadline pass).
    pub fn handle(&mut self, raw: &str, now: Instant) -> ActionsOutcome {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return ActionsOutcome::Ignored;
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str).map(str::to_owned) else {
            return ActionsOutcome::Ignored;
        };
        let r#type = type_str(&v).unwrap_or("");

        // A dispatch reply is correlated first so an in-flight edit/delete is resolved
        // before any verification (they never share a token).
        if let Some(d) = self.dispatch.as_ref()
            && d.extra == extra
        {
            if d.deadline <= now {
                self.dispatch = None;
                return ActionsOutcome::DispatchExpired;
            }
            let action = d.action;
            let target = (d.chat_id, d.message_id);
            self.dispatch = None;
            return match (action, r#type) {
                (MessageAction::Edit, "message")
                    if (v["chat_id"].as_i64(), v["id"].as_i64())
                        == (Some(target.0), Some(target.1)) =>
                {
                    ActionsOutcome::EditSuccess
                }
                (MessageAction::Delete, "ok") => ActionsOutcome::DeleteSuccess,
                (_, "error") => ActionsOutcome::Failed,
                _ => ActionsOutcome::DispatchExpired,
            };
        }

        if let Some(p) = self.verify.as_ref()
            && p.extra == extra
        {
            if p.deadline <= now {
                self.verify = None;
                return ActionsOutcome::VerifyExpired;
            }
            let pending = self.verify.take().expect("checked above");
            let props = parse_action_props(&v);
            let can = action_allowed(pending.action, &props);
            let outcome = match (pending.action, can) {
                (MessageAction::Reply, true) => ActionsOutcome::ReplyReady {
                    chat_id: pending.chat_id,
                    message_id: pending.message_id,
                },
                (MessageAction::Edit, true) => ActionsOutcome::EditReady {
                    chat_id: pending.chat_id,
                    message_id: pending.message_id,
                },
                (MessageAction::Delete, true) => ActionsOutcome::DeleteReady {
                    chat_id: pending.chat_id,
                    message_id: pending.message_id,
                    can_self: props.can_be_deleted_only_for_self,
                    can_all: props.can_be_deleted_for_all_users,
                },
                _ => ActionsOutcome::Denied,
            };
            return outcome;
        }

        ActionsOutcome::Ignored
    }
}

/// Whether `action` is permitted by the parsed properties (fail closed).
fn action_allowed(action: MessageAction, props: &ActionProps) -> bool {
    match action {
        MessageAction::Reply => props.can_be_replied,
        MessageAction::Edit => props.can_be_edited,
        MessageAction::Delete => {
            props.can_be_deleted_only_for_self || props.can_be_deleted_for_all_users
        }
        MessageAction::Forward => false, // handled by the dedicated forwarding flow
    }
}

/// Parse the permission flags from a `messageProperties` object, failing closed on any
/// field that is missing or not a bool.
pub fn parse_action_props(v: &Value) -> ActionProps {
    if type_str(v) != Some("messageProperties") {
        return ActionProps::fail_closed();
    }
    ActionProps {
        can_be_replied: bool_field(v, "can_be_replied").unwrap_or(false),
        can_be_edited: bool_field(v, "can_be_edited").unwrap_or(false),
        can_be_deleted_only_for_self: bool_field(v, "can_be_deleted_only_for_self")
            .unwrap_or(false),
        can_be_deleted_for_all_users: bool_field(v, "can_be_deleted_for_all_users")
            .unwrap_or(false),
    }
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn bool_field(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

pub(crate) fn get_message_properties_json(extra: &str, chat_id: i64, message_id: i64) -> String {
    json!({
        "@type": "getMessageProperties",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
    })
    .to_string()
}

fn edit_message_text_json(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    new_text: &str,
    entities: &[Value],
) -> String {
    json!({
        "@type": "editMessageText",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "reply_markup": null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": {"@type": "formattedText", "text": new_text, "entities": entities},
            "link_preview_options": null,
            "clear_draft": false,
        },
    })
    .to_string()
}

fn delete_messages_json(extra: &str, chat_id: i64, message_id: i64, revoke: bool) -> String {
    json!({
        "@type": "deleteMessages",
        "@extra": extra,
        "chat_id": chat_id,
        "message_ids": [message_id],
        "revoke": revoke,
    })
    .to_string()
}

impl Default for ActionsCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn is_action_extra_prefix() {
        assert!(is_action_extra("fza0"));
        assert!(is_action_extra("fza123"));
        assert!(!is_action_extra("fzg0"));
        assert!(!is_action_extra("fzr0"));
        assert!(!is_action_extra("fzq0"));
        assert!(!is_action_extra("fz0"));
        // The sign-in lane's `fzau…` token must not be claimed by actions.
        assert!(!is_action_extra("fzau0"));
        assert!(!is_action_extra("fzau"));
    }

    #[test]
    fn parse_props_fails_closed_on_foreign_object() {
        let props = parse_action_props(&json!({"@type":"message","id":1}));
        assert_eq!(props, ActionProps::fail_closed());
    }

    #[test]
    fn parse_props_reads_four_flags() {
        let props = parse_action_props(&json!({
            "@type":"messageProperties",
            "can_be_replied": true,
            "can_be_edited": false,
            "can_be_deleted_only_for_self": true,
            "can_be_deleted_for_all_users": true,
        }));
        assert!(props.can_be_replied);
        assert!(!props.can_be_edited);
        assert!(props.can_be_deleted_only_for_self);
        assert!(props.can_be_deleted_for_all_users);
    }

    #[test]
    fn begin_builds_properties_request() {
        let mut c = ActionsCoordinator::new();
        let json = c
            .begin(5, 100, MessageAction::Reply, Instant::now())
            .unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getMessageProperties");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 100);
        assert_eq!(c.verifying_action(), Some(MessageAction::Reply));
    }

    #[test]
    fn reply_verify_ready_then_stale_ignored() {
        let mut c = ActionsCoordinator::new();
        let json = c
            .begin(5, 100, MessageAction::Reply, Instant::now())
            .unwrap();
        let extra = extra_of(&json);

        // A foreign/stale reply is ignored.
        assert_eq!(
            c.handle(
                &json!({"@type":"messageProperties","@extra":"fza999","can_be_replied":true})
                    .to_string(),
                Instant::now(),
            ),
            ActionsOutcome::Ignored
        );

        // The exact reply is accepted.
        let ready = c.handle(
            &json!({
                "@type":"messageProperties",
                "@extra": extra,
                "can_be_replied": true,
            })
            .to_string(),
            Instant::now(),
        );
        assert_eq!(
            ready,
            ActionsOutcome::ReplyReady {
                chat_id: 5,
                message_id: 100
            }
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn denied_permissions_are_fail_closed() {
        for (action, props, expected) in [
            (
                MessageAction::Reply,
                json!({"can_be_replied":false}),
                ActionsOutcome::Denied,
            ),
            (
                MessageAction::Edit,
                json!({"can_be_edited":false}),
                ActionsOutcome::Denied,
            ),
            (
                MessageAction::Delete,
                json!({"can_be_deleted_only_for_self":false,"can_be_deleted_for_all_users":false}),
                ActionsOutcome::Denied,
            ),
        ] {
            let mut c = ActionsCoordinator::new();
            let json = c.begin(5, 100, action, Instant::now()).unwrap();
            let extra = extra_of(&json);
            let mut reply = props;
            reply["@type"] = json!("messageProperties");
            reply["@extra"] = json!(extra);
            assert_eq!(c.handle(&reply.to_string(), Instant::now()), expected);
        }
    }

    #[test]
    fn edit_confirm_builds_request_passing_entities_verbatim() {
        let mut c = ActionsCoordinator::new();
        let entities = vec![json!({"@type":"textEntityTypeBold","offset":0,"length":3})];
        let json = c
            .confirm_edit(5, 100, "abc", &entities, Instant::now())
            .unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "editMessageText");
        assert_eq!(v["chat_id"], 5);
        assert_eq!(v["message_id"], 100);
        assert_eq!(v["input_message_content"]["text"]["text"], "abc");
        // Entities are passed through verbatim — never clamped or reapplied.
        assert_eq!(
            v["input_message_content"]["text"]["entities"][0]["offset"],
            0
        );
        assert_eq!(
            v["input_message_content"]["text"]["entities"][0]["length"],
            3
        );
        // An entity that would not fit the new text is still passed verbatim; since this
        // slice only edits plain (empty-entities) outgoing text, this is safe.
        let long = vec![json!({"@type":"textEntityTypeBold","offset":0,"length":99})];
        let json2 = c
            .confirm_edit(5, 100, "abc", &long, Instant::now())
            .unwrap();
        let v2: Value = serde_json::from_str(&json2).unwrap();
        assert_eq!(
            v2["input_message_content"]["text"]["entities"][0]["length"],
            99
        );
    }

    #[test]
    fn dispatch_success_and_error_are_correlated() {
        let mut c = ActionsCoordinator::new();
        let json = c.confirm_delete(5, 100, true, Instant::now()).unwrap();
        let extra = extra_of(&json);

        // An error reply is a failed dispatch (the mutation did not apply).
        assert_eq!(
            c.handle(
                &json!({"@type":"error","@extra":extra,"code":400,"message":"x"}).to_string(),
                Instant::now(),
            ),
            ActionsOutcome::Failed
        );

        // A fresh delete dispatch then succeeds on `ok`.
        let json2 = c.confirm_delete(5, 100, false, Instant::now()).unwrap();
        let extra2 = extra_of(&json2);
        assert_eq!(
            c.handle(
                &json!({"@type":"ok","@extra":extra2}).to_string(),
                Instant::now(),
            ),
            ActionsOutcome::DeleteSuccess
        );
    }

    #[test]
    fn deadline_rejects_verify_and_dispatch() {
        let mut c = ActionsCoordinator::new().with_ttl(Duration::from_secs(1));
        let json = c
            .begin(5, 100, MessageAction::Edit, Instant::now())
            .unwrap();
        let extra = extra_of(&json);
        let late = Instant::now() + Duration::from_secs(2);

        // A reply after the deadline is VerifyExpired and the intent is dropped.
        assert_eq!(
            c.handle(
                &json!({"@type":"messageProperties","@extra":extra,"can_be_edited":true})
                    .to_string(),
                late,
            ),
            ActionsOutcome::VerifyExpired
        );
        assert!(!c.is_busy());

        // A pending verify is dropped by expire, reporting its phase.
        let _json2 = c
            .begin(5, 100, MessageAction::Delete, Instant::now())
            .unwrap();
        assert!(c.is_busy());
        assert_eq!(c.expire(late), Some(ActionPhase::Verify));
        assert!(!c.is_busy());

        // An in-flight dispatch timeout reports the dispatch phase.
        let _json3 = c.confirm_delete(5, 100, true, Instant::now()).unwrap();
        assert_eq!(c.expire(late), Some(ActionPhase::Dispatch));
        assert!(!c.is_busy());
    }

    #[test]
    fn cancel_drops_everything() {
        let mut c = ActionsCoordinator::new();
        c.begin(5, 100, MessageAction::Reply, Instant::now())
            .unwrap();
        c.confirm_edit(5, 100, "x", &[], Instant::now()).unwrap();
        assert!(c.is_busy());
        c.cancel();
        assert!(!c.is_busy());
    }

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }
}
