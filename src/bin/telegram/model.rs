//! Typed view of the allowlisted TDLib updates and replies the app consumes.
use crate::telegram::account_catalog::AccountId;
use crate::telegram::chat_folders::{ChatListId, FolderSet};
use crate::telegram::chat_mute::ChatNotificationSettings;
use crate::telegram::document::DocumentMeta;
use crate::telegram::media::StickerFormat;
use crate::telegram::notify_scope::{NotifyScope, ScopeSettings};
use crate::telegram::ntgcalls::VideoSourceGroup;
use crate::telegram::playback_source::InlineSource;
use crate::telegram::polls;
use crate::telegram::raster::RasterFileRef;
use crate::telegram::reactions;
use crate::telegram::rich_text::TextEntity;
use crate::telegram::stories::{ActiveStoriesPacket, Story, StoryRef};
use serde_json::Value;
use std::fmt;
/// Authorization state from `updateAuthorizationState`.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum AuthState {
    #[default]
    WaitTdlibParameters,
    WaitPhoneNumber,
    WaitCode,
    WaitEmailAddress,
    WaitEmailCode,
    WaitPassword,
    Ready,
    LoggingOut,
    Closing,
    Closed,
    Failed(String),
    Other(String),
}
impl AuthState {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
    /// The minimal `@type` string for this authorization state, used to reconstruct a
    /// raw `updateAuthorizationState` payload when the original object is unavailable
    /// (tests constructing an event directly). Lossy: detailed sub-fields (code
    /// timeout, QR link, recovery pattern) are not retained.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::WaitTdlibParameters => "authorizationStateWaitTdlibParameters",
            Self::WaitPhoneNumber => "authorizationStateWaitPhoneNumber",
            Self::WaitCode => "authorizationStateWaitCode",
            Self::WaitEmailAddress => "authorizationStateWaitEmailAddress",
            Self::WaitEmailCode => "authorizationStateWaitEmailCode",
            Self::WaitPassword => "authorizationStateWaitPassword",
            Self::Ready => "authorizationStateReady",
            Self::LoggingOut => "authorizationStateLoggingOut",
            Self::Closing => "authorizationStateClosing",
            Self::Closed => "authorizationStateClosed",
            Self::Failed(_) => "authorizationStateFailed",
            Self::Other(_) => "authorizationStateOther",
        }
    }
}
/// `Debug` for [`AuthState`] redacts the free-text payloads of `Failed`/`Other`, which may
/// carry a server error message or an unknown state type, so a secret/code never leaks.
impl fmt::Debug for AuthState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WaitTdlibParameters => f.write_str("WaitTdlibParameters"),
            Self::WaitPhoneNumber => f.write_str("WaitPhoneNumber"),
            Self::WaitCode => f.write_str("WaitCode"),
            Self::WaitEmailAddress => f.write_str("WaitEmailAddress"),
            Self::WaitEmailCode => f.write_str("WaitEmailCode"),
            Self::WaitPassword => f.write_str("WaitPassword"),
            Self::Ready => f.write_str("Ready"),
            Self::LoggingOut => f.write_str("LoggingOut"),
            Self::Closing => f.write_str("Closing"),
            Self::Closed => f.write_str("Closed"),
            Self::Failed(_) => f.write_str("Failed(<redacted>)"),
            Self::Other(_) => f.write_str("Other(<redacted>)"),
        }
    }
}
/// A browser-debug placeholder for a redacted payload.
const REDACTED: &str = "<redacted>";
/// Connection state from `updateConnectionState`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    WaitingForNetwork,
    Connecting,
    Updating,
    Ready,
    Other(String),
}
/// The subset of `chatPermissions` this slice consumes for gating. Only `can_send_polls` and
/// individually modelled switches control features that require specific permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChatPermissions {
    /// Whether the user can send polls to the chat (from `chatPermissions.can_send_polls`).
    pub can_send_polls: bool,
    /// Whether the user can send a document, not merely any kind of message.
    pub can_send_documents: bool,
    /// Whether the user can send voice notes (from `chatPermissions.can_send_voice_notes`).
    /// Parsed fail-closed: absent or false means voice notes are not offered.
    pub can_send_voice_notes: bool,
    /// Whether the user can send round video notes (from `chatPermissions.can_send_video_notes`).
    /// Parsed fail-closed: absent or false means video notes are not offered.
    pub can_send_video_notes: bool,
    /// Whether the user can send any message to the chat, derived from the union of every
    /// `can_send_*` switch. `false` unless at least one send switch is positively true, so a
    /// chat never accidentally looks writable without evidence (fail closed).
    pub can_send_messages: bool,
}
/// How a chat is categorized; used to gate features that are not modelled yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatKind {
    /// A private (1:1) chat with a user.
    Private,
    BasicGroup,
    /// Supergroup; `is_channel` distinguishes a channel from a plain group.
    Supergroup {
        is_channel: bool,
    },
    /// A secret (end-to-end encrypted) chat. Carries the TDLib `secret_chat_id` and the
    /// peer `user_id` so the app can correlate `updateSecretChat`/`fzsc` requests and
    /// render the lock/key/timer affordances.
    Secret {
        secret_chat_id: i32,
        user_id: i64,
    },
    Unknown,
}
/// A chat summary used for the chat list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatInfo {
    pub id: i64,
    pub title: String,
    pub unread_count: i64,
    /// Unread-mention count (`updateChatUnreadMentionCount` /
    /// `updateMessageMentionRead`). Never logged; used only for the chat-list badge.
    pub unread_mention_count: i64,
    /// Unread-reaction count (`updateChatUnreadReactionCount` /
    /// `updateMessageUnreadReactions`). Never logged; used only for the chat-list badge.
    pub unread_reaction_count: i64,
    pub last_message: Option<String>,
    /// Main-list position order (from `chat.position.order`), if known.
    pub order: Option<i64>,
    /// Every chat list position (list, order, pinned) reported by TDLib. The session
    /// routes each entry through the per-list [`super::chat_folders::FolderIndex`],
    /// so folder membership is never inferred from the main list alone.
    pub positions: Vec<(ChatListId, Option<i64>, bool)>,
    pub kind: ChatKind,
    /// For private chats, the peer user id.
    pub user_id: Option<i64>,
    /// For a supergroup/channel chat, the TDLib `supergroup_id` it maps to (`None` for
    /// other chat kinds). Used only to look up whether the supergroup has an active public
    /// @username (see session `supergroup_public`); never logged.
    pub supergroup_id: Option<i64>,
    /// The small avatar file ref (chat photo), if one is positively identified.
    pub avatar: Option<RasterFileRef>,
    /// The user's current send permissions in this chat (parsed from the `chat.permissions`
    /// and `updateChatPermissions`). The default denies.
    pub permissions: ChatPermissions,
    /// The authoritative message auto-delete (self-destruct) timer in seconds, taken only from
    /// TDLib (the `chat.message_auto_delete_time` field or `updateChatMessageAutoDeleteTime`).
    /// `Some(0)` means "off" (never auto-deleted); `None` means the host has not yet learned it
    /// from TDLib, which the UI renders as "Unknown" rather than inventing a value.
    pub message_auto_delete_time: Option<i64>,
    /// The authoritative per-chat `notification_settings`, taken only from TDLib
    /// (`chat.notification_settings` / `updateChatNotificationSettings`). `None` while the
    /// host has not yet learned them. Never taken from the mute coordinator's last edit,
    /// which only reflects a chat the user recently toggled.
    pub notification_settings: Option<ChatNotificationSettings>,
    /// The chat's live video-chat (group call) binding, taken only from TDLib
    /// (`chat.video_chat` / `updateChatVideoChat`). `Some` only when a group call
    /// is, or has been, active in the chat; `group_call_id` is 0 when the call is
    /// gone. `None` while the host has not yet learned it.
    pub video_chat: Option<ChatVideoChat>,
    /// Whether TDLib reported the chat as translatable (`chat.is_translatable`, or
    /// the authoritative `updateChatIsTranslatable`). This is the host's hint that
    /// the chat-level "Translate chat" toggle may be offered; the default is `false`
    /// (fail closed) so a chat is never assumed translatable without TDLib's word.
    /// Never logged.
    pub is_translatable: bool,
}

