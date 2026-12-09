//! Parse the allowlisted TDLib JSON messages into typed events.
//!
//! TDLib serializes int64 fields as JSON strings and int32/int53 fields as JSON
//! numbers. All integer extraction here accepts either representation, so the app
//! does not depend on TDLib's choice for a given field.
use crate::telegram::account_catalog::{parse_account_id, reply_extra};
use crate::telegram::actions::is_action_extra;
use crate::telegram::chat_folders::{
    ChatListId, LOAD_CHATS_PREFIX, parse_chat_position, parse_update_chat_folders,
};
use crate::telegram::chat_members_panel::is_bulk_member_extra;
use crate::telegram::chat_mute::ChatNotificationSettings;
use crate::telegram::compose_media::is_compose_media_extra;
use crate::telegram::document;
use crate::telegram::document_transfer::is_document_transfer_extra;
use crate::telegram::downloads::is_downloads_extra;
use crate::telegram::drawer_source::is_drawer_source_extra;
use crate::telegram::favorites::is_favorites_extra;
use crate::telegram::favorites_write::is_favorites_write_extra;
use crate::telegram::filing::is_filing_extra;
use crate::telegram::forward::is_forward_extra;
use crate::telegram::installed_packs::is_installed_packs_extra;
use crate::telegram::join_requests::is_join_requests_extra;
use crate::telegram::link_media;
use crate::telegram::media;
use crate::telegram::model::{
    AuthState, ChatInfo, ChatKind, ChatPermissions, ChatUpdate, ChatVideoChat, ConnectionState,
    ContentKind, EmojiSpan, ForwardOrigin, ForwardOriginKind, GroupCallInfo,
    GroupCallParticipantUpdate, GroupCallVideoInfo, Message, NotificationBody,
    NotificationGroupKind, NotificationItem, ParticipantSender, RasterPreviewRef, ReplyRef,
    ReplyResult, TgEvent, TimelineMedia, UserInfo, UserKind, unread_reaction_state_from,
};
use crate::telegram::moderation::is_moderation_extra;
use crate::telegram::network_stats::is_network_stats_extra;
use crate::telegram::ntgcalls::VideoSourceGroup;
use crate::telegram::pack_transfer::is_pack_transfer_extra;
use crate::telegram::packs_write::is_packs_write_extra;
use crate::telegram::pins::is_pins_extra;
use crate::telegram::playback_source;
use crate::telegram::polls;
use crate::telegram::preview;
use crate::telegram::raster;
use crate::telegram::reactions;
use crate::telegram::resend::is_resend_extra;
use crate::telegram::rich;
use crate::telegram::rich_text::parse_formatted_text;
use crate::telegram::search::{is_search_extra, parse_search_reply};
use crate::telegram::stories;
use crate::telegram::transcribe::{decode_speech_extra, is_speech_extra};
use crate::telegram::transfers::is_transfer_extra;
use crate::telegram::translate::{
    decode_draft_translate_extra, decode_text_translate_extra, decode_translate_extra,
    is_draft_translate_extra, is_text_translate_extra, is_translate_extra,
};
use serde_json::Value;

