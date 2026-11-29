//! Typed, bounded, strict parsers and request builders for TDLib message reactions.
//!
//! This is the reaction part of the "reaction + poll" landing. It is deliberately
//! self-contained: it consumes already-deserialised `serde_json::Value` objects (the lead /
//! next lane extracts them from the relevant `update`/`message`/reply payloads) and never
//! touches shared modules. It models only what the pinned `td_api.tl` actually describes:
//!
//! * [`ReactionType`] (`reactionTypeEmoji` / `reactionTypeCustomEmoji` / `reactionTypePaid`),
//!   [`messageReaction`], [`messageReactions`];
//! * the chat-level [`ChatAvailableReactions`] (`chatAvailableReactionsAll` /
//!   `chatAvailableReactionsSome`) and the message-level [`AvailableReactions`]
//!   (`getMessageAvailableReactions`);
//! * request builders for `getMessageAvailableReactions`, `addMessageReaction` and
//!   `removeMessageReaction`, plus a bounded "broad ordinary emoji" fallback used to seed a
//!   picker when the server says every reaction is allowed.
//!
//! No state optimism: nothing here assumes a reaction is chosen before the server replies;
//! it only reads server data and builds requests.

#![allow(dead_code)]

use std::collections::HashSet;

use serde_json::{Value, json};

/// `@extra` prefix for correlated reaction requests (`getMessageAvailableReactions` /
/// `addMessageReaction` / `removeMessageReaction`). Kept distinct so the parser can route the
/// raw reply to the session unchanged for exact correlation.
pub const REACTIONS_EXTRA_PREFIX: &str = "fzra";

/// Whether an `@extra` belongs to this module's correlated reaction requests.
pub fn is_reactions_extra(extra: &str) -> bool {
    extra.starts_with(REACTIONS_EXTRA_PREFIX)
}

/// Build a fresh `@extra` token for a reaction request.
pub fn reactions_extra(seq: u64) -> String {
    format!("{REACTIONS_EXTRA_PREFIX}{seq}")
}

/// Bounded number of reactions retained per message/category.
pub const MAX_REACTIONS: usize = 64;
/// Bounded number of recent sender ids retained per reaction.
pub const MAX_SENDERS: usize = 16;
/// Bounded number of picker entries.
pub const MAX_PICKER: usize = 48;

/// A broad, ordinary-emoji reference set for reaction pickers. It is **not** auto-used as a
/// fallback (the picker never guesses eligibility); it is exposed for a UI that wants to seed
/// its own picker while the server list is unavailable. Ordinary emoji map to
/// `reactionTypeEmoji`, so they are always valid to send.
pub const ORDINARY_EMOJI: &[&str] = &[
    "👍", "👎", "❤️", "🔥", "👏", "🙏", "😁", "🤔", "🎉", "😮", "😂", "🥰", "😍", "💯", "🎯", "💡",
    "🥳", "😎", "🙌", "👌", "✌️", "🤝", "🫡", "😢", "😭", "😅", "😇", "💪", "⭐", "⚡️", "✍️", "🤩",
    "🥲", "🤯", "👀", "✅", "❌", "🫶", "😴", "🤗", "😊", "🥺", "👏🏼", "😜",
];

/// The sender of a reaction/user: a plain user or a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sender {
    User(i64),
    Chat(i64),
}

/// A reaction type, as described by `ReactionType`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Reaction {
    /// `reactionTypeEmoji`.
    Emoji(String),
    /// `reactionTypeCustomEmoji`.
    CustomEmoji(i64),
    /// `reactionTypePaid`.
    Paid,
}