/// A TDLib `videoChat` object: the group-call binding on a chat. Parsed from a
/// chat's `video_chat` field or an `updateChatVideoChat` update. `group_call_id`
/// is 0 when no group call is active; `has_participants` reports whether the
/// call has any participants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatVideoChat {
    pub group_call_id: i32,
    pub has_participants: bool,
}
/// A partial (field-scoped) change to a chat. The app merges these into the
/// existing `ChatInfo` so an update never wipes unrelated metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatUpdate {
    /// A full chat object (`updateNewChat` or a `chat` reply).
    Full(ChatInfo),
    Title {
        chat_id: i64,
        title: String,
    },
    Position {
        chat_id: i64,
        /// The chat list the position belongs to. Main/Archive/folder lists are all
        /// routed through the shared [`super::chat_folders::FolderIndex`], so a
        /// chat's membership and ordering are never inferred from a single list.
        list: ChatListId,
        order: Option<i64>,
        /// Whether the chat is pinned at the top of `list`.
        pinned: bool,
    },
    /// A full set of chat list positions for one chat, as carried by a `positions`
    /// array (e.g. `updateNewChat`, `updateChatDraftMessage`). The session routes
    /// every entry through the shared [`super::chat_folders::FolderIndex`].
    Positions {
        chat_id: i64,
        positions: Vec<(ChatListId, Option<i64>, bool)>,
    },
    LastMessage {
        chat_id: i64,
        last_message: Option<String>,
        order: Option<i64>,
        positions: Vec<(ChatListId, Option<i64>, bool)>,
    },
    /// The user's send permissions changed for a chat (`updateChatPermissions`). Merged into
    /// the existing chat so a permissions update never wipes unrelated metadata.
    Permissions {
        chat_id: i64,
        permissions: ChatPermissions,
    },
    /// The authoritative message auto-delete timer changed for a chat
    /// (`updateChatMessageAutoDeleteTime`). `seconds` is the value TDLib reports; `0` means
    /// off. Only TDLib ever writes this, so the host never guesses a timer value.
    MessageAutoDeleteTime {
        chat_id: i64,
        seconds: i64,
    },
    /// The authoritative per-chat notification settings changed for a chat
    /// (`updateChatNotificationSettings`). Only TDLib ever writes this; the host never
    /// guesses a mute state.
    NotificationSettings {
        chat_id: i64,
        settings: ChatNotificationSettings,
    },
    /// The chat's video-chat binding changed (`updateChatVideoChat`). `video_chat`
    /// is `None` when the update reports no group call (fail closed: never assume a
    /// call is running without evidence). Merged into the existing chat so a video-
    /// chat update never wipes unrelated metadata.
    VideoChat {
        chat_id: i64,
        video_chat: Option<ChatVideoChat>,
    },
    /// The chat's unread mention count changed (`updateChatUnreadMentionCount` or
    /// `updateMessageMentionRead`; the message-level bit is not tracked). Merged
    /// into the existing chat; never wipes unrelated metadata. Count is clamped at 0.
    UnreadMentionCount {
        chat_id: i64,
        count: i64,
    },
    /// The chat's unread reaction count changed (`updateChatUnreadReactionCount` or
    /// `updateMessageUnreadReactions`). Merged into the existing chat; never wipes
    /// unrelated metadata. Count is clamped at 0.
    UnreadReactionCount {
        chat_id: i64,
        count: i64,
    },
}
/// How a message's content is represented for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    /// `messageText`: we render the actual text.
    Text,
    /// Anything else: render a content-kind label, never stale plaintext.
    NonText,
}
/// A validated static raster reference chosen for inline display (a photo
/// thumbnail, or a media cover). Dimensions are already capped to the display
/// decode bound ([`crate::telegram::raster::MAX_DISPLAY_DIM`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RasterPreviewRef {
    /// Positive TDLib `file.id` of the underlying file.
    pub file_id: i32,
    pub width: u32,
    pub height: u32,
}
/// Minimal typed media marker attached to a timeline message this slice can save.
/// Only animation (GIF) and sticker content that parsed cleanly carries one; it
/// records the media kind, any durable `remote.unique_id` already known, and whether
/// the message-level gates (can_be_saved, not expiring/ephemeral, not secret, durable
/// ref) say a save is worth offering. The two-step flow still re-checks every action.
///
/// Display-only inline rasters (photos, covers) are attached only when the outer
/// message is confirmed non-secret / non-spoiler / non-expiring; gated media leaves
/// `media` as `None` (a friendly label only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineMedia {
    Animation {
        unique_id: Option<String>,
        save_eligible: bool,
        /// Static raster cover (thumbnail) for the animated content, when a valid
        /// static thumbnail is present. Shown as a still; never played back.
        cover: Option<RasterPreviewRef>,
        /// Whether/whether not this message may inline-autoplay, when eligible.
        autoplay: Option<InlineSource>,
    },
    Sticker {
        unique_id: Option<String>,
        save_eligible: bool,
        /// Transient TDLib `file.id` (positive i32), when positively identified.
        file_id: Option<i32>,
        /// Container format of the sticker, when positively identified. Used to decide
        /// whether the row can auto-play as a TGS animation or an animated WebM.
        format: Option<StickerFormat>,
        /// Static (non-animated) WebP format, not secret, and not expiring/ephemeral.
        preview_eligible: bool,
        /// An animated WebM sticker's looping inline autoplay source, when positively
        /// identified (positive file id, sane dimensions). `None` for static WebP and TGS.
        autoplay: Option<InlineSource>,
        /// Static raster cover for a non-static (TGS/WebM) sticker thumbnail.
        cover: Option<RasterPreviewRef>,
    },
    /// A `messagePhoto` inline photo thumbnail (attached only when gates pass).
    Photo { thumb: Option<RasterPreviewRef> },
    /// A `messageVideo` static cover or eligible inline playback source.
    Video {
        cover: Option<RasterPreviewRef>,
        /// Whether/whether not this message may inline-autoplay (MP4 under 30 MB).
        autoplay: Option<InlineSource>,
    },
    /// A `messageText` link preview (`link_preview`) that TDLib resolved. Attached only when
    /// the message is non-expiring/non-ephemeral; never fetched from a third-party URL. Shows
    /// at most a static thumbnail (reusing the bounded raster pipeline) plus text attribution.
    Link {
        youtube: Option<super::youtube::VideoId>,
        thumb: Option<RasterPreviewRef>,
        autoplay: Option<InlineSource>,
        attribution: String,
    },
}
impl TimelineMedia {
    /// The durable remote unique id, if already present and nonempty.
    pub fn unique_id(&self) -> Option<&str> {
        match self {
            TimelineMedia::Animation { unique_id, .. }
            | TimelineMedia::Sticker { unique_id, .. } => unique_id.as_deref(),
            TimelineMedia::Photo { .. }
            | TimelineMedia::Video { .. }
            | TimelineMedia::Link { .. } => None,
        }
    }
    /// Whether the timeline metadata says a save is worth offering. A `false` never
    /// blocks the two-step recheck; it just hides the affordance for content we know
    /// is gated/protected/ephemeral/ambiguous. Photos and videos are not saveable in
    /// this slice, so they never offer one.
    pub fn save_eligible(&self) -> bool {
        match self {
            TimelineMedia::Animation { save_eligible, .. }
            | TimelineMedia::Sticker { save_eligible, .. } => *save_eligible,
            TimelineMedia::Photo { .. }
            | TimelineMedia::Video { .. }
            | TimelineMedia::Link { .. } => false,
        }
    }
    /// Whether this media can be previewed as a static WebP sticker.
    ///
    /// Only static (non-animated) WebP stickers that are not secret and whose
    /// message-level gates are not expiring/ephemeral are eligible. Animations,
    /// photos and videos are never "sticker-preview" eligible — they are either
    /// auto-displayed (covers/photos) or not previewed here at all.
    pub fn preview_eligible(&self) -> bool {
        match self {
            TimelineMedia::Sticker {
                preview_eligible, ..
            } => *preview_eligible,
            _ => false,
        }
    }
    /// The transient TDLib `file.id` for a static WebP sticker, if positively known.
    pub fn file_id(&self) -> Option<i32> {
        match self {
            TimelineMedia::Sticker { file_id, .. } => *file_id,
            _ => None,
        }
    }
    /// The inline raster this media should auto-display (photos, covers), if it is
    /// confirmed non-secret / non-spoiler / non-expiring and a valid ref exists.
    ///
    /// Static stickers may use their original WebP; animated stickers may use
    /// a separate cover.
    pub fn auto_raster(&self) -> Option<RasterPreviewRef> {
        match self {
            TimelineMedia::Photo { thumb, .. } => *thumb,
            TimelineMedia::Video { cover, .. } => *cover,
            TimelineMedia::Animation { cover, .. } => *cover,
            TimelineMedia::Link { thumb, .. } => *thumb,
            TimelineMedia::Sticker { cover, .. } => *cover,
        }
    }
    /// The inline autoplay source for an animation/video, if this message is eligible
    /// (file_id, typed format, dims, loop/once). `None` for photos/stickers or for
    /// media whose size/gate makes autoplay impossible.
    pub fn autoplay_source(&self) -> Option<InlineSource> {
        match self {
            TimelineMedia::Animation { autoplay, .. } | TimelineMedia::Video { autoplay, .. } => {
                *autoplay
            }
            TimelineMedia::Link { autoplay, .. } => *autoplay,
            TimelineMedia::Sticker { autoplay, .. } => *autoplay,
            _ => None,
        }
    }
    /// Whether the source is an animated format shown only as a static cover, so the
    /// UI must label it "not playable" rather than implying playback.
    pub fn show_not_playable(&self) -> bool {
        match self {
            TimelineMedia::Animation { .. } | TimelineMedia::Video { .. } => true,
            // An animated WebM sticker is genuinely playable, so never label it still.
            TimelineMedia::Sticker {
                autoplay: Some(_), ..
            } => false,
            TimelineMedia::Sticker {
                cover: Some(_),
                preview_eligible,
                ..
            } => !preview_eligible,
            TimelineMedia::Photo { .. }
            | TimelineMedia::Sticker { cover: None, .. }
            | TimelineMedia::Link { .. } => false,
        }
    }
}
/// A same- or cross-chat reply reference from a `messageReplyToMessage` object. Only the
/// int53 chat/message ids are captured; the quote/origin/content are intentionally ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyRef {
    pub chat_id: i64,
    pub message_id: i64,
}
/// A custom-emoji span retained for inline rendering. Offsets are **byte** ranges into
/// [`Message::text`] (already converted from TDLib's UTF-16 `textEntity` offsets), so the
/// renderer can slice the exact text it must fall back to and the id it must resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiSpan {
    /// Byte offset of the span start in [`Message::text`].
    pub start: usize,
    /// Byte offset one past the span end in [`Message::text`].
    pub end: usize,
    /// The `custom_emoji_id` to resolve (`textEntityTypeCustomEmoji.custom_emoji_id`).
    pub custom_emoji_id: i64,
}
/// The per-message unread-reaction tracking state, taken from TDLib's authoritative
/// `message.unread_reactions` array (or the split `updateMessageUnreadReactions` event).
/// This drives **only** whether a visible row is submitted to `viewMessages` to clear its
/// unread reactions; the chat-level badge is never derived from it (that stays
/// server-authoritative and is updated only when TDLib reports a count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreadReactionState {
    /// The state is unknown: the `unread_reactions` array was absent (e.g. a synthetic
    /// message with no reaction metadata) or malformed. Fail closed: never assumed unread.
    Unknown,
    /// TDLib reported an empty `unread_reactions` array: the message has no unread
    /// reactions (already read/cleared).
    Clear,
    /// TDLib reported a non-empty `unread_reactions` array: the message still carries at
    /// least one unread reaction.
    Unread,
    /// The host locally submitted this message to `viewMessages` to clear its unread
    /// reactions, and is still awaiting the authoritative TDLib per-message event. It is
    /// not re-submitted on idle frames; a subsequent `updateMessageUnreadReactions` event
    /// supersedes this state (to `Clear` or `Unread`) and re-arms the candidate logic.
    Acknowledging,
}
/// Derive the per-message unread-reaction state from a TDLib `message` object. Shared by
/// every message parser (chat history, in-chat search, notifications) so the semantics are
/// identical everywhere: a missing or malformed `unread_reactions` field yields
/// [`UnreadReactionState::Unknown`]; a present-but-empty array yields
/// [`UnreadReactionState::Clear`]; a non-empty array yields
/// [`UnreadReactionState::Unread`]. Never fabricates `Unread` without TDLib's word.
pub fn unread_reaction_state_from(v: &Value) -> UnreadReactionState {
    let Some(arr) = v.get("unread_reactions") else {
        return UnreadReactionState::Unknown;
    };
    if !arr.is_array() {
        return UnreadReactionState::Unknown;
    }
    let arr = arr.as_array().expect("unread_reactions checked as array");
    if arr.is_empty() {
        UnreadReactionState::Clear
    } else {
        UnreadReactionState::Unread
    }
}
/// A parsed message (text label only; no media decode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: i64,
    pub chat_id: i64,
    pub is_outgoing: bool,
    pub date: i64,
    /// The text, or a content-kind label for non-text media.
    pub text: String,
    /// A well-formed text payload with an explicitly empty entity list.
    pub plain_text: bool,
    /// A same- or cross-chat reply reference, if the message is a reply. Only the int53 ids
    /// are kept; the target text is looked up from the local timeline when available.
    pub reply_to: Option<ReplyRef>,
    /// Sender user id, when it is a plain user sender.
    pub sender: Option<i64>,
    /// Sender chat id, when `sender_id` is a `messageSenderChat` (a group/channel
    /// posting into this chat). This is a distinct namespace from `sender`; it is
    /// never looked up as a user.
    pub sender_chat: Option<i64>,
    pub content_kind: ContentKind,
    /// Typed media marker if this message is a saveable GIF/sticker; `None` for text
    /// and non-media/unsupported content.
    pub media: Option<TimelineMedia>,
    /// Parsed document metadata when the message is a `messageDocument`; `None` otherwise.
    /// This is what enables the explicit "Download…" affordance and the export flow.
    pub document: Option<DocumentMeta>,
    /// The TDLib `media_album_id` of an outgoing/incoming media album (`0` when the message
    /// is not part of an album). Used to aggregate upload progress across an album.
    pub media_album_id: i64,
    /// Server-reported reactions for this message (`interaction_info.reactions`), if present.
    /// Strictly server state: no optimistic chosen/count mutation is ever applied locally.
    pub reactions: Option<reactions::MessageReactions>,
    /// The per-message unread-reaction tracking state, taken from TDLib's authoritative
    /// `message.unread_reactions` array (or the split `updateMessageUnreadReactions` event).
    /// `Unknown` for synthetic messages that carry no reaction metadata; never assumed unread.
    pub unread_reaction_state: UnreadReactionState,
    /// The parsed poll when the message content is `messagePoll`; `None` otherwise.
    pub poll: Option<polls::Poll>,
    /// Byte ranges of custom-emoji spans in [`Message::text`] (from
    /// `textEntityTypeCustomEmoji`). The renderer uses these to resolve and draw the
    /// inline glyph; until resolved it falls back to the slice's literal text.
    pub custom_emoji: Vec<EmojiSpan>,
    /// The primary media/document file id (the TDLib `file.id`, never a thumbnail), when
    /// the message carries one. `None` for text/unsupported content. This is what drives
    /// download/playback for audio, voice note and video-note messages (which carry no
    /// [`TimelineMedia`]).
    pub content_file_id: Option<i64>,
    /// Fail-closed gates for media playback/export ([`MediaGate::plain_playable`]).
    pub media_gate: MediaGate,
    /// A resolved centered service notice (e.g. "took a screenshot!", "set the
    /// self-destruct timer to …") for messages the renderer must show outside a
    /// bubble. `None` for ordinary messages.
    pub service_notice: Option<String>,
    /// The forum topic a message belongs to (`topic_id.messageTopicForum.forum_topic_id`),
    /// when the message is inside a forum topic. `None` for ordinary chat messages and for
    /// the general/thread area. Used to scope a forum topic's timeline to its own messages.
    pub topic_id: Option<i32>,
    /// Rich-text entities for the displayed text (UTF-16 offsets, as TDLib reports them),
    /// parsed from the message's `formattedText` (text or media caption). Empty for plain
    /// text and non-text content. The renderer uses these for bold/italic/links/spoilers;
    /// when it is empty the plain wrapped-label path is used unchanged.
    pub entities: Vec<TextEntity>,
    /// Unix time (seconds) the message was last edited; `0` means never edited.
    pub edit_date: i64,
    /// The origin of a forwarded message (`forward_info.origin` + `forward_info.date`),
    /// if the message was forwarded. `None` for a non-forwarded message. The origin's
    /// `date` is the original send time of the forwarded message.
    pub forward_origin: Option<ForwardOrigin>,
    /// Server-reported view count (`interaction_info.view_count`), if present.
    pub views: Option<i32>,
    /// Server-reported forward count (`interaction_info.forward_count`), if present.
    pub forwards: Option<i32>,
    /// Server-reported reply count (`interaction_info.reply_info.reply_count`), if present.
    pub reply_count: Option<i32>,
    /// The story a `messageStory` content refers to (poster chat + story id), so the
    /// bubble can offer an "Open story" affordance. `None` for non-story content.
    pub story: Option<StoryRef>,
    /// The optional channel/anonymous author signature (`author_signature`); empty when
    /// none or unknown.
    pub author_signature: String,
    /// The inline-bot user id that sent this message (`via_bot_user_id`); `0` when none.
    pub via_bot_user_id: i64,
    /// The result of speech recognition for a voice/video note, as delivered by TDLib in
    /// the message content (`voiceNote.speech_recognition_result` /
    /// `videoNote.speech_recognition_result`). `None` means no recognition result is known
    /// (not requested yet, still pending, or never recognized). Never a secret: it is the
    /// transcript body, shown to everyone; only the "Transcribe" affordance is Premium.
    pub speech: Option<SpeechResult>,
}
/// The result of speech recognition on a voice/video note. TDLib delivers this as part of
/// the message content (`speech_recognition_result`), not as a `recognizeSpeech` reply,
/// so a recognition progress/final result is always routed through `updateMessageContent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechResult {
    /// Recognition is in progress; the string is the currently recognized prefix.
    Pending(String),
    /// Recognition completed; the string is the full transcript.
    Text(String),
    /// Recognition failed (`speechRecognitionResultError`).
    Error,
}
/// Fail-closed media playback/export gates, parsed from the raw message. An absent or
/// unreadable field counts against us, so an unknown message is never treated as
/// plain-playable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaGate {
    /// `message.can_be_saved` is present and true. Absent → `false` (fail closed).
    pub can_be_saved: bool,
    /// `message.has_protected_content` is true. Absent → `true` (protected, fail closed).
    pub protected_content: bool,
    /// A self-destruct/auto-delete countdown is active (or unreadable).
    pub expiring: bool,
    /// The message carries ephemeral content (or an ephemeral id).
    pub ephemeral: bool,
}
impl MediaGate {
    /// Whether a media message may be downloaded/played/saved without restriction. All
    /// gates must pass; an unknown or protected message fails closed.
    pub fn plain_playable(&self) -> bool {
        self.can_be_saved && !self.protected_content && !self.expiring && !self.ephemeral
    }
}
/// The origin of a forwarded message, as reported by TDLib `forward_info`. The
/// `date` is the point in time (Unix ts) when the originally sent message was
/// sent. Unknown origin types (never `None`) are simply not parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardOrigin {
    /// The kind of forward origin.
    pub kind: ForwardOriginKind,
    /// The point in time (Unix ts) the originally sent message was sent.
    pub date: i64,
}
/// The specific kind of a forward origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardOriginKind {
    /// The message was originally sent by a known user.
    User { user_id: i64 },
    /// The message was originally sent by a user hidden by privacy settings.
    HiddenUser { name: String },
    /// The message was originally sent on behalf of a chat.
    Chat {
        chat_id: i64,
        author_signature: String,
    },
    /// The message was originally a post in a channel.
    Channel {
        chat_id: i64,
        message_id: i64,
        author_signature: String,
    },
}
impl Message {
    /// Whether the message is eligible to be rendered. We model every content kind
    /// (text or a label), so all parsed messages are eligible.
    pub fn is_eligible(&self) -> bool {
        true
    }