/// Whether `extra` is one of this lane's own `fzu`-prefixed unread-mention/reaction
/// jump correlation tags. The exact shape `unread_jump_extra` produces is `fzu`
/// followed by one or more ASCII digits and nothing else, so it can never be claimed
/// by the `fzup` transfer lane (whose tags carry a non-digit suffix after `fzu`).
pub(crate) fn is_unread_jump_extra(extra: &str) -> bool {
    extra
        .strip_prefix("fzu")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Parse one raw JSON string (update or reply) into an event. Returns `None` for
/// messages the app does not consume.
pub fn parse_update(raw: &str) -> Option<TgEvent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let kind = v.get("@type")?.as_str()?;
    // Correlated `getMessage` / `getMessageProperties` replies (and their errors)
    // carry a `fzg`-prefixed `@extra`; these need the raw object for the filing
    // coordinator, so route them before the typed dispatch. Raw JSON is retained
    // only for these tagged replies.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_filing_extra)
    {
        return Some(TgEvent::Filing(raw.to_string()));
    }
    // `fzr`-prefixed replies belong to the resend coordinator, which likewise needs
    // the raw `message` / `messageProperties` object to re-parse and re-verify.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_resend_extra)
    {
        return Some(TgEvent::Resend(raw.to_string()));
    }
    // `fzf`-prefixed replies belong to the account-saved favorites coordinator; they
    // carry a raw `animations` / `stickers` / `error` object that must be re-parsed.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_favorites_extra)
    {
        return Some(TgEvent::Favorites(raw.to_string()));
    }
    // `fzw`-prefixed replies belong to the favorites-write coordinator (`ok` / `error`
    // for `addFavoriteSticker` / `removeFavoriteSticker` / `addSavedAnimation` /
    // `removeSavedAnimation`). Raw JSON is retained so the coordinator can
    // exact-correlate by `@extra` and revalidate the mutation outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_favorites_write_extra)
    {
        return Some(TgEvent::FavoritesWrite(raw.to_string()));
    }
    // `fzq`-prefixed replies are in-chat message search results (`foundChatMessages`
    // or a correlated `error`); parse them into a typed search reply.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_search_extra)
    {
        return parse_search_reply(&v).map(TgEvent::Search);
    }
    // `fzu`-prefixed replies belong to the unread-mention/reaction jump lane
    // (`searchChatMessages` with an unread filter). A `foundChatMessages` reply is
    // parsed into typed messages so the session can jump to the oldest unread one;
    // an `error` (or an unrecognized type) is dropped by the session. No raw JSON is
    // retained because only the message ids matter.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_unread_jump_extra)
    {
        let extra = v.get("@extra")?.as_str()?.to_string();
        let result = match kind {
            "foundChatMessages" => v
                .get("messages")
                .and_then(extract_messages)
                .map_or(ReplyResult::Empty, ReplyResult::History),
            "error" => ReplyResult::Error {
                code: i64_at(&v, "code").unwrap_or(-1),
                message: str_at(&v, "message").unwrap_or("").to_string(),
            },
            _ => ReplyResult::Empty,
        };
        return Some(TgEvent::Reply { extra, result });
    }
    // `fztr`-prefixed replies belong to the translation lane (`translateMessageText`):
    // a `formattedText`, or an `error`. The request's chat/message/language are decoded
    // from the `@extra` itself, so the typed event is built here without any session-side
    // correlation state (the pending map in the session only bounds in-flight requests).
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_translate_extra)
    {
        let extra = v.get("@extra")?.as_str()?.to_string();
        let (chat_id, message_id, lang, seq) = decode_translate_extra(&extra)?;
        let result = if kind == "formattedText" {
            match parse_formatted_text(&v) {
                Some(ft) => Ok(ft),
                None => Err("Translated text unavailable.".to_string()),
            }
        } else if kind == "error" {
            Err(str_at(&v, "message").unwrap_or("").to_string())
        } else {
            return None;
        };
        return Some(TgEvent::MessageTranslated {
            chat_id,
            message_id,
            lang,
            seq,
            result,
        });
    }
    // `fztx`-prefixed replies belong to the select-text translate lane (`translateText`):
    // a `formattedText`, or an `error`. Only the request `seq` travels in the `@extra`;
    // the translated substring was part of the request payload. Entities are ignored: the
    // plain text is extracted, or the error message on failure.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_text_translate_extra)
    {
        let extra = v.get("@extra")?.as_str()?.to_string();
        let seq = decode_text_translate_extra(&extra)?;
        let result = if kind == "formattedText" {
            match v.get("text").and_then(Value::as_str) {
                Some(txt) => Ok(txt.to_string()),
                None => Err("Translated text unavailable.".to_string()),
            }
        } else if kind == "error" {
            Err(str_at(&v, "message").unwrap_or("").to_string())
        } else {
            return None;
        };
        return Some(TgEvent::TextTranslated { seq, result });
    }
    // `fztd`-prefixed replies belong to the composer-draft translate lane (`translateText`):
    // a `formattedText`, or an `error`. Only the request `seq` travels in the `@extra`;
    // the translated draft was part of the request payload. Entities are ignored: the
    // plain text is extracted, or the error message on failure.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_draft_translate_extra)
    {
        let extra = v.get("@extra")?.as_str()?.to_string();
        let seq = decode_draft_translate_extra(&extra)?;
        let result = if kind == "formattedText" {
            match v.get("text").and_then(Value::as_str) {
                Some(txt) => Ok(txt.to_string()),
                None => Err("Translated text unavailable.".to_string()),
            }
        } else if kind == "error" {
            Err(str_at(&v, "message").unwrap_or("").to_string())
        } else {
            return None;
        };
        return Some(TgEvent::DraftTranslated { seq, result });
    }
    // `fzsr`-prefixed replies belong to the speech-recognition lane (`recognizeSpeech`).
    // A `recognizeSpeech` reply is `ok` (which changes nothing: the recognition result
    // arrives through `updateMessageContent`) or an `error` (routed as a typed failure).
    // The request `(chat_id, message_id, seq)` is decoded from the `@extra`; the session
    // accepts the failure only when `seq` matches the in-flight request and marks the
    // message locally failed.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_speech_extra)
    {
        let extra = v.get("@extra")?.as_str()?.to_string();
        let (chat_id, message_id, seq) = decode_speech_extra(&extra)?;
        if kind == "error" {
            return Some(TgEvent::SpeechRequestFailed {
                chat_id,
                message_id,
                seq,
            });
        }
        // An `ok` (or an unexpected known reply) is a benign no-op; still return a `Reply`
        // so the session's generic reply path can safely ignore it.
        return Some(TgEvent::Reply {
            extra,
            result: ReplyResult::Empty,
        });
    }
    // `fza`-prefixed replies belong to the message-action coordinator (reply/edit/delete).
    // They carry a `messageProperties` permission reply, or the `message`/`ok`/`error`
    // reply to an `editMessageText` / `deleteMessages` dispatch; raw JSON is retained.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_action_extra)
    {
        return Some(TgEvent::Actions(raw.to_string()));
    }
    // `fzdt`-prefixed replies belong to the explicit document-download coordinator
    // (getMessage / getMessageProperties / error). Raw JSON is retained so the
    // coordinator can revalidate identity and exact can_be_saved.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_document_transfer_extra)
    {
        return Some(TgEvent::Transfer(raw.to_string()));
    }
    // `fzpin`-prefixed replies belong to the pinned-message coordinator (getChatPinnedMessage /
    // getMessageProperties / pin/unpin replies). Raw JSON is retained for revalidation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_pins_extra)
    {
        return Some(TgEvent::Pins(raw.to_string()));
    }
    // `fzds`-prefixed replies belong to the local drawer-source coordinator
    // (getMessage / getMessageProperties / error). Raw JSON is retained so the
    // coordinator can exact-correlate the live source and revalidate it.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_drawer_source_extra)
    {
        return Some(TgEvent::DrawerSource(raw.to_string()));
    }
    // `fzip`-prefixed replies belong to the installed sticker-pack coordinator
    // (getInstalledStickerSets / getStickerSet / error). Raw JSON is retained so the
    // coordinator can exact-correlate the set-list/detail and revalidate it.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_installed_packs_extra)
    {
        return Some(TgEvent::InstalledPacks(raw.to_string()));
    }
    // `fzx`-prefixed replies belong to the packs-write coordinator (`ok` / `error` for
    // `changeStickerSet` / `reorderInstalledStickerSets`, or a `stickerSets` /
    // `stickerSet` payload for the archived list / pack preview). Raw JSON is retained
    // so the coordinator can exact-correlate and revalidate the mutation outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_packs_write_extra)
    {
        return Some(TgEvent::PacksWrite(raw.to_string()));
    }
    // `fzpk`-prefixed replies belong to the pack-transfer lane
    // (`getInstalledStickerSets` / `getArchivedStickerSets` / `searchStickerSet` /
    // `changeStickerSet` / `error`). Raw JSON is retained so the coordinator can
    // exact-correlate the collection, resolution and apply replies by `@extra`.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_pack_transfer_extra)
    {
        return Some(TgEvent::PackTransfer(raw.to_string()));
    }
    // `fzra`-prefixed replies belong to the reaction requests (`availableReactions` / `ok` /
    // `error`). Raw JSON is retained so the session can re-parse with the exact reaction parser.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(reactions::is_reactions_extra)
    {
        return Some(TgEvent::Reactions(raw.to_string()));
    }
    // `fzpo`-prefixed replies belong to the poll requests (`ok` / `pollVoters` / `error`). Raw
    // JSON is retained so the session can re-parse and correlate.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(polls::is_polls_extra)
    {
        return Some(TgEvent::Polls(raw.to_string()));
    }
    // `fzce`-prefixed replies belong to custom-emoji metadata requests
    // (`getCustomEmojiStickers` -> `stickers`, or an `error`). Raw JSON is retained so the
    // session can exact-correlate by `@extra` and decode the sticker metadata.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::custom_emoji::is_custom_emoji_extra)
    {
        return Some(TgEvent::CustomEmoji(raw.to_string()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::contact_profile::owns)
    {
        return Some(TgEvent::ContactProfile(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::profile_edit::owns_extra)
    {
        return Some(TgEvent::ProfileEdit(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::chat_discovery::is_chat_discovery_extra)
    {
        return super::chat_discovery::parse_chats_reply(&v).map(TgEvent::ChatDiscovery);
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::archive::is_archive_extra)
    {
        return Some(TgEvent::Archive(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::chat_mute::is_chat_mute_extra)
    {
        return Some(TgEvent::ChatMute(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::participation::is_membership_extra)
    {
        return Some(TgEvent::Membership(raw.to_owned()));
    }
    if matches!(
        kind,
        "updateNewChatJoinRequest" | "updateChatPendingJoinRequests"
    ) || (!kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::chat_invites::is_invites_extra))
    {
        return Some(TgEvent::Invites(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::invite_link_admin::is_link_admin_extra)
    {
        return Some(TgEvent::InviteLinkAdmin(raw.to_owned()));
    }
    if kind == "updateChatIsMarkedAsUnread"
        || (!kind.starts_with("update")
            && v["@extra"]
                .as_str()
                .is_some_and(super::chat_flags::is_flags_extra))
    {
        return Some(TgEvent::ChatFlags(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && v["@extra"].as_str().is_some_and(|extra| {
            extra
                .strip_prefix(super::scheduled_queue::TOKEN_PREFIX)
                .is_some_and(|id| !id.is_empty() && u64::from_str_radix(id, 16).is_ok())
        })
    {
        return Some(TgEvent::ScheduledQueue(raw.to_owned()));
    }
    if !kind.starts_with("update")
        && let Some(extra) = v["@extra"].as_str().filter(|extra| {
            extra.strip_prefix("fzsm:fz:").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
    {
        return Some(TgEvent::SavedMessagesReply {
            extra: extra.to_owned(),
            chat: (kind == "chat").then(|| chat_from(&v)).flatten(),
        });
    }
    // The direct Saved-Messages forward/reminder lane resolves the Saved chat via
    // `createPrivateChat`; its reply carries a `fzfs:fz:`-prefixed `@extra` (hex suffix,
    // matching the `fzsm:fz:` Saved-Messages lane shape), so a foreign `@extra` that merely
    // starts with `fzfs` is not mis-claimed.
    if !kind.starts_with("update")
        && v["@extra"].as_str().is_some_and(|extra| {
            extra
                .strip_prefix("fzfs:fz:")
                .is_some_and(|suffix| !suffix.is_empty() && u64::from_str_radix(suffix, 16).is_ok())
        })
    {
        let extra = v["@extra"].as_str().unwrap_or("").to_string();
        return Some(TgEvent::SavedChatReply {
            extra,
            chat: (kind == "chat").then(|| chat_from(&v)).flatten(),
        });
    }
    // `fzfw`-prefixed replies belong to the forward coordinator (`getMessageProperties` /
    // `forwardMessages` / `error`). Raw JSON is retained so the coordinator can exact-correlate
    // and revalidate the source permission and the dispatch outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_forward_extra)
    {
        return Some(TgEvent::Forward(raw.to_string()));
    }
    // `fzsp`-prefixed replies belong to the sponsored-message controller
    // (`getChatSponsoredMessages` / `clickChatSponsoredMessage` /
    // `reportChatSponsoredMessage` results). Raw JSON is retained so the controller
    // can exact-correlate and fully decode them. The suffix must be non-empty hex
    // (the controller's token counter), exactly like the scheduled / forum lanes, so
    // a foreign `@extra` that merely starts with `fzsp` is not mis-claimed.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(|extra| {
                extra
                    .strip_prefix(crate::telegram::sponsored_controller::TOKEN_PREFIX)
                    .is_some_and(|id| !id.is_empty() && u64::from_str_radix(id, 16).is_ok())
            })
    {
        return Some(TgEvent::Sponsored(raw.to_string()));
    }
    // `fzft`-prefixed replies belong to the forum-topics coordinator
    // (`getForumTopics` / `getForumTopicHistory` / `sendMessage` results). Raw JSON
    // is retained so the coordinator can exact-correlate and fully decode them.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(|extra| {
                extra
                    .strip_prefix(super::forum_topics::TOKEN_PREFIX)
                    .is_some_and(|id| !id.is_empty() && u64::from_str_radix(id, 16).is_ok())
            })
    {
        return Some(TgEvent::ForumTopics(raw.to_string()));
    }
    // `fzib`-prefixed replies belong to the inline-bot coordinator
    // (`searchPublicChat` / `getUser` / `getInlineQueryResults`). Raw JSON is
    // retained so the coordinator can exact-correlate and decode the chat, user and
    // results. The final `sendInlineQueryResultMessage` reply uses an ordinary
    // outbox `@extra`, so it is acked by the normal send pipeline instead.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::inline_bots::is_inline_bot_extra)
    {
        return Some(TgEvent::InlineBots(raw.to_string()));
    }
    if !kind.starts_with("update")
        && v["@extra"]
            .as_str()
            .is_some_and(super::forum_admin::is_forum_admin_extra)
    {
        return Some(TgEvent::ForumAdmin(raw.to_owned()));
    }
    // `fzkb`-prefixed replies belong to the bot-keyboard lane
    // (`getCallbackQueryAnswer` results / a correlated `error`). Raw JSON is
    // retained so the keyboard controller can exact-correlate by `@extra` and
    // revalidate the answer/error.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::bot_keyboard::is_keyboard_extra)
    {
        return Some(TgEvent::BotKeyboardReply(raw.to_string()));
    }
    // `fzme`-prefixed replies belong to the members roster/admin lane
    // (`getBasicGroupFullInfo` / `getSupergroupMembers` / `getChatAdministrators`
    // / `setChatMemberStatus` / `getChatMember` results, or a correlated `error`).
    // Raw JSON is retained so the members host can exact-correlate by `@extra` and
    // revalidate the roster, admins and the mutation outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::chat_members::is_chat_members_extra)
    {
        return Some(TgEvent::Members(raw.to_string()));
    }
    // `fzns`-prefixed replies belong to the network-stats controller (getNetworkStatistics
    // results and reset acknowledgements). Raw JSON is retained for exact correlation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_network_stats_extra)
    {
        return Some(TgEvent::NetworkStats(raw.to_string()));
    }
    // `fzno`-prefixed replies belong to the notification-scope settings lane
    // (`getScopeNotificationSettings` -> `scopeNotificationSettings`, or an `ok`/`error`
    // for `setScopeNotificationSettings` / `resetAllNotificationSettings`). Raw JSON is
    // retained so the session can exact-correlate by `@extra` and only store a genuine
    // `scopeNotificationSettings` object; an `ok`/`error` is dropped silently.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::notify_scope::is_scope_settings_extra)
    {
        return Some(TgEvent::ScopeReply(raw.to_string()));
    }
    // `fzne`-prefixed replies belong to the notification exceptions lane
    // (`getChatNotificationSettingsExceptions` -> `chats`, or a correlated `error`).
    // Raw JSON is retained so the session can exact-correlate by `@extra` and only
    // store a genuine `chats` list; an `error` is surfaced as an exceptions-load failure.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::notify_scope::is_exception_extra)
    {
        return Some(TgEvent::ExceptionsReply(raw.to_string()));
    }
    // `fzmo`-prefixed replies belong to the moderation coordinator (multi-select bulk
    // delete/forward, sender cleanup, restrict presets, slow mode). Raw JSON is retained.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_moderation_extra)
    {
        return Some(TgEvent::Moderation(raw.to_string()));
    }
    // `fzjr`-prefixed replies belong to the join-request manager (approve/decline / all).
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_join_requests_extra)
    {
        return Some(TgEvent::JoinRequests(raw.to_string()));
    }
    // `fzmb`-prefixed replies belong to the bulk-member coordinator (bulk restrict/mute).
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_bulk_member_extra)
    {
        return Some(TgEvent::BulkMembers(raw.to_string()));
    }
    // `fzbm`-prefixed replies belong to the bot-menu lane (`getUserFullInfo`
    // `userFullInfo` / a `getWebAppUrl` `webAppUrl` / a correlated `error`). Raw JSON is
    // retained so the controller can exact-correlate by `@extra` and revalidate.
    // `updateUserFullInfo` is an unsolicited push of the same shape and is routed here
    // too (never to an ordinary user-info lane), so the menu stays current.
    if kind == "updateUserFullInfo"
        || (!kind.starts_with("update")
            && v.get("@extra")
                .and_then(Value::as_str)
                .is_some_and(super::bot_menu::is_bot_menu_extra))
    {
        return Some(TgEvent::BotMenu(raw.to_string()));
    }
    // `fzbr`-prefixed replies belong to the two-way bridge lane (`customRequestResult`,
    // an `ok`/`error`, or a `sendWebAppData`/`canBotSendMessages`/`allowBotToSendMessages`
    // result). Raw JSON is retained for exact correlation and revalidation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::mini_app_bridge::is_bridge_extra)
    {
        return Some(TgEvent::Bridge(raw.to_string()));
    }
    // `fzcm`-prefixed replies belong to the composer-media controller (`sendMessage` /
    // `sendMessageAlbum` results). Raw JSON is retained so the controller can
    // exact-correlate the dispatch outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_compose_media_extra)
    {
        return Some(TgEvent::ComposeMedia(raw.to_string()));
    }
    // `fzup`-prefixed replies belong to the upload-transfer controller (`deleteMessages`
    // cancellations). Raw JSON is retained for exact correlation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_transfer_extra)
    {
        return Some(TgEvent::Transfers(raw.to_string()));
    }
    // `fzdl`-prefixed replies belong to the download-manager controller
    // (`foundFileDownloads` search results). Raw JSON is retained for exact correlation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(is_downloads_extra)
    {
        return Some(TgEvent::Downloads(raw.to_string()));
    }
    // `fzyt`-prefixed replies belong to the YouTube player lane. Raw JSON is retained.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(|extra| extra.starts_with("fzyt"))
    {
        return Some(TgEvent::YouTube(raw.to_string()));
    }
    // `fzma`-prefixed replies belong to the guarded Mini App lane (`openWebApp`
    // `webAppInfo` / a correlated `error`, or `closeWebApp` `ok`). Raw JSON is
    // retained so the controller can exact-correlate by `@extra` and revalidate the
    // launch (and decode a stale successful open so it cannot leak).
    if kind == "updateWebAppMessageSent"
        || (!kind.starts_with("update")
            && v.get("@extra")
                .and_then(Value::as_str)
                .is_some_and(super::mini_apps::is_mini_app_extra))
    {
        return Some(TgEvent::MiniApps(raw.to_string()));
    }
    // `fzau`-prefixed replies belong to the sign-in flow (`setAuthenticationPhoneNumber` /
    // `checkAuthenticationCode` / `resendAuthenticationCode` / `setAuthenticationEmailAddress`
    // / `checkAuthenticationEmailCode` / `checkAuthenticationPassword` / `register` /
    // `logOut` results, or a correlated `error`). Raw JSON is retained so the auth-flow
    // coordinator can exact-correlate by `@extra` and revalidate the outcome.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::auth_flow::is_auth_flow_extra)
    {
        return Some(TgEvent::AuthReply(raw.to_string()));
    }
    // `fzpx`-prefixed replies belong to the proxy controller (`getProxies` /
    // `addProxy` / `editProxy` / `enableProxy` / `disableProxy` / `removeProxy` /
    // `pingProxy` / `getInternalLinkType` results, or a correlated `error`). Raw JSON
    // is retained so the controller can exact-correlate by `@extra`.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::proxy::is_proxy_extra)
    {
        return Some(TgEvent::ProxyReply(raw.to_string()));
    }
    // `fzas`-prefixed replies belong to the active-sessions controller (`getActiveSessions`
    // / `terminateSession` / `terminateAllSessions` / `setActiveSession` / `setInactiveSessionTtl`
    // results, or a correlated `error`). Raw JSON is retained for exact correlation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::active_sessions::is_active_sessions_extra)
    {
        return Some(TgEvent::ActiveSessionsReply(raw.to_string()));
    }
    // `fzsc`-prefixed replies belong to the secret-chat controller (`createNewSecretChat` /
    // `createSecretChat` / `getSecretChat` / `setChatMessageAutoDeleteTime` /
    // `closeSecretChat` / `deleteChat` results, or a correlated `error`). Raw JSON is
    // retained for exact correlation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::secret_chats::is_secret_chats_extra)
    {
        return Some(TgEvent::SecretChatReply(raw.to_string()));
    }
    // `fzhs`-prefixed replies belong to the global-search coordinator (`searchMessages`
    // → `foundMessages` / a correlated `error`). Raw JSON is retained so the coordinator
    // can exact-correlate by `@extra`.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::global_search::is_global_search_extra)
    {
        return Some(TgEvent::GlobalSearch(raw.to_string()));
    }
    // `fzhm`-prefixed replies belong to the shared-media coordinator (`searchChatMessages`
    // → `foundChatMessages`, or `chatMessageCounts` / a correlated `error`). Raw JSON is
    // retained so the coordinator can exact-correlate by `@extra`.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::shared_media::is_shared_media_extra)
    {
        return Some(TgEvent::SharedMedia(raw.to_string()));
    }
    // `fzmt`-prefixed replies belong to the shared-media **export** collection lane
    // (`searchChatMessages` → `foundChatMessages`, or a correlated `error`) for the "Export this
    // tab to folder..." flow. They are routed into the same `SharedMedia` event as the panel, which
    // drops them (correct token mismatch) while the session's export collection handler consumes
    // them by exact token.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::shared_media::is_export_collect_extra)
    {
        return Some(TgEvent::SharedMedia(raw.to_string()));
    }
    // `fzfe`-prefixed replies belong to the chat-folder editor coordinator
    // (`chatFolder` / `chatFolderInfo` / `ok` / `error` for load/create/edit/delete). Raw
    // JSON is retained for exact correlation and revalidation.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::folder_edit::is_folder_edit_extra)
    {
        return Some(TgEvent::FolderEdit(raw.to_string()));
    }
    // `fzys`-prefixed replies belong to the story lane (`loadActiveStories` `ok`/`error`,
    // `openStory` / `closeStory` / `setStoryReaction` `ok`/`error`, or a `getStory`
    // `story` payload). Raw JSON is retained so the session can exact-correlate by
    // `@extra`. The suffix must be non-empty hex (the session's token counter), exactly
    // like the sponsored/forum lanes, so a foreign `@extra` that merely starts with
    // `fzys` is not mis-claimed.
    if !kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(|extra| {
                extra
                    .strip_prefix(stories::STORIES_EXTRA_PREFIX)
                    .is_some_and(|id| !id.is_empty() && u64::from_str_radix(id, 16).is_ok())
            })
    {
        return Some(TgEvent::Stories(raw.to_string()));
    }
    match kind {
        "updateAuthorizationState" => {
            let state = v.get("authorization_state")?;
            Some(TgEvent::Auth(auth_from(state), state.clone()))
        }
        // A `supergroupFullInfo` reply (no `@extra`) is routed so the session can capture
        // the authoritative `slow_mode_delay` for the moderation slow-mode picker.
        "supergroupFullInfo" => Some(TgEvent::SupergroupFullInfo {
            supergroup_id: i64_at(&v, "supergroup_id")?,
            slow_mode_delay: i32_at(&v, "slow_mode_delay").unwrap_or(0),
        }),
        "updateSecretChat" => Some(TgEvent::SecretChat(v.clone())),
        // A supergroup's active public @username decides the tdesktop public/private chat type
        // for the chat-history export. Fails closed: a missing or empty `active_usernames`
        // records the supergroup as private; only a non-empty list marks it public.
        "updateSupergroup" => {
            let sg = v.get("supergroup")?;
            let supergroup_id = i64_at(sg, "id")?;
            let is_public = sg
                .get("usernames")
                .and_then(|n| n.get("active_usernames"))
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            Some(TgEvent::Supergroup {
                supergroup_id,
                is_public,
            })
        }
        "updateConnectionState" => {
            let state = v.get("state")?;
            Some(TgEvent::Connection(conn_from(state)))
        }
        "updateNewMessage" => {
            let message = v.get("message")?;
            let parsed = message_from(message)?;
            // A scheduled message is handled by `updateMessageSendSucceeded`; it must not
            // enter the timeline yet and needs no early tracking.
            if message
                .get("scheduling_state")
                .is_some_and(|s| !s.is_null())
            {
                return None;
            }
            // A still-pending outgoing send carries a `sending_state`; bind media upload
            // tracking early by the temporary id (never inserted into the timeline).
            if message.get("sending_state").is_some_and(|s| !s.is_null()) {
                return Some(TgEvent::OutgoingMessage(parsed));
            }
            // A message carrying an inline keyboard must also be observed by
            // the bot-keyboard lane (per-message buttons); everything else is
            // an ordinary timeline message.
            let inline = message
                .get("reply_markup")
                .filter(|m| m["@type"] == "replyMarkupInlineKeyboard");
            match inline {
                Some(rm) => Some(TgEvent::MessageMarkup {
                    message: Box::new(parsed),
                    reply_markup: Box::new(rm.clone()),
                }),
                None => Some(TgEvent::NewMessage(parsed)),
            }
        }
        // A TDLib notification group: the authoritative source the notification
        // service drives toasts/sounds/badges from. Fails closed: a missing
        // required field (group id, chat id, added list) drops the update, and a
        // malformed notification inside the group drops the whole group.
        "updateNotificationGroup" => {
            let group_id = i32_at(&v, "notification_group_id")?;
            let kind = v
                .get("type")
                .map(notification_group_kind)
                .unwrap_or(NotificationGroupKind::Other);
            let chat_id = i64_at(&v, "chat_id")?;
            let settings_chat_id = i64_at(&v, "notification_settings_chat_id").unwrap_or(0);
            let sound_id = i64_at(&v, "notification_sound_id").unwrap_or(0);
            let total_count = i32_at(&v, "total_count").unwrap_or(0);
            let mut added = Vec::new();
            for item in v.get("added_notifications")?.as_array()? {
                added.push(notification_item_from(item)?);
            }
            let removed = v
                .get("removed_notification_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| val_i64(x).map(|n| n as i32))
                        .collect()
                })
                .unwrap_or_default();
            Some(TgEvent::NotificationGroup {
                group_id,
                kind,
                chat_id,
                settings_chat_id,
                sound_id,
                total_count,
                added,
                removed,
            })
        }
        // TDLib's authoritative active-group list. Used by the notification
        // service to coordinate group state, not to raise toasts itself.
        "updateActiveNotifications" => {
            let mut groups = Vec::new();
            for g in v.get("notification_groups")?.as_array()? {
                let group_id = i32_at(g, "id")?;
                let chat_id = i64_at(g, "chat_id")?;
                let mut ids = Vec::new();
                for n in g.get("notifications")?.as_array()? {
                    ids.push(i32_at(n, "id")?);
                }
                groups.push((group_id, chat_id, ids));
            }
            Some(TgEvent::ActiveNotifications { groups })
        }
        // A single-chat notification change (`updateNotification`) carries nothing
        // more than a group update will; ignore it (drop rather than model).
        "updateNotification" => None,
        "updateMessageSendSucceeded" => {
            let raw_message = v.get("message")?;
            if raw_message
                .get("scheduling_state")
                .is_some_and(|s| !s.is_null())
            {
                return Some(TgEvent::ScheduledMessageSucceeded {
                    chat_id: i64_at(raw_message, "chat_id")?,
                    old_message_id: i64_at(&v, "old_message_id")?,
                });
            }
            let message = message_from(raw_message)?;
            let old_message_id = i64_at(&v, "old_message_id").unwrap_or(0);
            // The success update carries the permanent message; `old_message_id`
            // is the temporary id we must replace.
            Some(TgEvent::MessageSucceeded {
                message,
                old_message_id,
            })
        }
        "updateMessageSendFailed" => {
            let message = v.get("message")?;
            let chat_id = i64_at(message, "chat_id")?;
            let old_message_id = i64_at(&v, "old_message_id").unwrap_or(0);
            // The cause is a nested `error` object, not a flat field.
            let error = v
                .get("error")
                .and_then(|e| str_at(e, "message"))
                .unwrap_or("send failed")
                .to_string();
            Some(TgEvent::MessageFailed {
                chat_id,
                old_message_id,
                error,
            })
        }
        "updateMessageContent" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let message_id = i64_at(&v, "message_id")?;
            let new_content = v.get("new_content")?;
            let (text, content_kind) = content_text(new_content);
            // Calls and stories need message-level state to be shaped into a readable
            // label; `updateMessageContent` does not carry `is_outgoing`, so fall back to
            // `false` (the store defaults to the same for inserted rows).
            let text = content_friendly_label(new_content, false).unwrap_or(text);
            // Re-validate the new content against a synthetic message: attach media only
            // if it parses cleanly, otherwise clear it (fail closed on edit).
            let media = {
                let synthetic = serde_json::json!({
                    "@type": "message",
                    "id": message_id,
                    "chat_id": chat_id,
                    "content": new_content,
                });
                timeline_media(&synthetic)
            };
            // Re-derive inline custom-emoji spans against the edited text. The stored
            // `Message.custom_emoji` byte offsets are stale once the text changes, so they
            // must never survive across an edit.
            let custom_emoji = custom_emoji_spans(new_content, &text);
            // Re-derive rich-text entities against the edited text. Like custom-emoji spans,
            // the stored `Message.entities` UTF-16 offsets are stale once the text changes,
            // so they must never survive across an edit.
            let entities = formatted_entities(Some(new_content), &text);
            // A recognition-progress/final update carries a `speech_recognition_result`
            // (and nothing else changes), so the type is re-attached here for the session
            // to detect a speech-only edit.
            let speech = crate::telegram::transcribe::parse_speech_result(new_content);
            Some(TgEvent::ContentUpdated {
                chat_id,
                message_id,
                text,
                content_kind,
                plain_text: is_plain_text(new_content),
                media,
                poll: polls::parse_message_poll(new_content),
                custom_emoji,
                entities,
                speech,
            })
        }
        "updateDeleteMessages" => Some(TgEvent::DeleteMessages {
            chat_id: i64_at(&v, "chat_id")?,
            message_ids: extract_ids(&v["message_ids"]),
        }),
        "updateMessageInteractionInfo" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let message_id = i64_at(&v, "message_id")?;
            let reactions = v
                .pointer("/interaction_info/reactions")
                .and_then(reactions::parse_message_reactions);
            let (views, forwards, reply_count) = interaction_counts(&v);
            Some(TgEvent::ReactionsUpdated {
                chat_id,
                message_id,
                reactions,
                views,
                forwards,
                reply_count,
            })
        }
        // User sessions primarily get polls through `updateMessageContent`.
        "updatePoll" => Some(TgEvent::PollUpdated(polls::Poll::parse(v.get("poll")?)?)),
        "updateChatReadInbox" => Some(TgEvent::ChatReadInbox {
            chat_id: i64_at(&v, "chat_id")?,
            last_read_inbox_message_id: i64_at(&v, "last_read_inbox_message_id")?,
            unread_count: i64_at(&v, "unread_count").unwrap_or(0),
        }),
        // Unread mention/reaction counts for a chat. A missing count drops the update
        // (fail closed); a parsed count is clamped at 0. The message-level bit of
        // `updateMessageMentionRead` / `updateMessageUnreadReactions` is deliberately
        // not tracked - only the chat-level count that TDLib also reports.
        "updateChatUnreadMentionCount" | "updateMessageMentionRead" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let count = i64_at(&v, "unread_mention_count")?.max(0);
            Some(TgEvent::Chat(ChatUpdate::UnreadMentionCount {
                chat_id,
                count,
            }))
        }
        "updateChatUnreadReactionCount" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let count = i64_at(&v, "unread_reaction_count")?.max(0);
            Some(TgEvent::Chat(ChatUpdate::UnreadReactionCount {
                chat_id,
                count,
            }))
        }
        // A per-message unread-reaction change. Split from the chat-level count so a
        // visible, already-read or outgoing message can be acknowledged individually.
        // The chat count is carried only when TDLib actually reported it (a valid count is
        // clamped at 0; missing/malformed is `None`, never fabricated as 0), while the
        // per-message payload is honored even without a count. If the per-message payload is
        // unusable (missing message id / non-array `unread_reactions`) the update falls back
        // to the prior count-only chat route; with no usable payload it is dropped.
        "updateMessageUnreadReactions" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let unread_reaction_count = i64_at(&v, "unread_reaction_count").map(|n| n.max(0));
            let count_only = || {
                unread_reaction_count
                    .map(|count| TgEvent::Chat(ChatUpdate::UnreadReactionCount { chat_id, count }))
            };
            match (i64_at(&v, "message_id"), v.get("unread_reactions")) {
                (Some(message_id), Some(unread_reactions)) if unread_reactions.is_array() => {
                    let has_unread_reactions = unread_reactions
                        .as_array()
                        .is_some_and(|arr| !arr.is_empty());
                    Some(TgEvent::MessageUnreadReactions {
                        chat_id,
                        message_id,
                        has_unread_reactions,
                        unread_reaction_count,
                    })
                }
                _ => count_only(),
            }
        }
        "updateForumTopic" => {
            // Only the authoritative unread counts are tracked; all other fields are
            // ignored. A missing chat/topic id drops the update (fail closed).
            let chat_id = i64_at(&v, "chat_id")?;
            let forum_topic_id = i32_at(&v, "forum_topic_id")?;
            let unread_count = i32_at(&v, "unread_count").unwrap_or(0).max(0);
            let unread_mention_count = i32_at(&v, "unread_mention_count").unwrap_or(0).max(0);
            let unread_reaction_count = i32_at(&v, "unread_reaction_count").unwrap_or(0).max(0);
            Some(TgEvent::ForumTopicUpdate {
                chat_id,
                forum_topic_id,
                unread_count,
                unread_mention_count,
                unread_reaction_count,
            })
        }
        "updateNewChat" => Some(TgEvent::Chat(ChatUpdate::Full(chat_from(v.get("chat")?)?))),
        "updateChatIsTranslatable" => {
            let chat_id = i64_at(&v, "chat_id")?;
            // Fail closed to `false` on a missing/malformed flag, so a chat is never
            // assumed translatable without an authoritative value.
            let is_translatable = bool_at(&v, "is_translatable").unwrap_or(false);
            Some(TgEvent::ChatIsTranslatable {
                chat_id,
                is_translatable,
            })
        }
        "updateChatFolders" => Some(TgEvent::ChatFolders(parse_update_chat_folders(&v)?)),
        "updateChatReplyMarkup" => {
            let chat_id = i64_at(&v, "chat_id")?;
            // The reply_markup_message is a full `message` object, or null when the
            // chat has no default reply markup. Null/absent → None.
            let reply_markup_message = v
                .get("reply_markup_message")
                .filter(|m| !m.is_null())
                .cloned()
                .map(Box::new);
            Some(TgEvent::ChatReplyMarkup {
                chat_id,
                reply_markup_message,
            })
        }
        "updateMessageEdited" => Some(TgEvent::EditedMessageMarkup {
            chat_id: i64_at(&v, "chat_id")?,
            message_id: i64_at(&v, "message_id")?,
            reply_markup: v
                .get("reply_markup")
                .filter(|m| m["@type"] == "replyMarkupInlineKeyboard")
                .cloned()
                .map(Box::new),
            edit_date: i64_at(&v, "edit_date").unwrap_or(0),
        }),
        "updateChatTitle" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let title = str_at(&v, "title").unwrap_or("").to_string();
            Some(TgEvent::Chat(ChatUpdate::Title { chat_id, title }))
        }
        "updateChatPermissions" => {
            let chat_id = i64_at(&v, "chat_id")?;
            // A chat that loses `can_send_polls` must immediately stop offering polls.
            // Missing/malformed plainly defaults to false (no accidental allowance).
            let permissions = chat_permissions(v.get("permissions"));
            Some(TgEvent::Chat(ChatUpdate::Permissions {
                chat_id,
                permissions,
            }))
        }
        "updateChatMessageAutoDeleteTime" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let seconds = i64_at(&v, "message_auto_delete_time")?;
            Some(TgEvent::Chat(ChatUpdate::MessageAutoDeleteTime {
                chat_id,
                seconds,
            }))
        }
        "updateChatNotificationSettings" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let settings = ChatNotificationSettings::parse(v.get("notification_settings")?)?;
            Some(TgEvent::Chat(ChatUpdate::NotificationSettings {
                chat_id,
                settings,
            }))
        }
        "updateScopeNotificationSettings" => {
            // An authoritative change to an account-level scope's defaults. An unknown
            // scope or a malformed settings object is dropped (fail closed), never
            // guessed. The scope is always present in the update, so the event is typed.
            let scope = crate::telegram::notify_scope::scope_from_value(v.get("scope")?)?;
            let settings = crate::telegram::notify_scope::ScopeSettings::parse(
                v.get("notification_settings")?,
            )?;
            Some(TgEvent::ScopeNotificationSettings { scope, settings })
        }
        "updateChatVideoChat" => {
            let chat_id = i64_at(&v, "chat_id")?;
            // The update carries the current video-chat binding; `None` when no
            // group call is bound (fail closed: never assume a call is running).
            let video_chat = parse_video_chat(v.get("video_chat"));
            Some(TgEvent::Chat(ChatUpdate::VideoChat {
                chat_id,
                video_chat,
            }))
        }
        "updateGroupCall" => {
            let call = v.get("group_call")?;
            Some(TgEvent::GroupCall(Box::new(GroupCallInfo {
                id: i32_at(call, "id").unwrap_or(0),
                title: str_at(call, "title").unwrap_or("").to_string(),
                is_active: bool_at(call, "is_active").unwrap_or(false),
                is_joined: bool_at(call, "is_joined").unwrap_or(false),
                need_rejoin: bool_at(call, "need_rejoin").unwrap_or(false),
                can_be_managed: bool_at(call, "can_be_managed").unwrap_or(false),
                participant_count: i32_at(call, "participant_count").unwrap_or(0),
                mute_new_participants: bool_at(call, "mute_new_participants").unwrap_or(false),
            })))
        }
        "updateGroupCallParticipant" => {
            let group_call_id = i32_at(&v, "group_call_id")?;
            let p = v.get("participant")?;
            let participant_id = parse_participant_sender(p.get("participant_id"))?;
            Some(TgEvent::GroupCallParticipant(GroupCallParticipantUpdate {
                group_call_id,
                participant_id,
                is_current_user: bool_at(p, "is_current_user").unwrap_or(false),
                is_speaking: bool_at(p, "is_speaking").unwrap_or(false),
                is_muted_for_all_users: bool_at(p, "is_muted_for_all_users").unwrap_or(false),
                can_unmute_self: bool_at(p, "can_unmute_self").unwrap_or(false),
                is_hand_raised: bool_at(p, "is_hand_raised").unwrap_or(false),
                order: i64_at(p, "order").unwrap_or(0),
                video: parse_group_call_video_info(p.get("video_info"), false),
                screen_sharing: parse_group_call_video_info(
                    p.get("screen_sharing_video_info"),
                    true,
                ),
            }))
        }
        "updateChatPosition" => {
            let chat_id = i64_at(&v, "chat_id")?;
            // `updateChatPosition` reports the new position for a single list, so the
            // list identity is read from the position itself (never assumed main).
            let (list, order, pinned) = parse_chat_position(v.get("position")?)?;
            Some(TgEvent::Chat(ChatUpdate::Position {
                chat_id,
                list,
                order,
                pinned,
            }))
        }
        "updateChatRemovedFromList" | "updateChatAddedToList" => {
            // The list membership is carried directly in the update; there is no order.
            // Removed -> the chat leaves `list`; added -> it enters at the bottom (order
            // 0) as a placeholder until a real `updateChatPosition` fixes the order. Both
            // route through the shared per-list index.
            let chat_id = i64_at(&v, "chat_id")?;
            let list = ChatListId::from_json(v.get("chat_list")?)?;
            let order = if kind == "updateChatRemovedFromList" {
                None
            } else {
                Some(0)
            };
            Some(TgEvent::Chat(ChatUpdate::Position {
                chat_id,
                list,
                order,
                pinned: false,
            }))
        }
        "updateChatDraftMessage" => {
            // A draft update also carries the chat's current positions; route every
            // one of them (a chat removed from the main list — e.g. archived to the
            // Archive list — has no main position and drops out of the sidebar).
            let chat_id = i64_at(&v, "chat_id")?;
            let positions = parse_positions(v.get("positions"));
            Some(TgEvent::Chat(ChatUpdate::Positions { chat_id, positions }))
        }
        "updateChatLastMessage" => {
            let chat_id = i64_at(&v, "chat_id")?;
            let last_message = v
                .get("last_message")
                .and_then(|m| {
                    let is_outgoing = bool_at(m, "is_outgoing").unwrap_or(false);
                    m.get("content").map(|c| content_label(c, is_outgoing))
                })
                .filter(|s| !s.is_empty());
            Some(TgEvent::Chat(ChatUpdate::LastMessage {
                chat_id,
                last_message,
                order: v.get("positions").and_then(positions_order),
                positions: parse_positions(v.get("positions")),
            }))
        }
        "updateUser" => {
            let user = v.get("user")?;
            user_event(user)
        }
        // Reply-objects / object replies we consume directly.
        "chat" => Some(TgEvent::Chat(ChatUpdate::Full(chat_from(&v)?))),
        "user" => {
            // A user object may be a correlated getMe reply (the account identity) or
            // an ordinary getUser result (user info only). Only a reply that carries an
            // @extra AND validates as a regular positive int53 user is the account; any
            // other user object is just user info and never establishes identity.
            if let Some(extra) = reply_extra(&v)
                && let Ok(account) = parse_account_id(&v, extra)
            {
                Some(TgEvent::Me {
                    account,
                    extra: extra.to_string(),
                    info: user_info(&v),
                })
            } else {
                user_event(&v)
            }
        }
        "chats" => {
            // A `getChats` reply (never a `loadChats` reply, which is `ok`/`error`)
            // enumerates chat ids. There is no `fzldr` correlation here.
            Some(TgEvent::ChatIds(extract_ids(&v["chat_ids"])))
        }
        // A correlated `loadChats` reply for a folder list is an `ok` (loaded) or an
        // `error` (404 = fully loaded; other codes are transient failures). It is
        // correlated by the exact `fzldr`-prefixed `@extra`; the folder's chats arrive
        // as position updates, never inside this reply. Non-`fzldr` `ok`/`error` replies
        // fall through to the generic handlers below.
        "ok" if v
            .get("@extra")
            .and_then(Value::as_str)
            .is_some_and(|e| e.starts_with(LOAD_CHATS_PREFIX)) =>
        {
            Some(TgEvent::LoadChatsOk {
                extra: v
                    .get("@extra")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        }
        "error"
            if v.get("@extra")
                .and_then(Value::as_str)
                .is_some_and(|e| e.starts_with(LOAD_CHATS_PREFIX)) =>
        {
            Some(TgEvent::LoadChatsError {
                extra: v
                    .get("@extra")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                code: i64_at(&v, "code").unwrap_or(-1),
            })
        }
        "messages" => {
            // The history reply carries no chat id, so it is correlated by
            // @extra (set on the getChatHistory request).
            let extra = v.get("@extra")?.as_str()?.to_string();
            // A `fzyx`-tagged history page is the chat-history export lane: hand it the raw
            // reply so the export can parse the page itself and keep the raw `content` only
            // for the messages it collects. All other replies are parsed into typed messages.
            if crate::telegram::chat_export::is_export_extra(&extra) {
                Some(TgEvent::ChatExportPage {
                    extra,
                    raw: raw.to_string(),
                })
            } else {
                Some(TgEvent::Reply {
                    extra,
                    result: v
                        .get("messages")
                        .and_then(extract_messages)
                        .map_or(ReplyResult::Empty, ReplyResult::History),
                })
            }
        }
        "message" => Some(TgEvent::Reply {
            extra: v.get("@extra")?.as_str()?.to_string(),
            result: ReplyResult::Message(Box::new(message_from(&v)?)),
        }),
        "error" => Some(TgEvent::Reply {
            extra: v.get("@extra")?.as_str()?.to_string(),
            result: ReplyResult::Error {
                code: i64_at(&v, "code").unwrap_or(-1),
                message: str_at(&v, "message").unwrap_or("").to_string(),
            },
        }),
        "file" => {
            // A `downloadFile` reply: the requested file, correlated by @extra.
            match (
                v.get("@extra").and_then(Value::as_str),
                preview::TdFile::from_value(&v),
            ) {
                (Some(extra), Some(file)) => Some(TgEvent::FileReply {
                    extra: extra.to_string(),
                    file,
                }),
                _ => None,
            }
        }
        // Media-file and download-list updates are dispatched raw, because the transfer
        // and download controllers consume the exact `@type`/file payload for exact
        // correlation (no optimistic mutation). The session re-inspects the payload and
        // forwards the raw JSON to the matching controllers while still driving the
        // ordinary timeline/outbox path. (`updateMessageSendSucceeded` / `…Failed` /
        // `updateDeleteMessages` are NOT here: they already have dedicated typed arms
        // above that carry the parsed message/chat/message-ids.)
        "updateFile"
        | "updateFileDownloads"
        | "updateFileAddedToDownloads"
        | "updateFileDownload"
        | "updateFileRemovedFromDownloads" => Some(TgEvent::RawUpdate(raw.to_string())),
        "updateMessageIsPinned" => Some(TgEvent::PinnedChanged {
            chat_id: i64_at(&v, "chat_id")?,
            message_id: i64_at(&v, "message_id")?,
            is_pinned: bool_at(&v, "is_pinned").unwrap_or(false),
        }),
        // The local UTC offset comes from TDLib's `updateOption` for `utc_time_offset`, an
        // `optionValueInteger` in seconds. Anything malformed or beyond ±14h yields `None`
        // (unknown), so the host never trusts a bad value. Other option names are ignored.
        "updateOption" => {
            if v.get("name").and_then(Value::as_str) == Some("utc_time_offset") {
                let offset = v
                    .get("value")
                    .and_then(|value| value.get("value"))
                    .and_then(Value::as_i64)
                    .filter(|secs| *secs >= -14 * 3_600 && *secs <= 14 * 3_600);
                Some(TgEvent::UtcTimeOffset(offset))
            } else {
                None
            }
        }
        // Account-saved list changes (`updateSavedAnimations` / `updateFavoriteStickers`)
        // carry no `@extra`; route them raw so the favorites coordinator can mark the
        // matching list stale and request a refresh.
        "updateSavedAnimations" | "updateFavoriteStickers" => {
            Some(TgEvent::Favorites(raw.to_string()))
        }
        // Installed regular sticker-pack changes carry no `@extra`; route them raw so
        // the installed-packs coordinator marks the cached list stale and re-requests.
        "updateInstalledStickerSets" => Some(TgEvent::InstalledPacks(raw.to_string())),
        // A story was added / changed. Only positively-parseable stories are surfaced;
        // a malformed story is dropped rather than leaving a placeholder.
        "updateStory" => Some(TgEvent::Story(Box::new(stories::parse_story(
            v.get("story")?,
        )?))),
        // A story became inaccessible; the chat and story id are read and forwarded so
        // the state can evict any cached content and placeholder.
        "updateStoryDeleted" => {
            let (chat_id, story_id) = stories::parse_story_deleted(&v)?;
            Some(TgEvent::StoryDeleted { chat_id, story_id })
        }
        // A chat's active-story list changed. Only positively-parseable packets are
        // surfaced; the session decides whether the entry is main-list or archive.
        "updateChatActiveStories" => {
            let packet = stories::parse_chat_active_stories(v.get("active_stories")?)?;
            Some(TgEvent::ActiveStories(Box::new(packet)))
        }
        // The number of chats with active stories in a list changed. Parsed so the
        // update is never silently dropped as unknown; the session can ignore it.
        "updateStoryListChatCount" => {
            let (is_main_list, chat_count) = stories::parse_story_list_chat_count(&v)?;
            Some(TgEvent::StoryListChatCount {
                chat_count,
                is_main_list,
            })
        }
        // A story was successfully posted; the new full story is surfaced so the session
        // can confirm the post without leaking server error text.
        "updateStoryPostSucceeded" => Some(TgEvent::StoryPostSucceeded(Box::new(
            stories::parse_story(v.get("story")?)?,
        ))),
        // A story failed to post. The `error` / `error_type` fields are intentionally not
        // surfaced (the UI always shows a generic message), so only a marker is produced.
        "updateStoryPostFailed" => {
            stories::parse_update_story_post_failed(&v).map(|()| TgEvent::StoryPostFailed)
        }
        // A call state change (`updateCall`). The payload is parsed; a malformed
        // `call`/`state` object is dropped rather than left half-applied.
        "updateCall" => parse_call_update(&v).map(TgEvent::Call),
        // New peer-to-peer signaling bytes for a call.
        "updateNewCallSignalingData" => {
            let call_id = i32_at(&v, "call_id")?;
            let data = bytes_at(&v, "data")?;
            Some(TgEvent::CallSignaling(super::model::CallSignaling {
                call_id,
                data,
            }))
        }
        // A `callId` reply to `createCall`/`acceptCall`: the server-assigned call id,
        // needed only on the `fzvc` call lane (to defer a hang-up discard until the id
        // is known). No other lane consumes it, so it routes as a generic `Reply`.
        "callId" => Some(TgEvent::Reply {
            extra: v.get("@extra")?.as_str()?.to_string(),
            result: ReplyResult::CallId {
                id: i32_at(&v, "id").unwrap_or(0),
            },
        }),
        // A `groupCallId` reply to `createVideoChat`: the server-assigned group call
        // id, consumed only on the `fzvg` group-call lane. It always carries an
        // `@extra`, so it is routed as a correlated `Reply`.
        "groupCallId" => {
            let extra = v.get("@extra")?.as_str()?.to_string();
            Some(TgEvent::Reply {
                extra,
                result: ReplyResult::GroupCallId {
                    id: i32_at(&v, "id").unwrap_or(0),
                },
            })
        }
        // A `text` reply carries the server's join response for `joinVideoChat`
        // (the NTgCalls join response). Only the `fzvg` group-call lane consumes it;
        // any other `text` reply is left to the generic fallback below.
        "text"
            if v.get("@extra")
                .and_then(Value::as_str)
                .is_some_and(super::calls::is_group_extra) =>
        {
            let extra = v.get("@extra")?.as_str()?.to_string();
            Some(TgEvent::Reply {
                extra,
                result: ReplyResult::GroupCallText {
                    text: str_at(&v, "text").unwrap_or("").to_string(),
                },
            })
        }
        _ => {
            // Any reply carrying an @extra that we do not otherwise model.
            v.get("@extra")
                .and_then(Value::as_str)
                .map(|extra| TgEvent::Reply {
                    extra: extra.to_string(),
                    result: ReplyResult::Empty,
                })
        }
    }
}
fn auth_from(state: &Value) -> AuthState {
    match str_at(state, "@type") {
        Some("authorizationStateWaitTdlibParameters") => AuthState::WaitTdlibParameters,
        Some("authorizationStateWaitPhoneNumber") => AuthState::WaitPhoneNumber,
        Some("authorizationStateWaitCode") => AuthState::WaitCode,
        Some("authorizationStateWaitEmailCode") => AuthState::WaitEmailCode,
        Some("authorizationStateWaitPassword") => AuthState::WaitPassword,
        Some("authorizationStateWaitEmailAddress") => AuthState::WaitEmailAddress,
        Some("authorizationStateReady") => AuthState::Ready,
        Some("authorizationStateLoggingOut") => AuthState::LoggingOut,
        Some("authorizationStateClosing") => AuthState::Closing,
        Some("authorizationStateClosed") => AuthState::Closed,
        Some("authorizationStateFailed") => AuthState::Failed(
            str_at(state, "message")
                .unwrap_or("log in failed")
                .to_string(),
        ),
        Some(other) => AuthState::Other(other.to_string()),
        None => AuthState::Other("unknown authorization state".to_string()),
    }
}
fn conn_from(state: &Value) -> ConnectionState {
    match str_at(state, "@type") {
        Some("connectionStateWaitingForNetwork") => ConnectionState::WaitingForNetwork,
        Some("connectionStateConnecting") => ConnectionState::Connecting,
        Some("connectionStateUpdating") => ConnectionState::Updating,
        Some("connectionStateReady") => ConnectionState::Ready,
        Some(other) => ConnectionState::Other(other.to_string()),
        None => ConnectionState::Other("unknown connection state".to_string()),
    }
}
pub(crate) fn chat_from(v: &Value) -> Option<ChatInfo> {
    let id = i64_at(v, "id")?;
    let title = str_at(v, "title").unwrap_or("").to_string();
    let unread_count = i64_at(v, "unread_count").unwrap_or(0);
    let unread_mention_count = i64_at(v, "unread_mention_count").unwrap_or(0).max(0);
    let unread_reaction_count = i64_at(v, "unread_reaction_count").unwrap_or(0).max(0);
    let last_message = v
        .get("last_message")
        .and_then(|m| {
            let is_outgoing = bool_at(m, "is_outgoing").unwrap_or(false);
            m.get("content").map(|c| content_label(c, is_outgoing))
        })
        .filter(|s| !s.is_empty());
    let kind = v.get("type").map(chat_kind).unwrap_or(ChatKind::Unknown);
    let user_id = match kind {
        ChatKind::Private => v
            .get("type")
            .and_then(|t| t.get("user_id").and_then(val_i64)),
        _ => None,
    };
    // For a supergroup/channel chat, keep the `chatTypeSupergroup.supergroup_id` so the
    // chat can be linked to its `updateSupergroup` username state at export time. Fails
    // closed to `None` for other kinds or a malformed `supergroup_id`.
    let supergroup_id = match kind {
        ChatKind::Supergroup { .. } => v
            .get("type")
            .and_then(|t| t.get("supergroup_id").and_then(val_i64)),
        _ => None,
    };
    let order = v.get("positions").and_then(positions_order);
    let positions = parse_positions(v.get("positions"));
    let avatar = v.get("photo").and_then(raster::small_avatar_file);
    let permissions = chat_permissions(v.get("permissions"));
    // The authoritative auto-delete timer comes only from TDLib; `None` while unknown.
    let message_auto_delete_time = i64_at(v, "message_auto_delete_time");
    // The authoritative per-chat notification settings come only from TDLib; `None`
    // while unknown (fail closed: never invent a mute state).
    let notification_settings = v
        .get("notification_settings")
        .and_then(ChatNotificationSettings::parse);
    // The authoritative video-chat binding comes only from TDLib; `None` while
    // unknown or when no group call is bound (fail closed: never assume a call).
    let video_chat = parse_video_chat(v.get("video_chat"));
    // TDLib's authoritative translatability hint (`chat.is_translatable`). Fail
    // closed to `false` so a chat is never assumed translatable without TDLib's word.
    let is_translatable = bool_at(v, "is_translatable").unwrap_or(false);
    Some(ChatInfo {
        id,
        title,
        unread_count,
        unread_mention_count,
        unread_reaction_count,
        last_message,
        order,
        positions,
        kind,
        user_id,
        supergroup_id,
        avatar,
        permissions,
        message_auto_delete_time,
        notification_settings,
        video_chat,
        is_translatable,
    })
}

/// Parse a `videoChat` object (from a chat's `video_chat` field or
/// `updateChatVideoChat`). Returns `None` when the object is absent, null, or
/// malformed (fail closed: a group call is never assumed without a carried
/// `group_call_id`).
fn parse_video_chat(v: Option<&Value>) -> Option<ChatVideoChat> {
    let t = v.filter(|t| !t.is_null())?;
    Some(ChatVideoChat {
        group_call_id: i32_at(t, "group_call_id").unwrap_or(0),
        has_participants: bool_at(t, "has_participants").unwrap_or(false),
    })
}

/// Parse a `MessageSender` used as a group-call participant id. Only
/// `messageSenderUser`/`messageSenderChat` are modelled; any other sender kind
/// fails closed (the participant row is dropped rather than shown anonymously).
fn parse_participant_sender(v: Option<&Value>) -> Option<ParticipantSender> {
    let t = v?;
    match str_at(t, "@type") {
        Some("messageSenderUser") => Some(ParticipantSender::User(i64_at(t, "user_id")?)),
        Some("messageSenderChat") => Some(ParticipantSender::Chat(i64_at(t, "chat_id")?)),
        _ => None,
    }
}

/// Parse a participant's `video_info` / `screen_sharing_video_info`
/// (`groupCallParticipantVideoInfo`). Fails closed to `None` on any malformed
/// object, and to an empty endpoint when `endpoint_id` is absent (so a bad track
/// is never shown as a real video tile). `is_screen_sharing` flags which of the
/// two fields produced this object (the app never renders screen sharing, but
/// still parses it so its presence never breaks the row).
fn parse_group_call_video_info(
    v: Option<&Value>,
    is_screen_sharing: bool,
) -> Option<GroupCallVideoInfo> {
    let v = v?;
    let endpoint = str_at(v, "endpoint_id").unwrap_or("").to_string();
    let is_paused = bool_at(v, "is_paused").unwrap_or(false);
    let source_groups = parse_video_source_groups(v.get("source_groups"));
    Some(GroupCallVideoInfo {
        endpoint,
        source_groups,
        is_paused,
        is_screen_sharing,
    })
}

/// Parse the `source_groups` array of a `groupCallParticipantVideoInfo`. Each
/// `groupCallVideoSourceGroup` carries a `semantics` string and the participant's
/// source ids; the ids are TDLib `int32` but are ssrcs, so they are reinterpreted
/// as `u32` (the library's `ntg_ssrc_group` type). Any malformed entry is dropped;
/// a malformed array yields an empty list (never a parse failure).
fn parse_video_source_groups(v: Option<&Value>) -> Vec<VideoSourceGroup> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        // Read the semantics as a plain JSON value (it may be a string).
        let semantics = match obj.get("semantics").and_then(Value::as_str) {
            Some(s) => s.to_string(),
            None => String::new(),
        };
        let mut source_ids = Vec::new();
        if let Some(ids) = obj.get("source_ids").and_then(Value::as_array) {
            for id in ids {
                if let Some(n) = id.as_i64() {
                    source_ids.push(n as u32);
                }
            }
        }
        out.push(VideoSourceGroup {
            semantics,
            source_ids,
        });
    }
    out
}