impl Reaction {
    /// Strict parse of a `ReactionType` object. `None` for any other/unknown `@type`.
    pub fn parse(v: &Value) -> Option<Self> {
        match type_str(v)? {
            "reactionTypeEmoji" => {
                let emoji = str_field(v, "emoji");
                (!emoji.is_empty() && emoji.len() <= 96 && !emoji.chars().any(char::is_control))
                    .then(|| Reaction::Emoji(emoji.to_owned()))
            }
            "reactionTypeCustomEmoji" => Some(Reaction::CustomEmoji(i64_at(v, "custom_emoji_id")?)),
            "reactionTypePaid" => Some(Reaction::Paid),
            _ => None,
        }
    }

    /// The JSON `ReactionType` object to send back to TDLib (e.g. for `addMessageReaction`).
    pub fn to_td_value(&self) -> Value {
        match self {
            Reaction::Emoji(e) => json!({"@type":"reactionTypeEmoji","emoji": e}),
            Reaction::CustomEmoji(id) => {
                json!({"@type":"reactionTypeCustomEmoji","custom_emoji_id": id.to_string()})
            }
            Reaction::Paid => json!({"@type":"reactionTypePaid"}),
        }
    }
}

/// A single `messageReaction` (a reaction plus its count / chosen state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageReaction {
    pub reaction: Reaction,
    pub total_count: i64,
    pub is_chosen: bool,
    pub used_sender_id: Option<Sender>,
    pub recent_sender_ids: Vec<Sender>,
}

/// A `messageReactions` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageReactions {
    pub reactions: Vec<MessageReaction>,
    pub are_tags: bool,
    pub can_get_added_reactions: bool,
    pub paid_reactor_count: usize,
}

/// The chat-level allowed reactions (`chat.available_reactions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatAvailableReactions {
    /// `chatAvailableReactionsAll` — every reaction is allowed (excluding paid/custom in
    /// channel chats).
    All { max_reaction_count: i64 },
    /// `chatAvailableReactionsSome` — only these reactions are allowed.
    Some {
        reactions: Vec<Reaction>,
        max_reaction_count: i64,
    },
}

/// `availableReaction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableReaction {
    pub reaction: Reaction,
    pub needs_premium: bool,
}

/// `availableReactions` (the reply to `getMessageAvailableReactions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableReactions {
    pub top: Vec<AvailableReaction>,
    pub recent: Vec<AvailableReaction>,
    pub popular: Vec<AvailableReaction>,
    pub allow_custom_emoji: bool,
    pub are_tags: bool,
    pub unavailability_reason: Option<String>,
}

/// A bounded reaction picker synthesised from server data plus an ordinary-emoji fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionPicker {
    pub reactions: Vec<Reaction>,
    pub allow_custom_emoji: bool,
    pub are_tags: bool,
}

impl ReactionPicker {
    /// Build a picker from the message-level (if any) and chat-level (if any) server data.
    ///
    /// * When per-message `getMessageAvailableReactions` succeeded (`message` is `Some`), we
    ///   use **exactly** its advertised eligibility, even if empty — no optimistic fallback to
    ///   the broad ordinary-emoji set. Paid reactions are surfaced.
    /// * Only when message data is absent/unknown/failed (`message` is `None`) do we consider a
    ///   chat fallback, and only an explicit concrete allowlist
    ///   (`ChatAvailableReactions::Some`) is used — never `chatAvailableReactionsAll` and never
    ///   the broad-emoji set. This never overrides message restrictions because it runs only
    ///   when no confirmed message-level data exists.
    ///
    /// Paid actions are never offered; entries are de-duplicated and bounded by [`MAX_PICKER`].
    pub fn from_servers(
        message: Option<&AvailableReactions>,
        chat: Option<&ChatAvailableReactions>,
    ) -> Self {
        let mut seen: HashSet<Reaction> = HashSet::new();
        let mut list: Vec<Reaction> = Vec::new();

        if let Some(msg) = message {
            // Confirmed message-level eligibility: use exactly what was advertised.
            for a in msg.top.iter().chain(&msg.recent).chain(&msg.popular) {
                if offerable(&a.reaction) {
                    push_reaction(&mut seen, &mut list, a.reaction.clone());
                }
            }
        } else if let Some(ChatAvailableReactions::Some { reactions, .. }) = chat {
            // Explicit concrete chat allowlist fallback only (prefer no fallback otherwise).
            for r in reactions {
                if offerable(r) {
                    push_reaction(&mut seen, &mut list, r.clone());
                }
            }
        }
        // Otherwise: no fallback (empty picker) — safer than guessing 36 arbitrary emoji.

        ReactionPicker {
            reactions: list,
            allow_custom_emoji: message.is_some_and(|m| m.allow_custom_emoji),
            are_tags: message.is_some_and(|m| m.are_tags),
        }
    }