    /// Whether the message carries at least one spoiler entity. Used to route rendering so a
    /// spoiler block is always honored (masked/interactive) even when the same message also has
    /// inline custom-emoji spans, and to suppress link affordances that would otherwise sit
    /// inside a hidden spoiler.
    #[must_use]
    pub fn has_spoiler(&self) -> bool {
        self.entities
            .iter()
            .any(|e| e.kind == crate::telegram::rich_text::EntityKind::Spoiler)
    }
}
/// One page of in-chat message search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    /// The safely-parsed messages (chat ids validated as int53).
    pub messages: Vec<Message>,
    /// `from_message_id` for the next page; `0` means there are no more results.
    pub next_from: i64,
    /// Approximate total, `-1` if unknown.
    pub total: Option<i32>,
}
/// A correlated `searchChatMessages` reply. A `page` is `None` for an `error`
/// (or an otherwise-malformed) reply, which the search state surfaces generically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReply {
    pub extra: String,
    pub page: Option<SearchPage>,
}
/// The permission flags read from a `messageProperties` reply for the reply/edit/delete
/// affordances. Missing or malformed flags fail closed (false); a `messageProperties`
/// foreign object also fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionProps {
    pub can_be_replied: bool,
    pub can_be_edited: bool,
    pub can_be_deleted_only_for_self: bool,
    pub can_be_deleted_for_all_users: bool,
}
impl ActionProps {
    /// Fail-closed: every permission is false until positively observed.
    #[must_use]
    pub fn fail_closed() -> Self {
        Self {
            can_be_replied: false,
            can_be_edited: false,
            can_be_deleted_only_for_self: false,
            can_be_deleted_for_all_users: false,
        }
    }
}
/// The in-chat message action the user requested on a live timeline row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAction {
    Reply,
    Edit,
    Delete,
    /// Forward this single message into another existing chat.
    Forward,
}
/// A confirmed reply-to target attached to the next composer send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTarget {
    pub chat_id: i64,
    pub message_id: i64,
    /// Short snippet for the banner; never leaks beyond a bounded length.
    pub text: String,
    /// Whether the correlated `getMessageProperties` has positively confirmed
    /// `can_be_replied`. The banner is shown optimistically; `false` means the
    /// verification is still in flight.
    pub verified: bool,
}
/// The phase of an in-flight edit/delete intent: a correlated permission check, or an
/// actual dispatch that must not be re-submitted while pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPhase {
    Verify,
    Dispatch,
}
/// The in-flight state of the edit dialog for one text message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditState {
    pub chat_id: i64,
    pub message_id: i64,
    /// Current editor text (unsaved user draft).
    pub input: String,
    /// While the correlated permission check or dispatch is outstanding, Save is disabled.
    pub verifying: bool,
    /// Whether we are still verifying permissions or have dispatched the mutation.
    pub phase: ActionPhase,
}
/// The in-flight state of the delete confirmation for one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteState {
    pub chat_id: i64,
    pub message_id: i64,
    /// Whether a "Delete for me" (revoke=false) option is offered (regular private only).
    pub can_self: bool,
    /// Whether a "Delete for everyone" (revoke=true) option is offered.
    pub can_all: bool,
    /// The currently selected revoke scope.
    pub revoke: bool,
    /// While the correlated permission check or dispatch is outstanding, Delete is disabled.
    pub verifying: bool,
    /// Whether we are still verifying permissions or have dispatched the mutation.
    pub phase: ActionPhase,
}
/// Conservative user classification. For private chats we only surface users we
/// positively identify as a regular human (`userTypeRegular`); bots, deleted and
/// unknown users gate until sponsored/group support lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserKind {
    /// `userTypeRegular` -- a known ordinary user.
    Regular,
    /// `userTypeBot`.
    Bot,
    /// `userTypeBot` with an explicit restriction or no access.
    RestrictedBot,
    /// `userTypeDeleted`.
    Deleted,
    /// Any other or missing type.
    #[default]
    Unknown,
}
/// A user identity (used to establish "is a regular user" before showing private chats).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserInfo {
    pub kind: UserKind,
    pub name: String,
    /// The small profile-photo file ref, if one is positively identified.
    pub avatar: Option<RasterFileRef>,
    /// The user's active @username (`usernames.active_usernames[0]`), if any. Used to
    /// label the account's own identity (see `self_label`); never secrets, never a path.
    pub username: Option<String>,
    /// The user's first name (`user.first_name`). May legitimately be empty. Used by the
    /// own-profile editor as the seed for the editable first-name field.
    pub first_name: String,
    /// The user's last name (`user.last_name`). May legitimately be empty. Used by the
    /// own-profile editor as the seed for the editable last-name field.
    pub last_name: String,
    /// The TDLib `profile_photo.id` (an int64 that TDLib may emit as a JSON number or a
    /// JSON string), if a profile photo is positively identified. `None` when the user
    /// has no profile photo.
    pub profile_photo_id: Option<i64>,
    /// Whether the user has Telegram Premium (`user.is_premium`). Gates the Premium-only
    /// story active-period choices (6h/12h/48h) in the story compose window.
    pub is_premium: bool,
}
/// A request-reply that the app correlates via `@extra`.
#[derive(Debug, Clone)]
pub enum ReplyResult {
    /// A `message` returned as a reply (e.g. from `sendMessage`).
    Message(Box<Message>),
    /// A `messages` reply to `getChatHistory`.
    History(Vec<Message>),
    /// An `error` reply. Fields are parsed but intentionally not surfaced (the UI
    /// shows a generic, retryable message instead of leaking raw TDLib text).
    #[allow(dead_code)]
    Error { code: i64, message: String },
    /// A `callId` reply to `createCall`/`acceptCall` (the server-assigned call id).
    CallId { id: i32 },
    /// A `groupCallId` reply to `createVideoChat` (the server-assigned group call
    /// id, needed only on the `fzvg` group-call lane).
    GroupCallId { id: i32 },
    /// A `text` reply to `joinVideoChat` (the server's join response payload for
    /// NTgCalls), needed only on the `fzvg` group-call lane.
    GroupCallText { text: String },
    /// No payload of interest.
    Empty,
}
/// A TDLib `callProtocol`: the call protocols the local app supports. No secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallProtocol {
    pub udp_p2p: bool,
    pub udp_reflector: bool,
    pub min_layer: i32,
    pub max_layer: i32,
    pub library_versions: Vec<String>,
}