/// Parse the `can_send_polls` permission and the derived `can_send_messages` from a
/// `chatPermissions` object (present on a `chat` as `permissions`, or on an
/// `updateChatPermissions` update). Missing or malformed defaults to `false` so a chat never
/// accidentally allows sends without evidence.
fn chat_permissions(v: Option<&Value>) -> ChatPermissions {
    let Some(p) = v else {
        return ChatPermissions::default();
    };
    let can_send_polls = bool_at(p, "can_send_polls").unwrap_or(false);
    // A chat is writable if any send switch is positively true. The union deliberately treats a
    // missing switch as `false` (fail closed) so an absent/partial permissions object never
    // makes a chat look writable by accident.
    const SEND_SWITCHES: &[&str] = &[
        "can_send_basic_messages",
        "can_send_other_messages",
        "can_send_audios",
        "can_send_documents",
        "can_send_photos",
        "can_send_videos",
        "can_send_video_notes",
        "can_send_voice_notes",
        "can_send_polls",
    ];
    let can_send_messages = SEND_SWITCHES.iter().any(|k| bool_at(p, k).unwrap_or(false));
    ChatPermissions {
        can_send_polls,
        can_send_documents: bool_at(p, "can_send_documents") == Some(true),
        can_send_video_notes: bool_at(p, "can_send_video_notes") == Some(true),
        can_send_voice_notes: bool_at(p, "can_send_voice_notes") == Some(true),
        can_send_messages,
    }
}
/// Find the main-list order from a `positions` array, if present.
fn positions_order(v: &Value) -> Option<i64> {
    v.as_array()?
        .iter()
        .find_map(position_order)
        .filter(|n| *n != 0)
}
/// Parse a `positions` array into `(list, order, pinned)` tuples, dropping any
/// malformed entry fail-closed (a bad entry is skipped rather than rejecting the
/// whole array; the authoritative membership still comes from `updateChatPosition`).
fn parse_positions(v: Option<&Value>) -> Vec<(ChatListId, Option<i64>, bool)> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter().filter_map(parse_chat_position).collect()
}
/// Extract the main-list `order` from a single `chatPosition` (only if the list is
/// the chat list "Main").
fn position_order(pos: &Value) -> Option<i64> {
    let list_main = pos
        .get("list")
        .and_then(|l| l.get("@type"))
        .and_then(Value::as_str)
        == Some("chatListMain");
    if list_main {
        i64_at(pos, "order")
    } else {
        None
    }
}
fn chat_kind(t: &Value) -> ChatKind {
    match str_at(t, "@type") {
        Some("chatTypePrivate") => ChatKind::Private,
        Some("chatTypeBasicGroup") => ChatKind::BasicGroup,
        Some("chatTypeSupergroup") => bool_at(t, "is_channel")
            .map_or(ChatKind::Unknown, |is_channel| ChatKind::Supergroup {
                is_channel,
            }),
        Some("chatTypeSecret") => ChatKind::Secret {
            secret_chat_id: i32_at(t, "secret_chat_id").unwrap_or(0),
            user_id: i64_at(t, "user_id").unwrap_or(0),
        },
        _ => ChatKind::Unknown,
    }
}
/// Parse a TDLib `message` object into the app's [`Message`]. Public so the session can build a
/// confirmed message from a `forwardMessages` reply (e.g. to insert a permanently-delivered
/// forward into the timeline).
pub(crate) fn message_from(v: &Value) -> Option<Message> {
    let id = i64_at(v, "id")?;
    let chat_id = i64_at(v, "chat_id")?;
    let (mut text, content_kind) = v
        .get("content")
        .map(content_text)
        .unwrap_or(("".to_string(), ContentKind::NonText));
    // A call's label needs the message-level `is_outgoing` flag (it is not part of the
    // content object); a story's label depends on `via_mention`. Replace the generic
    // `content_text` label with the readable one, so every consumer (bubble fallback,
    // reply preview, chat list, notifications) shows it rather than a raw `@type`.
    let is_outgoing = bool_at(v, "is_outgoing").unwrap_or(false);
    if let Some(content) = v.get("content")
        && let Some(special) = content_friendly_label(content, is_outgoing)
    {
        text = special;
    }
    let plain_text = v.get("content").is_some_and(is_plain_text);
    let reply_to = v.get("reply_to").and_then(reply_ref_from);
    // A plain `messageSenderUser` sender is a user id; a `messageSenderChat`
    // sender is a distinct chat id (a channel/group posting into this chat), which
    // is never looked up as a user.
    let sender = v
        .get("sender_id")
        .and_then(|s| s.get("user_id").and_then(val_i64));
    let sender_chat = v
        .get("sender_id")
        .and_then(|s| s.get("chat_id").and_then(val_i64));
    let media = timeline_media(v);
    let document = document_meta_from_content(v.get("content"));
    // Reactions are server state from `interaction_info.reactions`; no optimism is applied.
    let reactions = v
        .get("interaction_info")
        .and_then(|info| info.get("reactions"))
        .and_then(reactions::parse_message_reactions);
    // A poll is parsed strictly only when the content is `messagePoll`.
    let poll = v.get("content").and_then(polls::parse_message_poll);
    // Custom-emoji spans for inline rendering. Only a `messageText` (whose
    // `content.text` is a `formattedText`) carries them; other content yields none.
    let custom_emoji = v
        .get("content")
        .map(|c| custom_emoji_spans(c, &text))
        .unwrap_or_default();
    // Forum-topic membership: only a `messageTopicForum` topic ids the message into an
    // actual topic. A `messageTopicThread` (general/thread area) and an absent topic are
    // both `None`, so ordinary chats are never filtered out.
    let topic_id = v.get("topic_id").and_then(|t| {
        if t.get("@type").and_then(Value::as_str) == Some("messageTopicForum") {
            t.get("forum_topic_id")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
        } else {
            None
        }
    });
    // Rich-text entities, only when they describe exactly this message's text.
    let entities = formatted_entities(v.get("content"), &text);
    // Forward origin (`forward_info.origin` + `forward_info.date`); unknown origin
    // types yield `None` (the message is then treated as not forwarded).
    let forward_origin = forward_origin_of(v);
    // Interaction counts (`interaction_info`); all `None` when the info is absent.
    let (views, forwards, reply_count) = interaction_counts(v);
    // A `messageStory` content carries a poster chat + story id, so the bubble can
    // offer an "Open story" affordance. Non-story content yields `None`.
    let story = v.get("content").and_then(stories::parse_story_ref);
    // A voice/video note may carry a `speech_recognition_result`; absent/unknown -> `None`.
    let speech = v
        .get("content")
        .and_then(crate::telegram::transcribe::parse_speech_result);
    Some(Message {
        id,
        chat_id,
        is_outgoing,
        date: i64_at(v, "date").unwrap_or(0),
        text,
        plain_text,
        reply_to,
        sender,
        sender_chat,
        content_kind,
        media,
        document,
        media_album_id: i64_at(v, "media_album_id").unwrap_or(0).max(0),
        content_file_id: primary_content_file_id(v),
        media_gate: media_gate_of(v),
        reactions,
        unread_reaction_state: unread_reaction_state_from(v),
        poll,
        custom_emoji,
        service_notice: service_notice_of(v.get("content")),
        topic_id,
        entities,
        edit_date: i64_at(v, "edit_date").unwrap_or(0).max(0),
        forward_origin,
        views,
        forwards,
        reply_count,
        author_signature: str_at(v, "author_signature").unwrap_or("").to_string(),
        via_bot_user_id: i64_at(v, "via_bot_user_id").unwrap_or(0),
        story,
        speech,
    })
}

/// Parse a TDLib `notificationGroupType` into a [`NotificationGroupKind`].
/// Unknown or missing `@type` fail closed to [`NotificationGroupKind::Other`].
fn notification_group_kind(v: &Value) -> NotificationGroupKind {
    match str_at(v, "@type") {
        Some("notificationGroupTypeMessages") => NotificationGroupKind::Messages,
        Some("notificationGroupTypeMentions") => NotificationGroupKind::Mentions,
        Some("notificationGroupTypeSecretChat") => NotificationGroupKind::SecretChat,
        Some("notificationGroupTypeCalls") => NotificationGroupKind::Calls,
        _ => NotificationGroupKind::Other,
    }
}

/// Parse one TDLib `notification` object. Fails closed: an unreadable required
/// field, or a `notificationTypeNewMessage` whose `message` cannot parse, drops
/// the whole notification (and therefore the enclosing group).
fn notification_item_from(v: &Value) -> Option<NotificationItem> {
    let id = i32_at(v, "id")?;
    let date = i64_at(v, "date").unwrap_or(0);
    let is_silent = bool_at(v, "is_silent").unwrap_or(false);
    let type_v = v.get("type")?;
    let body = match str_at(type_v, "@type") {
        Some("notificationTypeNewMessage") => {
            let message = message_from(type_v.get("message")?)?;
            let show_preview = bool_at(type_v, "show_preview").unwrap_or(true);
            NotificationBody::NewMessage {
                message: Box::new(message),
                show_preview,
            }
        }
        Some("notificationTypeNewPushMessage") => {
            let message_id = i64_at(type_v, "message_id")?;
            let sender_name = str_at(type_v, "sender_name").unwrap_or("").to_string();
            let is_outgoing = bool_at(type_v, "is_outgoing").unwrap_or(false);
            let text = push_text_from(type_v.get("content"));
            NotificationBody::NewPushMessage {
                message_id,
                sender_name,
                is_outgoing,
                text,
            }
        }
        // New secret chat / new call / unknown: no toast.
        _ => NotificationBody::Other,
    };
    Some(NotificationItem {
        id,
        date,
        is_silent,
        body,
    })
}

/// Extract the display text from a `PushMessageContent`. Only
/// `pushMessageContentText` carries a readable string; every other push content
/// yields `None` (and so "New message").
fn push_text_from(content: Option<&Value>) -> Option<String> {
    let c = content?;
    if str_at(c, "@type") == Some("pushMessageContentText") {
        Some(str_at(c, "text").unwrap_or("").to_string())
    } else {
        None
    }
}

/// Parse `forward_info` into a typed [`ForwardOrigin`]. An absent `forward_info`, an
/// absent origin, or an unknown origin `@type` all yield `None` (the message is treated
/// as not forwarded). The `date` is the original send time of the forwarded message.
fn forward_origin_of(v: &Value) -> Option<ForwardOrigin> {
    let info = v.get("forward_info")?;
    let date = i64_at(info, "date").unwrap_or(0);
    let origin = info.get("origin")?;
    let kind = match str_at(origin, "@type") {
        Some("messageOriginUser") => ForwardOriginKind::User {
            user_id: i64_at(origin, "sender_user_id").unwrap_or(0),
        },
        Some("messageOriginHiddenUser") => ForwardOriginKind::HiddenUser {
            name: str_at(origin, "sender_name").unwrap_or("").to_string(),
        },
        Some("messageOriginChat") => ForwardOriginKind::Chat {
            chat_id: i64_at(origin, "sender_chat_id").unwrap_or(0),
            author_signature: str_at(origin, "author_signature").unwrap_or("").to_string(),
        },
        Some("messageOriginChannel") => ForwardOriginKind::Channel {
            chat_id: i64_at(origin, "chat_id").unwrap_or(0),
            message_id: i64_at(origin, "message_id").unwrap_or(0),
            author_signature: str_at(origin, "author_signature").unwrap_or("").to_string(),
        },
        _ => return None,
    };
    Some(ForwardOrigin { kind, date })
}

/// Extract the view / forward / reply counts from `interaction_info`. All three are
/// `None` when `interaction_info` is absent; each count is `None` when its own field
/// is absent/unreadable (fail-closed).
fn interaction_counts(v: &Value) -> (Option<i32>, Option<i32>, Option<i32>) {
    let Some(info) = v.get("interaction_info") else {
        return (None, None, None);
    };
    let views = i32_at(info, "view_count");
    let forwards = i32_at(info, "forward_count");
    let reply_count = info
        .get("reply_info")
        .and_then(|r| i32_at(r, "reply_count"));
    (views, forwards, reply_count)
}

/// Resolve a centered service notice for a secret-chat content object (a screenshot taken
/// or a self-destruct timer change). Returns `None` for ordinary message content. See
/// [`crate::telegram::secret_chats::screenshot_notice`] / `timer_notice`.
fn service_notice_of(content: Option<&Value>) -> Option<String> {
    let content = content?;
    crate::telegram::secret_chats::screenshot_notice(content)
        .or_else(|| crate::telegram::secret_chats::timer_notice(content))
}
/// The primary content `file.id` (never a thumbnail) for a media/document message, by
/// content type. `None` for text/unsupported content. This is the id a download/playback
/// affordance must target; audio/voice-note/video-note carry no [`TimelineMedia`], so the
/// id is only available here.
fn primary_content_file_id(v: &Value) -> Option<i64> {
    let content = v.get("content")?;
    let file = match type_str(content)? {
        // TDLib `photo` has `sizes[]`, each `photoSize.photo` being a file; there is no
        // single `photo.photo` field. Pick the largest (highest-resolution) size.
        "messagePhoto" => largest_photo_size_file(content),
        "messageVideo" => content.pointer("/video/video/id").and_then(val_i64),
        "messageAudio" => content.pointer("/audio/audio/id").and_then(val_i64),
        "messageVoiceNote" => content.pointer("/voice_note/voice/id").and_then(val_i64),
        "messageVideoNote" => content.pointer("/video_note/video/id").and_then(val_i64),
        "messageDocument" => content.pointer("/document/document/id").and_then(val_i64),
        "messageAnimation" => content.pointer("/animation/animation/id").and_then(val_i64),
        "messageSticker" => content.pointer("/sticker/sticker/id").and_then(val_i64),
        _ => None,
    };
    file.filter(|id| *id > 0)
}

/// The file id of the largest `photoSize` in a `messagePhoto` content object. TDLib stores photo
/// renderings in `photo.sizes[]` (each `photoSize` has a `photo:file`); this fails closed on any
/// malformed size and never returns a non-positive id.
fn largest_photo_size_file(content: &Value) -> Option<i64> {
    let sizes = content.get("photo")?.get("sizes")?.as_array()?;
    sizes
        .iter()
        .filter_map(|s| {
            let id = s.pointer("/photo/id").and_then(val_i64)?;
            if id <= 0 {
                return None;
            }
            let w = s.get("width").and_then(Value::as_u64).unwrap_or(0);
            let h = s.get("height").and_then(Value::as_u64).unwrap_or(0);
            Some((w, h, id))
        })
        .max_by_key(|(w, h, _)| w * h)
        .map(|(_, _, id)| id)
}
/// Fail-closed message-level gates for media playback/export. Mirrors the save/reuse
/// semantics: unknown protection flags are treated as protected, and an unreadable
/// message is never plain-playable.
fn media_gate_of(v: &Value) -> crate::telegram::model::MediaGate {
    let signals = super::media::parse_save_signals(v);
    crate::telegram::model::MediaGate {
        can_be_saved: signals.can_be_saved,
        protected_content: bool_at(v, "has_protected_content").unwrap_or(true),
        expiring: signals.expiring,
        ephemeral: signals.ephemeral,
    }
}
/// Rich-text entities for the message text, parsed from the content's `formattedText`
/// (a `messageText`'s `text`, or a media caption). Entities are only accepted when they
/// describe exactly the same string as the already-extracted `Message.text` (so UTF-16
/// offsets line up); anything else yields nothing.
fn formatted_entities(
    content: Option<&Value>,
    text: &str,
) -> Vec<crate::telegram::rich_text::TextEntity> {
    let Some(content) = content else {
        return Vec::new();
    };
    for key in ["text", "caption"] {
        let Some(ft) = content
            .get(key)
            .and_then(crate::telegram::rich_text::parse_formatted_text)
        else {
            continue;
        };
        if ft.text == text && !ft.entities.is_empty() {
            return ft.entities;
        }
    }
    Vec::new()
}
/// Extract custom-emoji byte spans from a `messageText` content object, slicing against
/// the already-extracted plain `text` (which equals `content.text.text` for a
/// `messageText`). Non-`messageText` content, or malformed spans, yield nothing.
fn custom_emoji_spans(content: &Value, text: &str) -> Vec<EmojiSpan> {
    // `content.text` is the `formattedText` object for a `messageText`; any other
    // content kind (richtext, media caption) has no flat `text` member to match.
    let Some(formatted) = content.get("text") else {
        return Vec::new();
    };
    super::custom_emoji::emoji_byte_spans(text, formatted)
        .into_iter()
        .map(|(range, id)| EmojiSpan {
            start: range.start,
            end: range.end,
            custom_emoji_id: id,
        })
        .collect()
}
/// If the message content is a `messageDocument`, parse its `DocumentMeta`. Other content
/// kinds (including unsupported) yield `None`. This is display/enablement only: the export
/// still revalidates identity and `can_be_saved` via the document-transfer coordinator.
fn document_meta_from_content(content: Option<&Value>) -> Option<document::DocumentMeta> {
    let content = content?;
    if type_str(content) != Some("messageDocument") {
        return None;
    }
    document::DocumentMeta::parse(content.get("document")?)
}
/// Parse a `messageReplyToMessage` reference, capturing only the int53 chat/message ids.
/// Any other `reply_to` type (e.g. a story) yields `None`; the sender origin is never
/// exposed here.
fn reply_ref_from(v: &Value) -> Option<ReplyRef> {
    if type_str(v) != Some("messageReplyToMessage") {
        return None;
    }
    const MAX: i64 = (1_i64 << 53) - 1;
    let chat_id = v
        .get("chat_id")?
        .as_i64()
        .filter(|id| *id != 0 && (-MAX..=MAX).contains(id))?;
    let message_id = v
        .get("message_id")?
        .as_i64()
        .filter(|id| (1..=MAX).contains(id))?;
    Some(ReplyRef {
        chat_id,
        message_id,
    })
}
fn is_plain_text(content: &Value) -> bool {
    type_str(content) == Some("messageText")
        && content.get("text").is_some_and(|t| {
            type_str(t) == Some("formattedText")
                && t.get("text").is_some_and(Value::is_string)
                && t.get("entities")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
        })
}
/// The known byte size of a sticker's own media file (`content.sticker.sticker`),
/// falling back to `expected_size` when the initial `size` is unknown (0). `None`
/// when neither is positive. Used to carry the autoplay size gate for an inline
/// animated WebM sticker source.
fn sticker_file_size(v: &Value) -> Option<u64> {
    let file = v.pointer("/content/sticker/sticker")?;
    let size = file.get("size").and_then(Value::as_i64).unwrap_or(0);
    let expected = file
        .get("expected_size")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let transfer = if size == 0 { expected } else { size };
    (transfer > 0).then_some(transfer as u64)
}

/// Attaches a minimal typed media marker for a saveable GIF/sticker message. Only a
/// message whose content parses cleanly as an animation or sticker yields a marker;
/// anything else (text, unsupported, malformed) is `None`. The durable unique id is
/// carried when already known, and `save_eligible` reflects whether the message-level
/// gates say a save is worth offering. Saving is confirmed by the two-step filing flow.
///
/// Display-only inline rasters (photos, covers) are attached only when the outer
/// message is confirmed non-secret / non-spoiler / non-expiring; gated media leaves
/// `media` as `None` (a friendly label only).
fn timeline_media(v: &Value) -> Option<TimelineMedia> {
    match media::parse_media(v) {
        media::MediaParse::Media(m) => {
            let signals = media::parse_save_signals(v);
            let eligible =
                signals.message_eligible() && !m.is_secret() && m.file_ref().is_durable();
            match m.kind() {
                media::MediaKind::Animation => Some(TimelineMedia::Animation {
                    unique_id: m.file_ref().unique_id.clone(),
                    save_eligible: eligible,
                    cover: raster_cover(v),
                    autoplay: playback_source::inline_source(v),
                }),
                media::MediaKind::Sticker => {
                    let (is_static_webp, file_id, format) = match &m {
                        media::Media::Sticker(s) => (
                            s.format == media::StickerFormat::Webp,
                            s.file.file_id,
                            Some(s.format.clone()),
                        ),
                        _ => (false, None, None),
                    };
                    // A preview is offered only for a positively identified static WebP
                    // sticker that is not secret and whose message is not expiring or
                    // ephemeral. It never requires a durable unique id (unlike saving).
                    let file_id = file_id.and_then(|id| i32::try_from(id).ok());
                    let preview_eligible = is_static_webp
                        && !signals.expiring
                        && !signals.ephemeral
                        && !m.is_secret()
                        && file_id.is_some();
                    // An animated WebM sticker becomes a looping inline autoplay source
                    // (played by the shared FFmpeg player with alpha preserved), so the row
                    // animates in place rather than showing a static thumbnail. It obeys the
                    // same lifecycle gates as the static WebP preview and the GIF/MP4
                    // autoplay: no auto-download for a secret, expiring, or ephemeral
                    // (self-destruct) message — the media can vanish before it is worth
                    // decoding, and the static cover is enough.
                    let autoplay = if signals.ephemeral || signals.expiring || m.is_secret() {
                        None
                    } else {
                        match &m {
                            media::Media::Sticker(s) if s.format == media::StickerFormat::Webm => {
                                let w = u32::try_from(s.width.max(0)).ok();
                                let h = u32::try_from(s.height.max(0)).ok();
                                let file_id = i32::try_from(s.file.file_id.unwrap_or(0))
                                    .ok()
                                    .filter(|id| *id > 0);
                                match (w, h, file_id) {
                                    (Some(w), Some(h), Some(fid))
                                        if (1..=raster::MAX_DIM).contains(&w)
                                            && (1..=raster::MAX_DIM).contains(&h) =>
                                    {
                                        Some(playback_source::InlineSource {
                                            file_id: fid,
                                            format: playback_source::InlineFormat::Webm,
                                            width: w,
                                            height: h,
                                            looping: true,
                                            kind: crate::telegram::media_prefs::AutoplayKind::VideoSticker,
                                            size: sticker_file_size(v),
                                        })
                                    }
                                    _ => None,
                                }
                            }
                            _ => None,
                        }
                    };
                    Some(TimelineMedia::Sticker {
                        unique_id: m.file_ref().unique_id.clone(),
                        save_eligible: eligible,
                        file_id,
                        format,
                        preview_eligible,
                        autoplay,
                        cover: (|| {
                            if !preview_eligible {
                                return None;
                            }
                            let sticker = v.pointer("/content/sticker")?;
                            Some(RasterPreviewRef {
                                file_id: file_id?,
                                width: sticker.get("width")?.as_u64()?.try_into().ok()?,
                                height: sticker.get("height")?.as_u64()?.try_into().ok()?,
                            })
                            .filter(|r| {
                                (1..=raster::MAX_DIM).contains(&r.width)
                                    && (1..=raster::MAX_DIM).contains(&r.height)
                            })
                        })()
                        .or_else(|| raster_cover(v)),
                    })
                }
            }
        }
        _ => display_media(v).or_else(|| link_preview_media(v)),
    }
}
/// The static raster cover (thumbnail) for a media content object, when it is a
/// JPEG/PNG/WebP thumbnail we can display as a still.
///
/// A cover is only attached when the outer message is confirmed non-spoiler/non-secret
/// (`raster::content_reveal`) and not expiring/ephemeral (`parse_save_signals`), so a
/// display-only still never leaks an auto-destroying or gated message.
fn raster_cover(v: &Value) -> Option<RasterPreviewRef> {
    let content = v.get("content")?;
    let gates = media::parse_save_signals(v);
    let not_expiring = !gates.expiring && !gates.ephemeral;
    if !not_expiring || !raster::content_reveal(content) {
        return None;
    }
    let thumb = raster::raster_thumbnail(content).or_else(|| raster::native_gif_cover(content))?;
    Some(RasterPreviewRef {
        file_id: thumb.file_id,
        width: thumb.width,
        height: thumb.height,
    })
}
/// Build a **display-only** inline raster marker for content `media::parse_media`
/// does not model for saving (photos, videos). Attached only when the outer message
/// is confirmed non-secret / non-spoiler / non-expiring; otherwise returns `None`
/// (a friendly content label only).
fn display_media(v: &Value) -> Option<TimelineMedia> {
    let content = v.get("content")?;
    // Fail-closed: require positive evidence the media is unprotected before requesting or
    // painting a still. An absent `can_be_saved`, a set `has_protected_content`, or an active
    // expiring/ephemeral timer all hide the raster (a label tile only). We never infer safety.
    if !media_gate_of(v).plain_playable() {
        return None;
    }
    match content.get("@type").and_then(Value::as_str)? {
        "messagePhoto" => {
            let photo = raster::message_photo(content)?;
            // Auto-reveal only for a confirmed non-spoiler/non-secret photo that is
            // not expiring/ephemeral. A gated photo renders as a label only.
            if !photo.reveal() {
                return None;
            }
            let thumb = photo.thumb.map(|t| RasterPreviewRef {
                file_id: t.file_id,
                width: t.width,
                height: t.height,
            });
            Some(TimelineMedia::Photo { thumb })
        }
        "messageVideo" => {
            if !raster::content_reveal(content) {
                return None;
            }
            let cover = raster::raster_thumbnail(content).map(|thumb| RasterPreviewRef {
                file_id: thumb.file_id,
                width: thumb.width,
                height: thumb.height,
            });
            let autoplay = playback_source::inline_source(v);
            if cover.is_none() && autoplay.is_none() {
                return None;
            }
            Some(TimelineMedia::Video { cover, autoplay })
        }
        _ => None,
    }
}
/// Static preview + text attribution for a TDLib-provided link preview (`messageText.link_preview`).
/// It never fetches the third-party URL — it only uses what TDLib already resolved. Returns
/// `None` unless there is something renderable (a bounded thumbnail/autoplay source) or
/// non-empty attribution.
fn link_preview_media(v: &Value) -> Option<TimelineMedia> {
    let link = link_media::parse_link_preview(v)?;
    let attribution = link.attribution();
    let thumb = link
        .media
        .as_ref()
        .and_then(link_media::LinkMediaKind::static_photo)
        .and_then(|photo| link_raster_ref(&photo));
    let autoplay = link
        .youtube
        .is_none()
        .then(|| link_autoplay_source(&link))
        .flatten();
    let youtube = link.youtube;
    if youtube.is_none() && thumb.is_none() && autoplay.is_none() && attribution.is_empty() {
        return None;
    }
    Some(TimelineMedia::Link {
        youtube,
        thumb,
        autoplay,
        attribution,
    })
}
/// Convert a link-preview `PhotoRef` into a bounded [`RasterPreviewRef`] the raster pipeline
/// can decode (positive file id, dimensions within [`raster::MAX_DIM`]).
fn link_raster_ref(photo: &link_media::PhotoRef) -> Option<RasterPreviewRef> {
    let width = u32::try_from(photo.width).ok()?;
    let height = u32::try_from(photo.height).ok()?;
    if !(1..=raster::MAX_DIM).contains(&width) || !(1..=raster::MAX_DIM).contains(&height) {
        return None;
    }
    let file_id = i32::try_from(photo.file_id).ok()?;
    (file_id > 0).then_some(RasterPreviewRef {
        file_id,
        width,
        height,
    })
}
/// Reuse the bounded inline-playback eligibility rules for a link video/animation: only a
/// positive file id, sane dimensions and a finite size strictly under the autoplay cap qualify.
fn link_autoplay_source(link: &link_media::LinkMedia) -> Option<playback_source::InlineSource> {
    let (file_id, width, height, size, format, looping, kind) = match link.media.as_ref()? {
        link_media::LinkMediaKind::Video(v) if v.is_mp4 => (
            v.file_id,
            v.width,
            v.height,
            v.size,
            playback_source::InlineFormat::Mp4,
            false,
            crate::telegram::media_prefs::AutoplayKind::Video,
        ),
        link_media::LinkMediaKind::Animation(a) => (
            a.file_id,
            a.width,
            a.height,
            a.size,
            a.format?,
            true,
            crate::telegram::media_prefs::AutoplayKind::Gif,
        ),
        _ => return None,
    };
    if !(1..playback_source::AUTOPLAY_MAX_BYTES).contains(&size) {
        return None;
    }
    let file_id = i32::try_from(file_id).ok()?;
    if file_id <= 0 {
        return None;
    }
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    if !(1..=raster::MAX_DIM).contains(&width) || !(1..=raster::MAX_DIM).contains(&height) {
        return None;
    }
    Some(playback_source::InlineSource {
        file_id,
        format,
        width,
        height,
        looping,
        kind,
        size: Some(size as u64),
    })
}
fn user_event(u: &Value) -> Option<TgEvent> {
    Some(TgEvent::User {
        user_id: i64_at(u, "id")?,
        info: user_info(u),
    })
}
/// Build a [`UserInfo`] from a raw `user` object. Used both for ordinary user events and
/// for the account's own identity (`getMe`). Never errors: missing fields degrade to
/// `Unknown`/empty rather than dropping the record.
fn user_info(u: &Value) -> UserInfo {
    let avatar = u.get("profile_photo").and_then(raster::small_avatar_file);
    let mut kind = user_kind(u.get("type"));
    if kind == UserKind::Bot && (!u["restriction_info"].is_null() || u["have_access"] == false) {
        kind = UserKind::RestrictedBot;
    }
    // The profile-photo id is a TDLib int64: it may arrive as a JSON number or as a JSON
    // string, so both are accepted (an explicit id is required for deleteProfilePhoto).
    let profile_photo_id = u
        .get("profile_photo")
        .and_then(|p| p.get("id"))
        .and_then(val_i64);
    UserInfo {
        kind,
        name: user_name(u),
        avatar,
        username: active_username(u),
        first_name: str_at(u, "first_name").unwrap_or("").to_string(),
        last_name: str_at(u, "last_name").unwrap_or("").to_string(),
        profile_photo_id,
        is_premium: u["is_premium"].as_bool().unwrap_or(false),
    }
}
/// The user's first active `@username` (without the leading `@`), if any. Used to label
/// an account's own identity; never secrets, never a path.
fn active_username(u: &Value) -> Option<String> {
    u.get("usernames")
        .and_then(|n| n.get("active_usernames"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}
fn user_kind(t: Option<&Value>) -> UserKind {
    match t.and_then(|t| t.get("@type")).and_then(Value::as_str) {
        Some("userTypeRegular") => UserKind::Regular,
        Some("userTypeBot") => UserKind::Bot,
        Some("userTypeDeleted") => UserKind::Deleted,
        _ => UserKind::Unknown,
    }
}
fn user_name(u: &Value) -> String {
    let first = str_at(u, "first_name").unwrap_or("");
    let last = str_at(u, "last_name").unwrap_or("");
    if last.is_empty() {
        first.to_string()
    } else {
        format!("{} {}", first, last).trim().to_string()
    }
}
/// Classify a `MessageContent` into a display label and a kind. Only
/// `messageText` and `messageRichMessage` keep real readable text; every other content
/// kind renders a label and never retains stale plaintext.
fn content_text(content: &Value) -> (String, ContentKind) {
    match str_at(content, "@type") {
        Some("messageText") => {
            let text = content
                .get("text")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (text, ContentKind::Text)
        }
        Some("messageRichMessage") => {
            // A rich message carries no flat `text`; it is a list of `PageBlock`s. Extract
            // the plaintext (block boundaries become newlines) so the timeline/search/sidebar
            // never show a raw `@type` tag. We do not execute HTML or open any URL.
            let text = content
                .get("message")
                .and_then(rich::RichDocument::parse_rich_message)
                .map(|doc| doc.plain_text())
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| "Rich message preview unavailable".to_owned());
            (text, ContentKind::Text)
        }
        Some("messagePoll") => {
            // A poll is rendered as a typed poll UI from `Message.poll`; the plaintext label is
            // only a fallback (e.g. for the chat-list preview).
            ("Poll".to_string(), ContentKind::NonText)
        }
        Some(_) if media_caption(content).is_some() => {
            // Media with a non-empty caption: expose the caption as the message text so it is
            // rendered (and is entity-rich editable) rather than a bare media-kind label.
            (
                media_caption(content).unwrap_or_default().0,
                ContentKind::Text,
            )
        }
        Some(other) => (other.to_string(), ContentKind::NonText),
        None => (String::new(), ContentKind::NonText),
    }
}
/// The non-empty caption `formattedText` of a media message, if any; `None` for text-only and
/// for media without a caption.
fn media_caption(content: &Value) -> Option<(String, &Value)> {
    let caption = content.get("caption")?;
    let text = caption.get("text").and_then(Value::as_str)?;
    if text.is_empty() {
        return None;
    }
    Some((text.to_string(), caption))
}
fn content_label(content: &Value, is_outgoing: bool) -> String {
    // Rich messages have no flat text; extract a bounded, single-line preview for the
    // chat list / sidebar so the raw `@type` tag is never shown. Timeline rows use the
    // full newline-preserving plaintext (via `content_text`).
    if str_at(content, "@type") == Some("messageRichMessage") {
        return content
            .get("message")
            .and_then(rich::RichDocument::parse_rich_message)
            .map(|doc| doc.summarize(120))
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "Rich message".to_owned());
    }
    content_friendly_label(content, is_outgoing).unwrap_or_else(|| content_text(content).0)
}
/// Format a call duration in seconds as `m:ss`, or `h:mm:ss` when at least an hour.
fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}
/// A readable label for a `messageCall` content object; never includes ids, names or
/// user data. `discard_reason_type` is the `@type` of the `callDiscardReason` (e.g.
/// `callDiscardReasonMissed`); unknown/empty types fall through to the base label.
pub(crate) fn call_label(
    is_video: bool,
    is_outgoing: bool,
    discard_reason_type: &str,
    duration: i64,
) -> String {
    if discard_reason_type == "callDiscardReasonMissed" {
        let label = match (is_video, is_outgoing) {
            (false, true) => "Cancelled call",
            (false, false) => "Missed call",
            (true, true) => "Cancelled video call",
            (true, false) => "Missed video call",
        };
        return label.to_string();
    }
    if discard_reason_type == "callDiscardReasonDeclined" {
        return if is_video {
            "Declined video call".to_string()
        } else {
            "Declined call".to_string()
        };
    }
    let base = match (is_outgoing, is_video) {
        (true, false) => "Outgoing call",
        (false, false) => "Incoming call",
        (true, true) => "Outgoing video call",
        (false, true) => "Incoming video call",
    };
    if duration > 0 {
        format!("{base} ({})", format_duration(duration))
    } else {
        base.to_string()
    }
}
/// A readable label for a `messageStory` content object; never includes ids/names.
pub(crate) fn story_label(via_mention: bool) -> String {
    if via_mention {
        "Story mention".to_string()
    } else {
        "Story".to_string()
    }
}
/// The content label for content whose display depends on message-level state (calls
/// need `is_outgoing`, stories need `via_mention`). Returns `None` for content that
/// keeps the generic [`content_text`] label, so a caller can fall back to it.
pub(crate) fn content_friendly_label(content: &Value, is_outgoing: bool) -> Option<String> {
    match type_str(content)? {
        "messageCall" => Some(call_label(
            bool_at(content, "is_video").unwrap_or(false),
            is_outgoing,
            content
                .get("discard_reason")
                .and_then(|r| r.get("@type"))
                .and_then(Value::as_str)
                .unwrap_or(""),
            i64_at(content, "duration").unwrap_or(0),
        )),
        "messageStory" => Some(story_label(
            bool_at(content, "via_mention").unwrap_or(false),
        )),
        _ => None,
    }
}
fn extract_messages(value: &Value) -> Option<Vec<Message>> {
    value.as_array()?.iter().map(message_from).collect()
}
#[cfg(test)]
#[test]
fn unavailable_rich_content_is_not_a_blank_message() {
    let content = serde_json::json!({
        "@type": "messageRichMessage",
        "message": {"@type": "richMessage", "blocks": []}
    });
    assert_eq!(content_text(&content).0, "Rich message preview unavailable");
    assert_eq!(content_label(&content, false), "Rich message");
}
#[cfg(test)]
#[test]
fn screenshot_and_timer_service_notices_are_resolved() {
    let shot = serde_json::json!({
        "@type": "message",
        "id": 1,
        "chat_id": 5,
        "date": 1,
        "content": {"@type": "messageScreenshotTaken"},
    });
    let m = message_from(&shot).expect("screenshot message must parse");
    assert_eq!(m.service_notice.as_deref(), Some("took a screenshot!"));
    let timer = serde_json::json!({
        "@type": "message",
        "id": 2,
        "chat_id": 5,
        "date": 1,
        "content": {"@type": "messageChatSetMessageAutoDeleteTime", "message_auto_delete_time": 60},
    });
    let m = message_from(&timer).expect("timer message must parse");
    assert_eq!(
        m.service_notice.as_deref(),
        Some("set the self-destruct timer to 1 minute")
    );
    // An ordinary text message carries no service notice.
    let text = serde_json::json!({
        "@type": "message",
        "id": 3,
        "chat_id": 5,
        "date": 1,
        "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}},
    });
    let m = message_from(&text).expect("text message must parse");
    assert!(m.service_notice.is_none());
}
#[cfg(test)]
#[test]
fn malformed_history_is_not_an_empty_page() {
    for payload in ["null", "{}", "[{}]"] {
        let raw = format!(r#"{{"@type":"messages","@extra":"history","messages":{payload}}}"#);
        assert!(matches!(
            parse_update(&raw),
            Some(TgEvent::Reply {
                result: ReplyResult::Empty,
                ..
            })
        ));
    }
}
#[cfg(test)]
#[test]
fn confirmed_remote_outgoing_updates_are_not_local_send_attempts() {
    let raw = |state: &str| {
        format!(
            r#"{{"@type":"updateNewMessage","message":{{"id":1,"chat_id":2,"is_outgoing":true,"sending_state":{state}}}}}"#
        )
    };
    assert!(matches!(
        parse_update(&raw("null")),
        Some(TgEvent::NewMessage(m)) if m.is_outgoing
    ));
    assert!(
        parse_update(&raw(r#"{"@type":"messageSendingStatePending"}"#))
            .is_some_and(|ev| { matches!(ev, TgEvent::OutgoingMessage(_)) }),
        "a pending local send attempt surfaces as an early OutgoingMessage (not a NewMessage)"
    );
}
fn extract_ids(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .map(|arr| arr.iter().filter_map(val_i64).collect())
        .unwrap_or_default()
}
// ---------------------------------------------------- int64 / int53 handling
/// Accepts an int64 either as a JSON number or as a JSON string, as TDLib may
/// emit either.
fn val_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
fn i64_at(v: &Value, key: &str) -> Option<i64> {
    val_i64(v.get(key)?)
}
fn i32_at(v: &Value, key: &str) -> Option<i32> {
    val_i64(v.get(key)?).map(|n| n as i32)
}
fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}
fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}
fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}
/// TDLib `bytes` fields are base64-encoded JSON strings; decode them. Fails
/// closed (None) on any malformed payload.
fn bytes_at(v: &Value, key: &str) -> Option<Vec<u8>> {
    let encoded = v.get(key)?.as_str()?;
    super::base64::decode(encoded)
}
fn string_list(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
    )
}
fn str_or_empty(v: &Value, key: &str) -> String {
    str_at(v, key).unwrap_or("").to_string()
}
/// Parse a `call` payload out of an `updateCall`. Fails closed (drops the update)
/// if the `call`/`state` object is malformed, so a bad update never panics.
fn parse_call_update(v: &Value) -> Option<Box<super::model::CallInfo>> {
    let call = v.get("call")?;
    let id = i32_at(call, "id")?;
    let user_id = i64_at(call, "user_id")?;
    let state = parse_call_state(call.get("state")?)?;
    Some(Box::new(super::model::CallInfo {
        id,
        unique_id: i64_at(call, "unique_id").unwrap_or(0),
        user_id,
        is_outgoing: bool_at(call, "is_outgoing").unwrap_or(false),
        is_video: bool_at(call, "is_video").unwrap_or(false),
        state,
    }))
}
fn parse_call_state(state: &Value) -> Option<super::model::CallState> {
    match type_str(state)? {
        "callStatePending" => Some(super::model::CallState::Pending {
            is_created: bool_at(state, "is_created").unwrap_or(false),
            is_received: bool_at(state, "is_received").unwrap_or(false),
        }),
        "callStateExchangingKeys" => Some(super::model::CallState::ExchangingKeys),
        "callStateReady" => Some(super::model::CallState::Ready(parse_call_ready(state))),
        "callStateHangingUp" => Some(super::model::CallState::HangingUp),
        "callStateDiscarded" => Some(super::model::CallState::Discarded {
            reason: parse_discard_reason(state.get("reason")),
        }),
        "callStateError" => Some(super::model::CallState::Error),
        _ => None,
    }
}
/// Parse the `callStateReady` payload. Fields are read leniently (missing
/// numerics default, missing lists default empty) so a legitimate ready state is
/// never dropped over an absent optional field.
fn parse_call_ready(state: &Value) -> super::model::CallReady {
    super::model::CallReady {
        protocol: parse_call_protocol(state.get("protocol")).unwrap_or_default(),
        servers: parse_call_servers(state.get("servers")).unwrap_or_default(),
        config: str_or_empty(state, "config"),
        encryption_key: bytes_at(state, "encryption_key").unwrap_or_default(),
        emojis: string_list(state.get("emojis")).unwrap_or_default(),
        allow_p2p: bool_at(state, "allow_p2p").unwrap_or(false),
        custom_parameters: str_or_empty(state, "custom_parameters"),
    }
}
fn parse_call_protocol(protocol: Option<&Value>) -> Option<super::model::CallProtocol> {
    let protocol = protocol?;
    Some(super::model::CallProtocol {
        udp_p2p: bool_at(protocol, "udp_p2p").unwrap_or(false),
        udp_reflector: bool_at(protocol, "udp_reflector").unwrap_or(false),
        min_layer: i32_at(protocol, "min_layer").unwrap_or(65),
        max_layer: i32_at(protocol, "max_layer").unwrap_or(92),
        library_versions: string_list(protocol.get("library_versions")).unwrap_or_default(),
    })
}
fn parse_call_servers(servers: Option<&Value>) -> Option<Vec<super::model::CallServerInfo>> {
    let arr = servers?.as_array()?;
    Some(arr.iter().filter_map(parse_call_server).collect())
}
fn parse_call_server(server: &Value) -> Option<super::model::CallServerInfo> {
    let server_type = server.get("type");
    let (username, password, turn, stun, tcp, peer_tag) = parse_call_server_type(server_type)
        .unwrap_or((None, None, false, false, false, Vec::new()));
    Some(super::model::CallServerInfo {
        id: i64_at(server, "id").unwrap_or(0),
        ipv4: str_or_empty(server, "ip_address"),
        ipv6: str_or_empty(server, "ipv6_address"),
        port: i32_at(server, "port").unwrap_or(0) as u16,
        username,
        password,
        turn,
        stun,
        tcp,
        peer_tag,
    })
}
/// The `(username, password, turn, stun, tcp, peer_tag)` parts decoded from a TDLib
/// `callServerType*` object. Factored into an alias because the tuple is long and
/// appears in a return type (keeps `clippy::type_complexity` quiet).
type CallServerTypeParts = (Option<String>, Option<String>, bool, bool, bool, Vec<u8>);