    /// The emoji reactions available to send (ordinary emoji only).
    pub fn emoji(&self) -> Vec<String> {
        self.reactions
            .iter()
            .filter_map(|r| match r {
                Reaction::Emoji(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }
}

/// Strict parse of a `messageReaction`.
pub fn parse_message_reaction(v: &Value) -> Option<MessageReaction> {
    let reaction = Reaction::parse(v.get("type")?)?;
    let total_count = i64_at(v, "total_count").unwrap_or(0);
    let is_chosen = bool_at(v, "is_chosen");
    let used_sender_id = v.get("used_sender_id").and_then(parse_sender);
    let recent_sender_ids = v
        .get("recent_sender_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(parse_sender)
                .take(MAX_SENDERS)
                .collect()
        })
        .unwrap_or_default();
    Some(MessageReaction {
        reaction,
        total_count,
        is_chosen,
        used_sender_id,
        recent_sender_ids,
    })
}

/// Strict parse of a `messageReactions` object.
pub fn parse_message_reactions(v: &Value) -> Option<MessageReactions> {
    if type_str(v) != Some("messageReactions") {
        return None;
    }
    let reactions = v
        .get("reactions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(parse_message_reaction)
                .take(MAX_REACTIONS)
                .collect()
        })
        .unwrap_or_default();
    let paid_reactor_count = v
        .get("paid_reactors")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    Some(MessageReactions {
        reactions,
        are_tags: bool_at(v, "are_tags"),
        can_get_added_reactions: bool_at(v, "can_get_added_reactions"),
        paid_reactor_count,
    })
}

/// Strict parse of a `ChatAvailableReactions` object.
pub fn parse_chat_available_reactions(v: &Value) -> Option<ChatAvailableReactions> {
    match type_str(v)? {
        "chatAvailableReactionsAll" => Some(ChatAvailableReactions::All {
            max_reaction_count: i64_at(v, "max_reaction_count").unwrap_or(0),
        }),
        "chatAvailableReactionsSome" => Some(ChatAvailableReactions::Some {
            reactions: v
                .get("reactions")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Reaction::parse)
                        .take(MAX_REACTIONS)
                        .collect()
                })
                .unwrap_or_default(),
            max_reaction_count: i64_at(v, "max_reaction_count").unwrap_or(0),
        }),
        _ => None,
    }
}

/// Strict parse of an `availableReaction`.
pub fn parse_available_reaction(v: &Value) -> Option<AvailableReaction> {
    if type_str(v) != Some("availableReaction") {
        return None;
    }
    Some(AvailableReaction {
        reaction: Reaction::parse(v.get("type")?)?,
        needs_premium: bool_at(v, "needs_premium"),
    })
}