/// A TDLib `callServer` relay server. No secrets in the fields themselves (an IPv4
/// address is not a secret), but the whole server list is redacted in Debug so a
/// relay/server never appears in a log line.
#[derive(Clone, PartialEq, Eq)]
pub struct CallServerInfo {
    pub id: i64,
    pub ipv4: String,
    pub ipv6: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub turn: bool,
    pub stun: bool,
    pub tcp: bool,
    pub peer_tag: Vec<u8>,
}

impl fmt::Debug for CallServerInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallServerInfo")
            .field("id", &self.id)
            .field("port", &self.port)
            .finish()
    }
}

/// A TDLib `callStateReady` payload: the negotiated keys/servers handed to the
/// media engine. The encryption key, config and server list are redacted in
/// `Debug`; only the protocol fingerprint, emoji count and `allow_p2p` show.
#[derive(Clone, Default, PartialEq)]
pub struct CallReady {
    pub protocol: CallProtocol,
    pub servers: Vec<CallServerInfo>,
    pub config: String,
    pub encryption_key: Vec<u8>,
    pub emojis: Vec<String>,
    pub allow_p2p: bool,
    pub custom_parameters: String,
}

impl fmt::Debug for CallReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallReady")
            .field("protocol", &self.protocol)
            .field("servers", &self.servers.len())
            .field("config", &"<redacted>")
            .field("encryption_key", &self.encryption_key.len())
            .field("emojis", &self.emojis)
            .field("allow_p2p", &self.allow_p2p)
            .field("custom_parameters", &"<redacted>")
            .finish()
    }
}

/// A TDLib `callDiscardReason`. Shown only as a generic notice, never as raw text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDiscardReason {
    Empty,
    Missed,
    Declined,
    Disconnected,
    HungUp,
    UpgradeToGroupCall,
}

/// The parsed `callState` of a `call`.
#[derive(Debug, Clone, PartialEq)]
pub enum CallState {
    Pending { is_created: bool, is_received: bool },
    ExchangingKeys,
    Ready(CallReady),
    HangingUp,
    Discarded { reason: CallDiscardReason },
    Error,
}

/// A parsed `updateCall`. Keys/servers/config are nested in `CallState`; the outer
/// `Debug` impl redacts them via `CallState`'s own impl.
#[derive(Clone, PartialEq)]
pub struct CallInfo {
    pub id: i32,
    pub unique_id: i64,
    pub user_id: i64,
    pub is_outgoing: bool,
    pub is_video: bool,
    pub state: CallState,
}

impl fmt::Debug for CallInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallInfo")
            .field("id", &self.id)
            .field("user_id", &self.user_id)
            .field("is_outgoing", &self.is_outgoing)
            .field("is_video", &self.is_video)
            .field("state", &self.state)
            .field("unique_id", &self.unique_id)
            .finish()
    }
}

/// A TDLib `updateNewCallSignalingData`: base64-decoded signaling bytes from the
/// peer that must be fed to the media engine.
#[derive(Clone, PartialEq)]
pub struct CallSignaling {
    pub call_id: i32,
    pub data: Vec<u8>,
}

impl fmt::Debug for CallSignaling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallSignaling")
            .field("call_id", &self.call_id)
            .field("data", &self.data.len())
            .finish()
    }
}

/// A parsed `updateGroupCall` update: the live state of a chat's group call. The
/// call id and title are redacted in `Debug` (a title is a human name, and the
/// id is never a stable user/chat id the UI needs to reason about).
#[derive(Clone, PartialEq, Eq)]
pub struct GroupCallInfo {
    pub id: i32,
    pub title: String,
    pub is_active: bool,
    pub is_joined: bool,
    pub need_rejoin: bool,
    pub can_be_managed: bool,
    pub participant_count: i32,
    pub mute_new_participants: bool,
}

impl fmt::Debug for GroupCallInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupCallInfo")
            .field("id", &self.id)
            .field("title", &"<redacted>")
            .field("is_active", &self.is_active)
            .field("is_joined", &self.is_joined)
            .field("need_rejoin", &self.need_rejoin)
            .field("can_be_managed", &self.can_be_managed)
            .field("participant_count", &self.participant_count)
            .field("mute_new_participants", &self.mute_new_participants)
            .finish()
    }
}

/// A `MessageSender` used as a group-call participant id. Only the two sender
/// kinds TDLib actually uses for participants are modelled; anything else fails
/// closed (it is dropped during parse).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParticipantSender {
    User(i64),
    Chat(i64),
}

/// A participant's `groupCallParticipantVideoInfo`/`screen_sharing_video_info`
/// object, parsed fail-closed. The endpoint is redacted in `Debug` (never a user
/// name), and the source-group ids (ssrcs) are never logged either.
#[derive(Clone, PartialEq, Eq)]
pub struct GroupCallVideoInfo {
    /// The remote media endpoint id (an internal key, never logged).
    pub endpoint: String,
    /// The participant's declared ssrc source groups.
    pub source_groups: Vec<VideoSourceGroup>,
    /// Whether this video track is currently paused by the participant.
    pub is_paused: bool,
    /// Whether this is the screen-share track (never rendered here).
    pub is_screen_sharing: bool,
}

impl fmt::Debug for GroupCallVideoInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupCallVideoInfo")
            .field("endpoint", &"<redacted>")
            .field("source_groups", &format!("<{}>", self.source_groups.len()))
            .field("is_paused", &self.is_paused)
            .field("is_screen_sharing", &self.is_screen_sharing)
            .finish()
    }
}

/// A parsed `updateGroupCallParticipant` update: one participant's live state in
/// a group call. The participant id and sort order are redacted in `Debug` (the
/// id is never a name, and the order is an internal sort key).
#[derive(Clone, PartialEq, Eq)]
pub struct GroupCallParticipantUpdate {
    pub group_call_id: i32,
    pub participant_id: ParticipantSender,
    pub is_current_user: bool,
    pub is_speaking: bool,
    pub is_muted_for_all_users: bool,
    pub can_unmute_self: bool,
    pub is_hand_raised: bool,
    pub order: i64,
    /// The participant's live camera video track, if it has one. `None` when the
    /// `video_info` object is absent or malformed (parsed fail-closed).
    pub video: Option<GroupCallVideoInfo>,
    /// The participant's screen-share track, if any. Never rendered in this app.
    pub screen_sharing: Option<GroupCallVideoInfo>,
}

impl fmt::Debug for GroupCallParticipantUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupCallParticipantUpdate")
            .field("group_call_id", &self.group_call_id)
            .field("participant_id", &"<redacted>")
            .field("is_current_user", &self.is_current_user)
            .field("is_speaking", &self.is_speaking)
            .field("is_muted_for_all_users", &self.is_muted_for_all_users)
            .field("can_unmute_self", &self.can_unmute_self)
            .field("is_hand_raised", &self.is_hand_raised)
            .field("order", &"<redacted>")
            .field("video", &self.video.as_ref().map(|v| format!("{v:?}")))
            .field(
                "screen_sharing",
                &self.screen_sharing.as_ref().map(|v| format!("{v:?}")),
            )
            .finish()
    }
}

