//! Pure builder for the "Message details" modal rows.
//!
//! The rows are assembled by [`message_details_rows`], a side-effect free function
//! that takes a [`DetailsNames`] facade for name resolution (so aliases and
//! privacy rules are applied by the caller before any value is returned) plus the
//! UTC offset and time-format. The modal never shows the message text.
use crate::telegram::message_prefs::TimeFormat;
use crate::telegram::model::{ForwardOriginKind, Message};

/// Name-resolution facade the details builder uses. Aliases / privacy are applied
/// by the implementing side (the session) before a value is returned, so the
/// builder stays pure and deterministic.
pub trait DetailsNames {
    /// The display name for a user id (alias/privacy applied).
    fn user_name(&self, user_id: i64) -> String;
    /// The display title for a chat id (privacy applied).
    fn chat_name(&self, chat_id: i64) -> String;
    /// The active `@username` for a user, if known.
    fn user_username(&self, user_id: i64) -> Option<String>;
    /// The bot display name (or `@username`) for a bot user, if known.
    fn bot_display(&self, user_id: i64) -> Option<String>;
    /// The sender display name the bubble shows for this message (alias/privacy
    /// applied), if any.
    fn sender_name(&self, m: &Message) -> Option<String>;
}

/// Assemble the `(label, value)` rows for the "Message details" modal. Rows are
/// added only when the corresponding data is present; there is never a row
/// containing the message text. Always ends with the message and chat ids.
#[must_use]
pub(crate) fn message_details_rows(
    m: &Message,
    names: &impl DetailsNames,
    utc_offset: i64,
    fmt: TimeFormat,
) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    if m.date > 0 {
        rows.push(("Sent".to_string(), full(m.date, utc_offset, fmt)));
    }
    if m.edit_date > 0 {
        rows.push(("Edited".to_string(), full(m.edit_date, utc_offset, fmt)));
    }
    if let Some(name) = names.sender_name(m)
        && !name.is_empty()
    {
        rows.push(("From".to_string(), name));
    }
    if !m.author_signature.is_empty() {
        rows.push(("Signature".to_string(), m.author_signature.clone()));
    }
    if m.via_bot_user_id != 0
        && let Some(bot) = names.bot_display(m.via_bot_user_id)
    {
        rows.push(("Via bot".to_string(), bot));
    }
    if let Some(origin) = &m.forward_origin {
        let from = match &origin.kind {
            ForwardOriginKind::User { user_id } => names.user_name(*user_id),
            ForwardOriginKind::HiddenUser { name } => name.clone(),
            ForwardOriginKind::Chat { chat_id, .. } => names.chat_name(*chat_id),
            ForwardOriginKind::Channel { chat_id, .. } => names.chat_name(*chat_id),
        };
        rows.push(("Forwarded from".to_string(), from));
        if origin.date > 0 {
            rows.push((
                "Original date".to_string(),
                full(origin.date, utc_offset, fmt),
            ));
        }
    }
    if let Some(v) = m.views {
        rows.push(("Views".to_string(), v.to_string()));
    }
    if let Some(f) = m.forwards {
        rows.push(("Forwards".to_string(), f.to_string()));
    }
    if let Some(r) = m.reply_count {
        rows.push(("Replies".to_string(), r.to_string()));
    }
    rows.push(("Message ID".to_string(), m.id.to_string()));
    rows.push(("Chat ID".to_string(), m.chat_id.to_string()));
    rows
}

fn full(unix: i64, utc_offset: i64, fmt: TimeFormat) -> String {
    crate::telegram::msg_time::full_datetime(unix, utc_offset, fmt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::message_prefs::TimeFormat;
    use crate::telegram::model::{
        ContentKind, ForwardOrigin, ForwardOriginKind, Message, UnreadReactionState,
    };

    /// A `DetailsNames` impl backed by fixed maps, so the builder can be tested
    /// without a session.
    struct FakeNames {
        users: std::collections::HashMap<i64, String>,
        chats: std::collections::HashMap<i64, String>,
        usernames: std::collections::HashMap<i64, String>,
        sender: Option<String>,
    }

    impl DetailsNames for FakeNames {
        fn user_name(&self, id: i64) -> String {
            self.users
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "User".to_string())
        }
        fn chat_name(&self, id: i64) -> String {
            self.chats
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "Chat".to_string())
        }
        fn user_username(&self, id: i64) -> Option<String> {
            self.usernames.get(&id).cloned()
        }
        fn bot_display(&self, id: i64) -> Option<String> {
            self.usernames
                .get(&id)
                .map(|u| format!("@{u}"))
                .or_else(|| self.users.get(&id).cloned())
        }
        fn sender_name(&self, _m: &Message) -> Option<String> {
            self.sender.clone()
        }
    }

    fn msg(id: i64, chat_id: i64) -> Message {
        Message {
            id,
            chat_id,
            is_outgoing: false,
            date: 100,
            text: String::new(),
            plain_text: true,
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
        }
    }

    fn labels(rows: &[(String, String)]) -> Vec<&str> {
        rows.iter().map(|(l, _)| l.as_str()).collect()
    }

    #[test]
    fn edited_message_adds_edited_row() {
        let mut m = msg(1, 5);
        m.edit_date = 200;
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: None,
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        assert!(labels(&rows).contains(&"Sent"));
        assert!(labels(&rows).contains(&"Edited"));
    }

    #[test]
    fn unedited_message_has_no_edited_row() {
        let m = msg(1, 5);
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: None,
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        assert!(!labels(&rows).contains(&"Edited"));
    }

    #[test]
    fn forwarded_from_hidden_user_uses_name() {
        let mut m = msg(1, 5);
        m.forward_origin = Some(ForwardOrigin {
            kind: ForwardOriginKind::HiddenUser {
                name: "Private".to_string(),
            },
            date: 300,
        });
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: None,
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        let idx = rows
            .iter()
            .position(|(l, _)| l == "Forwarded from")
            .unwrap();
        assert_eq!(rows[idx].1, "Private");
        assert!(labels(&rows).contains(&"Original date"));
    }

    #[test]
    fn views_absent_means_no_views_row() {
        let m = msg(1, 5);
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: None,
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        assert!(!labels(&rows).contains(&"Views"));
        assert!(!labels(&rows).contains(&"Forwards"));
        assert!(!labels(&rows).contains(&"Replies"));
    }

    #[test]
    fn alias_applied_to_from() {
        // The fake's `sender_name` returns the aliased name; the builder must use it.
        let m = msg(1, 5);
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: Some("Alias".to_string()),
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        let idx = rows.iter().position(|(l, _)| l == "From").unwrap();
        assert_eq!(rows[idx].1, "Alias");
    }

    #[test]
    fn no_text_row_ever() {
        let m = msg(1, 5);
        let names = FakeNames {
            users: Default::default(),
            chats: Default::default(),
            usernames: Default::default(),
            sender: None,
        };
        let rows = message_details_rows(&m, &names, 0, TimeFormat::H24);
        assert!(!labels(&rows).contains(&"Text"));
        assert!(!rows.iter().any(|(_, v)| v.is_empty()));
        // Message ID and Chat ID always present.
        assert!(labels(&rows).contains(&"Message ID"));
        assert!(labels(&rows).contains(&"Chat ID"));
    }
}