/// Strict parse of `availableReactions` (the reply to `getMessageAvailableReactions`).
pub fn parse_available_reactions(v: &Value) -> Option<AvailableReactions> {
    if type_str(v) != Some("availableReactions") {
        return None;
    }
    let list = |key: &str| -> Vec<AvailableReaction> {
        v.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(parse_available_reaction)
                    .take(MAX_REACTIONS)
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(AvailableReactions {
        top: list("top_reactions"),
        recent: list("recent_reactions"),
        popular: list("popular_reactions"),
        allow_custom_emoji: bool_at(v, "allow_custom_emoji"),
        are_tags: bool_at(v, "are_tags"),
        unavailability_reason: v
            .get("unavailability_reason")
            .and_then(type_str_of)
            .map(str::to_string),
    })
}

// ---------------------------------------------------------------- requests

/// `getMessageAvailableReactions` request. `row_size` is clamped to the pinned schema's 5-25.
pub fn available_reactions_request(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    row_size: i32,
) -> String {
    let row_size = row_size.clamp(5, 25);
    json!({
        "@type":"getMessageAvailableReactions",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "row_size": row_size,
    })
    .to_string()
}

/// `addMessageReaction` request.
pub fn add_reaction_request(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    reaction: &Reaction,
    is_big: bool,
    update_recent_reactions: bool,
) -> String {
    json!({
        "@type":"addMessageReaction",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "reaction_type": reaction.to_td_value(),
        "is_big": is_big,
        "update_recent_reactions": update_recent_reactions,
    })
    .to_string()
}

/// `removeMessageReaction` request.
pub fn remove_reaction_request(
    extra: &str,
    chat_id: i64,
    message_id: i64,
    reaction: &Reaction,
) -> String {
    json!({
        "@type":"removeMessageReaction",
        "@extra": extra,
        "chat_id": chat_id,
        "message_id": message_id,
        "reaction_type": reaction.to_td_value(),
    })
    .to_string()
}

// ---------------------------------------------------------------- helpers

/// Deduplicate and append a reaction, bounded by [`MAX_PICKER`].
fn push_reaction(seen: &mut HashSet<Reaction>, list: &mut Vec<Reaction>, r: Reaction) {
    if list.len() >= MAX_PICKER {
        return;
    }
    if seen.insert(r.clone()) {
        list.push(r);
    }
}

/// Whether a reaction should be offered in a picker. Paid reactions are never a pick action
/// in this slice (we only add/remove emoji and custom-emoji reactions), so they are excluded.
fn offerable(r: &Reaction) -> bool {
    !matches!(r, Reaction::Paid)
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn type_str_of(v: &Value) -> Option<&str> {
    type_str(v)
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn parse_sender(v: &Value) -> Option<Sender> {
    match type_str(v)? {
        "messageSenderUser" => Some(Sender::User(i64_at(v, "user_id")?)),
        "messageSenderChat" => Some(Sender::Chat(i64_at(v, "chat_id")?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_emoji_reaction_types_and_round_trips() {
        let v = json!({"@type":"reactionTypeEmoji","emoji":"👍"});
        let r = Reaction::parse(&v).unwrap();
        assert_eq!(r, Reaction::Emoji("👍".into()));
        assert_eq!(r.to_td_value(), v);

        let custom =
            Reaction::parse(&json!({"@type":"reactionTypeCustomEmoji","custom_emoji_id":"123"}))
                .unwrap();
        assert_eq!(custom, Reaction::CustomEmoji(123));
        assert_eq!(custom.to_td_value()["custom_emoji_id"], "123");

        assert_eq!(
            Reaction::parse(&json!({"@type":"reactionTypePaid"})),
            Some(Reaction::Paid)
        );
        assert_eq!(Reaction::parse(&json!({"@type":"reactionTypeNope"})), None);
    }

    #[test]
    fn parses_message_reaction_with_counts_and_senders() {
        let v = json!({
            "@type":"messageReaction",
            "type":{"@type":"reactionTypeEmoji","emoji":"🔥"},
            "total_count": 3,
            "is_chosen": true,
            "used_sender_id": {"@type":"messageSenderUser","user_id": 7},
            "recent_sender_ids": [
                {"@type":"messageSenderUser","user_id": 7},
                {"@type":"messageSenderChat","chat_id": 9}
            ]
        });
        let r = parse_message_reaction(&v).unwrap();
        assert_eq!(r.reaction, Reaction::Emoji("🔥".into()));
        assert_eq!(r.total_count, 3);
        assert!(r.is_chosen);
        assert_eq!(r.used_sender_id, Some(Sender::User(7)));
        assert_eq!(r.recent_sender_ids, vec![Sender::User(7), Sender::Chat(9)]);
    }

    #[test]
    fn parses_message_reactions_bounded() {
        let items: Vec<Value> = (0..200)
            .map(|i| {
                json!({
                    "@type":"messageReaction",
                    "type":{"@type":"reactionTypeEmoji","emoji":"🔥"},
                    "total_count": i,
                    "is_chosen": false
                })
            })
            .collect();
        let v = json!({"@type":"messageReactions","reactions": items, "are_tags": true, "can_get_added_reactions": true, "paid_reactors": []});
        let r = parse_message_reactions(&v).unwrap();
        assert!(r.are_tags && r.can_get_added_reactions);
        assert_eq!(r.reactions.len(), MAX_REACTIONS, "bounded by MAX_REACTIONS");
        // Wrong @type -> None.
        assert!(parse_message_reactions(&json!({"@type":"messageText"})).is_none());
    }

    #[test]
    fn parses_chat_available_reactions_all_and_some() {
        let all = parse_chat_available_reactions(
            &json!({"@type":"chatAvailableReactionsAll","max_reaction_count":11}),
        )
        .unwrap();
        assert_eq!(
            all,
            ChatAvailableReactions::All {
                max_reaction_count: 11
            }
        );

        let some = parse_chat_available_reactions(&json!({
            "@type":"chatAvailableReactionsSome",
            "max_reaction_count": 11,
            "reactions":[{"@type":"reactionTypeEmoji","emoji":"🔥"},{"@type":"reactionTypeEmoji","emoji":"🎉"}]
        })).unwrap();
        match &some {
            ChatAvailableReactions::Some {
                reactions,
                max_reaction_count,
            } => {
                assert_eq!(reactions.len(), 2);
                assert_eq!(*max_reaction_count, 11);
            }
            _ => panic!("expected Some"),
        }
        assert!(parse_chat_available_reactions(&json!({"@type":"nope"})).is_none());
    }

    #[test]
    fn parses_available_reactions_message_level() {
        let v = json!({
            "@type":"availableReactions",
            "top_reactions":[{"@type":"availableReaction","type":{"@type":"reactionTypeEmoji","emoji":"🔥"},"needs_premium":false}],
            "recent_reactions":[],
            "popular_reactions":[],
            "allow_custom_emoji": true,
            "are_tags": false,
            "unavailability_reason": {"@type":"reactionUnavailabilityReasonAdmin"}
        });
        let r = parse_available_reactions(&v).unwrap();
        assert_eq!(r.top.len(), 1);
        assert_eq!(r.top[0].reaction, Reaction::Emoji("🔥".into()));
        assert!(r.allow_custom_emoji);
        assert_eq!(
            r.unavailability_reason.as_deref(),
            Some("reactionUnavailabilityReasonAdmin")
        );
    }

    #[test]
    fn picker_uses_exact_server_eligibility_and_never_guesses() {
        // Confirmed message-level data -> exactly the advertised reactions (no fallback).
        let server = parse_available_reactions(&json!({
            "@type":"availableReactions",
            "top_reactions":[{"@type":"availableReaction","type":{"@type":"reactionTypeEmoji","emoji":"🔥"},"needs_premium":false}],
            "recent_reactions":[],"popular_reactions":[],
            "allow_custom_emoji":false,"are_tags":false
        })).unwrap();
        let p = ReactionPicker::from_servers(Some(&server), None);
        assert_eq!(p.reactions, vec![Reaction::Emoji("🔥".into())]);

        // Confirmed but EMPTY message-level eligibility -> empty picker, no 36-emoji guess,
        // and the chat allowlist is NOT used to override message restrictions.
        let empty = parse_available_reactions(&json!({
            "@type":"availableReactions",
            "top_reactions":[],"recent_reactions":[],"popular_reactions":[],
            "allow_custom_emoji":false,"are_tags":false
        }))
        .unwrap();
        let chat_some = ChatAvailableReactions::Some {
            reactions: vec![Reaction::Emoji("👍".into())],
            max_reaction_count: 11,
        };
        let p2 = ReactionPicker::from_servers(Some(&empty), Some(&chat_some));
        assert!(p2.reactions.is_empty(), "message data wins even when empty");

        // Paid reactions are never offered.
        let with_paid = parse_available_reactions(&json!({
            "@type":"availableReactions",
            "top_reactions":[
                {"@type":"availableReaction","type":{"@type":"reactionTypePaid"},"needs_premium":false},
                {"@type":"availableReaction","type":{"@type":"reactionTypeEmoji","emoji":"🎉"},"needs_premium":false}
            ],
            "recent_reactions":[],"popular_reactions":[],
            "allow_custom_emoji":false,"are_tags":false
        })).unwrap();
        let p3 = ReactionPicker::from_servers(Some(&with_paid), None);
        assert_eq!(p3.reactions, vec![Reaction::Emoji("🎉".into())]);
    }

    #[test]
    fn picker_chat_fallback_only_from_explicit_concrete_allowlist() {
        // Unknown/failed message data: an explicit concrete chat allowlist is used as a
        // fallback and never overrides message restrictions (message is None here).
        let chat = ChatAvailableReactions::Some {
            reactions: vec![
                Reaction::Emoji("👍".into()),
                Reaction::Emoji("🔥".into()),
                Reaction::Paid,
            ],
            max_reaction_count: 11,
        };
        let p = ReactionPicker::from_servers(None, Some(&chat));
        assert_eq!(
            p.reactions,
            vec![Reaction::Emoji("👍".into()), Reaction::Emoji("🔥".into())],
            "concrete allowlist used, paid excluded"
        );

        // `chatAvailableReactionsAll` is NOT a concrete allowlist -> prefer no fallback.
        let all = ChatAvailableReactions::All {
            max_reaction_count: 11,
        };
        assert!(
            ReactionPicker::from_servers(None, Some(&all))
                .reactions
                .is_empty()
        );
        assert!(
            ReactionPicker::from_servers(None, None)
                .reactions
                .is_empty()
        );
    }

    #[test]
    fn request_builders_match_schema_and_clamp_pinned_limits() {
        // row_size is clamped to the pinned schema range 5-25.
        let a: Value = serde_json::from_str(&available_reactions_request("fz9", 5, 12, 8)).unwrap();
        assert_eq!(a["@type"], "getMessageAvailableReactions");
        assert_eq!(a["chat_id"], 5);
        assert_eq!(a["message_id"], 12);
        assert_eq!(a["row_size"], 8);

        let clamped_low: Value =
            serde_json::from_str(&available_reactions_request("fz9", 5, 12, 3)).unwrap();
        assert_eq!(clamped_low["row_size"], 5);
        let clamped_high: Value =
            serde_json::from_str(&available_reactions_request("fz9", 5, 12, 30)).unwrap();
        assert_eq!(clamped_high["row_size"], 25);

        let add: Value = serde_json::from_str(&add_reaction_request(
            "fz9",
            5,
            12,
            &Reaction::Emoji("👍".into()),
            true,
            false,
        ))
        .unwrap();
        assert_eq!(add["@type"], "addMessageReaction");
        assert_eq!(add["reaction_type"]["@type"], "reactionTypeEmoji");
        assert_eq!(add["reaction_type"]["emoji"], "👍");
        assert_eq!(add["is_big"], true);
        assert_eq!(add["update_recent_reactions"], false);

        let rm: Value = serde_json::from_str(&remove_reaction_request(
            "fz9",
            5,
            12,
            &Reaction::CustomEmoji(88),
        ))
        .unwrap();
        assert_eq!(rm["@type"], "removeMessageReaction");
        assert_eq!(rm["reaction_type"]["custom_emoji_id"], "88");
    }
}