/// Events forwarded from the TDLib worker thread to the UI.
#[derive(Clone)]
pub enum TgEvent {
    /// An `updateAuthorizationState` event. Carries both the typed state (for the
    /// session state machine) and the raw authorization-state object (for
    /// [`crate::telegram::auth_flow`]'s `on_state`, which needs its detailed fields
    /// such as the code timeout, QR link and recovery pattern).
    Auth(AuthState, Value),
    Connection(ConnectionState),
    /// A chat object or a field-scoped chat update.
    Chat(ChatUpdate),
    /// The chat id list from a `getChats` reply.
    ChatIds(Vec<i64>),
    /// A correlated `loadChats` `ok` reply. `extra` is the exact `fzldr`-prefixed
    /// correlation token so the session can match the reply to the list it requested
    /// and ignore stale replies. The list's chats arrive as position updates; `ok`
    /// only means the load succeeded (and that list is now fully populated).
    LoadChatsOk {
        extra: String,
    },
    /// A correlated `loadChats` `error` reply. `extra` is the exact `fzldr`-prefixed
    /// token; `code` is the TDLib error code (404 means the list is fully loaded).
    LoadChatsError {
        extra: String,
        code: i64,
    },
    /// A parsed `updateChatFolders` update carrying the full, verified folder set.
    ChatFolders(FolderSet),
    /// A user identity update (`updateUser` or a `user` reply).
    User {
        user_id: i64,
        info: UserInfo,
    },
    /// A minimally-parsed account identity from a correlated `getMe` reply. This is
    /// the only event that establishes the active account catalog; it is never
    /// inferred from `updateUser` or an ordinary `getUser`. Carries the validated
    /// account id, the correlation `extra`, and the own-user profile (used for a
    /// self-label; never secrets, never a path).
    Me {
        account: AccountId,
        extra: String,
        info: UserInfo,
    },
    NewMessage(Message),
    /// A still-pending outgoing message (`updateNewMessage` with a non-null
    /// `sending_state`). Not inserted into the timeline (the outbox/confirmed path owns
    /// that); used to bind media upload tracking **early**, by the temporary message id,
    /// before the correlated send reply arrives.
    OutgoingMessage(Message),
    /// The permanent message; `old_message_id` is the temporary id.
    MessageSucceeded {
        message: Message,
        old_message_id: i64,
    },
    ScheduledMessageSucceeded {
        chat_id: i64,
        old_message_id: i64,
    },
    /// Fields are parsed but the UI always shows a generic failure, so `error` is
    /// not surfaced directly.
    #[allow(dead_code)]
    MessageFailed {
        chat_id: i64,
        old_message_id: i64,
        error: String,
    },
    /// The content of an existing message changed.
    ContentUpdated {
        chat_id: i64,
        message_id: i64,
        text: String,
        content_kind: ContentKind,
        plain_text: bool,
        /// Media re-attached from the new content, or `None` if it cannot be validated.
        media: Option<TimelineMedia>,
        /// The poll re-attached from the new content, or `None` if it is no longer a poll.
        poll: Option<polls::Poll>,
        /// Custom-emoji byte spans **re-derived against the edited `text`**. An edit never
        /// carries the old message's spans (they are stale against the new text). Recomputing
        /// here and placing them on the stored `Message` keeps the inline glyph renderer from
        /// slicing at offsets that no longer exist and panicking.
        custom_emoji: Vec<EmojiSpan>,
        /// Rich-text entities **re-derived against the edited `text`** (UTF-16 offsets). An
        /// edit never keeps the old message's entities (their offsets are stale against the
        /// new text), so they are recomputed here and installed with the new text.
        entities: Vec<TextEntity>,
        /// Speech recognition result re-attached from the new content, or `None`. A
        /// recognition-progress update carries only this (text/entities unchanged), which
        /// the session detects and treats as a speech-only edit (no translation eviction,
        /// no spoiler reset, no select-text popup close).
        speech: Option<SpeechResult>,
    },
    /// Messages were deleted.
    DeleteMessages {
        chat_id: i64,
        message_ids: Vec<i64>,
    },
    /// The chat's read-inbox pointer and unread count changed.
    ChatReadInbox {
        chat_id: i64,
        last_read_inbox_message_id: i64,
        unread_count: i64,
    },
    /// A `supergroupFullInfo` reply (the answer to `getSupergroupFullInfo`), carrying
    /// the authoritative `slow_mode_delay`. Keyed by `supergroup_id` (the reply has no
    /// `@extra`) so the session can store the current value without any correlation.
    SupergroupFullInfo {
        supergroup_id: i64,
        slow_mode_delay: i32,
    },
    /// An `updateSupergroup` event, carrying only what the chat-history export needs to
    /// decide public vs private: whether the supergroup has an active public @username.
    /// Fails closed: a missing/empty `active_usernames` is reported as private.
    Supergroup {
        supergroup_id: i64,
        is_public: bool,
    },
    Reply {
        extra: String,
        result: ReplyResult,
    },
    /// A `fzyx`-tagged `messages` reply (a `getChatHistory` page for the chat-history export
    /// lane), carried as raw JSON so the export can parse the page itself and keep the raw
    /// `content` only for the messages it exports -- never for messages held open in a chat.
    /// `extra` is the exact `@extra` token; `raw` is the whole reply object string.
    ChatExportPage {
        extra: String,
        raw: String,
    },
    /// A tagged `downloadFile` reply carrying the requested file; correlated by
    /// `extra` to an active preview request.
    FileReply {
        extra: String,
        file: crate::telegram::preview::TdFile,
    },
    /// An `updateFile` update carrying a file whose local state changed; matched to
    /// an active preview request by file id. Constructed directly by session tests; the
    /// live TDLib path routes `updateFile` through [`TgEvent::RawUpdate`] instead, so
    /// this variant is a test-only construction surface.
    #[cfg(test)]
    FileUpdate(crate::telegram::preview::TdFile),
    /// A correlated `getMe`-style filing reply carried as raw JSON, because the
    /// [`crate::telegram::filing`] coordinator needs the full `message` /
    /// `messageProperties` object (not a parsed preview). Raw JSON is retained only
    /// for these tagged `fzg` replies; ordinary history/send replies never keep it.
    Filing(String),
    /// A correlated resend reply tagged with a `fzr` `@extra`. The resend
    /// [`crate::telegram::resend`] coordinator re-parses the full `message` /
    /// `messageProperties` object, so the raw JSON is retained for these replies only.
    Resend(String),
    /// A correlated account-saved list reply tagged with a `fzf` `@extra`
    /// (`animations` / `stickers` / `error`), or a `updateSavedAnimations` /
    /// `updateFavoriteStickers` update. The [`crate::telegram::favorites`] coordinator
    /// needs the raw object to re-parse and re-verify, so raw JSON is retained.
    Favorites(String),
    /// A correlated installed sticker-pack reply tagged with a `fzip` `@extra`
    /// (`stickerSets` / `stickerSet` / `error`), or a `updateInstalledStickerSets`
    /// update. The [`crate::telegram::installed_packs`] coordinator needs the raw
    /// object to re-parse and exact-correlate, so raw JSON is retained.
    InstalledPacks(String),
    /// A correlated favorites-write reply tagged with a `fzw` `@extra` (`ok` / `error`
    /// for `addFavoriteSticker` / `removeFavoriteSticker` / `addSavedAnimation` /
    /// `removeSavedAnimation`). Raw JSON is retained so the
    /// [`crate::telegram::favorites_write`] coordinator can exact-correlate by `@extra`.
    FavoritesWrite(String),
    /// A correlated packs-write reply tagged with a `fzx` `@extra` (`ok` / `error` for
    /// `changeStickerSet` / `reorderInstalledStickerSets`, or a `stickerSets` /
    /// `stickerSet` payload for the archived list / pack preview). Raw JSON is retained
    /// so the [`crate::telegram::packs_write`] coordinator can exact-correlate.
    PacksWrite(String),
    /// A correlated pack-transfer reply tagged with a `fzpk` `@extra`
    /// (`getInstalledStickerSets` / `getArchivedStickerSets` / `searchStickerSet` /
    /// `changeStickerSet`, or an `error`). Raw JSON is retained so the
    /// [`crate::telegram::pack_transfer`] coordinator can exact-correlate.
    PackTransfer(String),
    /// A correlated in-chat message search reply (`fzq` `@extra`). Carries either a
    /// parsed page or a generic error marker; never causes a read receipt.
    Search(SearchReply),
    /// A correlated message-action reply (`fza` `@extra`) for the reply/edit/delete
    /// coordinator: a `messageProperties` (permission) reply, or the `message`/`ok`/`error`
    /// reply to an `editMessageText` / `deleteMessages` dispatch. Raw JSON is retained
    /// because the coordinator re-parses the exact permission flags and dispatch outcome.
    Actions(String),
    /// A `document-transfer` coordinator reply (`fzdt` `@extra`): the `message` /
    /// `messageProperties` / `error` JSON for the explicit Download flow. Raw JSON is
    /// retained because the coordinator re-parses and revalidates it.
    Transfer(String),
    /// A `fzpin`-correlated pinned-message coordinator reply (`message` / `messageProperties` /
    /// `ok` / `error`). Raw JSON is retained for revalidation and reconciliation.
    Pins(String),
    /// A correlated `fzds` local-drawer-source reply (`getMessage` / `getMessageProperties` /
    /// `error`) for the local GIF/sticker drawer coordinator. Raw JSON is retained so the
    /// coordinator can re-parse and exact-correlate the live message source.
    DrawerSource(String),
    /// An `updateMessageIsPinned` change: the banner should refresh via a schema-based
    /// `getChatPinnedMessage` when it concerns the selected chat.
    PinnedChanged {
        chat_id: i64,
        message_id: i64,
        is_pinned: bool,
    },
    /// A correlated reaction reply (`availableReactions` / `ok` / `error`) carried raw, so the
    /// session can re-parse it with the exact reaction parser and correlate by `@extra`.
    Reactions(String),
    /// A correlated poll reply (`ok` / `pollVoters` / `error`) carried raw, correlated by
    /// `@extra`.
    Polls(String),
    /// A correlated custom-emoji reply (`getCustomEmojiStickers` → `stickers`, or an
    /// `error`) tagged with an `fzce` `@extra`, carried raw so the
    /// [`crate::telegram::custom_emoji`] coordinator can exact-correlate and decode the
    /// sticker metadata.
    CustomEmoji(String),
    /// A correlated forward reply (`fzfw` `@extra`): a `messageProperties` permission reply in
    /// the probe phase, or the `messages`/`error` reply to a `forwardMessages` dispatch. Raw
    /// JSON is retained so the forward coordinator can exact-correlate and revalidate it.
    Forward(String),
    ContactProfile(String),
    /// A correlated own-profile editor reply (`fzpe` `@extra`: `userFullInfo` / an `ok` /
    /// `error` for `setName` / `setUsername` / `setBio` / `setProfilePhoto` /
    /// `deleteProfilePhoto`, or a `checkChatUsernameResult*`). Raw JSON is retained so the
    /// [`crate::telegram::profile_edit`] coordinator can exact-correlate by `@extra`.
    ProfileEdit(String),
    ScheduledQueue(String),
    ChatDiscovery(super::chat_discovery::ChatsReply),
    Archive(String),
    ArchiveUpdate(String),
    ChatFlags(String),
    Membership(String),
    SavedMessagesReply {
        extra: String,
        chat: Option<ChatInfo>,
    },
    /// A correlated `createPrivateChat` reply for the direct saved-Messages forward/reminder
    /// lane (`fzfs:` `@extra`). Carries the resolved chat object (or `None` on an error) so the
    /// session can forward into Saved Messages once it has been materialised locally.
    SavedChatReply {
        extra: String,
        chat: Option<ChatInfo>,
    },
    ChatMute(String),
    /// A correlated sponsored-message reply (`sponsoredMessages` / `error` /
    /// `reportSponsoredResult*` / `ok`) tagged with `fzsp` `@extra`, carried raw so
    /// the sponsored controller can re-correlate and decode it exactly.
    Sponsored(String),
    /// A correlated forum-topics reply (`getForumTopics` / `getForumTopicHistory` /
    /// `sendMessage` result) tagged with a `fzft` `@extra`, carried raw so the
    /// [`crate::telegram::forum_topics`] coordinator can exact-correlate and decode it.
    ForumTopics(String),
    /// An `updateForumTopic` carrying authoritative unread counts for one topic.
    /// The app only tracks the mention/reaction counts (and never wipes the topic's
    /// metadata); an unknown topic is ignored (fail closed).
    ForumTopicUpdate {
        chat_id: i64,
        forum_topic_id: i32,
        unread_count: i32,
        unread_mention_count: i32,
        unread_reaction_count: i32,
    },
    ForumAdmin(String),
    /// A correlated inline-bot reply (`searchPublicChat` / `getUser` /
    /// `getInlineQueryResults`) tagged with an `fzib` `@extra`, carried raw so the
    /// [`crate::telegram::inline_bots`] coordinator can exact-correlate and decode
    /// the chat / user / results. The final `sendInlineQueryResultMessage` reply is
    /// *not* routed here: it uses an ordinary outbox `@extra` and is acked by the
    /// host's normal send pipeline.
    InlineBots(String),
    /// A correlated invite reply (`fzci` `@extra`) or an authoritative
    /// `updateNewChatJoinRequest` / `updateChatPendingJoinRequests` update. Raw JSON is
    /// retained so the [`crate::telegram::chat_invites`] coordinator can exact-correlate
    /// and revalidate it (and so pending join-request updates can be applied).
    Invites(String),
    /// A correlated invite-link admin reply (`fzli` `@extra`: `getChatInviteLinks` /
    /// `createChatInviteLink` / `revokeChatInviteLink` results). Raw JSON is retained so
    /// the [`crate::telegram::invite_link_admin`] coordinator can exact-correlate and
    /// revalidate it.
    InviteLinkAdmin(String),
    /// Authoritative reaction counts and chosen state for a user client, plus the
    /// server-reported interaction counts for the same message. All counts are
    /// `None` when the source `interaction_info` omitted them.
    ReactionsUpdated {
        chat_id: i64,
        message_id: i64,
        reactions: Option<reactions::MessageReactions>,
        views: Option<i32>,
        forwards: Option<i32>,
        reply_count: Option<i32>,
    },
    /// The authoritative per-message unread-reaction state changed for one message
    /// (`updateMessageUnreadReactions`). Split out from the chat-level count so a visible,
    /// already-read or outgoing message can be acknowledged without touching the chat badge.
    /// `has_unread_reactions` is derived from the parsed `unread_reactions` array; the
    /// `unread_reaction_count` is the server-reported chat count (clamped at 0, `None` when
    /// TDLib omitted or malformed it), which the session stores verbatim (never optimistic,
    /// never fabricated as 0).
    MessageUnreadReactions {
        chat_id: i64,
        message_id: i64,
        has_unread_reactions: bool,
        unread_reaction_count: Option<i64>,
    },
    PollUpdated(polls::Poll),
    /// The chat's default reply markup changed (`updateChatReplyMarkup`). This is
    /// the **only** authoritative source for a chat's ordinary reply keyboard.
    /// Carries the exact `chat_id` and the `reply_markup_message` message object
    /// (`None` when it was null: no default reply markup in the chat).
    ChatReplyMarkup {
        chat_id: i64,
        reply_markup_message: Option<Box<Value>>,
    },
    /// A message that carries an inline `replyMarkupInlineKeyboard`. Carries the
    /// typed message (for the timeline) plus the raw inline `reply_markup` object,
    /// so the keyboard lane can record the exact per-message buttons.
    MessageMarkup {
        message: Box<Message>,
        reply_markup: Box<Value>,
    },
    /// A message that was edited. Carries the raw inline `reply_markup` object (so the
    /// keyboard lane can record the exact per-message buttons) plus the `edit_date`
    /// (Unix ts) of the edit, `0` when the source omitted it.
    EditedMessageMarkup {
        chat_id: i64,
        message_id: i64,
        reply_markup: Option<Box<Value>>,
        edit_date: i64,
    },
    /// A `callbackQueryAnswer`/`error` reply correlated to a bot-keyboard request
    /// (a `fzkb`-prefixed `@extra`). Raw JSON is retained so the keyboard lane can
    /// exact-correlate and revalidate it.
    BotKeyboardReply(String),
    /// A correlated members roster/admin reply carrying a `fzme` `@extra`
    /// (`getBasicGroupFullInfo` / `getSupergroupMembers` / `getChatAdministrators`
    /// / `setChatMemberStatus` / `getChatMember` results, or a correlated `error`).
    /// Raw JSON is retained so the [`crate::telegram::chat_members_panel`] host can
    /// exact-correlate by `@extra` and revalidate the roster, admins and mutation.
    Members(String),
    /// A correlated network-stats reply tagged with a `fzns` `@extra`
    /// (`getNetworkStatistics` result, an `ok`/`error` for `resetNetworkStatistics`,
    /// or a compatible raw object). Raw JSON is retained so the
    /// [`crate::telegram::network_stats`] controller can exact-correlate and
    /// decode the totals.
    NetworkStats(String),
    /// A correlated moderation reply tagged with a `fzmo` `@extra` (multi-select
    /// bulk delete/forward, sender cleanup, restrict presets, slow mode). Raw JSON
    /// is retained for exact correlation and revalidation.
    Moderation(String),
    /// A correlated join-request reply tagged with a `fzjr` `@extra` (approve /
    /// decline / process-all results). Raw JSON is retained for exact correlation.
    JoinRequests(String),
    /// A correlated bulk-member action reply tagged with a `fzmb` `@extra` (bulk
    /// restrict/mute/ban on the members panel). Raw JSON is retained for exact
    /// correlation.
    BulkMembers(String),
    /// A correlated Mini App reply (`fzma` `@extra`: an `openWebApp` `webAppInfo` /
    /// a correlated `error`, or a `closeWebApp` `ok`). Raw JSON is retained so the
    /// [`crate::telegram::mini_apps`] controller can exact-correlate by `@extra` and
    /// revalidate the launch, and decode a stale successful open to close it.
    MiniApps(String),
    /// A correlated bot-menu reply (`fzbm` `@extra`: `userFullInfo` / `getWebAppUrl`
    /// `webAppUrl`, or an unsolicited `updateUserFullInfo`). Raw JSON is retained so
    /// [`crate::telegram::bot_menu`] can exact-correlate by `@extra` and revalidate.
    BotMenu(String),
    /// A correlated bridge reply (`fzbr` `@extra`: `customRequestResult`, an `ok`/`error`,
    /// or a `sendWebAppData`/`canBotSendMessages`/`allowBotToSendMessages` result).
    /// Raw JSON is retained for exact correlation and revalidation.
    Bridge(String),
    /// A correlated composer-media reply tagged with a `fzcm` `@extra` (a `message` /
    /// `messages` / `error` for a `sendMessage` / `sendMessageAlbum` dispatch). Raw JSON
    /// is retained so the [`crate::telegram::compose_media`] controller can exact-correlate.
    ComposeMedia(String),
    /// A correlated upload-transfer reply tagged with a `fzup` `@extra` (a `deleteMessages`
    /// `ok` ack). Raw JSON is retained for exact correlation.
    Transfers(String),
    /// A correlated download-manager reply tagged with a `fzdl` `@extra` (a
    /// `foundFileDownloads` search reply), carried raw for exact correlation.
    Downloads(String),
    /// A correlated YouTube player handoff (`fzyt` `@extra`), carried raw.
    YouTube(String),
    /// A raw TDLib **update** payload that the session must re-inspect and dispatch by
    /// `@type`. Used for the media-file / download-list / outgoing-send updates the
    /// transfer and download controllers consume raw (exact correlation, no optimistic
    /// mutation). The session re-parses it and feeds the matching controllers.
    RawUpdate(String),
    /// A correlated sign-in reply tagged with a `fzau` `@extra` (`ok` / `error` for
    /// `setAuthenticationPhoneNumber`, `checkAuthenticationCode`,
    /// `resendAuthenticationCode`, `setAuthenticationEmailAddress`,
    /// `checkAuthenticationEmailCode`, `checkAuthenticationPassword`, `register` or
    /// `logOut`). Raw JSON is retained so the
    /// [`crate::telegram::auth_flow`] coordinator can exact-correlate by `@extra`.
    AuthReply(String),
    /// A correlated proxy reply tagged with a `fzpx` `@extra` (proxy adds/edits/
    /// enables/disables/removes/pings, or a `getInternalLinkType` result). Raw JSON is
    /// retained so the [`crate::telegram::proxy`] controller can exact-correlate.
    ProxyReply(String),
    /// A correlated active-sessions reply tagged with a `fzas` `@extra` (a `sessions`
    /// list, a terminate result or a preference toggle). Raw JSON is retained so the
    /// [`crate::telegram::active_sessions`] controller can exact-correlate.
    ActiveSessionsReply(String),
    /// A raw `updateSecretChat` object. The raw object is retained so the
    /// [`crate::telegram::secret_chats`] controller can upsert the secret chat's state.
    SecretChat(serde_json::Value),
    /// A correlated secret-chat reply tagged with a `fzsc` `@extra` (`createNewSecretChat` /
    /// `createSecretChat` / `getSecretChat` / `setChatMessageAutoDeleteTime` /
    /// `closeSecretChat` / `deleteChat` results, or a correlated `error`). Raw JSON is
    /// retained so the [`crate::telegram::secret_chats`] controller can exact-correlate.
    SecretChatReply(String),
    /// A correlated global-search reply tagged with a `fzhs` `@extra`
    /// (`searchMessages` → `foundMessages`, or a correlated `error`). Raw JSON is retained so
    /// the [`crate::telegram::global_search`] coordinator can exact-correlate and decode it.
    GlobalSearch(String),
    /// A correlated shared-media reply tagged with a `fzhm` `@extra`
    /// (`searchChatMessages` → `foundChatMessages` / `chatMessageCounts` / an `error`). Raw JSON
    /// is retained so the [`crate::telegram::shared_media`] coordinator can exact-correlate.
    SharedMedia(String),
    /// A correlated chat-folder edit reply tagged with a `fzfe` `@extra` (`chatFolder` /
    /// `chatFolderInfo` / `ok` / `error` for load/create/edit/delete). Raw JSON is retained so
    /// the [`crate::telegram::folder_edit`] coordinator can exact-correlate.
    FolderEdit(String),
    /// A parsed `updateOption` for `utc_time_offset` (an [`optionValueInteger`] measured in
    /// seconds). Carries the validated offset, or `None` when malformed or outside ±14h (so the
    /// host treats it as unknown rather than trusting a bad value).
    UtcTimeOffset(Option<i64>),
    /// A story was changed (`updateStory`). Carries the full parsed story; no raw JSON.
    Story(Box<Story>),
    /// A story became inaccessible (`updateStoryDeleted`).
    StoryDeleted {
        chat_id: i64,
        story_id: i32,
    },
    /// A chat's active-story list changed (`updateChatActiveStories`).
    ActiveStories(Box<ActiveStoriesPacket>),
    /// The number of chats with active stories in a list changed
    /// (`updateStoryListChatCount`). Only the main list is surfaced; the count is
    /// currently informational.
    StoryListChatCount {
        chat_count: i32,
        is_main_list: bool,
    },
    /// A correlated story reply tagged with a `fzys` `@extra` (`loadActiveStories`
    /// `ok`/`error`, `openStory`/`closeStory` `ok`/`error`,
    /// `setStoryReaction` `ok`/`error`, or a `getStory` `story`). Raw JSON is retained
    /// so the session can exact-correlate by `@extra` and revalidate.
    Stories(String),
    /// A story was successfully posted (`updateStoryPostSucceeded`).
    StoryPostSucceeded(Box<Story>),
    /// A story failed to post (`updateStoryPostFailed`).
    StoryPostFailed,
    /// A parsed `updateCall` carrying the TDLib call state. Keys, data and server
    /// lists are redacted in `Debug`.
    Call(Box<CallInfo>),
    /// A parsed `updateNewCallSignalingData`: signaling bytes from the peer that
    /// must be fed to the media engine.
    CallSignaling(CallSignaling),
    /// A parsed `updateGroupCall`: the live state of a chat's group call.
    GroupCall(Box<GroupCallInfo>),
    /// A parsed `updateGroupCallParticipant`: one participant's live state.
    GroupCallParticipant(GroupCallParticipantUpdate),
    /// A TDLib notification group (`updateNotificationGroup`). TDLib has already
    /// applied the account/chat mute rules; this is the authoritative source the
    /// notification service drives toasts/sounds/badges from.
    NotificationGroup {
        group_id: i32,
        kind: NotificationGroupKind,
        chat_id: i64,
        settings_chat_id: i64,
        sound_id: i64,
        total_count: i32,
        added: Vec<NotificationItem>,
        removed: Vec<i32>,
    },
    /// TDLib's authoritative set of currently-active notification groups
    /// (`updateActiveNotifications`), each as `(group_id, chat_id, notification-ids)`.
    /// Used to open/close toasts for groups TDLib has dismissed.
    ActiveNotifications {
        groups: Vec<(i32, i64, Vec<i32>)>,
    },
    /// The account-level defaults for a notification scope changed
    /// (`updateScopeNotificationSettings`). The scope is always known here (the
    /// update carries it), so the event is typed; the session stores it and
    /// republishes the resulting mute triple to the notification service.
    ScopeNotificationSettings {
        scope: NotifyScope,
        settings: ScopeSettings,
    },
    /// A correlated `fzno`-prefixed scope-settings reply (a `getScopeNotificationSettings`
    /// result, or an `ok`/`error` for a `setScopeNotificationSettings` /
    /// `resetAllNotificationSettings`). Raw JSON is retained so the session can
    /// exact-correlate by `@extra` (via its pending map) and only store a genuine
    /// `scopeNotificationSettings` object; an `ok`/`error` is dropped silently.
    ScopeReply(String),
    /// A correlated `fzne`-prefixed exceptions reply (`getChatNotificationSettingsExceptions`
    /// `chats`, or an `ok`/`error`). Raw JSON is retained so the session can
    /// exact-correlate by `@extra` and only store a genuine `chats` list.
    ExceptionsReply(String),
    /// A chat's translatability flag changed (`updateChatIsTranslatable`).
    /// `is_translatable` is TDLib's authoritative hint that the chat can be
    /// translated; the session stores it on the `ChatInfo` and never guesses
    /// it. Never logged.
    ChatIsTranslatable {
        chat_id: i64,
        is_translatable: bool,
    },
    /// A correlated `fztr`-prefixed `translateMessageText` reply. The request
    /// payload (chat id, message id, target language, sequence) is decoded from
    /// the `@extra` itself, so no session state is needed to route it; `result`
    /// is `Ok` with the translated `formattedText`, or `Err` with the TDLib
    /// error message. `lang` is never logged. `seq` correlates the reply to the
    /// specific in-flight request; a stale reply (message edited/deleted while
    /// the request was in flight) carries a seq no longer in the pending map,
    /// so it is dropped instead of re-inserting a cache entry for the old text.
    MessageTranslated {
        chat_id: i64,
        message_id: i64,
        lang: String,
        seq: u64,
        result: Result<crate::telegram::rich_text::FormattedText, String>,
    },
    /// A correlated `fztx`-prefixed select-text `translateText` reply. The request
    /// carries the substring (or whole text) in its payload; only the request `seq`
    /// travels in the `@extra`, so the event carries the plain text `result` (entities
    /// are ignored) or the TDLib error message. `seq` correlates the reply to the exact
    /// in-flight request; a stale reply (a newer request superseded it, or the popup
    /// was closed) is dropped.
    TextTranslated {
        seq: u64,
        result: Result<String, String>,
    },
    /// A correlated `fztd`-prefixed composer-draft `translateText` reply. The request
    /// carries the draft in its payload; only the request `seq` travels in the `@extra`,
    /// so the event carries the plain text `result` (entities are ignored) or the TDLib
    /// error message. `seq` correlates the reply to the exact in-flight request; a stale
    /// or mismatched reply is dropped by the session.
    DraftTranslated {
        seq: u64,
        result: Result<String, String>,
    },
    /// A correlated `fzsr`-prefixed `recognizeSpeech` `error` reply. The request
    /// `(chat_id, message_id, seq)` is decoded from the `@extra`; the session accepts it
    /// only when `seq` matches the in-flight request and marks the message as locally
    /// failed (a bounded set). The `ok` reply is a benign no-op (the recognition result
    /// arrives through `updateMessageContent`), so it is carried as an `Empty` reply and
    /// never routed here.
    SpeechRequestFailed {
        chat_id: i64,
        message_id: i64,
        seq: u64,
    },
}
impl TgEvent {
    /// Build an [`TgEvent::Auth`] event from a typed state, reconstructing a minimal
    /// authorization-state payload. Lossy: detailed sub-fields (code timeout, QR link,
    /// recovery pattern) are not retained, so prefer constructing with the real raw
    /// object when it is available.
    pub fn auth(state: AuthState) -> Self {
        let type_name = state.type_name();
        Self::Auth(state, serde_json::json!({ "@type": type_name }))
    }
}