fn parse_call_server_type(server_type: Option<&Value>) -> Option<CallServerTypeParts> {
    match server_type.and_then(type_str) {
        Some("callServerTypeWebrtc") => {
            let t = server_type?;
            Some((
                str_at(t, "username").map(String::from),
                str_at(t, "password").map(String::from),
                bool_at(t, "supports_turn").unwrap_or(false),
                bool_at(t, "supports_stun").unwrap_or(false),
                false,
                Vec::new(),
            ))
        }
        Some("callServerTypeTelegramReflector") => {
            let t = server_type?;
            let is_tcp = bool_at(t, "is_tcp").unwrap_or(false);
            Some((
                None,
                None,
                true,
                false,
                is_tcp,
                bytes_at(t, "peer_tag").unwrap_or_default(),
            ))
        }
        _ => Some((None, None, false, false, false, Vec::new())),
    }
}
fn parse_discard_reason(reason: Option<&Value>) -> super::model::CallDiscardReason {
    match reason.and_then(type_str) {
        Some("callDiscardReasonMissed") => super::model::CallDiscardReason::Missed,
        Some("callDiscardReasonDeclined") => super::model::CallDiscardReason::Declined,
        Some("callDiscardReasonDisconnected") => super::model::CallDiscardReason::Disconnected,
        Some("callDiscardReasonHungUp") => super::model::CallDiscardReason::HungUp,
        Some("callDiscardReasonUpgradeToGroupCall") => {
            super::model::CallDiscardReason::UpgradeToGroupCall
        }
        _ => super::model::CallDiscardReason::Empty,
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn call_label_covers_every_branch() {
        // Base labels (no discard reason, no duration).
        assert_eq!(super::call_label(false, true, "", 0), "Outgoing call");
        assert_eq!(super::call_label(false, false, "", 0), "Incoming call");
        assert_eq!(super::call_label(true, true, "", 0), "Outgoing video call");
        assert_eq!(super::call_label(true, false, "", 0), "Incoming video call");
        // Missed: incoming -> Missed, outgoing -> Cancelled.
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonMissed", 0),
            "Cancelled call"
        );
        assert_eq!(
            super::call_label(false, false, "callDiscardReasonMissed", 0),
            "Missed call"
        );
        assert_eq!(
            super::call_label(true, true, "callDiscardReasonMissed", 0),
            "Cancelled video call"
        );
        assert_eq!(
            super::call_label(true, false, "callDiscardReasonMissed", 0),
            "Missed video call"
        );
        // Declined: same string both directions.
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonDeclined", 30),
            "Declined call"
        );
        assert_eq!(
            super::call_label(false, false, "callDiscardReasonDeclined", 30),
            "Declined call"
        );
        assert_eq!(
            super::call_label(true, true, "callDiscardReasonDeclined", 30),
            "Declined video call"
        );
        // Duration formatting: 0, 59, 61, 3600, 3725.
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonHungUp", 0),
            "Outgoing call"
        );
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonHungUp", 59),
            "Outgoing call (0:59)"
        );
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonHungUp", 61),
            "Outgoing call (1:01)"
        );
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonHungUp", 3600),
            "Outgoing call (1:00:00)"
        );
        assert_eq!(
            super::call_label(false, true, "callDiscardReasonHungUp", 3725),
            "Outgoing call (1:02:05)"
        );
        // Unknown / other discard reasons with duration fall through to the base label.
        assert_eq!(
            super::call_label(true, false, "callDiscardReasonDisconnected", 95),
            "Incoming video call (1:35)"
        );
        assert_eq!(
            super::call_label(false, false, "callDiscardReasonUpgradeToGroupCall", 10),
            "Incoming call (0:10)"
        );
        assert_eq!(
            super::call_label(false, true, "someUnknownReason", 5),
            "Outgoing call (0:05)"
        );
    }
    #[test]
    fn story_label_marks_mentions() {
        assert_eq!(super::story_label(false), "Story");
        assert_eq!(super::story_label(true), "Story mention");
    }
    #[test]
    fn forum_topic_replies_are_not_claimed_by_favorites_or_filing() {
        for kind in ["forumTopics", "ok", "error"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzft1a"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::ForumTopics(r)) if r == raw)
            );
        }
    }

    #[test]
    fn reaction_replies_are_not_claimed_by_resend() {
        for kind in ["availableReactions", "ok", "error"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzra1"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::Reactions(r)) if r == raw)
            );
        }
    }
    /// The `utc_time_offset` option drives the scheduled-queue reschedule form. A valid integer
    /// within ±14h is parsed; a malformed / out-of-range value yields `None` (unknown).
    #[test]
    fn parses_utc_time_offset_option() {
        let raw = serde_json::json!({
            "@type":"updateOption",
            "name":"utc_time_offset",
            "value":{"@type":"optionValueInteger","value":3600},
        })
        .to_string();
        assert!(matches!(
            super::parse_update(&raw),
            Some(super::TgEvent::UtcTimeOffset(Some(3600)))
        ));
        // Negative offsets are valid (west of UTC).
        let west = serde_json::json!({
            "@type":"updateOption",
            "name":"utc_time_offset",
            "value":{"@type":"optionValueInteger","value":-5 * 3600},
        })
        .to_string();
        assert!(matches!(
            super::parse_update(&west),
            Some(super::TgEvent::UtcTimeOffset(Some(-18_000)))
        ));
        // A different option name is ignored (not an event).
        let other = serde_json::json!({
            "@type":"updateOption",
            "name":"notification_settings",
            "value":{"@type":"optionValueInteger","value":3600},
        })
        .to_string();
        assert!(super::parse_update(&other).is_none());
    }
    #[test]
    fn utc_time_offset_rejects_malformed_and_out_of_range() {
        // Out of range: beyond ±14h.
        let too_far = serde_json::json!({
            "@type":"updateOption",
            "name":"utc_time_offset",
            "value":{"@type":"optionValueInteger","value":15 * 3600},
        })
        .to_string();
        assert!(matches!(
            super::parse_update(&too_far),
            Some(super::TgEvent::UtcTimeOffset(None))
        ));
        // Malformed: missing the integer value.
        let missing = serde_json::json!({
            "@type":"updateOption",
            "name":"utc_time_offset",
            "value":{"@type":"optionValueInteger"},
        })
        .to_string();
        assert!(matches!(
            super::parse_update(&missing),
            Some(super::TgEvent::UtcTimeOffset(None))
        ));
        // Malformed: not an optionValueInteger.
        let wrong = serde_json::json!({
            "@type":"updateOption",
            "name":"utc_time_offset",
            "value":{"@type":"optionValueString","value":"3600"},
        })
        .to_string();
        assert!(matches!(
            super::parse_update(&wrong),
            Some(super::TgEvent::UtcTimeOffset(None))
        ));
    }
    /// The generic `fz:` prefix is emitted by `TdClient::fresh_extra`; every `fz…` lane
    /// tag must be NEITHER a prefix of, NOR prefixed by, `fz:` (or they would steal each
    /// other's replies). Also assert `fzbm`/`fzbr` do not collide with any sibling lane.
    #[test]
    fn fzbm_and_fzbr_do_not_collide_with_existing_prefixes() {
        let lane_tags: &[&str] = &[
            "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp",
            "fzci", "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzib", "fzkb", "fzma", "fzcl", "fzcm",
            "fzcf", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw", "fzx", "fzce", "fztg", "fzra",
            "fzbm", "fzbr", "fzbot", "fzpe", "fzfs", "fzys", "fzyx",
        ];
        // The generic `fz:` prefix must never be prefixed by, nor prefix, any lane tag.
        for &tag in lane_tags {
            assert!(
                !tag.starts_with("fz:") && !"fz:".starts_with(tag),
                "`fz:` collides with lane tag {tag}"
            );
        }
        // The two new Mini App tags must not collide with any sibling lane tag.
        let others: Vec<&str> = lane_tags
            .iter()
            .copied()
            .filter(|t| *t != "fzbm" && *t != "fzbr")
            .collect();
        for new in ["fzbm", "fzbr"] {
            for &k in &others {
                assert!(
                    !k.starts_with(new) && !new.starts_with(k),
                    "{new} collides with existing lane tag {k}"
                );
            }
        }
    }
    /// The media-lane prefixes must route raw replies to their exact controllers and never
    /// be claimed by the generic text/mini-app lanes.
    #[test]
    fn media_prefixes_route_to_their_controllers() {
        type LaneCtor = fn(String) -> super::TgEvent;
        let lanes: [(&str, &str, LaneCtor); 4] = [
            ("fzmd0", "ComposeMedia", super::TgEvent::ComposeMedia),
            ("fzup1", "Transfers", super::TgEvent::Transfers),
            ("fzdl2", "Downloads", super::TgEvent::Downloads),
            ("fzyt3", "YouTube", super::TgEvent::YouTube),
        ];
        for (extra, name, ctor) in lanes {
            let raw = serde_json::json!({"@type": "ok", "@extra": extra}).to_string();
            let ev = super::parse_update(&raw)
                .unwrap_or_else(|| panic!("`{extra}` ({name}) must parse"));
            let expected = ctor(raw.clone());
            assert_eq!(
                std::mem::discriminant(&ev),
                std::mem::discriminant(&expected),
                "prefix `{extra}` must route to {name}"
            );
        }
    }
    /// Story updates and the `fzys` correlated reply lane route to the story events,
    /// and neither a malformed story update nor a near-miss `fzys` token is mis-claimed.
    #[test]
    fn story_updates_route_and_fzys_is_exact() {
        // `updateStory` routes to the typed Story event.
        let raw = r#"{"@type":"updateStory","story":{"@type":"story","poster_chat_id":"42","id":6,"date":6,"is_being_edited":false,"is_edited":false,"is_posted_to_chat_page":false,"is_visible_only_for_self":false,"can_be_replied":true,"can_be_deleted":true,"can_be_edited":true,"can_be_forwarded":true,"can_be_replied":true,"can_set_privacy_settings":true,"can_toggle_is_posted_to_chat_page":true,"can_get_statistics":true,"can_get_interactions":true,"has_expired_viewers":false,"repost_info":{"@type":"storyRepostInfo","origin":{"@type":"storyOriginPublicChat","chat_id":1,"author_signature":""},"is_content_modified":false},"interaction_info":{"@type":"storyInteractionInfo","view_count":5,"forward_count":0,"reaction_count":0,"recent_viewer_user_ids":[]},"chosen_reaction_type":{"@type":"reactionTypeEmoji","emoji":"\u2764"},"privacy_settings":{"@type":"storyPrivacySettingsCloseFriends"},"content":{"@type":"storyContentPhoto","photo":{"sizes":[{"type":"a","width":100,"height":80,"photo":{"id":9}}]}},"caption":{"@type":"formattedText","text":"hi","entities":[]},"music":{},"album_ids":[]}}"#;
        match super::parse_update(raw) {
            Some(super::TgEvent::Story(s)) => {
                assert_eq!(s.poster_chat_id, 42);
                assert_eq!(s.id, 6);
                assert_eq!(
                    s.chosen_reaction_type,
                    Some(crate::telegram::reactions::Reaction::Emoji(
                        "\u{2764}".into()
                    ))
                );
                assert_eq!(s.caption, "hi");
            }
            other => panic!("updateStory must route to Story, got {other:?}"),
        }
        // A malformed `updateStory` (no `story`) is dropped rather than panicking.
        assert!(super::parse_update(r#"{"@type":"updateStory"}"#).is_none());
        // `updateStoryDeleted` routes to the typed removal event.
        assert!(matches!(
            super::parse_update(
                r#"{"@type":"updateStoryDeleted","story_poster_chat_id":"7","story_id":5}"#
            ),
            Some(super::TgEvent::StoryDeleted {
                chat_id: 7,
                story_id: 5
            })
        ));
        // `updateChatActiveStories` routes to the typed active-stories event.
        assert!(matches!(
            super::parse_update(
                r#"{"@type":"updateChatActiveStories","active_stories":{"@type":"chatActiveStories","chat_id":"9","list":{"@type":"storyListMain"},"order":1,"can_be_archived":false,"max_read_story_id":0,"stories":[{"@type":"storyInfo","story_id":3,"date":3,"is_for_close_friends":false}]}}"#
            ),
            Some(super::TgEvent::ActiveStories(_))
        ));
        // `updateStoryListChatCount` routes to the typed count event.
        assert!(matches!(
            super::parse_update(
                r#"{"@type":"updateStoryListChatCount","story_list":{"@type":"storyListMain"},"chat_count":4}"#
            ),
            Some(super::TgEvent::StoryListChatCount {
                chat_count: 4,
                is_main_list: true
            })
        ));
        // A genuine `fzys` + hex token routes only to the story lane.
        assert!(matches!(
            super::parse_update(r#"{"@type":"ok","@extra":"fzys0"}"#),
            Some(super::TgEvent::Stories(_))
        ));
        // A bare base `fzys`, a non-hex tail, and a sibling prefix must NOT be claimed
        // by the story lane, and must fall to the generic Reply lane instead.
        for extra in ["fzys", "fzysz", "fzysx", "fzs0", "fz0"] {
            let raw = format!(r#"{{"@type":"ok","@extra":"{extra}"}}"#);
            let ev = super::parse_update(&raw).unwrap_or_else(|| panic!("`{extra}` must parse"));
            assert!(
                !matches!(ev, super::TgEvent::Stories(_)),
                "`{extra}` must not be claimed by the story lane"
            );
            assert!(
                matches!(ev, super::TgEvent::Reply { extra: ref e, .. } if e == extra),
                "`{extra}` must route to the generic Reply lane"
            );
        }
    }
    /// The `updateStoryPostSucceeded` / `updateStoryPostFailed` updates route to the new
    /// story-post marker events (the session surfaces a generic notice, never server text).
    #[test]
    fn d4_story_post_updates_route() {
        let ok = r#"{"@type":"updateStoryPostSucceeded","story":{"@type":"story","poster_chat_id":"7","id":1,"date":6,"is_being_posted":false,"is_being_edited":false,"is_edited":false,"is_posted_to_chat_page":false,"is_visible_only_for_self":false,"can_be_replied":false,"can_be_deleted":true,"can_get_interactions":true,"content":{"@type":"storyContentPhoto","photo":{"sizes":[{"type":"a","width":100,"height":80,"photo":{"id":9}}]}},"caption":{"@type":"formattedText","text":"hi","entities":[]}},"old_story_id":0}"#;
        match super::parse_update(ok) {
            Some(super::TgEvent::StoryPostSucceeded(s)) => {
                assert_eq!(s.id, 1);
                assert_eq!(s.poster_chat_id, 7);
                assert!(s.can_be_deleted);
                assert!(s.can_get_interactions);
            }
            other => {
                panic!("updateStoryPostSucceeded must route to StoryPostSucceeded, got {other:?}")
            }
        }
        let failed = r#"{"@type":"updateStoryPostFailed","story":{"@type":"story","poster_chat_id":"7","id":2},"error":{"@type":"error","code":5,"message":"oops"},"error_type":{"@type":"canPostStoryResultPremiumNeeded"}}"#;
        assert!(matches!(
            super::parse_update(failed),
            Some(super::TgEvent::StoryPostFailed)
        ));
        // A malformed succeeded update (no story) is dropped.
        assert!(super::parse_update(r#"{"@type":"updateStoryPostSucceeded"}"#).is_none());
    }

    /// The `fzau` sign-in lane must claim only its own canonical-hex tokens, and never be
    /// stolen by — or steal from — a sibling/successor prefix (resend) or a non-canonical
    /// near-miss.
    #[test]
    fn auth_prefix_is_exact_and_does_not_steal_or_get_stolen() {
        // A genuine `fzau` + hex token routes only to the sign-in lane.
        let raw = serde_json::json!({"@type":"ok", "@extra":"fzau0"}).to_string();
        assert!(matches!(
            super::parse_update(&raw),
            Some(super::TgEvent::AuthReply(r)) if r == raw
        ));
        // A base-`fzau` (no hex tail), a non-hex tail, and the sibling resend prefix must
        // NOT be claimed as a sign-in reply, and must instead fall to the generic Reply
        // lane. (`fzsc`/`fzas`/`fzpx` are claimed by their own dedicated lanes, so they
        // are covered by `proxy_and_active_sessions_prefixes_are_exact` and
        // `secret_chat_prefix_is_exact_and_does_not_steal_or_get_stolen`.)
        for extra in [
            "fzau",  // no tail
            "fzaug", // non-hex tail
            "fzs0",  // resend/scheduled reservoir
        ] {
            let raw = serde_json::json!({"@type":"ok", "@extra": extra}).to_string();
            let ev = super::parse_update(&raw).unwrap_or_else(|| panic!("`{extra}` must parse"));
            assert!(
                !matches!(ev, super::TgEvent::AuthReply(_)),
                "`{extra}` must not be claimed by the sign-in lane"
            );
            assert!(
                matches!(ev, super::TgEvent::Reply { extra: ref e, .. } if e == extra),
                "`{extra}` must route to the generic Reply lane"
            );
        }
    }
    /// The `fzpx`/`fzas` lanes must claim only their canonical-hex tokens and never be
    /// stolen by — or steal from — a sibling prefix (resend `fzs`, the `fza` family, or
    /// a non-canonical near-miss).
    #[test]
    fn proxy_and_active_sessions_prefixes_are_exact() {
        // Genuine tokens route to their dedicated controller lanes.
        let proxy_raw = serde_json::json!({"@type":"ok","@extra":"fzpx0"}).to_string();
        assert!(matches!(
            super::parse_update(&proxy_raw),
            Some(super::TgEvent::ProxyReply(r)) if r == proxy_raw
        ));
        let sessions_raw = serde_json::json!({"@type":"ok","@extra":"fzas0"}).to_string();
        assert!(matches!(
            super::parse_update(&sessions_raw),
            Some(super::TgEvent::ActiveSessionsReply(r)) if r == sessions_raw
        ));
        // Near-misses and sibling prefixes must not be claimed by either controller lane.
        // `fza0` belongs to the message-action lane (`is_action_extra`), and `fzau0` to
        // the sign-in lane, so both are asserted separately below.
        for extra in ["fzpx", "fzpxz", "fzp0", "fzs0", "fzas", "fzasz"] {
            let raw = serde_json::json!({"@type":"ok","@extra": extra}).to_string();
            let ev = super::parse_update(&raw).unwrap_or_else(|| panic!("`{extra}` must parse"));
            assert!(
                !matches!(ev, super::TgEvent::ProxyReply(_))
                    && !matches!(ev, super::TgEvent::ActiveSessionsReply(_)),
                "`{extra}` must not be claimed by proxy/active-sessions lanes"
            );
            assert!(
                matches!(ev, super::TgEvent::Reply { extra: ref e, .. } if e == extra),
                "`{extra}` must route to the generic Reply lane"
            );
        }
        // The `fza` family must never be claimed by the proxy/active-sessions lanes: the
        // sign-in sibling `fzau` stays on the sign-in lane, and a bare `fza0` action token
        // stays on the message-action lane.
        let au_raw = serde_json::json!({"@type":"ok","@extra":"fzau0"}).to_string();
        assert!(matches!(
            super::parse_update(&au_raw),
            Some(super::TgEvent::AuthReply(_))
        ));
        let action_raw = serde_json::json!({"@type":"ok","@extra":"fza0"}).to_string();
        let ev = super::parse_update(&action_raw).unwrap();
        assert!(
            matches!(ev, super::TgEvent::Actions(_)),
            "`fza0` must route to the message-action lane, not proxy/active-sessions"
        );
    }
    /// The `fzsc` secret-chat lane must claim only its canonical-hex tokens and never be
    /// stolen by — or steal from — a sibling prefix (resend `fzs`, sign-in `fzau`,
    /// active sessions `fzas`, or a non-canonical near-miss).
    #[test]
    fn secret_chat_prefix_is_exact_and_does_not_steal_or_get_stolen() {
        // A genuine `fzsc` + hex token routes only to the secret-chat lane.
        let raw = serde_json::json!({"@type":"ok", "@extra":"fzsc0"}).to_string();
        assert!(matches!(
            super::parse_update(&raw),
            Some(super::TgEvent::SecretChatReply(r)) if r == raw
        ));
        // Near-misses and sibling prefixes must not be claimed by the secret-chat lane.
        for extra in ["fzsc", "fzscz", "fzs0", "fzau0", "fzas0"] {
            let raw = serde_json::json!({"@type":"ok","@extra": extra}).to_string();
            let ev = super::parse_update(&raw).unwrap_or_else(|| panic!("`{extra}` must parse"));
            assert!(
                !matches!(ev, super::TgEvent::SecretChatReply(_)),
                "`{extra}` must not be claimed by the secret-chat lane"
            );
            let expected = match extra {
                "fzau0" => Some(super::TgEvent::AuthReply(extra.to_string())),
                "fzas0" => Some(super::TgEvent::ActiveSessionsReply(extra.to_string())),
                _ => None,
            };
            if let Some(exp) = expected {
                assert_eq!(
                    std::mem::discriminant(&ev),
                    std::mem::discriminant(&exp),
                    "`{extra}` must route to its own lane"
                );
            } else {
                assert!(
                    matches!(ev, super::TgEvent::Reply { extra: ref e, .. } if e == extra),
                    "`{extra}` must route to the generic Reply lane"
                );
            }
        }
        // A genuine `updateSecretChat` update routes to the secret-chat update variant.
        let update = serde_json::json!({
            "@type": "updateSecretChat",
            "secret_chat": {"@type": "secretChat", "id": 42, "user_id": 7},
        })
        .to_string();
        let ev = super::parse_update(&update).expect("updateSecretChat must parse");
        assert!(matches!(ev, super::TgEvent::SecretChat(_)));
    }
    #[test]
    fn media_album_id_is_parsed_and_zero_when_absent() {
        let with_album = serde_json::json!({
            "@type": "message",
            "id": 1,
            "chat_id": 5,
            "date": 1,
            "media_album_id": "1234567890123456",
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}},
        });
        let msg = super::message_from(&with_album).unwrap();
        assert_eq!(msg.media_album_id, 1234567890123456);
        let without = serde_json::json!({
            "@type": "message",
            "id": 2,
            "chat_id": 5,
            "date": 1,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}},
        });
        let msg = super::message_from(&without).unwrap();
        assert_eq!(msg.media_album_id, 0);
    }
    #[test]
    fn message_from_parses_edit_date_and_defaults_zero() {
        let with = serde_json::json!({
            "@type":"message","id":1,"chat_id":5,"date":100,"edit_date":200,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&with).unwrap();
        assert_eq!(m.edit_date, 200);
        let without = serde_json::json!({
            "@type":"message","id":2,"chat_id":5,"date":100,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&without).unwrap();
        assert_eq!(m.edit_date, 0);
    }
    /// A minimal message object carrying `forward_info` with the given origin and date.
    fn forwarded(origin: serde_json::Value, date: i64) -> serde_json::Value {
        serde_json::json!({
            "@type":"message","id":1,"chat_id":5,"date":100,
            "forward_info":{"@type":"messageForwardInfo","origin":origin,"date":date},
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        })
    }
    #[test]
    fn message_from_parses_user_forward_origin() {
        let raw = forwarded(
            serde_json::json!({"@type":"messageOriginUser","sender_user_id":42}),
            300,
        );
        let m = super::message_from(&raw).unwrap();
        let origin = m.forward_origin.expect("forward origin present");
        assert_eq!(origin.date, 300);
        assert!(matches!(
            origin.kind,
            super::ForwardOriginKind::User { user_id: 42 }
        ));
    }
    #[test]
    fn message_from_parses_hidden_user_forward_origin() {
        let raw = forwarded(
            serde_json::json!({"@type":"messageOriginHiddenUser","sender_name":"Private"}),
            301,
        );
        let m = super::message_from(&raw).unwrap();
        let origin = m.forward_origin.unwrap();
        assert_eq!(origin.date, 301);
        match origin.kind {
            super::ForwardOriginKind::HiddenUser { name } => assert_eq!(name, "Private"),
            _ => panic!("wrong origin kind"),
        }
    }
    #[test]
    fn message_from_parses_chat_forward_origin() {
        let raw = forwarded(
            serde_json::json!({
                "@type":"messageOriginChat","sender_chat_id":-100,"author_signature":"Moderator"
            }),
            302,
        );
        let m = super::message_from(&raw).unwrap();
        let origin = m.forward_origin.unwrap();
        assert_eq!(origin.date, 302);
        match origin.kind {
            super::ForwardOriginKind::Chat {
                chat_id,
                author_signature,
            } => {
                assert_eq!(chat_id, -100);
                assert_eq!(author_signature, "Moderator");
            }
            _ => panic!("wrong origin kind"),
        }
    }
    #[test]
    fn message_from_parses_channel_forward_origin() {
        let raw = forwarded(
            serde_json::json!({
                "@type":"messageOriginChannel","chat_id":-200,"message_id":300,
                "author_signature":"Admin"
            }),
            303,
        );
        let m = super::message_from(&raw).unwrap();
        let origin = m.forward_origin.unwrap();
        assert_eq!(origin.date, 303);
        match origin.kind {
            super::ForwardOriginKind::Channel {
                chat_id,
                message_id,
                author_signature,
            } => {
                assert_eq!(chat_id, -200);
                assert_eq!(message_id, 300);
                assert_eq!(author_signature, "Admin");
            }
            _ => panic!("wrong origin kind"),
        }
    }
    #[test]
    fn message_from_unknown_forward_origin_is_none() {
        let raw = forwarded(
            serde_json::json!({"@type":"messageOriginSomething","x":1}),
            304,
        );
        let m = super::message_from(&raw).unwrap();
        assert!(m.forward_origin.is_none());
    }
    #[test]
    fn message_from_parses_interaction_counts_with_and_without_reply_info() {
        let with_reply = serde_json::json!({
            "@type":"message","id":1,"chat_id":5,"date":100,
            "interaction_info":{"@type":"messageInteractionInfo","view_count":10,"forward_count":2,
                "reply_info":{"@type":"messageReplyInfo","reply_count":3}},
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&with_reply).unwrap();
        assert_eq!(m.views, Some(10));
        assert_eq!(m.forwards, Some(2));
        assert_eq!(m.reply_count, Some(3));
        let no_reply = serde_json::json!({
            "@type":"message","id":2,"chat_id":5,"date":100,
            "interaction_info":{"@type":"messageInteractionInfo","view_count":5,"forward_count":1},
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&no_reply).unwrap();
        assert_eq!(m.views, Some(5));
        assert_eq!(m.forwards, Some(1));
        assert_eq!(m.reply_count, None);
    }
    #[test]
    fn message_from_without_metadata_uses_defaults() {
        let raw = serde_json::json!({
            "@type":"message","id":1,"chat_id":5,"date":100,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&raw).unwrap();
        assert_eq!(m.edit_date, 0);
        assert!(m.forward_origin.is_none());
        assert_eq!(m.views, None);
        assert_eq!(m.forwards, None);
        assert_eq!(m.reply_count, None);
        assert_eq!(m.author_signature, "");
        assert_eq!(m.via_bot_user_id, 0);
    }
    #[test]
    fn message_from_parses_unread_reactions_state() {
        let empty = serde_json::json!({
            "@type":"message","id":1,"chat_id":5,"date":100,
            "unread_reactions":[],
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&empty).unwrap();
        assert_eq!(m.unread_reaction_state, UnreadReactionState::Clear);
        assert!(
            m.reactions.is_none(),
            "server reactions are not conflated with the unread-reaction marker"
        );
        let reacted = serde_json::json!({
            "@type":"message","id":2,"chat_id":5,"date":100,
            "unread_reactions":[{"@type":"unreadReaction","type":{"@type":"reactionTypeEmoji","emoji":"x"}}],
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&reacted).unwrap();
        assert_eq!(m.unread_reaction_state, UnreadReactionState::Unread);
        // A snapshot message carrying *server* reactions (`interaction_info.reactions`)
        // and an unread-reaction marker keeps the two fields independent: the parsed
        // reactions are populated while the per-message unread state is derived solely
        // from `unread_reactions`.
        let with_reactions = serde_json::json!({
            "@type":"message","id":5,"chat_id":5,"date":100,
            "unread_reactions":[],
            "interaction_info":{
                "reactions":{
                    "@type":"messageReactions",
                    "reactions":[
                        {"@type":"messageReaction","reaction":{"@type":"reactionTypeEmoji","emoji":"x"},"is_chosen":false,"total_count":1}
                    ]
                },
                "view_count":0,
                "forward_count":0,
                "reply_info":{"reply_count":0}
            },
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&with_reactions).unwrap();
        assert!(m.reactions.is_some(), "server reactions are parsed");
        assert_eq!(
            m.unread_reaction_state,
            UnreadReactionState::Clear,
            "the unread marker is derived from `unread_reactions`, not the server reactions"
        );
        // Missing field -> Unknown (a synthetic message carries no reaction metadata).
        let missing = serde_json::json!({
            "@type":"message","id":3,"chat_id":5,"date":100,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&missing).unwrap();
        assert_eq!(m.unread_reaction_state, UnreadReactionState::Unknown);
        // Malformed (non-array) field -> Unknown (fail closed).
        let malformed = serde_json::json!({
            "@type":"message","id":4,"chat_id":5,"date":100,
            "unread_reactions":7,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi"}},
        });
        let m = super::message_from(&malformed).unwrap();
        assert_eq!(m.unread_reaction_state, UnreadReactionState::Unknown);
    }
    #[test]
    fn update_message_edited_routes_edit_date() {
        let update = serde_json::json!({
            "@type":"updateMessageEdited","chat_id":5,"message_id":10,
            "edit_date":987,"reply_markup":{"@type":"replyMarkupInlineKeyboard","rows":[]},
        });
        let Some(super::TgEvent::EditedMessageMarkup {
            chat_id,
            message_id,
            edit_date,
            ..
        }) = super::parse_update(&update.to_string())
        else {
            panic!("not an edited-markup event")
        };
        assert_eq!(chat_id, 5);
        assert_eq!(message_id, 10);
        assert_eq!(edit_date, 987);
        // Absent edit_date defaults to 0.
        let no_date = serde_json::json!({
            "@type":"updateMessageEdited","chat_id":5,"message_id":11,
        });
        let Some(super::TgEvent::EditedMessageMarkup { edit_date, .. }) =
            super::parse_update(&no_date.to_string())
        else {
            panic!("not an edited-markup event")
        };
        assert_eq!(edit_date, 0);
    }
    #[test]
    fn update_message_interaction_info_routes_counts_and_reactions() {
        let update = serde_json::json!({
            "@type":"updateMessageInteractionInfo","chat_id":5,"message_id":10,
            "interaction_info":{"@type":"messageInteractionInfo","view_count":7,"forward_count":1,
                "reply_info":{"@type":"messageReplyInfo","reply_count":2},
                "reactions":{"@type":"messageReactions","reactions":[]}},
        });
        let Some(super::TgEvent::ReactionsUpdated {
            chat_id,
            message_id,
            views,
            forwards,
            reply_count,
            ..
        }) = super::parse_update(&update.to_string())
        else {
            panic!("not a reactions event")
        };
        assert_eq!(chat_id, 5);
        assert_eq!(message_id, 10);
        assert_eq!(views, Some(7));
        assert_eq!(forwards, Some(1));
        assert_eq!(reply_count, Some(2));
    }
    #[test]
    fn fzbm_replies_and_user_full_info_route_to_bot_menu() {
        // A correlated reply (any kind) carrying an fzbm token routes raw to BotMenu.
        for kind in ["userFullInfo", "webAppUrl", "error"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzbm42"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::BotMenu(r)) if r == raw),
                "{kind} must route to BotMenu"
            );
        }
        // An unsolicited updateUserFullInfo push routes to BotMenu even without a token.
        let raw = serde_json::json!({"@type":"updateUserFullInfo", "user_id":7,
            "user_full_info": {"@type":"userFullInfo", "bot_info":{"menu_button":{"text":"Menu","url":"https://b.example"}}}})
            .to_string();
        assert!(matches!(
            super::parse_update(&raw),
            Some(super::TgEvent::BotMenu(_))
        ));
    }
    #[test]
    fn fzbr_replies_route_to_bridge() {
        for kind in ["ok", "error", "customRequestResult", "webAppDataSend"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzbr7"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::Bridge(r)) if r == raw),
                "{kind} must route to Bridge"
            );
        }
        // A foreign prefix must never be claimed as a bridge reply.
        let m = serde_json::json!({"@type":"ok", "@extra":"fzbm42"}).to_string();
        assert!(matches!(
            super::parse_update(&m),
            Some(super::TgEvent::BotMenu(_))
        ));
    }
    #[test]
    fn custom_emoji_replies_route_raw_to_the_coordinator() {
        // Both the success (`stickers`) and the failure (`error`) reply kinds for a
        // custom-emoji metadata request must route raw to the coordinator.
        for kind in ["stickers", "error"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzce9"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::CustomEmoji(r)) if r == raw),
                "{kind} must route to CustomEmoji"
            );
        }
        // A foreign prefix is never claimed as custom-emoji (reaction replies still route
        // to Reactions, not CustomEmoji).
        let reaction = serde_json::json!({"@type":"ok", "@extra":"fzra1"}).to_string();
        assert!(matches!(
            super::parse_update(&reaction),
            Some(super::TgEvent::Reactions(_))
        ));
    }
    #[test]
    fn custom_emoji_byte_ranges_are_utf16_to_utf8_correct() {
        let msg = serde_json::json!({
            "@type":"message", "id":1, "chat_id":5, "date":100, "is_outgoing":false,
            "content":{
                "@type":"messageText",
                "text":{
                    "@type":"formattedText",
                    "text":"Hi 😀 there",
                    "entities":[
                        {"@type":"textEntity","offset":3,"length":2,"type":{
                            "@type":"textEntityTypeCustomEmoji","custom_emoji_id":123
                        }}
                    ]
                }
            }
        });
        let m = super::message_from(&msg).expect("message should parse");
        assert_eq!(m.custom_emoji.len(), 1);
        let span = &m.custom_emoji[0];
        assert_eq!(span.custom_emoji_id, 123);
        // The span byte range must slice exactly the custom-emoji scalar from `Message.text`,
        // converting the TDLib UTF-16 offset/length to UTF-8 byte indices.
        assert_eq!(&m.text[span.start..span.end], "😀");
    }
    #[test]
    fn content_edit_recomputes_custom_emoji_spans_against_new_text() {
        // A long text with a custom-emoji span at the multi-byte scalar 😀 (byte range [3,7)).
        let raw = r#"{
            "@type":"updateMessageContent",
            "chat_id":"5",
            "message_id":"10",
            "new_content":{
                "@type":"messageText",
                "text":{
                    "@type":"formattedText",
                    "text":"Hi 😀 there",
                    "entities":[
                        {"@type":"textEntity","offset":3,"length":2,"type":{
                            "@type":"textEntityTypeCustomEmoji","custom_emoji_id":123
                        }}
                    ]
                }
            }
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::ContentUpdated {
                text, custom_emoji, ..
            } => {
                assert_eq!(text, "Hi 😀 there");
                assert_eq!(custom_emoji.len(), 1);
                assert_eq!(&text[custom_emoji[0].start..custom_emoji[0].end], "😀");
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
        // Edit to a shorter multi-byte text with no custom emoji: the old span must be replaced
        // (never retained against the stale text, which would slice out of bounds).
        let short = r#"{
            "@type":"updateMessageContent",
            "chat_id":"5",
            "message_id":"10",
            "new_content":{"@type":"messageText","text":{"@type":"formattedText","text":"yé","entities":[]}}
        }"#;
        let ev2 = parse_update(short).unwrap();
        match ev2 {
            TgEvent::ContentUpdated {
                text, custom_emoji, ..
            } => {
                assert_eq!(text, "yé");
                assert!(
                    custom_emoji.is_empty(),
                    "no custom emoji in the edited text, so no stale spans may survive"
                );
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
    }
    /// A `messageText` carrying formatted-text entities must expose them on `Message.entities`
    /// (bold, a link, and a spoiler), and the plain text must stay readable (no markup injected).
    #[test]
    fn message_from_parses_entities_for_text() {
        let raw = serde_json::json!({
            "@type": "message",
            "id": 1,
            "chat_id": -10,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messageText",
                "text": {
                    "@type": "formattedText",
                    "text": "hello https://example.com",
                    "entities": [
                        {"@type":"textEntity","offset":0,"length":5,"type":{"@type":"textEntityTypeBold"}},
                        {"@type":"textEntity","offset":6,"length":19,"type":{"@type":"textEntityTypeTextUrl","url":"https://example.com"}},
                    ],
                },
            },
        });
        let m = super::message_from(&raw).expect("message must parse");
        assert_eq!(m.text, "hello https://example.com");
        assert_eq!(m.entities.len(), 2);
        // The bold span covers the first word; the URL span covers the web address.
        assert_eq!(m.entities[0].offset_utf16, 0);
        assert_eq!(m.entities[0].length_utf16, 5);
        assert_eq!(m.entities[1].offset_utf16, 6);
        assert_eq!(m.entities[1].length_utf16, 19);
    }
    /// A media caption exposed as message text must carry its entities too (offset/length are in
    /// the caption's UTF-16 code space, matching `Message.text`).
    #[test]
    fn message_from_parses_entities_for_caption() {
        let raw = serde_json::json!({
            "@type": "message",
            "id": 2,
            "chat_id": -11,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messagePhoto",
                "photo": {"@type":"photo"},
                "caption": {
                    "@type": "formattedText",
                    "text": "a bold caption",
                    "entities": [
                        {"@type":"textEntity","offset":2,"length":4,"type":{"@type":"textEntityTypeBold"}},
                    ],
                },
            },
        });
        let m = super::message_from(&raw).expect("message must parse");
        assert_eq!(m.text, "a bold caption");
        assert_eq!(m.entities.len(), 1);
        assert_eq!(m.entities[0].offset_utf16, 2);
        assert_eq!(m.entities[0].length_utf16, 4);
    }
    /// `messagePhoto` content exposes its renderings via `photo.sizes[]`, so
    /// `primary_content_file_id` must pick the largest size's file id, never the (nonexistent)
    /// `/photo/photo/id` pointer.
    #[test]
    fn primary_content_file_id_uses_largest_photo_size() {
        let raw = serde_json::json!({
            "@type": "message",
            "id": 3,
            "chat_id": -12,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messagePhoto",
                "photo": {"@type": "photo", "sizes": [
                    {"@type": "photoSize", "type": "t", "width": 32, "height": 32,
                     "photo": {"@type": "file", "id": 11}},
                    {"@type": "photoSize", "type": "m", "width": 256, "height": 256,
                     "photo": {"@type": "file", "id": 22}},
                    {"@type": "photoSize", "type": "w", "width": 800, "height": 600,
                     "photo": {"@type": "file", "id": 33}},
                ]},
            },
        });
        let m = super::message_from(&raw).expect("message must parse");
        assert_eq!(
            m.content_file_id,
            Some(33),
            "the largest photo size must be used"
        );
    }
    /// Voice and video notes expose the media file under `voice_note.voice` and
    /// `video_note.video` (never `voice_note.voice_note` / `video_note.video_note`),
    /// matching downloads.rs and media_export.rs.
    #[test]
    fn primary_content_file_id_uses_tdlib_voice_and_video_note_paths() {
        let voice = serde_json::json!({
            "@type": "message",
            "id": 3,
            "chat_id": -12,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messageVoiceNote",
                "voice_note": {
                    "@type": "voiceNote",
                    "voice": {"@type": "file", "id": 501, "size": 4000},
                },
            },
        });
        let m = super::message_from(&voice).expect("voice note must parse");
        assert_eq!(m.content_file_id, Some(501));

        let video = serde_json::json!({
            "@type": "message",
            "id": 4,
            "chat_id": -12,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messageVideoNote",
                "video_note": {
                    "@type": "videoNote",
                    "video": {"@type": "file", "id": 502, "size": 20_000},
                },
            },
        });
        let m = super::message_from(&video).expect("video note must parse");
        assert_eq!(m.content_file_id, Some(502));
    }
    /// `message_from` overrides the generic content label for calls and stories with the
    /// readable label (using the message-level `is_outgoing` for calls), so the bubble
    /// fallback / reply preview / chat list / notifications never show a raw `@type`.
    #[test]
    fn message_from_uses_readable_call_and_story_labels() {
        let call = serde_json::json!({
            "@type": "message",
            "id": 5,
            "chat_id": -12,
            "date": 1_752_000_000,
            "is_outgoing": true,
            "content": {
                "@type": "messageCall",
                "is_video": true,
                "discard_reason": {"@type": "callDiscardReasonHungUp"},
                "duration": 61,
            },
        });
        let m = super::message_from(&call).expect("call must parse");
        assert_eq!(m.text, "Outgoing video call (1:01)");

        let story = serde_json::json!({
            "@type": "message",
            "id": 6,
            "chat_id": -12,
            "date": 1_752_000_000,
            "is_outgoing": false,
            "content": {
                "@type": "messageStory",
                "story_id": 7,
                "via_mention": true,
            },
        });
        let m = super::message_from(&story).expect("story must parse");
        assert_eq!(m.text, "Story mention");
    }
    #[test]
    fn drawer_source_replies_route_raw_to_the_local_coordinator() {
        // A `fzds`-tagged getMessage/properties reply routes raw to the local drawer-
        // source coordinator, so it can exact-correlate and revalidate the live source.
        let raw = serde_json::json!({
            "@type":"message","@extra":"fzds7","chat_id":5,"message_id":100,
            "content":{"@type":"messageAnimation"}
        })
        .to_string();
        assert!(
            matches!(super::parse_update(&raw), Some(super::TgEvent::DrawerSource(r)) if r == raw)
        );
        // Foreign coordinator prefixes are never claimed by drawer-source routing.
        let filing = serde_json::json!({"@type":"message","@extra":"fzg0"}).to_string();
        assert!(matches!(
            super::parse_update(&filing),
            Some(super::TgEvent::Filing(_))
        ));
        let fav = serde_json::json!({"@type":"message","@extra":"fzf0"}).to_string();
        assert!(matches!(
            super::parse_update(&fav),
            Some(super::TgEvent::Favorites(_))
        ));
    }
    #[test]
    fn user_reaction_snapshot_routes_counts_and_selected_state() {
        let update = serde_json::json!({
            "@type":"updateMessageInteractionInfo", "chat_id":1, "message_id":2,
            "interaction_info":{"@type":"messageInteractionInfo","reactions":{
                "@type":"messageReactions","reactions":[{
                    "@type":"messageReaction","type":{"@type":"reactionTypeEmoji","emoji":"👍"},
                    "total_count":4,"is_chosen":true
                }]
            }}
        });
        let Some(TgEvent::ReactionsUpdated {
            chat_id: 1,
            message_id: 2,
            reactions: Some(snapshot),
            ..
        }) = parse_update(&update.to_string())
        else {
            panic!("reaction snapshot missing")
        };
        assert_eq!(snapshot.reactions.len(), 1);
        assert_eq!(snapshot.reactions[0].total_count, 4);
        assert!(snapshot.reactions[0].is_chosen);
    }
    use super::*;
    #[test]
    fn installed_packs_replies_and_updates_route_raw() {
        // A `fzip`-tagged stickerSets/stickerSet/error reply routes raw to the
        // installed-packs coordinator, so it can exact-correlate and revalidate.
        for kind in ["stickerSets", "stickerSet", "error"] {
            let raw = serde_json::json!({"@type":kind, "@extra":"fzip:12"}).to_string();
            assert!(matches!(parse_update(&raw), Some(TgEvent::InstalledPacks(r)) if r == raw));
        }
        // A no-`@extra` installed-set change routes raw as a staleness signal.
        let update = serde_json::json!({
            "@type":"updateInstalledStickerSets",
            "sticker_type":{"@type":"stickerTypeRegular"},
            "sticker_set_ids":["-5","7"],
        })
        .to_string();
        assert!(matches!(parse_update(&update), Some(TgEvent::InstalledPacks(r)) if r == update));
        // Foreign prefixes are never claimed by installed-packs routing.
        let fav = serde_json::json!({"@type":"message","@extra":"fzf0"}).to_string();
        assert!(matches!(parse_update(&fav), Some(TgEvent::Favorites(_))));
        let ds = serde_json::json!({"@type":"message","@extra":"fzds0"}).to_string();
        assert!(matches!(parse_update(&ds), Some(TgEvent::DrawerSource(_))));
    }
    #[test]
    fn static_webp_sticker_without_thumbnail_has_inline_raster() {
        let mut message = serde_json::json!({
            "@type":"message", "id":42, "chat_id":10,
            "self_destruct_in":0.0, "auto_delete_in":0.0, "ephemeral_message_id":0,
            "can_be_saved":false,
            "content":{"@type":"messageSticker", "sticker":{
                "@type":"sticker", "id":"12", "set_id":"34",
                "width":512, "height":384,
                "format":{"@type":"stickerFormatWebp"},
                "sticker":{"@type":"file", "id":42}
            }}
        });
        let media = timeline_media(&message).expect("sticker media");
        assert!(!media.save_eligible());
        assert_eq!(media.auto_raster().map(|r| r.file_id), Some(42));
        message["ephemeral_message_id"] = 12.into();
        assert!(timeline_media(&message).unwrap().auto_raster().is_none());
    }
    #[test]
    fn webm_sticker_yields_looping_autoplay_source() {
        // An animated WebM sticker must produce a looping inline autoplay source (played by
        // the shared FFmpeg player with alpha preserved), not None, so the row animates.
        let mut message = serde_json::json!({
            "@type":"message", "id":43, "chat_id":11,
            "self_destruct_in":0.0, "auto_delete_in":0.0, "ephemeral_message_id":0,
            "can_be_saved":false,
            "content":{"@type":"messageSticker", "sticker":{
                "@type":"sticker", "id":"12", "set_id":"34",
                "width":512, "height":384,
                "format":{"@type":"stickerFormatWebm"},
                "sticker":{"@type":"file", "id":43}
            }}
        });
        let media = timeline_media(&message).expect("sticker media");
        let src = media
            .autoplay_source()
            .expect("a WebM sticker must be autoplayable");
        assert_eq!(src.format, playback_source::InlineFormat::Webm);
        assert!(src.looping, "an animated sticker always loops");
        assert_eq!(src.width, 512);
        assert_eq!(src.height, 384);
        assert_eq!(src.file_id, 43);
        // A static WebP sticker of the same shape is not autoplayable (None), so it stays a
        // static raster (we never spawn an FFmpeg child for it).
        message["content"]["sticker"]["format"] = serde_json::json!({"@type":"stickerFormatWebp"});
        let media = timeline_media(&message).expect("sticker media");
        assert!(media.autoplay_source().is_none());
    }
    #[test]
    fn webm_sticker_honors_expiring_and_ephemeral_gates() {
        // A WebM sticker in a self-destruct/expiring or ephemeral message must produce no
        // looping autoplay source, exactly like the GIF/MP4 inline autoplay and the static
        // WebP preview — otherwise the row would auto-download (decode) media that may
        // vanish before it is worth playing.
        let base = serde_json::json!({
            "@type":"message", "id":44, "chat_id":12,
            "self_destruct_in":0.0, "auto_delete_in":0.0, "ephemeral_message_id":0,
            "can_be_saved":false,
            "content":{"@type":"messageSticker", "sticker":{
                "@type":"sticker", "id":"12", "set_id":"34",
                "width":512, "height":384,
                "format":{"@type":"stickerFormatWebm"},
                "sticker":{"@type":"file", "id":44}
            }}
        });
        // Baseline: a normal (non-gated) message is autoplayable.
        assert!(timeline_media(&base).unwrap().autoplay_source().is_some());
        // Expiring (self-destruct countdown started / auto-delete timed): no autoplay.
        let mut expiring = base.clone();
        expiring["self_destruct_in"] = serde_json::json!(10.0);
        assert!(
            timeline_media(&expiring)
                .unwrap()
                .autoplay_source()
                .is_none(),
            "an expiring WebM sticker must not auto-play"
        );
        // Ephemeral (the message is tied to an ephemeral id): no autoplay.
        let mut ephemeral = base.clone();
        ephemeral["ephemeral_message_id"] = serde_json::json!(55);
        assert!(
            timeline_media(&ephemeral)
                .unwrap()
                .autoplay_source()
                .is_none(),
            "an ephemeral WebM sticker must not auto-play"
        );
    }
    /// A `messageText` message carrying a server-resolved link preview (no third-party
    /// fetch — TDLib already resolved it). `can_be_saved:false` proves link display never
    /// requires save permission.
    fn link_message(preview: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "@type":"message", "id":1, "chat_id":5,
            "self_destruct_in":0.0, "auto_delete_in":0.0, "ephemeral_message_id":0,
            "can_be_saved":false,
            "content":{
                "@type":"messageText",
                "text":{"@type":"formattedText","text":"https://fixupx.example/post"},
                "link_preview":preview,
            },
        })
    }
    #[test]
    fn link_photo_preview_becomes_bounded_static_link_media() {
        let msg = link_message(serde_json::json!({
            "@type":"linkPreview",
            "url":"https://www.instagram.com/p/abc",
            "display_url":"instagram.com/p/abc",
            "site_name":"Instagram", "title":"A post", "description":null, "author":"",
            "type":{"@type":"linkPreviewTypePhoto","photo":{
                "@type":"photo","sizes":[
                    {"@type":"photoSize","type":"m","width":256,"height":256,
                     "photo":{"@type":"file","id":100}},
                    {"@type":"photoSize","type":"x","width":4096,"height":4096,
                     "photo":{"@type":"file","id":200}},
                ]
            }},
        }));
        let media = timeline_media(&msg).expect("link preview media");
        let TimelineMedia::Link {
            thumb,
            autoplay,
            attribution,
            ..
        } = media
        else {
            panic!("expected TimelineMedia::Link");
        };
        assert!(autoplay.is_none(), "a photo link never autoplays");
        let r = thumb.expect("photo link must carry a bounded static thumb");
        assert_eq!(
            r.file_id, 100,
            "must pick the near-inline 256px, not the 4096 original"
        );
        assert!(
            r.width <= raster::MAX_DIM && r.height <= raster::MAX_DIM,
            "thumbnail must stay within the raster decode bound"
        );
        assert!(attribution.contains("Instagram") || attribution.contains("A post"));
    }
    #[test]
    fn youtube_preview_has_no_autoplay_even_if_tdlib_attaches_video() {
        let mut msg = link_message(serde_json::json!({
            "@type":"linkPreview", "url":"https://youtu.be/abcDEF012-_?autoplay=1",
            "type":{"@type":"linkPreviewTypeEmbeddedVideoPlayer",
                "video":{"@type":"video","mime_type":"video/mp4","width":640,"height":360,"duration":5,
                         "video":{"@type":"file","id":7,"size":1_000_000}},
                "thumbnail":{"@type":"photo","sizes":[
                    {"@type":"photoSize","type":"m","width":128,"height":128,
                     "photo":{"@type":"file","id":8}}]}}
        }));
        assert!(matches!(
            timeline_media(&msg),
            Some(TimelineMedia::Link {
                youtube: Some(_),
                autoplay: None,
                thumb: Some(_),
                ..
            })
        ));
        msg["content"]["link_preview"]["url"] = "https://example.com/redirect".into();
        msg["content"]["link_preview"]["type"]["url"] =
            "https://www.youtube.com/embed/abcDEF012-_".into();
        assert!(matches!(
            timeline_media(&msg),
            Some(TimelineMedia::Link {
                youtube: Some(_),
                autoplay: None,
                ..
            })
        ));
    }
    #[test]
    fn link_video_autoplay_is_gated_by_size_and_still_shows_cover() {
        // A kkinstagram host, under the autoplay cap: both a static cover and an autoplay source.
        let small = link_message(serde_json::json!({
            "@type":"linkPreview",
            "url":"https://kkinstagram.example/v", "display_url":"kkinstagram.example/v",
            "site_name":"KK", "title":"Clip", "description":null, "author":"",
            "type":{"@type":"linkPreviewTypeEmbeddedVideoPlayer",
                "video":{"@type":"video","mime_type":"video/mp4","width":640,"height":360,"duration":5,
                         "video":{"@type":"file","id":7,"size":1_000_000}},
                "thumbnail":{"@type":"photo","sizes":[
                    {"@type":"photoSize","type":"m","width":128,"height":128,
                     "photo":{"@type":"file","id":8}}]}}
        }));
        let TimelineMedia::Link {
            thumb,
            autoplay: Some(_),
            ..
        } = timeline_media(&small).unwrap()
        else {
            panic!("expected a cover + autoplay source");
        };
        assert!(thumb.is_some(), "the cover thumbnail must still be present");
        // Over the autoplay cap: the cover remains, autoplay is suppressed.
        let big = link_message(serde_json::json!({
            "@type":"linkPreview",
            "url":"https://kkinstagram.example/big", "display_url":"kkinstagram.example/big",
            "site_name":"KK", "title":"Big", "description":null, "author":"",
            "type":{"@type":"linkPreviewTypeVideo",
                "video":{"@type":"video","mime_type":"video/mp4","width":640,"height":360,"duration":8,
                         "video":{"@type":"file","id":9,"size":30_000_000}},
                "cover":{"@type":"photo","sizes":[
                    {"@type":"photoSize","type":"m","width":128,"height":128,
                     "photo":{"@type":"file","id":10}}]}}
        }));
        let TimelineMedia::Link { autoplay, .. } = timeline_media(&big).unwrap() else {
            panic!("expected Link");
        };
        assert!(autoplay.is_none(), "oversize must suppress autoplay");
    }
    #[test]
    fn link_animation_uses_actual_format_and_nested_cover() {
        let mut message = link_message(serde_json::json!({
            "@type":"linkPreview", "url":"https://fixupx.example/post",
            "type":{"@type":"linkPreviewTypeAnimation","animation":{
                "@type":"animation","mime_type":"video/mp4","width":128,"height":96,
                "animation":{"@type":"file","id":7,"size":5000},
                "thumbnail":{"@type":"thumbnail","format":{"@type":"thumbnailFormatJpeg"},
                             "width":128,"height":96,"file":{"@type":"file","id":8}}
            }}
        }));
        let Some(TimelineMedia::Link {
            thumb: Some(thumb),
            autoplay: Some(source),
            ..
        }) = timeline_media(&message)
        else {
            panic!("expected animation with a static thumbnail");
        };
        assert_eq!(thumb.file_id, 8);
        assert_eq!(source.format, playback_source::InlineFormat::Mp4);
        assert!(source.looping);
        message["content"]["link_preview"]["type"]["animation"]["mime_type"] =
            serde_json::json!("video/webm");
        assert!(matches!(
            timeline_media(&message),
            Some(TimelineMedia::Link {
                thumb: Some(_),
                autoplay: None,
                ..
            })
        ));
    }
    #[test]
    fn link_preview_without_media_still_attributes() {
        // An unsupported preview type yields friendly attribution only (no static thumb).
        let msg = link_message(serde_json::json!({
            "@type":"linkPreview","url":"https://t.me/somechat","display_url":"t.me/somechat",
            "site_name":"Telegram","title":"Some chat",
            "description":{"@type":"formattedText","text":"A chat."},
            "author":"","type":{"@type":"linkPreviewTypeMessage"},
        }));
        let TimelineMedia::Link {
            thumb,
            autoplay,
            attribution,
            ..
        } = timeline_media(&msg).unwrap()
        else {
            panic!("expected TimelineMedia::Link");
        };
        assert!(thumb.is_none());
        assert!(autoplay.is_none());
        assert!(!attribution.is_empty());
    }
    #[test]
    fn link_preview_gates_on_expiring_or_changeable_messages() {
        let msg = link_message(serde_json::json!({
            "@type":"linkPreview","url":"https://x","display_url":"x",
            "site_name":"S","title":"","description":null,"author":"",
            "type":{"@type":"linkPreviewTypePhoto","photo":{
                "@type":"photo","sizes":[
                    {"@type":"photoSize","type":"m","width":128,"height":128,
                     "photo":{"@type":"file","id":5}}]}},
        }));
        assert!(
            timeline_media(&msg).is_some(),
            "a clean message carries the link"
        );
        let mut exp = msg.clone();
        exp["self_destruct_in"] = serde_json::json!(10.0);
        assert!(
            timeline_media(&exp).is_none(),
            "an expiring message must hide the link preview"
        );
    }
    #[test]
    fn chat_position_updates_route_every_list() {
        use crate::telegram::chat_folders::ChatListId;
        // An archive-list position is no longer dropped: it parses with its list.
        let archived = r#"{"@type":"updateChatPosition","chat_id":42,"position":{
            "@type":"chatPosition","list":{"@type":"chatListArchive"},"order":"10"
        }}"#;
        assert!(matches!(
            parse_update(archived),
            Some(TgEvent::Chat(ChatUpdate::Position {
                chat_id: 42,
                list: ChatListId::Archive,
                order: Some(10),
                pinned: false
            }))
        ));
        // A chat removed from the main list parses as `order: None` (not a position).
        let removed = archived
            .replace("chatListArchive", "chatListMain")
            .replace("\"10\"", "\"0\"");
        assert!(matches!(
            parse_update(&removed),
            Some(TgEvent::Chat(ChatUpdate::Position {
                chat_id: 42,
                list: ChatListId::Main,
                order: None,
                pinned: false
            }))
        ));
        // A folder-list position parses with its folder id.
        let folder = r#"{"@type":"updateChatPosition","chat_id":42,"position":{
            "@type":"chatPosition","list":{"@type":"chatListFolder","chat_folder_id":7},"order":"12"
        }}"#;
        assert!(matches!(
            parse_update(folder),
            Some(TgEvent::Chat(ChatUpdate::Position {
                chat_id: 42,
                list: ChatListId::Folder(7),
                order: Some(12),
                ..
            }))
        ));
    }
    use crate::telegram::model::{
        AuthState, ChatUpdate, ContentKind, ReplyResult, UnreadReactionState, UserKind,
    };
    #[test]
    fn new_message_text_and_int64_string_ids() {
        let raw = r#"{
            "@type":"updateNewMessage",
            "message": {
                "id":"9007199254740993",
                "chat_id":"123456789012345",
                "date":1699999999,
                "is_outgoing":false,
                "sender_id":{"@type":"messageSenderUser","user_id":"555"},
                "content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi there","entities":[]}}
            }
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::NewMessage(m) => {
                assert_eq!(m.id, 9007199254740993);
                assert_eq!(m.chat_id, 123456789012345);
                assert_eq!(m.text, "hi there");
                assert_eq!(m.sender, Some(555));
                assert_eq!(m.content_kind, ContentKind::Text);
                assert!(!m.is_outgoing);
            }
            other => panic!("expected NewMessage, got {other:?}"),
        }
    }
    fn gif_update_raw(can_be_saved: bool) -> String {
        format!(
            r#"{{
                "@type":"updateNewMessage",
                "message":{{
                    "@type":"message","id":1,"chat_id":5,"date":1,"is_outgoing":false,
                    "can_be_saved":{can_be_saved},"self_destruct_in":0.0,"auto_delete_in":0.0,"ephemeral_message_id":0,
                    "content":{{
                        "@type":"messageAnimation",
                        "animation":{{"@type":"animation","duration":1,"width":10,"height":10,"mime_type":"image/gif","file_name":"a.gif",
                            "animation":{{"@type":"file","id":1,"size":1,"local":{{"@type":"localFile","path":"/tmp/a"}},"remote":{{"@type":"remoteFile","id":"r","unique_id":"u1"}}}}}},
                        "is_secret":false
                    }}
                }}
            }}"#
        )
    }
    #[test]
    fn save_affordance_follows_message_level_gates() {
        // can_be_saved == true -> eligible for a save offer.
        let ev = parse_update(&gif_update_raw(true)).unwrap();
        match ev {
            TgEvent::NewMessage(m) => {
                let media = m.media.expect("gif marker parsed");
                assert!(media.unique_id().is_some());
                assert!(media.save_eligible(), "can_be_saved true must offer save");
            }
            other => panic!("expected NewMessage, got {other:?}"),
        }
        // can_be_saved == false -> still a GIF marker, but no save affordance.
        let ev = parse_update(&gif_update_raw(false)).unwrap();
        match ev {
            TgEvent::NewMessage(m) => {
                let media = m.media.expect("gif marker parsed");
                assert!(
                    !media.save_eligible(),
                    "gated media must not offer a save affordance"
                );
            }
            other => panic!("expected NewMessage, got {other:?}"),
        }
    }
    #[test]
    fn int64_accepted_as_number_too() {
        // TDLib may emit int64 as a JSON number; the parser accepts both.
        let raw = r#"{
            "@type":"chat",
            "id":42,
            "title":"Chat",
            "type":{"@type":"chatTypePrivate","user_id":7},
            "positions":[{"@type":"chatPosition","list":{"@type":"chatListMain"},"order":100}]
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(c.id, 42);
                assert_eq!(c.user_id, Some(7));
                assert_eq!(c.order, Some(100));
                assert_eq!(c.kind, ChatKind::Private);
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
    }
    #[test]
    fn new_chat_update_parses_as_full() {
        let raw = r#"{
            "@type":"updateNewChat",
            "chat":{"id":"7","title":"Status","type":{"@type":"chatTypeSupergroup","is_channel":true}}
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(c.id, 7);
                assert_eq!(c.title, "Status");
            }
            other => panic!("expected full Chat from updateNewChat, got {other:?}"),
        }
    }
    #[test]
    fn chat_object_carries_authoritative_auto_delete_time() {
        // The chat object reports the authoritative message auto-delete timer; the host must
        // never invent it, so a missing field stays `None` (Unknown) and a present `0` is "off".
        let without = r#"{
            "@type":"chat",
            "id":42,
            "title":"Chat",
            "type":{"@type":"chatTypePrivate","user_id":7}
        }"#;
        match parse_update(without).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(
                    c.message_auto_delete_time, None,
                    "unknown until TDLib reports it"
                );
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
        let with_on = r#"{
            "@type":"chat",
            "id":42,
            "title":"Chat",
            "message_auto_delete_time":0,
            "type":{"@type":"chatTypePrivate","user_id":7}
        }"#;
        match parse_update(with_on).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(
                    c.message_auto_delete_time,
                    Some(0),
                    "0 means auto-delete off"
                );
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
        let with_timer = r#"{
            "@type":"chat",
            "id":42,
            "title":"Chat",
            "message_auto_delete_time":60,
            "type":{"@type":"chatTypePrivate","user_id":7}
        }"#;
        match parse_update(with_timer).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(c.message_auto_delete_time, Some(60));
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
    }
    #[test]
    fn auto_delete_time_update_routes_to_chat_update() {
        let raw = r#"{
            "@type":"updateChatMessageAutoDeleteTime",
            "chat_id":42,
            "message_auto_delete_time":300
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Chat(ChatUpdate::MessageAutoDeleteTime { chat_id, seconds }) => {
                assert_eq!(chat_id, 42);
                assert_eq!(seconds, 300);
            }
            other => panic!("expected MessageAutoDeleteTime update, got {other:?}"),
        }
    }
    #[test]
    fn parse_chat_reads_unread_mention_and_reaction_counts() {
        // A full chat object carries the authoritative unread mention/reaction counts; a
        // negative value is clamped to 0 (never a negative badge).
        let raw = r#"{
            "@type":"chat",
            "id":777000123,
            "title":"Chat",
            "unread_count":0,
            "unread_mention_count":3,
            "unread_reaction_count":-7,
            "type":{"@type":"chatTypePrivate","user_id":5}
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(c.id, 777000123);
                assert_eq!(c.unread_mention_count, 3);
                assert_eq!(c.unread_reaction_count, 0, "a negative count clamps to 0");
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
    }
    #[test]
    fn parse_update_chat_unread_mention_count() {
        let direct = r#"{"@type":"updateChatUnreadMentionCount","chat_id":777000123,"unread_mention_count":4}"#;
        match parse_update(direct).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadMentionCount { chat_id, count }) => {
                assert_eq!(chat_id, 777000123);
                assert_eq!(count, 4);
            }
            other => panic!("expected UnreadMentionCount, got {other:?}"),
        }
        // A negative count is clamped to 0.
        let neg = r#"{"@type":"updateChatUnreadMentionCount","chat_id":777000123,"unread_mention_count":-2}"#;
        match parse_update(neg).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadMentionCount { count, .. }) => {
                assert_eq!(count, 0);
            }
            other => panic!("expected UnreadMentionCount with clamped count, got {other:?}"),
        }
    }
    #[test]
    fn parse_update_chat_unread_reaction_count() {
        let direct = r#"{"@type":"updateChatUnreadReactionCount","chat_id":777000123,"unread_reaction_count":2}"#;
        match parse_update(direct).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadReactionCount { chat_id, count }) => {
                assert_eq!(chat_id, 777000123);
                assert_eq!(count, 2);
            }
            other => panic!("expected UnreadReactionCount, got {other:?}"),
        }
        let neg = r#"{"@type":"updateChatUnreadReactionCount","chat_id":777000123,"unread_reaction_count":-7}"#;
        match parse_update(neg).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadReactionCount { count, .. }) => {
                assert_eq!(count, 0);
            }
            other => panic!("expected UnreadReactionCount with clamped count, got {other:?}"),
        }
    }
    #[test]
    fn chat_is_translatable_parsed_from_chat() {
        let raw = r#"{
            "@type":"chat",
            "id":777000123,
            "title":"Chat",
            "is_translatable":true,
            "type":{"@type":"chatTypePrivate","user_id":5}
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert_eq!(c.id, 777000123);
                assert!(
                    c.is_translatable,
                    "a chat marked is_translatable parses as true"
                );
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
        // A missing flag defaults to false (fail closed).
        let absent = r#"{
            "@type":"chat",
            "id":777000124,
            "title":"Chat",
            "type":{"@type":"chatTypePrivate","user_id":6}
        }"#;
        match parse_update(absent).unwrap() {
            TgEvent::Chat(ChatUpdate::Full(c)) => {
                assert!(
                    !c.is_translatable,
                    "a chat without is_translatable defaults to false"
                );
            }
            other => panic!("expected full Chat, got {other:?}"),
        }
    }
    #[test]
    fn update_chat_is_translatable_routes() {
        let raw =
            r#"{"@type":"updateChatIsTranslatable","chat_id":777000123,"is_translatable":true}"#;
        match parse_update(raw).unwrap() {
            TgEvent::ChatIsTranslatable {
                chat_id,
                is_translatable,
            } => {
                assert_eq!(chat_id, 777000123);
                assert!(is_translatable);
            }
            other => panic!("expected ChatIsTranslatable, got {other:?}"),
        }
        // A missing flag fails closed to false.
        let absent = r#"{"@type":"updateChatIsTranslatable","chat_id":777000124}"#;
        match parse_update(absent).unwrap() {
            TgEvent::ChatIsTranslatable {
                chat_id,
                is_translatable,
            } => {
                assert_eq!(chat_id, 777000124);
                assert!(!is_translatable);
            }
            other => panic!("expected ChatIsTranslatable with default false, got {other:?}"),
        }
    }
    #[test]
    fn parse_update_message_mention_read_sets_chat_count() {
        // updateMessageMentionRead carries the same chat-level count value.
        let read = r#"{"@type":"updateMessageMentionRead","chat_id":777000123,"message_id":1048576,"unread_mention_count":3}"#;
        match parse_update(read).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadMentionCount { chat_id, count }) => {
                assert_eq!(chat_id, 777000123);
                assert_eq!(count, 3);
            }
            other => {
                panic!("expected UnreadMentionCount from updateMessageMentionRead, got {other:?}")
            }
        }
    }
    #[test]
    fn parse_update_message_unread_reactions_routes_to_per_message_event() {
        let read = r#"{"@type":"updateMessageUnreadReactions","chat_id":777000123,"message_id":2097152,"unread_reactions":[],"unread_reaction_count":1}"#;
        match parse_update(read).unwrap() {
            TgEvent::MessageUnreadReactions {
                chat_id,
                message_id,
                has_unread_reactions,
                unread_reaction_count,
            } => {
                assert_eq!(chat_id, 777000123);
                assert_eq!(message_id, 2097152);
                assert!(
                    !has_unread_reactions,
                    "an empty unread_reactions array carries no unread reactions"
                );
                assert_eq!(unread_reaction_count, Some(1));
            }
            other => panic!(
                "expected MessageUnreadReactions from updateMessageUnreadReactions, got {other:?}"
            ),
        }
        // A non-empty array only if it actually carries reactions; the chat count stays
        // clamped at 0 (never negative).
        let reacted = r#"{"@type":"updateMessageUnreadReactions","chat_id":777000123,"message_id":2097153,"unread_reactions":[{"@type":"unreadReaction","type":{"@type":"reactionTypeEmoji","emoji":"\u2764"}}],"unread_reaction_count":-3}"#;
        match parse_update(reacted).unwrap() {
            TgEvent::MessageUnreadReactions {
                has_unread_reactions,
                unread_reaction_count,
                ..
            } => {
                assert!(has_unread_reactions);
                assert_eq!(
                    unread_reaction_count,
                    Some(0),
                    "a negative count clamps to 0"
                );
            }
            other => panic!("expected MessageUnreadReactions, got {other:?}"),
        }
        // A usable per-message payload is honored even when the count is missing/malformed:
        // the count is `None` (never fabricated as 0) but the message state still changes.
        let no_count = r#"{"@type":"updateMessageUnreadReactions","chat_id":777000123,"message_id":2097154,"unread_reactions":[{"@type":"unreadReaction","type":{"@type":"reactionTypeEmoji","emoji":"x"}}]}"#;
        match parse_update(no_count).unwrap() {
            TgEvent::MessageUnreadReactions {
                has_unread_reactions,
                unread_reaction_count,
                ..
            } => {
                assert!(has_unread_reactions);
                assert_eq!(
                    unread_reaction_count, None,
                    "a missing count stays None, never fabricated as 0"
                );
            }
            other => panic!("expected MessageUnreadReactions, got {other:?}"),
        }
        // A malformed (non-integer) count is `None` too, and never zeroes the badge.
        let bad_count = r#"{"@type":"updateMessageUnreadReactions","chat_id":777000123,"message_id":2097155,"unread_reactions":[],"unread_reaction_count":true}"#;
        match parse_update(bad_count).unwrap() {
            TgEvent::MessageUnreadReactions {
                unread_reaction_count,
                ..
            } => {
                assert_eq!(
                    unread_reaction_count, None,
                    "a malformed count stays None, never fabricated as 0"
                );
            }
            other => panic!("expected MessageUnreadReactions, got {other:?}"),
        }
    }
    #[test]
    fn parse_update_chat_unread_reaction_count_routing_is_unchanged() {
        let direct = r#"{"@type":"updateChatUnreadReactionCount","chat_id":777000123,"unread_reaction_count":2}"#;
        match parse_update(direct).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadReactionCount { chat_id, count }) => {
                assert_eq!(chat_id, 777000123);
                assert_eq!(count, 2);
            }
            other => {
                panic!("updateChatUnreadReactionCount must stay a chat-level update, got {other:?}")
            }
        }
        // A missing count still drops the update (fail closed).
        assert!(
            parse_update(r#"{"@type":"updateChatUnreadReactionCount","chat_id":777000123}"#)
                .is_none()
        );
    }
    #[test]
    fn parse_update_message_unread_reactions_routes_per_message_or_falls_back_to_count() {
        // A usable per-message payload routes to the per-message event.
        let ok = r#"{"@type":"updateMessageUnreadReactions","chat_id":5,"message_id":10,"unread_reactions":[],"unread_reaction_count":1}"#;
        assert!(matches!(
            parse_update(ok).unwrap(),
            TgEvent::MessageUnreadReactions { .. }
        ));
        // Missing message id: the per-message payload is unusable, but the chat count is
        // valid, so the update falls back to the prior count-only routing.
        let no_id = r#"{"@type":"updateMessageUnreadReactions","chat_id":5,"unread_reactions":[],"unread_reaction_count":1}"#;
        match parse_update(no_id).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadReactionCount { chat_id, count }) => {
                assert_eq!(chat_id, 5);
                assert_eq!(count, 1);
            }
            other => panic!("expected count-only fallback for a missing message id, got {other:?}"),
        }
        // Malformed (non-array) unread_reactions: same count-only fallback.
        let bad_array = r#"{"@type":"updateMessageUnreadReactions","chat_id":5,"message_id":10,"unread_reactions":7,"unread_reaction_count":1}"#;
        match parse_update(bad_array).unwrap() {
            TgEvent::Chat(ChatUpdate::UnreadReactionCount { chat_id, count }) => {
                assert_eq!(chat_id, 5);
                assert_eq!(count, 1);
            }
            other => panic!("expected count-only fallback for a malformed array, got {other:?}"),
        }
        // Neither payload usable (missing id AND missing count) -> dropped.
        assert!(parse_update(r#"{"@type":"updateMessageUnreadReactions","chat_id":5}"#).is_none());
        // A missing chat id -> dropped.
        assert!(parse_update(r#"{"@type":"updateMessageUnreadReactions","message_id":10,"unread_reactions":[],"unread_reaction_count":1}"#).is_none());
    }
    #[test]
    fn parse_unread_count_update_missing_count_dropped() {
        // A missing count drops the update (fail closed); the chat is never invented.
        assert!(
            parse_update(r#"{"@type":"updateChatUnreadMentionCount","chat_id":777000123}"#)
                .is_none()
        );
        assert!(
            parse_update(r#"{"@type":"updateChatUnreadReactionCount","chat_id":777000123}"#)
                .is_none()
        );
    }
    #[test]
    fn forum_topic_update_parses_unread_counts() {
        let raw = r#"{
            "@type":"updateForumTopic",
            "chat_id":-1001234567890,
            "forum_topic_id":9,
            "is_pinned":false,
            "last_read_inbox_message_id":3145728,
            "unread_count":2,
            "unread_mention_count":5,
            "unread_reaction_count":3
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::ForumTopicUpdate {
                chat_id,
                forum_topic_id,
                unread_count,
                unread_mention_count,
                unread_reaction_count,
            } => {
                assert_eq!(chat_id, -1001234567890);
                assert_eq!(forum_topic_id, 9);
                assert_eq!(unread_count, 2);
                assert_eq!(unread_mention_count, 5);
                assert_eq!(unread_reaction_count, 3);
            }
            other => panic!("expected ForumTopicUpdate, got {other:?}"),
        }
        // Missing counts default to 0; missing topic id drops the update.
        let bare = r#"{"@type":"updateForumTopic","chat_id":-1001234567890,"forum_topic_id":9}"#;
        match parse_update(bare).unwrap() {
            TgEvent::ForumTopicUpdate {
                unread_count,
                unread_mention_count,
                unread_reaction_count,
                ..
            } => {
                assert_eq!(unread_count, 0);
                assert_eq!(unread_mention_count, 0);
                assert_eq!(unread_reaction_count, 0);
            }
            other => panic!("expected ForumTopicUpdate with zero counts, got {other:?}"),
        }
        assert!(parse_update(r#"{"@type":"updateForumTopic","chat_id":-1001234567890}"#).is_none());
    }
    #[test]
    fn unread_jump_search_reply_routes_to_typed_reply() {
        // A `fzu`-correlated `searchChatMessages` reply carries the oldest-first page in a
        // typed Reply. The oldest result is the minimum message id.
        let found = r#"{
            "@type":"foundChatMessages",
            "@extra":"fzu17",
            "total_count":2,
            "messages":[
                {"@type":"message","id":3145728,"chat_id":777000123},
                {"@type":"message","id":1048576,"chat_id":777000123}
            ],
            "next_from_message_id":0
        }"#;
        match parse_update(found).unwrap() {
            TgEvent::Reply { extra, result } => {
                assert_eq!(extra, "fzu17");
                match result {
                    ReplyResult::History(messages) => {
                        assert_eq!(messages.len(), 2);
                        assert!(messages.iter().any(|m| m.id == 1048576));
                        assert!(messages.iter().any(|m| m.id == 3145728));
                    }
                    other => panic!("expected History reply, got {other:?}"),
                }
            }
            other => panic!("expected Reply, got {other:?}"),
        }
        // An error reply is carried as a typed error (the session drops the request).
        let err = r#"{"@type":"error","@extra":"fzu18","code":401,"message":"bad"}"#;
        match parse_update(err).unwrap() {
            TgEvent::Reply { extra, result } => {
                assert_eq!(extra, "fzu18");
                assert!(matches!(result, ReplyResult::Error { code: 401, .. }));
            }
            other => panic!("expected Reply error, got {other:?}"),
        }
    }
    #[test]
    fn user_classification_is_conservative() {
        let regular =
            r#"{"@type":"user","id":1,"first_name":"A","type":{"@type":"userTypeRegular"}}"#;
        let bot = r#"{"@type":"user","id":2,"first_name":"B","type":{"@type":"userTypeBot"}}"#;
        let unknown = r#"{"@type":"user","id":3,"first_name":"C"}"#;
        let classify = |raw: &str| match parse_update(raw).unwrap() {
            TgEvent::User { info, .. } => info.kind,
            other => panic!("expected User, got {other:?}"),
        };
        assert_eq!(classify(regular), UserKind::Regular);
        assert_eq!(classify(bot), UserKind::Bot);
        // No type field: gate rather than assume a human.
        assert_eq!(classify(unknown), UserKind::Unknown);
    }
    #[test]
    fn correlated_user_reply_becomes_me_not_user_info() {
        // A getMe reply is a `user` object carrying a correlation @extra and a valid
        // regular identity; it must surface as the account, not ordinary user info.
        let raw = r#"{
            "@type":"user","@extra":"fz1","id":7,
            "first_name":"A","type":{"@type":"userTypeRegular"}
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Me {
                account,
                extra,
                info,
            } => {
                assert_eq!(account.as_i64(), 7);
                assert_eq!(extra, "fz1");
                // The own-user profile is carried for a self-label.
                assert_eq!(info.name, "A");
                assert_eq!(info.username, None);
            }
            other => panic!("expected Me, got {other:?}"),
        }
    }
    #[test]
    fn invalid_identity_user_reply_is_user_info_not_me() {
        // An invalid id (non-positive) carrying an @extra is still not the account:
        // it falls back to ordinary user info so identity is never badly established.
        let raw = r#"{
            "@type":"user","@extra":"fz1","id":-5,
            "first_name":"A","type":{"@type":"userTypeRegular"}
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::User { user_id, .. } => assert_eq!(user_id, -5),
            other => panic!("invalid identity must stay User info, got {other:?}"),
        }
    }
    #[test]
    fn message_send_failed_uses_nested_error() {
        let raw = r#"{
            "@type":"updateMessageSendFailed",
            "old_message_id":"3",
            "message":{
                "id":"3",
                "chat_id":"1",
                "date":1,
                "is_outgoing":true,
                "content":{"@type":"messageText","text":{"@type":"formattedText","text":"x","entities":[]}}
            },
            "error":{"@type":"error","code":400,"message":"Bad value"}
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::MessageFailed {
                chat_id,
                old_message_id,
                error,
            } => {
                assert_eq!(chat_id, 1);
                assert_eq!(old_message_id, 3);
                assert_eq!(error, "Bad value");
            }
            other => panic!("expected MessageFailed, got {other:?}"),
        }
    }
    #[test]
    fn message_send_succeeded_carries_old_id_and_message() {
        let raw = r#"{
            "@type":"updateMessageSendSucceeded",
            "old_message_id":"3",
            "message":{
                "id":"9",
                "chat_id":"1",
                "date":2,
                "is_outgoing":true,
                "content":{"@type":"messageText","text":{"@type":"formattedText","text":"x","entities":[]}}
            }
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::MessageSucceeded {
                message,
                old_message_id,
            } => {
                assert_eq!(old_message_id, 3);
                assert_eq!(message.id, 9);
                assert_eq!(message.chat_id, 1);
                assert_eq!(message.content_kind, ContentKind::Text);
            }
            other => panic!("expected MessageSucceeded, got {other:?}"),
        }
    }
    #[test]
    fn delete_messages_parses_ids() {
        let raw = r#"{"@type":"updateDeleteMessages","chat_id":"1","message_ids":[1,2,3],"is_permanent":false,"from_cache":true}"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::DeleteMessages {
                chat_id,
                message_ids,
            } => {
                assert_eq!(chat_id, 1);
                assert_eq!(message_ids, vec![1, 2, 3]);
            }
            other => panic!("expected DeleteMessages, got {other:?}"),
        }
    }
    #[test]
    fn message_content_update_clears_stale_plaintext() {
        // A text message becomes a poll: plaintext must not be kept.
        let raw = r#"{
            "@type":"updateMessageContent",
            "chat_id":"1",
            "message_id":"9",
            "new_content":{"@type":"messagePoll","poll":{"@type":"poll"}}
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::ContentUpdated {
                chat_id,
                message_id,
                text,
                content_kind,
                media,
                ..
            } => {
                assert_eq!(chat_id, 1);
                assert_eq!(message_id, 9);
                assert_eq!(text, "Poll");
                assert_eq!(content_kind, ContentKind::NonText);
                // A poll content edit clears any stale media/save affordance.
                assert!(media.is_none());
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
    }
    #[test]
    fn update_user_parses_kind() {
        let raw = r#"{
            "@type":"updateUser",
            "user":{"id":7,"first_name":"AlexBot","type":{"@type":"userTypeBot"}}
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::User { user_id, info } => {
                assert_eq!(user_id, 7);
                assert_eq!(info.kind, UserKind::Bot);
                assert_eq!(info.name, "AlexBot");
            }
            other => panic!("expected User, got {other:?}"),
        }
    }
    #[test]
    fn update_user_fills_editor_profile_fields() {
        // A number-form profile photo id must parse to the int64 id.
        let raw_num = r#"{
            "@type":"updateUser",
            "user":{
                "id":7,
                "first_name":"Ada",
                "last_name":"Lovelace",
                "profile_photo":{"id":42,"small":{"@type":"file"}},
                "type":{"@type":"userTypeRegular"}
            }
        }"#;
        let ev = parse_update(raw_num).unwrap();
        match ev {
            TgEvent::User { user_id, info } => {
                assert_eq!(user_id, 7);
                assert_eq!(info.first_name, "Ada");
                assert_eq!(info.last_name, "Lovelace");
                assert_eq!(info.profile_photo_id, Some(42));
            }
            other => panic!("expected User, got {other:?}"),
        }
        // TDLib may emit the int64 id as a JSON string; accept both forms.
        let raw_str = r#"{
            "@type":"updateUser",
            "user":{
                "id":7,
                "first_name":"Ada",
                "last_name":"",
                "profile_photo":{"id":"99","small":{"@type":"file"}},
                "type":{"@type":"userTypeRegular"}
            }
        }"#;
        let ev = parse_update(raw_str).unwrap();
        match ev {
            TgEvent::User { info, .. } => {
                assert_eq!(info.first_name, "Ada");
                assert_eq!(info.last_name, "");
                assert_eq!(info.profile_photo_id, Some(99));
            }
            other => panic!("expected User, got {other:?}"),
        }
    }
    #[test]
    fn profile_edit_extra_routes_to_editor_lane() {
        let raw = r#"{"@type":"ok","@extra":"fzpe:3:0"}"#;
        let ev = parse_update(raw).unwrap_or_else(|| panic!("fzpe extra must parse"));
        assert!(
            matches!(ev, super::TgEvent::ProfileEdit(r) if r == raw),
            "fzpe replies must route to ProfileEdit"
        );
        // A stale/foreign extra is not claimed by the editor lane.
        let foreign = r#"{"@type":"ok","@extra":"fzcp:3:0"}"#;
        let ev = parse_update(foreign).unwrap_or_else(|| panic!("fzcp extra must parse"));
        assert!(matches!(ev, super::TgEvent::ContactProfile(_)));
    }
    #[test]
    fn reply_message_correlates_via_extra() {
        let raw = r#"{
            "@type":"message",
            "@extra":"fz1",
            "id":"9",
            "chat_id":"1",
            "date":2,
            "is_outgoing":true,
            "content":{"@type":"messageText","text":{"@type":"formattedText","text":"ok","entities":[]}}
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::Reply { extra, result } => {
                assert_eq!(extra, "fz1");
                match result {
                    ReplyResult::Message(m) => assert_eq!(m.id, 9),
                    other => panic!("expected ReplyResult::Message, got {other:?}"),
                }
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }
    #[test]
    fn authorization_state_closed_parses() {
        let raw = r#"{"@type":"updateAuthorizationState","authorization_state":{"@type":"authorizationStateClosed"}}"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::Auth(AuthState::Closed, _) => {}
            other => panic!("expected Auth(Closed), got {other:?}"),
        }
    }
    #[test]
    fn non_text_media_reports_content_kind_label() {
        let raw = r#"{
            "@type":"updateNewMessage",
            "message":{
                "id":"1",
                "chat_id":"1",
                "date":1,
                "is_outgoing":false,
                "sender_id":{"@type":"messageSenderUser","user_id":"5"},
                "content":{"@type":"messagePhoto"}
            }
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::NewMessage(m) => {
                assert_eq!(m.text, "messagePhoto");
                assert_eq!(m.content_kind, ContentKind::NonText);
            }
            other => panic!("expected NewMessage, got {other:?}"),
        }
    }
    #[test]
    fn wait_email_address_is_a_distinct_state_from_wait_email_code() {
        let addr = r#"{"@type":"updateAuthorizationState","authorization_state":{"@type":"authorizationStateWaitEmailAddress","allow_apple_id":false,"allow_google_id":false}}"#;
        let ev = parse_update(addr).unwrap();
        assert!(
            matches!(ev, TgEvent::Auth(AuthState::WaitEmailAddress, _)),
            "address state must be distinct"
        );
        let code = r#"{"@type":"updateAuthorizationState","authorization_state":{"@type":"authorizationStateWaitEmailCode","allow_apple_id":false,"allow_google_id":false,"code_info":{"@type":"emailAddressAuthenticationCodeInfo","email_address_pattern":"a***@b.com","length":6},"email_address_reset_state":null}}"#;
        let ev = parse_update(code).unwrap();
        assert!(
            matches!(ev, TgEvent::Auth(AuthState::WaitEmailCode, _)),
            "code state must be distinct"
        );
    }
    #[test]
    fn update_chat_draft_message_routes_all_positions() {
        use crate::telegram::chat_folders::ChatListId;
        // A draft update carries the chat's full positions set; every entry is routed.
        let raw = r#"{
            "@type":"updateChatDraftMessage",
            "chat_id":9,
            "draft_message":{"@type":"draftMessage","date":0,"input_message_text":{"@type":"inputMessageText","text":{"@type":"formattedText","text":"hi","entities":[]}}},
            "positions":[{"@type":"chatPosition","list":{"@type":"chatListMain"},"order":300}]
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Chat(ChatUpdate::Positions { chat_id, positions }) => {
                assert_eq!(chat_id, 9);
                assert_eq!(positions, vec![(ChatListId::Main, Some(300), false)]);
            }
            other => panic!("expected Positions, got {other:?}"),
        }
        // Archiving: only an Archive-list position routes that list.
        let archived = r#"{
            "@type":"updateChatDraftMessage",
            "chat_id":9,
            "draft_message":{"@type":"draftMessage","date":0,"input_message_text":{"@type":"inputMessageText","text":{"@type":"formattedText","text":"hi","entities":[]}}},
            "positions":[{"@type":"chatPosition","list":{"@type":"chatListArchive"},"order":300}]
        }"#;
        match parse_update(archived).unwrap() {
            TgEvent::Chat(ChatUpdate::Positions { positions, .. }) => {
                assert_eq!(positions, vec![(ChatListId::Archive, Some(300), false)]);
            }
            other => panic!("expected Positions, got {other:?}"),
        }
        // Empty positions array -> no positions.
        let none = raw.replace(
            "\"positions\":[{\"@type\":\"chatPosition\",\"list\":{\"@type\":\"chatListMain\"},\"order\":300}]",
            "\"positions\":[]",
        );
        match parse_update(&none).unwrap() {
            TgEvent::Chat(ChatUpdate::Positions { positions, .. }) => {
                assert!(positions.is_empty());
            }
            other => panic!("expected Positions, got {other:?}"),
        }
    }
    #[test]
    fn rich_message_initial_history_is_text_not_raw_tag() {
        // A `messageRichMessage` in the initial history must yield a typed Text message
        // whose `text` is the extracted plaintext (block boundaries -> newlines), never the
        // raw `@type` tag. `plain_text` is false so it is never offered for plain-text edit.
        let raw = r#"{
            "@type":"messages",
            "@extra":"hist",
            "messages":[{
                "id":"1","chat_id":"2","date":3,"is_outgoing":false,
                "content":{
                    "@type":"messageRichMessage",
                    "message":{
                        "blocks":[
                            {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"Hello "}},
                            {"@type":"pageBlockParagraph","text":{
                                "@type":"richTextBold",
                                "text":{"@type":"richTextPlain","text":"world"}
                            }}
                        ]
                    }
                }
            }]
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::Reply { result, .. } => match result {
                ReplyResult::History(mut messages) => {
                    assert_eq!(messages.len(), 1);
                    let m = messages.remove(0);
                    assert_eq!(m.content_kind, ContentKind::Text);
                    assert_eq!(m.text, "Hello \nworld");
                    assert!(!m.plain_text, "a rich message is never plain-text editable");
                }
                other => panic!("expected History, got {other:?}"),
            },
            other => panic!("expected Reply, got {other:?}"),
        }
    }
    #[test]
    fn rich_message_content_update_extracts_text() {
        // `updateMessageContent` switching a message to a rich message carries the extracted
        // text as a Text kind (no stale plaintext, never treated as plain-text editable).
        let raw = r#"{
            "@type":"updateMessageContent",
            "chat_id":"1",
            "message_id":"9",
            "new_content":{
                "@type":"messageRichMessage",
                "message":{
                    "blocks":[
                        {"@type":"pageBlockSectionHeading","text":{"@type":"richTextPlain","text":"Title"},"size":1},
                        {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"Body"}}
                    ]
                }
            }
        }"#;
        let ev = parse_update(raw).unwrap();
        match ev {
            TgEvent::ContentUpdated {
                text,
                content_kind,
                plain_text,
                ..
            } => {
                assert_eq!(content_kind, ContentKind::Text);
                assert_eq!(text, "Title\nBody");
                assert!(!plain_text);
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
    }
    #[test]
    fn chat_last_message_label_never_shows_rich_tag() {
        // The sidebar/chat-list preview comes from `updateChatLastMessage`; a rich last
        // message must yield the extracted text, not `messageRichMessage`.
        let raw = r#"{
            "@type":"updateChatLastMessage",
            "chat_id":"1",
            "last_message":{
                "content":{
                    "@type":"messageRichMessage",
                    "message":{"blocks":[
                        {"@type":"pageBlockParagraph","text":{"@type":"richTextPlain","text":"last text"}}
                    ]}
                }
            },
            "positions":[{"@type":"chatPosition","list":{"@type":"chatListMain"},"order":1}]
        }"#;
        match parse_update(raw).unwrap() {
            TgEvent::Chat(ChatUpdate::LastMessage { last_message, .. }) => {
                assert_eq!(last_message.as_deref(), Some("last text"));
            }
            other => panic!("expected Chat LastMessage, got {other:?}"),
        }
    }
    #[test]
    fn favorites_write_replies_route_raw_and_are_never_claimed_by_favorites() {
        // A `fzw`-tagged `ok`/`error` must route to FavoritesWrite, not to Favorites.
        for kind in ["ok", "error"] {
            let raw = serde_json::json!({"@type":kind,"@extra":"fzw1"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::FavoritesWrite(r)) if r == raw),
                "{kind} with fzw @extra must route to FavoritesWrite"
            );
        }
        // `fzf` still routes to the read-only favorites coordinator and never to the
        // write lane, so the two never cross.
        let fav = serde_json::json!({"@type":"animations","@extra":"fzf7"}).to_string();
        assert!(matches!(
            super::parse_update(&fav),
            Some(super::TgEvent::Favorites(_))
        ));
    }
    #[test]
    fn packs_write_replies_route_raw_and_are_never_claimed_by_installed_packs() {
        // A `fzx`-tagged `ok`/`stickerSets`/`stickerSet` must route to PacksWrite, never
        // to the read-only installed-packs coordinator.
        for (kind, extra) in [
            ("ok", "fzx1"),
            ("stickerSets", "fzx2"),
            ("stickerSet", "fzx3"),
        ] {
            let raw = serde_json::json!({"@type":kind,"@extra":extra}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::PacksWrite(r)) if r == raw),
                "{kind} with {extra} must route to PacksWrite"
            );
        }
        // `fzip` still routes to installed_packs.
        let installed = serde_json::json!({"@type":"stickerSets","@extra":"fzip:0"}).to_string();
        assert!(matches!(
            super::parse_update(&installed),
            Some(super::TgEvent::InstalledPacks(_))
        ));
    }
    #[test]
    fn pack_transfer_replies_route_raw_and_do_not_claim_neighbors() {
        // `fzpk`-tagged replies always route to PackTransfer.
        for kind in [
            "getInstalledStickerSets",
            "getArchivedStickerSets",
            "searchStickerSet",
            "changeStickerSet",
            "stickerSets",
            "stickerSet",
            "ok",
            "error",
        ] {
            let raw = serde_json::json!({"@type": kind, "@extra":"fzpk12"}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::PackTransfer(r)) if r == raw),
                "{kind} with fzpk @extra must route to PackTransfer"
            );
        }
        // `fzx` still routes to PacksWrite and never to PackTransfer.
        let write = serde_json::json!({"@type":"ok","@extra":"fzx7"}).to_string();
        assert!(matches!(
            super::parse_update(&write),
            Some(super::TgEvent::PacksWrite(_))
        ));
        // `fzip:` still routes to InstalledPacks and never to PackTransfer.
        let installed = serde_json::json!({"@type":"stickerSets","@extra":"fzip:0"}).to_string();
        assert!(matches!(
            super::parse_update(&installed),
            Some(super::TgEvent::InstalledPacks(_))
        ));
    }
    #[test]
    fn sponsored_replies_require_a_hex_suffix_and_do_not_claim_colliders() {
        // Genuine sponsored tokens (`fzsp` + hex, as the controller's token counter
        // emits) route to the sponsored lane with the raw JSON retained.
        for extra in ["fzsp0", "fzsp1", "fzspf", "fzsp1a2b"] {
            let raw = serde_json::json!({"@type":"sponsoredMessages","@extra": extra}).to_string();
            assert!(
                matches!(super::parse_update(&raw), Some(super::TgEvent::Sponsored(r)) if r == raw),
                "{extra} must route to Sponsored"
            );
        }
        // A prefix collision or a non-hex / empty suffix must NOT be claimed by the
        // sponsored lane (strict suffix validation, along the lines of the scheduled /
        // forum lanes), so a foreign `@extra` is never mis-routed.
        for extra in ["fzsp", "fzsp-wrong", "fzspX", "fzsp:x", "fzspp"] {
            let raw = serde_json::json!({"@type":"ok","@extra": extra}).to_string();
            assert!(
                !matches!(
                    super::parse_update(&raw),
                    Some(super::TgEvent::Sponsored(_))
                ),
                "{extra} must not route to Sponsored"
            );
        }
    }
    #[test]
    fn global_search_shared_media_folder_edit_replies_route_strictly() {
        // Genuine tokens route to their own event, raw JSON retained.
        let cases = [
            ("fzhs0", "foundMessages", "GlobalSearch"),
            ("fzhs1a2b", "foundMessages", "GlobalSearch"),
            ("fzhm0", "foundChatMessages", "SharedMedia"),
            ("fzhm1a2b", "chatMessageCounts", "SharedMedia"),
            ("fzfe0", "chatFolder", "FolderEdit"),
            ("fzfe1a2b", "ok", "FolderEdit"),
        ];
        for (extra, ty, variant) in cases {
            let raw = serde_json::json!({"@type": ty, "@extra": extra}).to_string();
            let parsed = super::parse_update(&raw);
            let ok = match variant {
                "GlobalSearch" => {
                    matches!(parsed, Some(super::TgEvent::GlobalSearch(r)) if r == raw)
                }
                "SharedMedia" => matches!(parsed, Some(super::TgEvent::SharedMedia(r)) if r == raw),
                _ => matches!(parsed, Some(super::TgEvent::FolderEdit(r)) if r == raw),
            };
            assert!(ok, "token {extra} must route to {variant}");
        }
        // An empty or non-hex suffix is never claimed by these lanes, and a neighbouring
        // prefix (fzf / fzg / fzr) is never stolen by them.
        for extra in ["fzhs", "fzhs-x", "fzhsX", "fzhm", "fzhm:x", "fzfe", "fzfeX"] {
            let raw = serde_json::json!({"@type":"ok","@extra": extra}).to_string();
            assert!(
                !matches!(
                    super::parse_update(&raw),
                    Some(super::TgEvent::GlobalSearch(_))
                        | Some(super::TgEvent::SharedMedia(_))
                        | Some(super::TgEvent::FolderEdit(_))
                ),
                "{extra} must not route to any global/media/folder lane"
            );
        }
        for extra in ["fzf0", "fzg0", "fzr0", "fzq0"] {
            let raw = serde_json::json!({"@type":"ok","@extra": extra}).to_string();
            assert!(
                !matches!(
                    super::parse_update(&raw),
                    Some(super::TgEvent::GlobalSearch(_))
                        | Some(super::TgEvent::SharedMedia(_))
                        | Some(super::TgEvent::FolderEdit(_))
                ),
                "{extra} must not be stolen by global/media/folder lanes"
            );
        }
    }
    /// Every `@extra` prefix already claimed by another lane, so we can assert the two new
    /// write-lane prefixes never collide (are never a prefix of, nor prefixed by, any).
    const KNOWN_PREFIXES: &[&str] = &[
        "fzs",
        "fzr",
        "fzi",
        "fzf",
        "fzip",
        "fzdp",
        "fzds",
        "fzpg",
        "fzsv",
        "fzsp",
        "fzgp",
        "fzci",
        "fzli",
        "fzft",
        "fzfa",
        "fzme",
        "fzmx",
        "fzmo",
        "fzns",
        "fzno",
        "fzne",
        "fzjr",
        "fzmb",
        "fzib",
        "fzkb",
        "fzma",
        "fzcl",
        "fzcm",
        "fzcf",
        "fzldr",
        "fzsq",
        "fzq",
        "fzsm",
        "fzsr",
        "fzfw",
        "fzcp",
        "fzg",
        "fzdt",
        "fzpin",
        "fzcd",
        "fzra",
        "fza",
        "fzpreview",
        "fzce",
        "fztg",
        "fzbm",
        "fzbr",
        "fzbot",
        "fzhs",
        "fzhm",
        "fzfe",
        "fzfs",
        "fzys",
        "fzyx",
        "fzvc",
        "fzvg",
        "fztd",
        "fztr",
        "fztx",
    ];
    #[test]
    fn write_lane_prefixes_never_collide_with_existing_lanes() {
        let candidates = ["fzw", "fzx"];
        for cand in candidates {
            for known in KNOWN_PREFIXES {
                let cand_prefix_of_known = known.starts_with(cand);
                let known_prefix_of_cand = cand.starts_with(known);
                assert!(
                    !cand_prefix_of_known && !known_prefix_of_cand,
                    "{cand:?} and {known:?} are not prefix-disjoint"
                );
            }
        }
    }
    #[test]
    fn stories_prefix_is_disjoint_from_existing_lanes() {
        // The `fzys` story lane must never be a prefix of, nor prefixed by, any other
        // lane tag, so a story reply is never mis-claimed by a sibling lane. `fzys` is
        // itself a member of `KNOWN_PREFIXES` (so future candidate lanes are checked
        // against it), so the self-comparison is excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fzys" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fzys");
            let known_prefix_of_cand = "fzys".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fzys and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn chat_export_prefix_is_disjoint_from_existing_lanes() {
        // The `fzyx` chat-history export lane must never be a prefix of, nor prefixed by,
        // any other lane tag, so an export reply is never mis-claimed by a sibling lane.
        // `fzyx` is itself a member of `KNOWN_PREFIXES`, so the self-comparison is excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fzyx" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fzyx");
            let known_prefix_of_cand = "fzyx".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fzyx and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn text_translate_prefix_is_disjoint_from_existing_lanes() {
        // The `fztx` select-text translate lane must never be a prefix of, nor prefixed
        // by, any other lane tag, so a translate reply is never mis-claimed by a sibling
        // lane. `fztx` is itself a member of `KNOWN_PREFIXES`, so the self-comparison is
        // excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fztx" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fztx");
            let known_prefix_of_cand = "fztx".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fztx and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn draft_translate_prefix_is_disjoint_from_existing_lanes() {
        // The `fztd` composer-draft translate lane must never be a prefix of, nor
        // prefixed by, any other lane tag, so a draft-translate reply is never
        // mis-claimed by a sibling lane. `fztd` is itself a member of
        // `KNOWN_PREFIXES`, so the self-comparison is excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fztd" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fztd");
            let known_prefix_of_cand = "fztd".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fztd and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn group_call_prefix_is_disjoint_from_existing_lanes() {
        // The `fzvg` group-call lane must never be a prefix of, nor prefixed by, any
        // other lane tag, so a group-call reply is never mis-claimed by a sibling
        // lane (in particular it must not collide with the 1:1 `fzvc` call lane).
        // `fzvg` is itself a member of `KNOWN_PREFIXES`, so the self-comparison is
        // excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fzvg" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fzvg");
            let known_prefix_of_cand = "fzvg".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fzvg and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn speech_prefix_is_disjoint_from_existing_lanes() {
        // The `fzsr` recognize-speech lane must never be a prefix of, nor prefixed by,
        // any other lane tag, so a speech reply is never mis-claimed by a sibling lane.
        // The legacy resend `fzs` built-only send-extra prefix (which never claims
        // replies via a predicate) is the one intentional family relation: `fzsr`
        // legitimately begins with it, so it is excluded from the disjointness check.
        for known in KNOWN_PREFIXES {
            if *known == "fzsr" || *known == "fzs" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fzsr");
            let known_prefix_of_cand = "fzsr".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fzsr and {known:?} are not prefix-disjoint"
            );
        }
    }
    #[test]
    fn group_call_text_reply_routes_only_to_the_group_lane() {
        // A `text` reply carrying an `fzvg`-prefixed @extra is a joinVideoChat
        // response: it must surface the server's join response, not be swallowed as
        // an `Empty` reply. Any other `text` reply falls through to `Empty`.
        let join = r#"{"@type":"text","@extra":"fzvg0","text":"{\"ufrag\":\"x\"}"}"#;
        assert!(matches!(
            super::parse_update(join),
            Some(super::TgEvent::Reply {
                extra,
                result: super::ReplyResult::GroupCallText { text },
            }) if extra == "fzvg0" && text.contains("ufrag")
        ));
        // An unrelated `text` reply (e.g. a search entities result) stays `Empty`.
        let other = r#"{"@type":"text","@extra":"ab1","text":"hello"}"#;
        assert!(matches!(
            super::parse_update(other),
            Some(super::TgEvent::Reply {
                result: super::ReplyResult::Empty,
                ..
            })
        ));
    }
    #[test]
    fn speech_request_error_routes_failed() {
        // A `recognizeSpeech` `error` reply carrying an `fzsr:` @extra is correlated by the
        // lane and must surface as `TgEvent::SpeechRequestFailed`, never as a generic reply.
        let fail = r#"{"@type":"error","@extra":"fzsr:-1001234567890:4194304000:7","code":400,"message":"bad"}"#;
        assert!(matches!(
            super::parse_update(fail),
            Some(super::TgEvent::SpeechRequestFailed {
                chat_id,
                message_id,
                seq,
            }) if chat_id == -1001234567890 && message_id == 4194304000 && seq == 7
        ));
        // An `ok` reply for the same lane changes nothing; it must route to a benign `Empty`
        // reply so the session's generic path can ignore it.
        let ok = r#"{"@type":"ok","@extra":"fzsr:-1001234567890:4194304000:7"}"#;
        assert!(matches!(
            super::parse_update(ok),
            Some(super::TgEvent::Reply {
                extra,
                result: super::ReplyResult::Empty,
            }) if extra == "fzsr:-1001234567890:4194304000:7"
        ));
        // A stray `fzsr`-prefixed token with an invalid shape is never claimed by the lane.
        let malformed = r#"{"@type":"error","@extra":"fzsr:x:2:3","code":400,"message":"bad"}"#;
        assert!(matches!(
            super::parse_update(malformed),
            Some(super::TgEvent::Reply {
                result: super::ReplyResult::Error { .. },
                ..
            })
        ));
    }
    #[test]
    fn content_update_carries_speech() {
        // An `updateMessageContent` that re-attaches a voice note's recognized text must carry
        // the parsed `speech` result on `ContentUpdated`, so the session can detect a
        // speech-only update (no text/caption/entity change) and avoid disturbing the message.
        let raw = serde_json::json!({
            "@type": "updateMessageContent",
            "chat_id": -1001234567890_i64,
            "message_id": 4194304000_i64,
            "new_content": {
                "@type": "messageVoiceNote",
                "voice_note": {
                    "@type": "voiceNote",
                    "duration": 5,
                    "waveform": "AA==",
                    "mime_type": "audio/ogg",
                    "speech_recognition_result": {
                        "@type": "speechRecognitionResultText",
                        "text": "Hello world this is a transcript",
                    },
                    "voice": {"@type": "file", "id": 9, "size": 100},
                },
            },
        })
        .to_string();
        let ev = super::parse_update(&raw).unwrap();
        match ev {
            super::TgEvent::ContentUpdated { speech, .. } => {
                assert_eq!(
                    speech,
                    Some(crate::telegram::model::SpeechResult::Text(
                        "Hello world this is a transcript".to_string()
                    ))
                );
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
        // A pending partial is carried through the same event.
        let pending = serde_json::json!({
            "@type": "updateMessageContent",
            "chat_id": -1001234567890_i64,
            "message_id": 4195352576_i64,
            "new_content": {
                "@type": "messageVideoNote",
                "video_note": {
                    "@type": "videoNote",
                    "duration": 3,
                    "waveform": "AA==",
                    "length": 320,
                    "speech_recognition_result": {
                        "@type": "speechRecognitionResultPending",
                        "partial_text": "Hello wo",
                    },
                    "video": {"@type": "file", "id": 11, "size": 200},
                },
            },
        })
        .to_string();
        let ev2 = super::parse_update(&pending).unwrap();
        match ev2 {
            super::TgEvent::ContentUpdated { speech, .. } => {
                assert_eq!(
                    speech,
                    Some(crate::telegram::model::SpeechResult::Pending(
                        "Hello wo".to_string()
                    ))
                );
            }
            other => panic!("expected ContentUpdated, got {other:?}"),
        }
    }
    #[test]
    fn chat_export_history_replies_route_only_to_the_export_lane() {
        // A `messages` reply carrying an `fzyx`-prefixed @extra is a chat-history export page:
        // it routes to `ChatExportPage` (raw), never to the typed `Reply` lane, so the export
        // can parse the page itself and keep the raw `content` only for what it collects.
        let export_page = r#"{"@type":"messages","@extra":"fzyx1","messages":[]}"#;
        assert!(matches!(
            super::parse_update(export_page),
            Some(super::TgEvent::ChatExportPage { extra, raw })
                if extra == "fzyx1" && raw.contains("\"messages\"")
        ));
        // Any other history reply (e.g. the open chat's own getChatHistory) stays on the typed
        // `Reply` lane and is never claimed by the export lane.
        let ordinary = r#"{"@type":"messages","@extra":"ab1","messages":[]}"#;
        assert!(matches!(
            super::parse_update(ordinary),
            Some(super::TgEvent::Reply { extra, result })
                if extra == "ab1" && matches!(result, super::ReplyResult::History(_))
        ));
    }
    #[test]
    fn new_settings_and_moderation_prefixes_never_steal_each_other() {
        // fzns / fzmo / fzjr / fzmb / fzme / fzmx must be mutually prefix-disjoint so none of
        // them mis-claims another lane's reply. Any pair must not share a prefix.
        let lanes = ["fzns", "fzmo", "fzjr", "fzmb", "fzme", "fzmx"];
        for a in lanes {
            for b in lanes {
                if a != b {
                    assert!(
                        !a.starts_with(b),
                        "{a:?} is a prefix of {b:?} (would steal replies)"
                    );
                    assert!(
                        !b.starts_with(a),
                        "{b:?} is a prefix of {a:?} (would steal replies)"
                    );
                }
            }
        }
    }
    #[test]
    fn media_export_file_replies_are_not_claimed_by_members_lane() {
        // A `downloadFile` reply (a `file` object) carrying a `fzmx`-prefixed `@extra` must
        // route to the media-export file path (TgEvent::FileReply), never to the `fzme`
        // members lane. Conversely a members reply still routes to Members.
        let export_reply = r#"{"@type":"file","@extra":"fzmx1","id":42,"size":10,"local":{"@type":"localFile","path":"/tmp/a"}}"#;
        assert!(matches!(
            super::parse_update(export_reply),
            Some(super::TgEvent::FileReply { extra, file }) if extra == "fzmx1" && file.id == 42
        ));
        // The export lane claims any `fzmx`-prefixed extra (even a bare `fzmx`) and never a
        // members token.
        assert!(crate::telegram::media_export::is_export_extra("fzmx1"));
        assert!(crate::telegram::media_export::is_export_extra("fzmx"));
        assert!(!crate::telegram::media_export::is_export_extra("fzme1"));
        // The members lane still claims its digit-suffixed `fzme<n>` and never `fzmx<n>`.
        assert!(crate::telegram::chat_members::is_chat_members_extra(
            "fzme1"
        ));
        assert!(!crate::telegram::chat_members::is_chat_members_extra(
            "fzme"
        ));
        assert!(!crate::telegram::chat_members::is_chat_members_extra(
            "fzmx1"
        ));
        // A members-shaped `file` reply (`fzme<n>`) still routes to the members lane.
        let members_reply = r#"{"@type":"file","@extra":"fzme1","id":43,"size":10,"local":{"@type":"localFile","path":"/tmp/b"}}"#;
        assert!(matches!(
            super::parse_update(members_reply),
            Some(super::TgEvent::Members(_))
        ));
    }
    #[test]
    fn saved_chat_lane_is_fzfs_prefixed_and_not_stolen() {
        // A fzfs: reply routes to SavedChatReply with the chat object.
        let raw = r#"{"@type":"chat","@extra":"fzfs:fz:2a","id":"7","type":{"@type":"chatTypePrivate","user_id":"7"}}"#;
        assert!(matches!(
            super::parse_update(raw),
            Some(super::TgEvent::SavedChatReply { extra, chat: Some(_) }) if extra == "fzfs:fz:2a"
        ));
        // A non-hex suffix is not claimed (foreign).
        let foreign = r#"{"@type":"chat","@extra":"fzfs:fz:zz","id":"7","type":{"@type":"chatTypePrivate","user_id":"7"}}"#;
        assert!(
            !matches!(
                super::parse_update(foreign),
                Some(super::TgEvent::SavedChatReply { .. })
            ),
            "fzfs:fz:zz must not be claimed"
        );
        // `fzf` (favorites) is the only textual prefix of `fzfs`; its digit-only tail check
        // must ensure it does not mis-claim a `fzfs:` reply, and a real favorites token must
        // never route to SavedChatReply.
        assert!(
            !crate::telegram::favorites::is_favorites_extra("fzfs:fz:2a"),
            "fzfs must not be claimed by the fzf favorites lane"
        );
        let fav = r#"{"@type":"animations","@extra":"fzf1"}"#;
        assert!(matches!(
            super::parse_update(fav),
            Some(super::TgEvent::Favorites(_))
        ));
        // The new tag is disjoint from the generic `fz:` token.
        let tag = "fzfs:";
        assert!(!tag.starts_with("fz:") && !"fz:".starts_with(tag));
    }
    #[test]
    fn chat_permissions_voice_notes_parse_fail_closed() {
        // Absent permissions object: the default denies voice notes and writes.
        let p = super::chat_permissions(None);
        assert!(!p.can_send_voice_notes);
        assert!(!p.can_send_messages);
        // Voice notes positively true but no other switch: this alone must make the chat
        // writable (SEND_SWITCHES union) and parse the dedicated flag true.
        let v = serde_json::json!({"can_send_voice_notes": true});
        let p = super::chat_permissions(Some(&v));
        assert!(p.can_send_voice_notes);
        assert!(p.can_send_messages);
        // Voice notes false / absent while another switch is on: not offered, still writable.
        let absent = serde_json::json!({"can_send_basic_messages": true});
        let p = super::chat_permissions(Some(&absent));
        assert!(!p.can_send_voice_notes);
        assert!(p.can_send_messages);
        // Malformed (non-bool) voice-note value is treated as false (fail closed).
        let bad =
            serde_json::json!({"can_send_voice_notes": "yes", "can_send_basic_messages": true});
        let p = super::chat_permissions(Some(&bad));
        assert!(!p.can_send_voice_notes);
        assert!(p.can_send_messages);
    }

    #[test]
    fn chat_permissions_video_notes_parse_fail_closed() {
        // Absent permissions object: the default denies video notes and writes.
        let p = super::chat_permissions(None);
        assert!(!p.can_send_video_notes);
        // Video notes positively true but no other switch: this alone must make the chat
        // writable (SEND_SWITCHES union) and parse the dedicated flag true.
        let v = serde_json::json!({"can_send_video_notes": true});
        let p = super::chat_permissions(Some(&v));
        assert!(p.can_send_video_notes);
        assert!(p.can_send_messages);
        // Video notes false / absent while another switch is on: not offered, still writable.
        let absent = serde_json::json!({"can_send_basic_messages": true});
        let p = super::chat_permissions(Some(&absent));
        assert!(!p.can_send_video_notes);
        assert!(p.can_send_messages);
        // Malformed (non-bool) video-note value is treated as false (fail closed).
        let bad =
            serde_json::json!({"can_send_video_notes": "yes", "can_send_basic_messages": true});
        let p = super::chat_permissions(Some(&bad));
        assert!(!p.can_send_video_notes);
        assert!(p.can_send_messages);
    }

    #[test]
    fn fzvc_lane_is_disjoint_from_existing_lanes() {
        // The `fzvc` call-request lane must never be a prefix of, nor prefixed by, any other
        // lane token, so a call reply is never mis-claimed by a sibling lane and never steals
        // a sibling's reply. `fzvc` is itself a member of `KNOWN_PREFIXES`, so the
        // self-comparison is excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fzvc" {
                continue;
            }
            let cand_prefix_of_known = known.starts_with("fzvc");
            let known_prefix_of_cand = "fzvc".starts_with(known);
            assert!(
                !cand_prefix_of_known && !known_prefix_of_cand,
                "fzvc and {known:?} are not prefix-disjoint"
            );
        }
        assert!(crate::telegram::calls::is_calls_extra("fzvc0"));
        assert!(crate::telegram::calls::is_calls_extra("fzvc"));
        assert!(!crate::telegram::calls::is_calls_extra("fzys0"));
        assert!(!crate::telegram::calls::is_calls_extra("fzf0"));
    }

    #[test]
    fn call_update_and_signaling_parse() {
        // A full `updateCall` (ready state with servers/key/config) parses into `Call`, and the
        // Debug impl redacts the key/config/server bytes.
        let update = r#"{
            "@type":"updateCall",
            "call":{
                "id":5,
                "unique_id":55,
                "user_id":77,
                "is_outgoing":true,
                "is_video":false,
                "state":{
                    "@type":"callStateReady",
                    "protocol":{"@type":"callProtocol","udp_p2p":true,"udp_reflector":true,"min_layer":65,"max_layer":92,"library_versions":["8.0.0"]},
                    "servers":[{"@type":"callServer","id":7,"ip_address":"10.0.0.7","ipv6_address":"::1","port":3478,"type":{"@type":"callServerTypeTelegramReflector","is_tcp":false,"peer_tag":"AQID"}}],
                    "config":"{\"secret\":\"cx\"}",
                    "encryption_key":"CQgHBg==",
                    "emojis":["\uD83D\uDE00","\uD83D\uDE04"],
                    "allow_p2p":true,
                    "custom_parameters":"{\"k\":\"v\"}"
                }
            }
        }"#;
        let parsed = super::parse_update(update).expect("updateCall must parse");
        match &parsed {
            super::TgEvent::Call(info) => {
                assert_eq!(info.id, 5);
                assert_eq!(info.user_id, 77);
                assert!(info.is_outgoing);
                assert!(!info.is_video);
                match &info.state {
                    crate::telegram::model::CallState::Ready(ready) => {
                        assert!(ready.allow_p2p);
                        assert!(ready.protocol.udp_p2p);
                        assert_eq!(ready.emojis.len(), 2);
                        assert_eq!(ready.servers.len(), 1);
                        assert_eq!(ready.servers[0].id, 7);
                        assert_eq!(ready.encryption_key, vec![9, 8, 7, 6]);
                    }
                    other => panic!("expected ready, got {other:?}"),
                }
                let debug = format!("{:?}", info);
                assert!(debug.contains("<redacted>"), "must redact: {debug}");
                assert!(!debug.contains("10.0.0.7"), "server leaked: {debug}");
                assert!(!debug.contains("secret"), "config leaked: {debug}");
            }
            other => panic!("expected Call, got {other:?}"),
        }
        // A malformed updateCall (no state) is dropped, not half-applied.
        let bad = r#"{"@type":"updateCall","call":{"id":5,"user_id":77}}"#;
        assert!(super::parse_update(bad).is_none());
        // `updateNewCallSignalingData` parses into `CallSignaling`; the data decodes from base64.
        let sig = r#"{"@type":"updateNewCallSignalingData","call_id":5,"data":"aGVsbG8="}"#;
        match super::parse_update(sig) {
            Some(super::TgEvent::CallSignaling(s)) => {
                assert_eq!(s.call_id, 5);
                assert_eq!(s.data, b"hello");
            }
            other => panic!("expected CallSignaling, got {other:?}"),
        }
    }

    #[test]
    fn call_request_replies_route_to_generic_reply() {
        // A `callId` reply (createCall/acceptCall success) and an `ok` reply (discard /
        // sendCallSignalingData success) carry a `fzvc` extra and are routed to the generic
        // `Reply` lane, where the session intercepts them by prefix. They are never claimed
        // by a sibling lane.
        let id_reply = r#"{"@type":"callId","@extra":"fzvc3","id":9}"#;
        assert!(matches!(
            super::parse_update(id_reply),
            Some(super::TgEvent::Reply { extra, result: super::ReplyResult::CallId { id: 9 } })
                if extra == "fzvc3"
        ));
        let ok_reply = r#"{"@type":"ok","@extra":"fzvc4"}"#;
        assert!(matches!(
            super::parse_update(ok_reply),
            Some(super::TgEvent::Reply { extra, result: super::ReplyResult::Empty })
                if extra == "fzvc4"
        ));
    }

    #[test]
    fn chat_video_chat_and_update_parse() {
        // A chat object with a video_chat binding parses the group-call id and the
        // has_participants flag into ChatInfo.video_chat.
        let chat = r#"{
            "@type":"chat",
            "id":20,
            "title":"Group",
            "video_chat":{"@type":"videoChat","group_call_id":99,"has_participants":true}
        }"#;
        match super::parse_update(chat) {
            Some(super::TgEvent::Chat(crate::telegram::model::ChatUpdate::Full(info))) => {
                let vc = info.video_chat.expect("video_chat must parse");
                assert_eq!(vc.group_call_id, 99);
                assert!(vc.has_participants);
            }
            other => panic!("expected Full chat, got {other:?}"),
        }
        // An updateChatVideoChat applies as a field-scoped VideoChat update.
        let upd = r#"{"@type":"updateChatVideoChat","chat_id":20,"video_chat":{"@type":"videoChat","group_call_id":55,"has_participants":false}}"#;
        assert!(matches!(
            super::parse_update(upd),
            Some(super::TgEvent::Chat(crate::telegram::model::ChatUpdate::VideoChat {
                chat_id: 20,
                video_chat: Some(vc),
            })) if vc.group_call_id == 55 && !vc.has_participants
        ));
        // An update carrying no video_chat clears the binding (fail closed).
        let cleared = r#"{"@type":"updateChatVideoChat","chat_id":20,"video_chat":null}"#;
        assert!(matches!(
            super::parse_update(cleared),
            Some(super::TgEvent::Chat(
                crate::telegram::model::ChatUpdate::VideoChat {
                    chat_id: 20,
                    video_chat: None,
                }
            ))
        ));
    }

    #[test]
    fn group_call_update_participant_and_id_reply_parse() {
        // updateGroupCall parses into GroupCall and the Debug impl redacts the title.
        let upd = r#"{
            "@type":"updateGroupCall",
            "group_call":{"@type":"groupCall","id":99,"title":"Admin group","is_active":true,"is_joined":true,"need_rejoin":false,"can_be_managed":true,"participant_count":5,"mute_new_participants":false}
        }"#;
        match super::parse_update(upd) {
            Some(super::TgEvent::GroupCall(info)) => {
                assert_eq!(info.id, 99);
                assert!(info.is_active);
                assert!(info.is_joined);
                assert!(info.can_be_managed);
                assert_eq!(info.participant_count, 5);
                let debug = format!("{:?}", info);
                assert!(debug.contains("<redacted>"), "must redact title: {debug}");
                assert!(!debug.contains("Admin"), "title leaked: {debug}");
            }
            other => panic!("expected GroupCall, got {other:?}"),
        }
        // updateGroupCallParticipant parses the live participant row.
        let part = r#"{
            "@type":"updateGroupCallParticipant",
            "group_call_id":99,
            "participant":{
                "@type":"groupCallParticipant",
                "participant_id":{"@type":"messageSenderUser","user_id":77},
                "is_current_user":false,
                "is_speaking":true,
                "is_muted_for_all_users":false,
                "can_unmute_self":true,
                "is_hand_raised":true,
                "order":"100"
            }
        }"#;
        match super::parse_update(part) {
            Some(super::TgEvent::GroupCallParticipant(p)) => {
                assert_eq!(p.group_call_id, 99);
                assert_eq!(
                    p.participant_id,
                    crate::telegram::model::ParticipantSender::User(77)
                );
                assert!(p.is_speaking);
                assert!(p.is_hand_raised);
                assert!(p.can_unmute_self);
                assert_eq!(p.order, 100);
            }
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        }
        // A malformed participant without a sender id is dropped.
        let bad = r#"{"@type":"updateGroupCallParticipant","group_call_id":99,"participant":{"@type":"groupCallParticipant","is_current_user":true}}"#;
        assert!(super::parse_update(bad).is_none());
        // A groupCallId reply routes to the fzvg lane with the server-assigned id.
        let id_reply = r#"{"@type":"groupCallId","@extra":"fzvg7","id":123}"#;
        assert!(matches!(
            super::parse_update(id_reply),
            Some(super::TgEvent::Reply { extra, result: super::ReplyResult::GroupCallId { id: 123 } })
                if extra == "fzvg7"
        ));
    }

    #[test]
    fn group_participant_video_info_parse() {
        use crate::telegram::model::GroupCallVideoInfo;

        // A participant with a live camera track: video_info parses to a `video` Some with the
        // endpoint, source-group semantics/ids, and the not-paused flag.
        let with_video = r#"{
            "@type":"updateGroupCallParticipant",
            "group_call_id":99,
            "participant":{
                "@type":"groupCallParticipant",
                "participant_id":{"@type":"messageSenderUser","user_id":77},
                "is_current_user":false,
                "order":"100",
                "video_info":{
                    "@type":"groupCallParticipantVideoInfo",
                    "endpoint_id":"ep-a",
                    "is_paused":false,
                    "source_groups":[
                        {"@type":"groupCallVideoSourceGroup","semantics":"FID","source_ids":[1001,1002]}
                    ]
                }
            }
        }"#;
        let p = match super::parse_update(with_video) {
            Some(super::TgEvent::GroupCallParticipant(p)) => p,
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        };
        let video = p.video.expect("video_info should parse to a track");
        assert_eq!(video.endpoint, "ep-a");
        assert!(!video.is_paused);
        assert!(!video.is_screen_sharing);
        assert_eq!(video.source_groups.len(), 1);
        assert_eq!(video.source_groups[0].semantics, "FID");
        assert_eq!(video.source_groups[0].source_ids, vec![1001, 1002]);
        assert!(p.screen_sharing.is_none(), "no screen share track");

        // A paused camera track is preserved as paused (never rendered as live).
        let paused = with_video.replace("\"is_paused\":false", "\"is_paused\":true");
        let p = match super::parse_update(&paused) {
            Some(super::TgEvent::GroupCallParticipant(p)) => p,
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        };
        assert!(p.video.unwrap().is_paused);

        // Absent video_info -> `video` is None (fail closed), so no tile is ever shown.
        let no_video = r#"{
            "@type":"updateGroupCallParticipant",
            "group_call_id":99,
            "participant":{
                "@type":"groupCallParticipant",
                "participant_id":{"@type":"messageSenderUser","user_id":77},
                "is_current_user":false,
                "order":"100"
            }
        }"#;
        let p = match super::parse_update(no_video) {
            Some(super::TgEvent::GroupCallParticipant(p)) => p,
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        };
        assert!(p.video.is_none());

        // A screen-share-only participant: `screen_sharing` is parsed separately and marked
        // is_screen_sharing, while `video` stays None.
        let screen_only = r#"{
            "@type":"updateGroupCallParticipant",
            "group_call_id":99,
            "participant":{
                "@type":"groupCallParticipant",
                "participant_id":{"@type":"messageSenderUser","user_id":77},
                "is_current_user":false,
                "order":"100",
                "screen_sharing_video_info":{
                    "@type":"groupCallParticipantVideoInfo",
                    "endpoint_id":"ep-s",
                    "is_paused":false,
                    "source_groups":[
                        {"@type":"groupCallVideoSourceGroup","semantics":"SIM","source_ids":[3001]}
                    ]
                }
            }
        }"#;
        let p = match super::parse_update(screen_only) {
            Some(super::TgEvent::GroupCallParticipant(p)) => p,
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        };
        assert!(p.video.is_none());
        let ss = p
            .screen_sharing
            .expect("screen_sharing video_info should parse");
        let _: GroupCallVideoInfo = ss.clone();
        assert!(ss.is_screen_sharing);
        assert_eq!(ss.endpoint, "ep-s");
        assert_eq!(ss.source_groups.len(), 1);

        // A malformed video_info (no endpoint_id) still yields a track (endpoint empty), never
        // a parse failure, and never a real tile (an empty endpoint is not in the routing set).
        let malformed = r#"{
            "@type":"updateGroupCallParticipant",
            "group_call_id":99,
            "participant":{
                "@type":"groupCallParticipant",
                "participant_id":{"@type":"messageSenderUser","user_id":77},
                "is_current_user":false,
                "order":"100",
                "video_info":{"@type":"groupCallParticipantVideoInfo","is_paused":false}
            }
        }"#;
        let p = match super::parse_update(malformed) {
            Some(super::TgEvent::GroupCallParticipant(p)) => p,
            other => panic!("expected GroupCallParticipant, got {other:?}"),
        };
        assert_eq!(p.video.as_ref().unwrap().endpoint, "");
    }

    #[test]
    fn parse_update_notification_group_new_message_and_push() {
        let msg = serde_json::json!({
            "@type": "message",
            "id": 100,
            "chat_id": 10,
            "date": 100,
            "is_outgoing": false,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}},
        });
        let raw = serde_json::json!({
            "@type": "updateNotificationGroup",
            "notification_group_id": 5,
            "type": {"@type": "notificationGroupTypeMessages"},
            "chat_id": 10,
            "notification_settings_chat_id": 0,
            "notification_sound_id": 1,
            "total_count": 1,
            "added_notifications": [
                {
                    "@type": "notification",
                    "id": 1,
                    "date": 100,
                    "is_silent": false,
                    "type": {"@type": "notificationTypeNewMessage", "message": msg, "show_preview": true}
                },
                {
                    "@type": "notification",
                    "id": 2,
                    "date": 101,
                    "is_silent": false,
                    "type": {
                        "@type": "notificationTypeNewPushMessage",
                        "message_id": "123456789012345",
                        "sender_name": "Bob",
                        "is_outgoing": false,
                        "content": {"@type": "pushMessageContentText", "text": "hi there"}
                    }
                }
            ],
            "removed_notification_ids": []
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("a notification group must parse");
        match ev {
            super::TgEvent::NotificationGroup {
                group_id,
                kind,
                chat_id,
                settings_chat_id,
                sound_id,
                total_count,
                added,
                removed,
            } => {
                assert_eq!(group_id, 5);
                assert_eq!(kind, super::NotificationGroupKind::Messages);
                assert_eq!(chat_id, 10);
                assert_eq!(settings_chat_id, 0);
                assert_eq!(sound_id, 1);
                assert_eq!(total_count, 1);
                assert_eq!(removed, Vec::<i32>::new());
                assert_eq!(added.len(), 2);
                match &added[0].body {
                    super::NotificationBody::NewMessage {
                        message,
                        show_preview,
                    } => {
                        assert_eq!(message.id, 100);
                        assert_eq!(message.chat_id, 10);
                        assert_eq!(message.text, "hi");
                        assert!(*show_preview);
                    }
                    other => panic!("expected NewMessage body, got {other:?}"),
                }
                match &added[1].body {
                    super::NotificationBody::NewPushMessage {
                        message_id,
                        sender_name,
                        is_outgoing,
                        text,
                    } => {
                        assert_eq!(*message_id, 123456789012345);
                        assert_eq!(sender_name, "Bob");
                        assert!(!is_outgoing);
                        assert_eq!(text.as_deref(), Some("hi there"));
                    }
                    other => panic!("expected NewPushMessage body, got {other:?}"),
                }
            }
            other => panic!("expected a notification group, got {other:?}"),
        }
    }

    #[test]
    fn parse_update_active_notifications() {
        let raw = serde_json::json!({
            "@type": "updateActiveNotifications",
            "notification_groups": [
                {
                    "@type": "notificationGroup",
                    "id": 5,
                    "chat_id": 10,
                    "notifications": [{"@type": "notification", "id": 1}, {"@type": "notification", "id": 2}]
                },
                {
                    "@type": "notificationGroup",
                    "id": 6,
                    "chat_id": 11,
                    "notifications": [{"@type": "notification", "id": 3}]
                }
            ]
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("active notifications must parse");
        match ev {
            super::TgEvent::ActiveNotifications { groups } => {
                assert_eq!(groups.len(), 2);
                assert_eq!(groups[0], (5, 10, vec![1, 2]));
                assert_eq!(groups[1], (6, 11, vec![3]));
            }
            other => panic!("expected active notifications, got {other:?}"),
        }
    }

    #[test]
    fn parse_notification_group_malformed_fails_closed() {
        // A missing required chat id drops the whole update.
        let no_chat = serde_json::json!({
            "@type": "updateNotificationGroup",
            "notification_group_id": 1,
            "type": {"@type": "notificationGroupTypeMessages"},
            "added_notifications": []
        })
        .to_string();
        assert!(super::parse_update(&no_chat).is_none());

        // A notification whose NewMessage cannot parse also drops the whole group.
        let bad_msg = serde_json::json!({
            "@type": "updateNotificationGroup",
            "notification_group_id": 1,
            "type": {"@type": "notificationGroupTypeMessages"},
            "chat_id": 10,
            "added_notifications": [
                {
                    "@type": "notification",
                    "id": 1,
                    "date": 100,
                    "is_silent": false,
                    "type": {"@type": "notificationTypeNewMessage", "message": {"@type": "message"}}
                }
            ]
        })
        .to_string();
        assert!(super::parse_update(&bad_msg).is_none());

        // An unrecognized notification type fails closed to a non-toast body, not a
        // parse failure.
        let unknown = serde_json::json!({
            "@type": "updateNotificationGroup",
            "notification_group_id": 1,
            "type": {"@type": "notificationGroupTypeSecretChat"},
            "chat_id": 10,
            "added_notifications": [
                {
                    "@type": "notification",
                    "id": 1,
                    "date": 100,
                    "is_silent": true,
                    "type": {"@type": "notificationTypeNewCall", "call_id": 7}
                }
            ]
        })
        .to_string();
        let ev = super::parse_update(&unknown).expect("an unknown notification type still parses");
        match ev {
            super::TgEvent::NotificationGroup { kind, added, .. } => {
                assert_eq!(kind, super::NotificationGroupKind::SecretChat);
                assert_eq!(added.len(), 1);
                if super::NotificationBody::Other == added[0].body {
                } else {
                    panic!("expected an Other body, got {:?}", added[0].body);
                }
            }
            other => panic!("expected a notification group, got {other:?}"),
        }
    }

    #[test]
    fn parse_notification_ids_are_notification_not_message_ids() {
        // TDLib's notification id and message id live in DIFFERENT id spaces: a
        // notification gets a small int32 id, while the message it carries has a
        // large, unrelated id. The parser must preserve both separately so the
        // service never substitutes one for the other.
        let msg = serde_json::json!({
            "@type": "message",
            "id": 1048576,
            "chat_id": 10,
            "date": 100,
            "is_outgoing": false,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi"}},
        });
        let raw = serde_json::json!({
            "@type": "updateNotificationGroup",
            "notification_group_id": 5,
            "type": {"@type": "notificationGroupTypeMessages"},
            "chat_id": 10,
            "added_notifications": [
                {
                    "@type": "notification",
                    "id": 5,
                    "date": 100,
                    "is_silent": false,
                    "type": {"@type": "notificationTypeNewMessage", "message": msg, "show_preview": true}
                }
            ],
            "removed_notification_ids": [6]
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("a notification group must parse");
        match ev {
            super::TgEvent::NotificationGroup {
                group_id,
                added,
                removed,
                ..
            } => {
                assert_eq!(group_id, 5);
                assert_eq!(removed, vec![6], "removed ids are notification ids");
                assert_eq!(added.len(), 1);
                assert_eq!(
                    added[0].id, 5,
                    "the added id is the notification id, not 1048576"
                );
                match &added[0].body {
                    super::NotificationBody::NewMessage { message, .. } => {
                        assert_eq!(message.id, 1048576, "the message keeps its own large id");
                    }
                    other => panic!("expected a NewMessage body, got {other:?}"),
                }
            }
            other => panic!("expected a notification group, got {other:?}"),
        }

        let active = serde_json::json!({
            "@type": "updateActiveNotifications",
            "notification_groups": [
                {
                    "@type": "notificationGroup",
                    "id": 5,
                    "chat_id": 10,
                    "notifications": [{"@type": "notification", "id": 5}, {"@type": "notification", "id": 6}]
                }
            ]
        })
        .to_string();
        let ev = super::parse_update(&active).expect("active notifications must parse");
        match ev {
            super::TgEvent::ActiveNotifications { groups } => {
                assert_eq!(groups, vec![(5, 10, vec![5, 6])]);
            }
            other => panic!("expected active notifications, got {other:?}"),
        }
    }

    // ------------------------------------------------------------ notify scope

    /// A valid `scopeNotificationSettings` object used by the parse tests.
    fn sample_scope_settings_value() -> serde_json::Value {
        serde_json::json!({
            "@type": "scopeNotificationSettings",
            "mute_for": 5,
            "sound_id": 77,
            "show_preview": true,
            "use_default_mute_stories": true,
            "mute_stories": false,
            "story_sound_id": 1234,
            "show_story_poster": true,
            "disable_pinned_message_notifications": false,
            "disable_mention_notifications": true,
        })
    }

    #[test]
    fn parse_update_scope_notification_settings_each_scope() {
        for (tl, scope) in [
            (
                "notificationSettingsScopePrivateChats",
                crate::telegram::notify_scope::NotifyScope::Private,
            ),
            (
                "notificationSettingsScopeGroupChats",
                crate::telegram::notify_scope::NotifyScope::Group,
            ),
            (
                "notificationSettingsScopeChannelChats",
                crate::telegram::notify_scope::NotifyScope::Channel,
            ),
        ] {
            let raw = serde_json::json!({
                "@type": "updateScopeNotificationSettings",
                "scope": { "@type": tl },
                "notification_settings": sample_scope_settings_value(),
            })
            .to_string();
            match super::parse_update(&raw).expect("scope update must parse") {
                super::TgEvent::ScopeNotificationSettings {
                    scope: parsed_scope,
                    settings,
                } => {
                    assert_eq!(parsed_scope, scope);
                    assert_eq!(settings.mute_for, 5);
                    assert!(settings.show_preview);
                    assert!(settings.disable_mention_notifications);
                }
                other => panic!("expected a scope settings update, got {other:?}"),
            }
        }
    }

    #[test]
    fn parse_update_scope_notification_settings_unknown_scope_dropped() {
        let raw = serde_json::json!({
            "@type": "updateScopeNotificationSettings",
            "scope": { "@type": "notificationSettingsScopeUnknown" },
            "notification_settings": sample_scope_settings_value(),
        })
        .to_string();
        assert!(super::parse_update(&raw).is_none());
    }

    #[test]
    fn parse_scope_settings_reply_routes_by_extra() {
        let mut settings = sample_scope_settings_value();
        settings["@extra"] = serde_json::json!("fzno0");
        let raw = settings.to_string();
        match super::parse_update(&raw).expect("scope reply must route") {
            super::TgEvent::ScopeReply(r) => assert_eq!(r, raw),
            other => panic!("expected a ScopeReply, got {other:?}"),
        }
    }

    #[test]
    fn parse_exceptions_reply_routes_by_extra() {
        let raw = serde_json::json!({
            "@type": "chats",
            "@extra": "fzne0",
            "chat_ids": [7i64, -1001234567890i64],
        })
        .to_string();
        match super::parse_update(&raw).expect("exceptions reply must route") {
            super::TgEvent::ExceptionsReply(r) => assert_eq!(r, raw),
            other => panic!("expected an ExceptionsReply, got {other:?}"),
        }
    }

    #[test]
    fn scope_and_exception_extras_never_claim_other_lanes() {
        // The `fzno` / `fzne` lanes must never be a prefix of, nor prefixed by, any
        // other lane token, so a scope/exceptions reply is never mis-claimed by a
        // sibling lane and never steals a sibling's reply. Both are members of
        // `KNOWN_PREFIXES`, so self-comparisons are excluded.
        for known in KNOWN_PREFIXES {
            if *known == "fzno" || *known == "fzne" {
                continue;
            }
            let no_prefix_of_known = known.starts_with("fzno");
            let known_prefix_of_no = "fzno".starts_with(known);
            let ne_prefix_of_known = known.starts_with("fzne");
            let known_prefix_of_ne = "fzne".starts_with(known);
            assert!(
                !no_prefix_of_known && !known_prefix_of_no,
                "fzno and {known:?} are not prefix-disjoint"
            );
            assert!(
                !ne_prefix_of_known && !known_prefix_of_ne,
                "fzne and {known:?} are not prefix-disjoint"
            );
        }
        // The network-stats lane keeps its own `fzns<hex>` tags; a scope/exceptions
        // reply is never claimed by it, and vice versa.
        assert!(crate::telegram::network_stats::is_network_stats_extra(
            "fzns7"
        ));
        assert!(!crate::telegram::notify_scope::is_scope_settings_extra(
            "fzns7"
        ));
        assert!(!crate::telegram::notify_scope::is_exception_extra("fzns7"));
        assert!(crate::telegram::notify_scope::is_scope_settings_extra(
            "fzno7"
        ));
        assert!(crate::telegram::notify_scope::is_exception_extra("fzne7"));
        assert!(!crate::telegram::notify_scope::is_scope_settings_extra(
            "fzne7"
        ));
        assert!(!crate::telegram::notify_scope::is_exception_extra("fzno7"));
    }
    /// The `fztr` translate lane must never be claimed by another lane or by the
    /// generic `fz:` prefix, and its exact shape is required before any reply is
    /// routed to it.
    #[test]
    fn translate_extra_exact_shape() {
        // The real lane helper builds the token (never a hand-made shortcut).
        let extra =
            crate::telegram::translate::build_translate_extra(-1001234567890, 4194304000, "en", 1);
        assert!(crate::telegram::translate::is_translate_extra(&extra));
        assert_eq!(
            crate::telegram::translate::decode_translate_extra(&extra),
            Some((-1001234567890, 4194304000, "en".to_string(), 1))
        );
        // Shape must be exact: `fztr` + chat + message + lang + seq.
        assert!(!crate::telegram::translate::is_translate_extra("fztr"));
        assert!(!crate::telegram::translate::is_translate_extra(
            "fztr:1:2:en"
        ));
        assert!(!crate::telegram::translate::is_translate_extra(
            "fztr:1:2:en:7:xx"
        ));
        assert!(!crate::telegram::translate::is_translate_extra(
            "fztr:x:2:en:7"
        ));
        assert!(!crate::telegram::translate::is_translate_extra("fzs"));
        // Disjoint from the generic `fz:` prefix and the sibling `fztg` lane.
        assert!(!crate::telegram::translate::is_translate_extra("fz:7"));
        assert!(!crate::telegram::translate::is_translate_extra("fztg1"));
    }
    /// A `formattedText` reply under a real `fztr` `@extra` routes to the typed
    /// `TgEvent::MessageTranslated`, preserving the entity markup.
    #[test]
    fn translate_reply_routes_formatted_text() {
        let extra =
            crate::telegram::translate::build_translate_extra(-1001234567890, 4194304000, "en", 1);
        let raw = serde_json::json!({
            "@type": "formattedText",
            "text": "Hello world",
            "entities": [
                {
                    "@type": "textEntity",
                    "offset": 0,
                    "length": 5,
                    "type": {"@type": "textEntityTypeBold"},
                }
            ],
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("formattedText reply must parse");
        match ev {
            super::TgEvent::MessageTranslated {
                chat_id,
                message_id,
                lang,
                seq,
                result,
            } => {
                assert_eq!(chat_id, -1001234567890);
                assert_eq!(message_id, 4194304000);
                assert_eq!(lang, "en");
                assert_eq!(seq, 1);
                let ft = result.expect("formattedText resolves to Ok");
                assert_eq!(ft.text, "Hello world");
                assert_eq!(ft.entities.len(), 1);
                assert_eq!(ft.entities[0].offset_utf16, 0);
                assert_eq!(ft.entities[0].length_utf16, 5);
                assert_eq!(
                    ft.entities[0].kind,
                    crate::telegram::rich_text::EntityKind::Bold
                );
            }
            other => panic!("expected MessageTranslated, got {other:?}"),
        }
    }
    /// An `error` reply under a real `fztr` `@extra` routes to the typed
    /// `TgEvent::MessageTranslated` with a failed result.
    #[test]
    fn translate_error_routes_failed() {
        let extra =
            crate::telegram::translate::build_translate_extra(-1001234567890, 4194304000, "en", 1);
        let raw = serde_json::json!({
            "@type": "error",
            "code": 400,
            "message": "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED",
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("error reply must parse");
        match ev {
            super::TgEvent::MessageTranslated {
                chat_id,
                message_id,
                lang,
                result,
                ..
            } => {
                assert_eq!(chat_id, -1001234567890);
                assert_eq!(message_id, 4194304000);
                assert_eq!(lang, "en");
                let err = result.expect_err("error resolves to Err");
                assert_eq!(err, "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED");
            }
            other => panic!("expected MessageTranslated, got {other:?}"),
        }
    }
    /// A `formattedText` reply under a real `fztx` `@extra` routes to the typed
    /// `TgEvent::TextTranslated`, keeping only the plain text (entities ignored).
    #[test]
    fn text_translate_reply_routes_text() {
        let extra = crate::telegram::translate::build_text_translate_extra(3);
        let raw = serde_json::json!({
            "@type": "formattedText",
            "text": "Bonjour le monde",
            "entities": [
                {
                    "@type": "textEntity",
                    "offset": 0,
                    "length": 7,
                    "type": {"@type": "textEntityTypeBold"},
                }
            ],
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("formattedText reply must parse");
        match ev {
            super::TgEvent::TextTranslated { seq, result } => {
                assert_eq!(seq, 3);
                let txt = result.expect("formattedText resolves to Ok");
                assert_eq!(txt, "Bonjour le monde");
            }
            other => panic!("expected TextTranslated, got {other:?}"),
        }
    }
    /// An `error` reply under a real `fztx` `@extra` routes to the typed
    /// `TgEvent::TextTranslated` with a failed result.
    #[test]
    fn text_translate_error_routes_failed() {
        let extra = crate::telegram::translate::build_text_translate_extra(4);
        let raw = serde_json::json!({
            "@type": "error",
            "code": 400,
            "message": "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED",
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("error reply must parse");
        match ev {
            super::TgEvent::TextTranslated { seq, result } => {
                assert_eq!(seq, 4);
                let err = result.expect_err("error resolves to Err");
                assert_eq!(err, "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED");
            }
            other => panic!("expected TextTranslated, got {other:?}"),
        }
    }
    /// A `formattedText` reply under a real `fztd` `@extra` routes to the typed
    /// `TgEvent::DraftTranslated`, keeping only the plain text (entities ignored).
    #[test]
    fn draft_translate_reply_routes_text() {
        let extra = crate::telegram::translate::build_draft_translate_extra(3);
        let raw = serde_json::json!({
            "@type": "formattedText",
            "text": "Bonjour le monde",
            "entities": [
                {
                    "@type": "textEntity",
                    "offset": 0,
                    "length": 7,
                    "type": {"@type": "textEntityTypeBold"},
                }
            ],
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("formattedText reply must parse");
        match ev {
            super::TgEvent::DraftTranslated { seq, result } => {
                assert_eq!(seq, 3);
                let txt = result.expect("formattedText resolves to Ok");
                assert_eq!(txt, "Bonjour le monde");
            }
            other => panic!("expected DraftTranslated, got {other:?}"),
        }
    }
    /// An `error` reply under a real `fztd` `@extra` routes to the typed
    /// `TgEvent::DraftTranslated` with a failed result.
    #[test]
    fn draft_translate_error_routes_failed() {
        let extra = crate::telegram::translate::build_draft_translate_extra(4);
        let raw = serde_json::json!({
            "@type": "error",
            "code": 400,
            "message": "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED",
            "@extra": extra,
        })
        .to_string();
        let ev = super::parse_update(&raw).expect("error reply must parse");
        match ev {
            super::TgEvent::DraftTranslated { seq, result } => {
                assert_eq!(seq, 4);
                let err = result.expect_err("error resolves to Err");
                assert_eq!(err, "TRANSLATE_TEXT_FAILED_PREMIUM_REQUIRED");
            }
            other => panic!("expected DraftTranslated, got {other:?}"),
        }
    }
}