/// The type of a TDLib notification group. TDLib only ever reports these four;
/// anything unknown is [`NotificationGroupKind::Other`] and produces no toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationGroupKind {
    /// Ordinary unread messages (`notificationGroupTypeMessages`).
    Messages,
    /// Unread mentions/replies/pinned (`notificationGroupTypeMentions`).
    Mentions,
    /// A new secret chat (`notificationGroupTypeSecretChat`).
    SecretChat,
    /// A new call (`notificationGroupTypeCalls`).
    Calls,
    /// An unrecognized group type; fail closed to no toast.
    Other,
}

/// The body of a [`NotificationItem`]: the specific notification type TDLib
/// attached to it.
#[derive(Debug, Clone, PartialEq)]
pub enum NotificationBody {
    /// A real message delivered in the group (`notificationTypeNewMessage`).
    NewMessage {
        message: Box<Message>,
        show_preview: bool,
    },
    /// A push-notification-derived message (`notificationTypeNewPushMessage`).
    NewPushMessage {
        message_id: i64,
        sender_name: String,
        is_outgoing: bool,
        text: Option<String>,
    },
    /// Any other notification type (new secret chat, new call, unknown); yields
    /// no toast.
    Other,
}

/// One notification in a notification group. Purposely small; carries only what
/// the notification lane needs.
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationItem {
    pub id: i32,
    pub date: i64,
    pub is_silent: bool,
    pub body: NotificationBody,
}

/// A `Debug` impl for [`TgEvent`]. Auth/proxy/secret-chat payloads carry the raw TDLib
/// object or JSON reply, which can include a QR link, an auth code/password, or proxy
/// credentials; those are printed as `<redacted>` so a secret never leaks into a log.
impl fmt::Debug for TgEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TgEvent::Auth(state, _) => f.debug_tuple("Auth").field(state).field(&REDACTED).finish(),
            TgEvent::AuthReply(_) => f.write_str("AuthReply(<redacted>)"),
            TgEvent::ProxyReply(_) => f.write_str("ProxyReply(<redacted>)"),
            TgEvent::ActiveSessionsReply(_) => f.write_str("ActiveSessionsReply(<redacted>)"),
            TgEvent::SecretChat(_) => f.write_str("SecretChat(<redacted>)"),
            TgEvent::SecretChatReply(_) => f.write_str("SecretChatReply(<redacted>)"),
            TgEvent::GlobalSearch(s) => f.debug_tuple("GlobalSearch").field(s).finish(),
            TgEvent::SharedMedia(s) => f.debug_tuple("SharedMedia").field(s).finish(),
            TgEvent::FolderEdit(s) => f.debug_tuple("FolderEdit").field(s).finish(),
            TgEvent::UtcTimeOffset(s) => f.debug_tuple("UtcTimeOffset").field(s).finish(),
            TgEvent::Connection(s) => f.debug_tuple("Connection").field(s).finish(),
            TgEvent::Chat(c) => f.debug_tuple("Chat").field(c).finish(),
            TgEvent::ChatIds(ids) => f.debug_tuple("ChatIds").field(ids).finish(),
            TgEvent::LoadChatsOk { extra } => {
                f.debug_struct("LoadChatsOk").field("extra", extra).finish()
            }
            TgEvent::LoadChatsError { extra, code } => f
                .debug_struct("LoadChatsError")
                .field("extra", extra)
                .field("code", code)
                .finish(),
            TgEvent::ChatFolders(folders) => f.debug_tuple("ChatFolders").field(folders).finish(),
            TgEvent::User { user_id, info } => f
                .debug_struct("User")
                .field("user_id", user_id)
                .field("info", info)
                .finish(),
            TgEvent::Me {
                account,
                extra,
                info,
            } => f
                .debug_struct("Me")
                .field("account", account)
                .field("extra", extra)
                .field("info", info)
                .finish(),
            TgEvent::NewMessage(m) => f.debug_tuple("NewMessage").field(m).finish(),
            TgEvent::OutgoingMessage(m) => f.debug_tuple("OutgoingMessage").field(m).finish(),
            TgEvent::MessageSucceeded {
                message,
                old_message_id,
            } => f
                .debug_struct("MessageSucceeded")
                .field("message", message)
                .field("old_message_id", old_message_id)
                .finish(),
            TgEvent::ScheduledMessageSucceeded {
                chat_id,
                old_message_id,
            } => f
                .debug_struct("ScheduledMessageSucceeded")
                .field("chat_id", chat_id)
                .field("old_message_id", old_message_id)
                .finish(),
            TgEvent::MessageFailed {
                chat_id,
                old_message_id,
                error,
            } => f
                .debug_struct("MessageFailed")
                .field("chat_id", chat_id)
                .field("old_message_id", old_message_id)
                .field("error", error)
                .finish(),
            TgEvent::ContentUpdated {
                chat_id,
                message_id,
                text,
                content_kind,
                plain_text,
                media,
                poll,
                custom_emoji,
                entities,
                speech,
            } => f
                .debug_struct("ContentUpdated")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("text", text)
                .field("content_kind", content_kind)
                .field("plain_text", plain_text)
                .field("media", media)
                .field("poll", poll)
                .field("custom_emoji", custom_emoji)
                .field("entities", entities)
                .field("speech", speech)
                .finish(),
            TgEvent::DeleteMessages {
                chat_id,
                message_ids,
            } => f
                .debug_struct("DeleteMessages")
                .field("chat_id", chat_id)
                .field("message_ids", message_ids)
                .finish(),
            TgEvent::ChatReadInbox {
                chat_id,
                last_read_inbox_message_id,
                unread_count,
            } => f
                .debug_struct("ChatReadInbox")
                .field("chat_id", chat_id)
                .field("last_read_inbox_message_id", last_read_inbox_message_id)
                .field("unread_count", unread_count)
                .finish(),
            TgEvent::SupergroupFullInfo {
                supergroup_id,
                slow_mode_delay,
            } => f
                .debug_struct("SupergroupFullInfo")
                .field("supergroup_id", supergroup_id)
                .field("slow_mode_delay", slow_mode_delay)
                .finish(),
            TgEvent::Supergroup {
                supergroup_id,
                is_public,
            } => f
                .debug_struct("Supergroup")
                .field("supergroup_id", supergroup_id)
                .field("is_public", is_public)
                .finish(),
            TgEvent::Reply { extra, result } => f
                .debug_struct("Reply")
                .field("extra", extra)
                .field("result", result)
                .finish(),
            TgEvent::ChatExportPage { .. } => f.write_str("ChatExportPage(<redacted>)"),
            TgEvent::FileReply { extra, file } => f
                .debug_struct("FileReply")
                .field("extra", extra)
                .field("file", file)
                .finish(),
            #[cfg(test)]
            TgEvent::FileUpdate(file) => f.debug_tuple("FileUpdate").field(file).finish(),
            TgEvent::Filing(s) => f.debug_tuple("Filing").field(s).finish(),
            TgEvent::Resend(s) => f.debug_tuple("Resend").field(s).finish(),
            TgEvent::Favorites(s) => f.debug_tuple("Favorites").field(s).finish(),
            TgEvent::InstalledPacks(s) => f.debug_tuple("InstalledPacks").field(s).finish(),
            TgEvent::FavoritesWrite(s) => f.debug_tuple("FavoritesWrite").field(s).finish(),
            TgEvent::PacksWrite(s) => f.debug_tuple("PacksWrite").field(s).finish(),
            TgEvent::PackTransfer(s) => f.debug_tuple("PackTransfer").field(s).finish(),
            TgEvent::Search(r) => f.debug_tuple("Search").field(r).finish(),
            TgEvent::Actions(s) => f.debug_tuple("Actions").field(s).finish(),
            TgEvent::Transfer(s) => f.debug_tuple("Transfer").field(s).finish(),
            TgEvent::Pins(s) => f.debug_tuple("Pins").field(s).finish(),
            TgEvent::DrawerSource(s) => f.debug_tuple("DrawerSource").field(s).finish(),
            TgEvent::PinnedChanged {
                chat_id,
                message_id,
                is_pinned,
            } => f
                .debug_struct("PinnedChanged")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("is_pinned", is_pinned)
                .finish(),
            TgEvent::Reactions(s) => f.debug_tuple("Reactions").field(s).finish(),
            TgEvent::Polls(s) => f.debug_tuple("Polls").field(s).finish(),
            TgEvent::CustomEmoji(s) => f.debug_tuple("CustomEmoji").field(s).finish(),
            TgEvent::Forward(s) => f.debug_tuple("Forward").field(s).finish(),
            TgEvent::ContactProfile(s) => f.debug_tuple("ContactProfile").field(s).finish(),
            TgEvent::ProfileEdit(s) => f.debug_tuple("ProfileEdit").field(s).finish(),
            TgEvent::ScheduledQueue(s) => f.debug_tuple("ScheduledQueue").field(s).finish(),
            TgEvent::ChatDiscovery(r) => f.debug_tuple("ChatDiscovery").field(r).finish(),
            TgEvent::Archive(s) => f.debug_tuple("Archive").field(s).finish(),
            TgEvent::ArchiveUpdate(s) => f.debug_tuple("ArchiveUpdate").field(s).finish(),
            TgEvent::ChatFlags(s) => f.debug_tuple("ChatFlags").field(s).finish(),
            TgEvent::Membership(s) => f.debug_tuple("Membership").field(s).finish(),
            TgEvent::SavedMessagesReply { extra, chat } => f
                .debug_struct("SavedMessagesReply")
                .field("extra", extra)
                .field("chat", chat)
                .finish(),
            TgEvent::SavedChatReply { extra, chat } => f
                .debug_struct("SavedChatReply")
                .field("extra", extra)
                .field("chat", chat)
                .finish(),
            TgEvent::ChatMute(s) => f.debug_tuple("ChatMute").field(s).finish(),
            TgEvent::Sponsored(s) => f.debug_tuple("Sponsored").field(s).finish(),
            TgEvent::ForumTopics(s) => f.debug_tuple("ForumTopics").field(s).finish(),
            TgEvent::ForumTopicUpdate {
                chat_id,
                forum_topic_id,
                unread_count,
                unread_mention_count,
                unread_reaction_count,
            } => f
                .debug_struct("ForumTopicUpdate")
                .field("chat_id", chat_id)
                .field("forum_topic_id", forum_topic_id)
                .field("unread_count", unread_count)
                .field("unread_mention_count", unread_mention_count)
                .field("unread_reaction_count", unread_reaction_count)
                .finish(),
            TgEvent::ForumAdmin(s) => f.debug_tuple("ForumAdmin").field(s).finish(),
            TgEvent::InlineBots(s) => f.debug_tuple("InlineBots").field(s).finish(),
            TgEvent::Invites(s) => f.debug_tuple("Invites").field(s).finish(),
            TgEvent::InviteLinkAdmin(s) => f.debug_tuple("InviteLinkAdmin").field(s).finish(),
            TgEvent::ReactionsUpdated {
                chat_id,
                message_id,
                reactions,
                views,
                forwards,
                reply_count,
            } => f
                .debug_struct("ReactionsUpdated")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("reactions", reactions)
                .field("views", views)
                .field("forwards", forwards)
                .field("reply_count", reply_count)
                .finish(),
            TgEvent::MessageUnreadReactions {
                chat_id,
                message_id,
                has_unread_reactions,
                unread_reaction_count,
            } => f
                .debug_struct("MessageUnreadReactions")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("has_unread_reactions", has_unread_reactions)
                .field("unread_reaction_count", unread_reaction_count)
                .finish(),
            TgEvent::PollUpdated(p) => f.debug_tuple("PollUpdated").field(p).finish(),
            TgEvent::ChatReplyMarkup {
                chat_id,
                reply_markup_message,
            } => f
                .debug_struct("ChatReplyMarkup")
                .field("chat_id", chat_id)
                .field("reply_markup_message", reply_markup_message)
                .finish(),
            TgEvent::MessageMarkup {
                message,
                reply_markup,
            } => f
                .debug_struct("MessageMarkup")
                .field("message", message)
                .field("reply_markup", reply_markup)
                .finish(),
            TgEvent::EditedMessageMarkup {
                chat_id,
                message_id,
                reply_markup,
                edit_date,
            } => f
                .debug_struct("EditedMessageMarkup")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("reply_markup", reply_markup)
                .field("edit_date", edit_date)
                .finish(),
            TgEvent::BotKeyboardReply(s) => f.debug_tuple("BotKeyboardReply").field(s).finish(),
            TgEvent::Members(s) => f.debug_tuple("Members").field(s).finish(),
            TgEvent::NetworkStats(_) => f.write_str("NetworkStats(<redacted>)"),
            TgEvent::Moderation(_) => f.write_str("Moderation(<redacted>)"),
            TgEvent::JoinRequests(_) => f.write_str("JoinRequests(<redacted>)"),
            TgEvent::BulkMembers(_) => f.write_str("BulkMembers(<redacted>)"),
            TgEvent::MiniApps(s) => f.debug_tuple("MiniApps").field(s).finish(),
            TgEvent::BotMenu(s) => f.debug_tuple("BotMenu").field(s).finish(),
            TgEvent::Bridge(s) => f.debug_tuple("Bridge").field(s).finish(),
            TgEvent::ComposeMedia(s) => f.debug_tuple("ComposeMedia").field(s).finish(),
            TgEvent::Transfers(s) => f.debug_tuple("Transfers").field(s).finish(),
            TgEvent::Downloads(s) => f.debug_tuple("Downloads").field(s).finish(),
            TgEvent::YouTube(s) => f.debug_tuple("YouTube").field(s).finish(),
            TgEvent::RawUpdate(s) => f.debug_tuple("RawUpdate").field(s).finish(),
            TgEvent::Story(s) => f.debug_tuple("Story").field(s).finish(),
            TgEvent::StoryDeleted { chat_id, story_id } => f
                .debug_struct("StoryDeleted")
                .field("chat_id", chat_id)
                .field("story_id", story_id)
                .finish(),
            TgEvent::ActiveStories(p) => f.debug_tuple("ActiveStories").field(p).finish(),
            TgEvent::StoryListChatCount {
                chat_count,
                is_main_list,
            } => f
                .debug_struct("StoryListChatCount")
                .field("chat_count", chat_count)
                .field("is_main_list", is_main_list)
                .finish(),
            TgEvent::Stories(_) => f.write_str("Stories(<redacted>)"),
            TgEvent::StoryPostSucceeded(s) => f.debug_tuple("StoryPostSucceeded").field(s).finish(),
            TgEvent::StoryPostFailed => f.write_str("StoryPostFailed(<redacted>)"),
            TgEvent::Call(info) => f.debug_tuple("Call").field(info).finish(),
            TgEvent::CallSignaling(s) => f.debug_tuple("CallSignaling").field(s).finish(),
            TgEvent::GroupCall(info) => f.debug_tuple("GroupCall").field(info).finish(),
            TgEvent::GroupCallParticipant(p) => {
                f.debug_tuple("GroupCallParticipant").field(p).finish()
            }
            TgEvent::NotificationGroup { group_id, .. } => {
                f.debug_tuple("NotificationGroup").field(group_id).finish()
            }
            TgEvent::ActiveNotifications { groups } => {
                f.debug_tuple("ActiveNotifications").field(groups).finish()
            }
            TgEvent::ScopeNotificationSettings { scope, settings } => f
                .debug_struct("ScopeNotificationSettings")
                .field("scope", scope)
                .field("settings", settings)
                .finish(),
            TgEvent::ScopeReply(_) => f.write_str("ScopeReply(<redacted>)"),
            TgEvent::ExceptionsReply(_) => f.write_str("ExceptionsReply(<redacted>)"),
            TgEvent::ChatIsTranslatable {
                chat_id,
                is_translatable,
            } => f
                .debug_struct("ChatIsTranslatable")
                .field("chat_id", chat_id)
                .field("is_translatable", is_translatable)
                .finish(),
            TgEvent::MessageTranslated {
                chat_id,
                message_id,
                lang,
                seq,
                result,
            } => {
                let outcome = match result {
                    Ok(_) => "ok",
                    Err(_) => "error",
                };
                f.debug_struct("MessageTranslated")
                    .field("chat_id", chat_id)
                    .field("message_id", message_id)
                    .field("lang", lang)
                    .field("seq", seq)
                    .field("result", &outcome)
                    .finish()
            }
            TgEvent::TextTranslated { seq, result } => {
                let outcome = match result {
                    Ok(_) => "ok",
                    Err(_) => "error",
                };
                f.debug_struct("TextTranslated")
                    .field("seq", seq)
                    .field("result", &outcome)
                    .finish()
            }
            TgEvent::DraftTranslated { seq, result } => {
                let outcome = match result {
                    Ok(_) => "ok",
                    Err(_) => "error",
                };
                f.debug_struct("DraftTranslated")
                    .field("seq", seq)
                    .field("result", &outcome)
                    .finish()
            }
            TgEvent::SpeechRequestFailed {
                chat_id,
                message_id,
                seq,
            } => f
                .debug_struct("SpeechRequestFailed")
                .field("chat_id", chat_id)
                .field("message_id", message_id)
                .field("seq", seq)
                .finish(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn event_debug_redacts_auth_proxy_and_secret_payloads() {
        let sentinel = "SECRET-link-or-code";
        let raw_state = serde_json::json!({
            "@type": "authorizationStateWaitCode",
            "code": sentinel,
            "qr_link": sentinel,
        });
        let debug = format!("{:?}", TgEvent::Auth(AuthState::WaitCode, raw_state));
        assert!(
            debug.contains("<redacted>"),
            "auth value must redact: {debug}"
        );
        assert!(!debug.contains(sentinel), "auth value leaked: {debug}");
        let pairs = [
            format!("{:?}", TgEvent::AuthReply(sentinel.to_string())),
            format!("{:?}", TgEvent::ProxyReply(sentinel.to_string())),
            format!("{:?}", TgEvent::ActiveSessionsReply(sentinel.to_string())),
            format!(
                "{:?}",
                TgEvent::SecretChat(serde_json::json!({ "secret": sentinel }))
            ),
            format!("{:?}", TgEvent::SecretChatReply(sentinel.to_string())),
        ];
        for debug in pairs {
            assert!(debug.contains("<redacted>"), "must redact: {debug}");
            assert!(!debug.contains(sentinel), "payload leaked: {debug}");
        }
        // A *safe* variant (a normal chat update) keeps showing its payload detail.
        let safe = format!("{:?}", TgEvent::ChatIds(vec![1, 2]));
        assert!(safe.contains("ChatIds"), "{safe}");
        assert!(!safe.contains("<redacted>"), "{safe}");
    }
    #[test]
    fn auth_state_debug_redacts_free_text_payloads() {
        assert_eq!(
            format!("{:?}", AuthState::Failed("secret error".to_string())),
            "Failed(<redacted>)"
        );
        assert_eq!(
            format!("{:?}", AuthState::Other("secret type".to_string())),
            "Other(<redacted>)"
        );
        assert_eq!(format!("{:?}", AuthState::Ready), "Ready");
    }
    #[test]
    fn call_debug_redacts_keys_config_and_servers() {
        let ready = CallReady {
            protocol: CallProtocol {
                udp_p2p: true,
                udp_reflector: true,
                min_layer: 65,
                max_layer: 92,
                library_versions: vec!["8.0.0".to_string()],
            },
            servers: vec![CallServerInfo {
                id: 7,
                ipv4: "10.0.0.7".to_string(),
                ipv6: "::1".to_string(),
                port: 3478,
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                turn: true,
                stun: false,
                tcp: false,
                peer_tag: vec![1, 2, 3],
            }],
            config: r#"{"secret":"cx"}"#.to_string(),
            encryption_key: vec![9, 8, 7, 6],
            emojis: vec!["\u{1F600}".to_string(), "\u{1F604}".to_string()],
            allow_p2p: true,
            custom_parameters: r#"{"k":"v"}"#.to_string(),
        };
        let info = CallInfo {
            id: 5,
            unique_id: 55,
            user_id: 77,
            is_outgoing: true,
            is_video: false,
            state: CallState::Ready(ready),
        };
        let debug = format!("{:?}", TgEvent::Call(Box::new(info)));
        assert!(
            debug.contains("<redacted>"),
            "call ready must redact config/custom params: {debug}"
        );
        // Keys and config never leak bytes/text.
        assert!(!debug.contains("secret"), "config leaked: {debug}");
        assert!(!debug.contains("10.0.0.7"), "server leaked: {debug}");
        assert!(
            !debug.contains("\"pass\""),
            "server password leaked: {debug}"
        );
        // The emoji fingerprint and protocol layer are still visible.
        assert!(debug.contains("allow_p2p"), "{debug}");
    }
}
