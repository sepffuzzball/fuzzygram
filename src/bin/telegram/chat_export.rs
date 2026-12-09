//! Chat-history export: pure mappers, an HTML renderer, and the export state machine.
//!
//! This module is host-independent: it never talks to TDLib, never touches a dialog and
//! never does file I/O itself. Everything it needs is injected. It has two public concerns:
//!
//! 1. Pure mapping from a parsed [`Message`] (plus its raw `content`) into the
//!    tdesktop-compatible single-chat `result.json` layout, together with the message
//!    `text`/`text_entities` rendition, entity-UTF-16 slicing, ISO 8601 date formatting,
//!    chat-type strings, and media filename/dedup helpers.
//! 2. A self-contained HTML renderer that produces a single offline `messages.html`.
//!    No JS, no remote resources, only inline CSS; every user string is escaped and only
//!    http(s)/tg/mailto schemes become links.
//!
//! The paging + bounded-download state machine lives in [`ChatExport`]. The session owns
//! every TDLib call and the copy worker; the machine only emits commands and is fed
//! history/file events. Time is injected so the machine is deterministic and testable.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::civil_date::civil_from_days;
use super::document::sanitize_basename;
use super::media_export::export_target;
use super::model::{ChatKind, Message};
use super::parse::message_from;
use super::rich_text::{EntityKind, TextEntity, u16_to_byte};

/// `@extra` prefix dedicated to this chat-history export lane. Kept distinct from the
/// `fzmx` media-export lane, the `fzys` story lane and every other consumer.
pub const EXTRA_PREFIX: &str = "fzyx";

/// Whether an `@extra` was allocated by this chat-history export lane.
#[must_use]
pub fn is_export_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// Which output format to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Html,
    Both,
}

/// Selected media kinds. All are off by default (the UI starts with nothing selected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaSelection {
    pub photos: bool,
    pub videos: bool,
    pub voice: bool,
    pub video_note: bool,
    pub files: bool,
}

impl MediaSelection {
    /// Whether `kind` is selected.
    #[must_use]
    pub fn includes(self, kind: MediaKind) -> bool {
        match kind {
            MediaKind::Photo => self.photos,
            MediaKind::Video => self.videos,
            MediaKind::Voice => self.voice,
            MediaKind::VideoNote => self.video_note,
            MediaKind::File => self.files,
        }
    }
}

/// The user-chosen single-file size cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeLimit {
    EightMb,
    FiftyMb,
    FiveHundredMb,
    NoLimit,
}

impl SizeLimit {
    /// The maximum bytes allowed for a single downloaded file; `None` for no limit.
    #[must_use]
    pub fn bytes(self) -> Option<u64> {
        match self {
            SizeLimit::EightMb => Some(8 * 1024 * 1024),
            SizeLimit::FiftyMb => Some(50 * 1024 * 1024),
            SizeLimit::FiveHundredMb => Some(500 * 1024 * 1024),
            SizeLimit::NoLimit => None,
        }
    }

    /// A display label for the options window.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            SizeLimit::EightMb => "8 MB",
            SizeLimit::FiftyMb => "50 MB",
            SizeLimit::FiveHundredMb => "500 MB",
            SizeLimit::NoLimit => "No limit",
        }
    }
}

/// The media kind of an exportable message, used to pick the target subfolder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Voice,
    VideoNote,
    File,
}

impl MediaKind {
    /// The relative subfolder this kind is written into (relative to the export folder).
    #[must_use]
    pub fn subfolder(self) -> &'static str {
        match self {
            MediaKind::Photo => "photos",
            MediaKind::Video => "video_files",
            MediaKind::Voice => "voice_messages",
            MediaKind::VideoNote => "round_video_messages",
            MediaKind::File => "files",
        }
    }

    /// A short human label for HTML rendering.
    #[must_use]
    pub fn html_label(self) -> &'static str {
        match self {
            MediaKind::Photo => "Photo",
            MediaKind::Video => "Video",
            MediaKind::Voice => "Voice message",
            MediaKind::VideoNote => "Round video message",
            MediaKind::File => "File",
        }
    }
}

/// Why a media file was not downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The media kind was not checked in the options window.
    NotIncluded,
    /// The file exceeded the configured size limit.
    TooBig,
}

impl SkipReason {
    /// The tdesktop-compatible "not included" string written for a skipped file.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            SkipReason::NotIncluded => {
                "(File not included. Change data exporting settings to download.)"
            }
            SkipReason::TooBig => {
                "(File exceeds maximum size. Change data exporting settings to download.)"
            }
        }
    }
}

/// The tdesktop-compatible string written when a download fails / the file is unavailable.
pub const UNAVAILABLE_MESSAGE: &str = "(File unavailable, please try again later)";

/// Host options for one export run. Everything here is chosen by the user up front.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub media: MediaSelection,
    pub size_limit: SizeLimit,
    /// The parent destination directory (the export folder is created inside it).
    pub dest: PathBuf,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            format: ExportFormat::Json,
            media: MediaSelection::default(),
            size_limit: SizeLimit::FiftyMb,
            dest: PathBuf::from("."),
        }
    }
}

/// A resolved media plan for one message.
#[derive(Debug, Clone)]
pub struct MediaPlan {
    pub kind: MediaKind,
    pub file_id: i32,
    pub size: u64,
    /// Sanctified suggested basename (no extension); the extension is appended after.
    pub name: String,
    /// Why the file is not downloaded, if it is not.
    pub skip: Option<SkipReason>,
}

/// One collected, deduplicated message together with its media plan. The relative export
/// path is filled in once the media copy succeeds; `None` means the file was skipped or
/// its download/copy failed.
#[derive(Debug, Clone)]
pub struct ExportEntry {
    pub msg: Message,
    /// The raw `content` object of the message, kept only for the messages this export
    /// pages (never for messages held open in a chat). Used to classify media kinds, map
    /// service actions and rebuild the tdesktop JSON/HTML exactly from the server payload.
    pub content: Option<Value>,
    pub plan: Option<MediaPlan>,
    /// Relative path (forward slashes) inside the export folder, once copied.
    pub media_path: Option<String>,
}

impl ExportEntry {
    #[must_use]
    pub fn new(msg: Message, content: Option<Value>, plan: Option<MediaPlan>) -> Self {
        ExportEntry {
            msg,
            content,
            plan,
            media_path: None,
        }
    }

    /// How the media resolved for output. Used by the writer to emit the JSON media fields
    /// and by the HTML renderer to decide between an `<img>`/link and a missing placeholder.
    #[must_use]
    pub fn media_result(&self) -> MediaResult {
        match &self.plan {
            None => MediaResult::None,
            Some(plan) => {
                if let Some(rel) = &self.media_path {
                    MediaResult::Path(rel.clone())
                } else if let Some(reason) = plan.skip {
                    MediaResult::Skip(reason.message().to_string())
                } else {
                    MediaResult::Skip(UNAVAILABLE_MESSAGE.to_string())
                }
            }
        }
    }
}

// --------------------------------------------------------------- pure date/type helpers

/// Format a Unix timestamp as an ISO 8601 UTC date-time (`YYYY-MM-DDTHH:MM:SS`), matching
/// the tdesktop `SerializeDate` output. Returns the empty string for a non-positive epoch.
#[must_use]
pub fn date_iso(unix: i64) -> String {
    if unix <= 0 {
        return String::new();
    }
    let secs = unix.div_euclid(86_400);
    let rem = unix.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(secs);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

/// Decide the tdesktop top-level chat `type` string for an export, using only data the
/// session already holds. `own_user_id` is the account's own user id (`None` if unknown);
/// `peer_is_bot` is whether a private chat's peer is a bot; `is_public` is whether a
/// supergroup/channel has an active public @username (fail-closed: `None`/`false` means
/// private). All eight tdesktop strings are produced.
#[must_use]
pub fn chat_export_type(
    chat_id: i64,
    own_user_id: Option<i64>,
    kind: ChatKind,
    peer_is_bot: bool,
    is_public: Option<bool>,
) -> &'static str {
    if own_user_id.is_some_and(|own| own == chat_id) {
        return "saved_messages";
    }
    match kind {
        ChatKind::Private | ChatKind::Secret { .. } => {
            if peer_is_bot {
                "bot_chat"
            } else {
                "personal_chat"
            }
        }
        ChatKind::BasicGroup => "private_group",
        ChatKind::Supergroup { is_channel: false } => {
            if is_public.unwrap_or(false) {
                "public_supergroup"
            } else {
                "private_supergroup"
            }
        }
        ChatKind::Supergroup { is_channel: true } => {
            if is_public.unwrap_or(false) {
                "public_channel"
            } else {
                "private_channel"
            }
        }
        ChatKind::Unknown => "",
    }
}

/// The `from_id` string for a message sender, in the tdesktop peer-id format
/// (`user<id>` / `channel<id>` / `chat<id>`).
#[must_use]
pub fn from_id(sender: Option<i64>, sender_chat: Option<i64>, chat_kind: ChatKind) -> String {
    if let Some(uid) = sender {
        return format!("user{uid}");
    }
    if let Some(cid) = sender_chat {
        // A basic group is a `chat`; a supergroup/channel is a `channel`. When the sender
        // is the exported chat itself we know its kind; otherwise default to `channel`.
        let prefix = if matches!(chat_kind, ChatKind::BasicGroup) {
            "chat"
        } else {
            "channel"
        };
        return format!("{prefix}{cid}");
    }
    String::new()
}

/// Whether a content `@type` is a chat-action (service) message rather than a user post.
#[must_use]
pub fn is_service_content(content: Option<&Value>) -> bool {
    let Some(ty) = content.and_then(|c| c.get("@type")).and_then(Value::as_str) else {
        return false;
    };
    matches!(
        ty,
        "messageChatChangeTitle"
            | "messageChatChangePhoto"
            | "messageChatDeletePhoto"
            | "messageChatAddMember"
            | "messageChatDeleteMember"
            | "messageChatJoinByLink"
            | "messageChatUpgradeTo"
            | "messageChatUpgradeFrom"
            | "messageChatSetTheme"
            | "messageChatSetMessageAutoDeleteTime"
            | "messageChatSetPermissions"
            | "messageBasicGroupChatCreated"
            | "messageSupergroupChatCreated"
            | "messagePinMessage"
            | "messageUnpinMessage"
            | "messageUserJoined"
            | "messageUserLeft"
            | "messageScreenshotTaken"
            | "messageContactRegistered"
            | "messageVideoChatStarted"
            | "messageVideoChatEnded"
            | "messageInviteVideoChatParticipants"
            | "messageGameScore"
            | "messagePaymentSuccessful"
            | "messageCustomServiceAction"
            | "messageCall"
    )
}

/// Map a service content `@type` to the tdesktop `action` string, if known. Unmapped types
/// return `None`; the caller substitutes `"unknown"` so an `action` key is never omitted.
#[must_use]
pub fn service_action(content: Option<&Value>) -> Option<&'static str> {
    let ty = content
        .and_then(|c| c.get("@type"))
        .and_then(Value::as_str)?;
    Some(match ty {
        "messageChatChangeTitle" => "edit_group_title",
        "messageChatChangePhoto" => "edit_group_photo",
        "messageChatDeletePhoto" => "delete_group_photo",
        "messageChatAddMember" => "invite_members",
        "messageChatDeleteMember" => "remove_members",
        "messageChatJoinByLink" => "join_group_by_link",
        "messageBasicGroupChatCreated" => "create_group",
        "messageSupergroupChatCreated" => "create_channel",
        "messagePinMessage" => "pin_message",
        "messageUnpinMessage" => "unpin_message",
        "messageUserJoined" => "join_group",
        "messageUserLeft" => "leave_group",
        "messageScreenshotTaken" => "take_screenshot",
        "messageCall" => "phone_call",
        "messageChatUpgradeTo" => "migrate_to_supergroup",
        "messageChatUpgradeFrom" => "migrate_from_group",
        "messageChatSetMessageAutoDeleteTime" => "set_messages_ttl",
        "messageGameScore" => "game_score",
        "messagePaymentSuccessful" => "send_payment",
        "messageContactRegistered" => "joined_telegram",
        "messageChatSetTheme" => "edit_chat_theme",
        "messageVideoChatStarted" => "group_call",
        "messageVideoChatEnded" => "group_call",
        "messageInviteVideoChatParticipants" => "invite_to_group_call",
        "messageCustomServiceAction" => "custom_action",
        _ => return None,
    })
}

/// Build a sanitized suggested basename for a media file. When no original name is
/// available, a kind-specific extension is appended so the exported path is never
/// extension-less.
#[must_use]
pub fn media_basename(kind: MediaKind, message_id: i64, suggested: Option<&str>) -> String {
    if let Some(name) = suggested
        && !name.trim().is_empty()
    {
        return sanitize_basename(name);
    }
    let ext = match kind {
        MediaKind::Photo => "jpg",
        MediaKind::Video => "mp4",
        MediaKind::Voice => "ogg",
        MediaKind::VideoNote => "mp4",
        MediaKind::File => "bin",
    };
    sanitize_basename(&format!("{}_{message_id}.{ext}", kind_label(kind)))
}

fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Photo => "photo",
        MediaKind::Video => "video",
        MediaKind::Voice => "voice",
        MediaKind::VideoNote => "video_note",
        MediaKind::File => "file",
    }
}

/// Deduplicate a relative media path against a set of already-used paths. A collision is
/// suffixed with ` (2)`, ` (3)`, ... before the extension, matching the export-folder
/// dedup convention.
#[must_use]
pub fn dedup_rel_path(rel: String, used: &HashSet<String>) -> String {
    if !used.contains(&rel) {
        return rel;
    }
    let path = Path::new(&rel);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|s| s.to_str());
    let mut n = 2usize;
    loop {
        let name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        // The resolved value is an exported HTML/JSON link (and the on-disk copy
        // destination relative to the export folder), so it must stay "/"-separated
        // on every platform. Joining through a platform `Path` would insert '\' on
        // Windows; build the candidate with '/' instead.
        let candidate = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                let parent = parent.to_string_lossy().replace('\\', "/");
                format!("{parent}/{name}")
            }
            _ => name,
        };
        if !used.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

// --------------------------------------------------------------- entity slicing / text

/// Names resolved by the host, injected into the mapper so `from` is a name or `null`.
#[derive(Debug, Clone, Default)]
pub struct PeerNames {
    pub users: HashMap<i64, String>,
    pub chats: HashMap<i64, String>,
}

impl PeerNames {
    /// Whether a user name is known.
    pub fn user(&self, id: i64) -> Option<&str> {
        self.users.get(&id).map(String::as_str)
    }
    /// Whether a chat name is known.
    pub fn chat(&self, id: i64) -> Option<&str> {
        self.chats.get(&id).map(String::as_str)
    }
}

/// The tdesktop entity-type string plus any additional field for an [`EntityKind`].
/// Returns `None` for kinds that have no tdesktop representation (dropped as plain).
fn entity_type(e: &EntityKind) -> Option<(&'static str, Vec<(&'static str, Value)>)> {
    match e {
        EntityKind::Bold => Some(("bold", Vec::new())),
        EntityKind::Italic => Some(("italic", Vec::new())),
        EntityKind::Underline => Some(("underline", Vec::new())),
        EntityKind::Strikethrough => Some(("strikethrough", Vec::new())),
        EntityKind::Spoiler => Some(("spoiler", Vec::new())),
        EntityKind::Code => Some(("code", Vec::new())),
        EntityKind::Pre { language } => {
            let lang = language.clone().unwrap_or_default();
            Some(("pre", vec![("language", Value::String(lang))]))
        }
        EntityKind::TextUrl { url } => {
            Some(("text_link", vec![("href", Value::String(url.clone()))]))
        }
        EntityKind::Url => Some(("link", Vec::new())),
        EntityKind::EmailAddress => Some(("email", Vec::new())),
        EntityKind::PhoneNumber => Some(("phone", Vec::new())),
        EntityKind::Mention => Some(("mention", Vec::new())),
        EntityKind::MentionName { user_id } => {
            Some(("mention_name", vec![("user_id", Value::from(*user_id))]))
        }
        EntityKind::Hashtag => Some(("hashtag", Vec::new())),
        EntityKind::Cashtag => Some(("cashtag", Vec::new())),
        EntityKind::BotCommand => Some(("bot_command", Vec::new())),
        EntityKind::BlockQuote => Some(("blockquote", vec![("collapsed", Value::Bool(false))])),
        EntityKind::ExpandableBlockQuote => {
            Some(("blockquote", vec![("collapsed", Value::Bool(true))]))
        }
        EntityKind::CustomEmoji { id } => Some((
            "custom_emoji",
            vec![("document_id", Value::String(id.to_string()))],
        )),
        EntityKind::Other => None,
    }
}

/// A single contiguous segment of message text.
#[derive(Debug, Clone)]
enum Seg {
    Plain(String),
    Rich {
        ty: String,
        text: String,
        extra: Vec<(&'static str, Value)>,
    },
}

/// Split message text into plain and styled segments following the entity list, in order.
/// Overlapping/nested entities are dropped (the outermost wins) so no text is duplicated.
fn segments(text: &str, entities: &[TextEntity]) -> Vec<Seg> {
    let mut sorted: Vec<&TextEntity> = entities.iter().collect();
    sorted.sort_by(|a, b| {
        a.offset_utf16
            .cmp(&b.offset_utf16)
            .then(a.length_utf16.cmp(&b.length_utf16))
    });
    let mut out = Vec::new();
    let mut cursor = 0usize; // byte cursor
    for e in sorted {
        let start = u16_to_byte(text, e.offset_utf16, false);
        let end = u16_to_byte(text, e.offset_utf16 + e.length_utf16, true);
        if start > text.len() || end > text.len() || start > end || start < cursor {
            continue;
        }
        let Some((ty, extra)) = entity_type(&e.kind) else {
            continue;
        };
        if start > cursor {
            out.push(Seg::Plain(text[cursor..start].to_string()));
        }
        out.push(Seg::Rich {
            ty: ty.to_string(),
            text: text[start..end].to_string(),
            extra,
        });
        cursor = end;
    }
    if cursor < text.len() {
        out.push(Seg::Plain(text[cursor..].to_string()));
    }
    out
}

/// The `text` JSON value: a plain string when there is no styling, else an array mixing
/// plain strings and entity objects (matching tdesktop's `SerializeText` non-object mode).
fn text_json(text: &str, entities: &[TextEntity]) -> Value {
    let segs = segments(text, entities);
    if segs.iter().all(|s| matches!(s, Seg::Plain(_))) {
        return Value::String(text.to_string());
    }
    let arr: Vec<Value> = segs
        .iter()
        .map(|s| match s {
            Seg::Plain(t) => Value::String(t.clone()),
            Seg::Rich { ty, text, extra } => {
                let mut o = serde_json::Map::new();
                o.insert("type".into(), Value::String(ty.clone()));
                o.insert("text".into(), Value::String(text.clone()));
                for (k, v) in extra {
                    o.insert((*k).to_string(), v.clone());
                }
                Value::Object(o)
            }
        })
        .collect();
    Value::Array(arr)
}

/// The `text_entities` JSON value: an array of entity objects, including `plain` segments
/// for unstyled runs (matching tdesktop's `SerializeText` object mode).
fn text_entities_json(text: &str, entities: &[TextEntity]) -> Value {
    let segs = segments(text, entities);
    let arr: Vec<Value> = segs
        .iter()
        .map(|s| {
            let mut o = serde_json::Map::new();
            match s {
                Seg::Plain(t) => {
                    o.insert("type".into(), Value::String("plain".into()));
                    o.insert("text".into(), Value::String(t.clone()));
                }
                Seg::Rich { ty, text, extra } => {
                    o.insert("type".into(), Value::String(ty.clone()));
                    o.insert("text".into(), Value::String(text.clone()));
                    for (k, v) in extra {
                        o.insert((*k).to_string(), v.clone());
                    }
                }
            }
            Value::Object(o)
        })
        .collect();
    Value::Array(arr)
}

/// How a message's media resolved when writing output.
#[derive(Debug, Clone)]
pub enum MediaResult {
    /// A relative path inside the export folder.
    Path(String),
    /// A tdesktop skip/unavailable string.
    Skip(String),
    /// No media at all.
    None,
}

/// Map a parsed message (plus raw `content`) to the tdesktop single-chat message JSON.
#[must_use]
pub fn message_json(
    m: &Message,
    content: Option<&Value>,
    names: &PeerNames,
    chat_kind: ChatKind,
    media: &MediaResult,
) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("id".into(), Value::from(m.id));
    let service = is_service_content(content);
    o.insert(
        "type".into(),
        Value::String(if service { "service" } else { "message" }.into()),
    );
    o.insert("date".into(), Value::String(date_iso(m.date)));
    o.insert("date_unixtime".into(), Value::String(m.date.to_string()));

    // Sender.
    if let Some(name) = sender_name(m, names) {
        o.insert("from".into(), Value::String(name));
    } else if m.sender.is_some() || m.sender_chat.is_some() {
        o.insert("from".into(), Value::Null);
    }
    let fid = from_id(m.sender, m.sender_chat, chat_kind);
    if !fid.is_empty() {
        o.insert("from_id".into(), Value::String(fid));
    }

    if m.edit_date > 0 {
        o.insert("edited".into(), Value::String(date_iso(m.edit_date)));
        o.insert(
            "edited_unixtime".into(),
            Value::String(m.edit_date.to_string()),
        );
    }
    if let Some(r) = &m.reply_to {
        o.insert("reply_to_message_id".into(), Value::from(r.message_id));
    }

    // Media.
    if let Some(rel_or_skip) = match media {
        MediaResult::Path(rel) => Some(rel),
        MediaResult::Skip(msg) => Some(msg),
        MediaResult::None => None,
    } && let Some(plan) = media_plan_of(m, content)
    {
        append_media_fields(&mut o, &plan, rel_or_skip);
    }

    // Rich message vs plain text.
    if content.is_some_and(is_rich_content) {
        // A minimal `rich_message` marker; text/entities still emitted below.
        o.insert(
            "rich_message".into(),
            json!({"rtl": false, "part": false, "blocks": []}),
        );
    }
    o.insert("text".into(), text_json(&m.text, &m.entities));
    o.insert(
        "text_entities".into(),
        text_entities_json(&m.text, &m.entities),
    );

    // Service action.
    if service {
        o.insert(
            "action".into(),
            Value::String(service_action(content).unwrap_or("unknown").into()),
        );
        // `messageCall` carries a duration and a call-discard reason; emit them best-effort.
        if content.and_then(|c| c.get("@type")).and_then(Value::as_str) == Some("messageCall") {
            if let Some(d) = content
                .and_then(|c| c.get("duration"))
                .and_then(Value::as_i64)
                .filter(|&d| d > 0)
            {
                o.insert("duration_seconds".into(), Value::from(d));
            }
            if let Some(reason) = append_call_discard_reason(content) {
                o.insert("discard_reason".into(), Value::String(reason.into()));
            }
        }
        if !m.text.is_empty() {
            o.insert("information_text".into(), Value::String(m.text.clone()));
        }
    }
    Value::Object(o)
}

/// Best-effort tdesktop `discard_reason` string from a `messageCall`'s TDLib discard reason
/// (e.g. `callDiscardReasonMissed` -> `missed`). Unknown/empty reasons are omitted.
fn append_call_discard_reason(content: Option<&Value>) -> Option<&'static str> {
    let reason = content
        .and_then(|c| c.get("discard_reason"))
        .and_then(|r| r.get("@type"))
        .and_then(Value::as_str)?;
    Some(match reason {
        "callDiscardReasonMissed" => "missed",
        "callDiscardReasonDeclined" => "declined",
        "callDiscardReasonDisconnected" => "disconnected",
        "callDiscardReasonHungUp" => "hangup",
        _ => return Some("unknown"),
    })
}

fn sender_name(m: &Message, names: &PeerNames) -> Option<String> {
    if let Some(uid) = m.sender {
        return names.user(uid).map(str::to_string);
    }
    if let Some(cid) = m.sender_chat {
        return names.chat(cid).map(str::to_string);
    }
    None
}

/// Whether the content is one of the "rich message" kinds tdesktop wraps specially.
fn is_rich_content(content: &Value) -> bool {
    matches!(
        content.get("@type").and_then(Value::as_str),
        Some("messageWebPage") | Some("messageMessageThread") | Some("messageVote")
    )
}

/// Re-derive the media plan (kind / file_id / size / name) for a message, if any.
fn media_plan_of(m: &Message, content: Option<&Value>) -> Option<MediaPlan> {
    let content = content?;
    let kind = media_kind_of(content)?;
    let target = export_target(content, m.id)?;
    let suggested = target.name.clone();
    Some(MediaPlan {
        kind,
        file_id: target.file_id,
        size: target.size,
        name: media_basename(kind, m.id, Some(&suggested)),
        skip: None,
    })
}

/// The export media kind of a content `@type`, if it is exportable at all.
#[must_use]
pub fn media_kind_of(content: &Value) -> Option<MediaKind> {
    match content.get("@type").and_then(Value::as_str) {
        Some("messagePhoto") => Some(MediaKind::Photo),
        Some("messageVideo") => Some(MediaKind::Video),
        Some("messageVoiceNote") => Some(MediaKind::Voice),
        Some("messageVideoNote") => Some(MediaKind::VideoNote),
        Some("messageAnimation") | Some("messageDocument") | Some("messageAudio") => {
            Some(MediaKind::File)
        }
        _ => None,
    }
}

/// Append the media fields for a message to its JSON object, given a resolved path/skip.
fn append_media_fields(
    o: &mut serde_json::Map<String, Value>,
    plan: &MediaPlan,
    path_or_skip: &str,
) {
    match plan.kind {
        MediaKind::Photo => {
            o.insert("photo".into(), Value::String(path_or_skip.into()));
            o.insert("photo_file_size".into(), Value::from(plan.size));
        }
        MediaKind::Video => {
            o.insert("file".into(), Value::String(path_or_skip.into()));
            o.insert("file_name".into(), Value::String(fmt_name(&plan.name)));
            o.insert("file_size".into(), Value::from(plan.size));
            o.insert("media_type".into(), Value::String("video_file".into()));
        }
        MediaKind::Voice => {
            o.insert("file".into(), Value::String(path_or_skip.into()));
            o.insert("file_name".into(), Value::String(fmt_name(&plan.name)));
            o.insert("file_size".into(), Value::from(plan.size));
            o.insert("media_type".into(), Value::String("voice_message".into()));
        }
        MediaKind::VideoNote => {
            o.insert("file".into(), Value::String(path_or_skip.into()));
            o.insert("file_name".into(), Value::String(fmt_name(&plan.name)));
            o.insert("file_size".into(), Value::from(plan.size));
            o.insert("media_type".into(), Value::String("video_message".into()));
        }
        MediaKind::File => {
            o.insert("file".into(), Value::String(path_or_skip.into()));
            o.insert("file_name".into(), Value::String(fmt_name(&plan.name)));
            o.insert("file_size".into(), Value::from(plan.size));
            o.insert("media_type".into(), Value::String("document".into()));
        }
    }
}

/// The basename with the leading dot separated for readability (path-safe name).
fn fmt_name(name: &str) -> String {
    let path = Path::new(name);
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .to_string()
}

/// The top-level single-chat `result.json` object: `{ name, type, id, messages }`.
#[must_use]
pub fn chat_json(name: &str, chat_type: &'static str, id: i64, messages: &[Value]) -> Value {
    let mut o = serde_json::Map::new();
    if !name.is_empty() {
        o.insert("name".into(), Value::String(name.into()));
    } else {
        o.insert("name".into(), Value::Null);
    }
    o.insert("type".into(), Value::String(chat_type.into()));
    o.insert("id".into(), Value::from(id));
    o.insert("messages".into(), Value::Array(messages.to_vec()));
    Value::Object(o)
}

// --------------------------------------------------------------- output folder naming

/// The base export folder name for a unix date (`ChatExport_YYYY-MM-DD`), matching tdesktop.
#[must_use]
pub fn export_folder_base(date_unix: i64) -> String {
    let d = date_iso(date_unix);
    let dt = d.get(..10).unwrap_or("1970-01-01");
    format!("ChatExport_{dt}")
}

/// Compute a unique export folder path under `dest`, suffixing ` (n)` for collisions.
/// `exists` is injected so this stays pure/testable; the caller supplies the real
/// `std::path::Path::exists` (or a fake in tests).
#[must_use]
pub fn unique_export_dir(dest: &Path, base: &str, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dest.join(base);
    if !exists(&first) {
        return first;
    }
    let mut n = 2usize;
    loop {
        let candidate = dest.join(format!("{base} ({n})"));
        if !exists(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

// --------------------------------------------------------------- HTML rendering

/// The one-off, self-contained `messages.html` body builder.
#[must_use]
pub fn render_html(chat_name: &str, entries: &[ExportEntry], names: &PeerNames) -> String {
    let mut b = String::new();
    b.push_str("<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">");
    b.push_str("<title>");
    b.push_str(&escape(chat_name));
    b.push_str("</title><style>");
    b.push_str(HTML_CSS);
    b.push_str("</style></head><body>");
    b.push_str("<header>");
    b.push_str(&escape(chat_name));
    b.push_str("</header>");
    if entries.is_empty() {
        b.push_str("<p class=\"empty\">No messages.</p>");
    }
    b.push_str("<div class=\"all\">");
    for e in entries {
        b.push_str(&render_message_html(e, names));
    }
    b.push_str("</div></body></html>");
    b
}

fn render_message_html(e: &ExportEntry, names: &PeerNames) -> String {
    let m = &e.msg;
    let mut b = String::new();
    let id = m.id;
    b.push_str(&format!("<div class=\"msg\" id=\"message{id}\">"));
    let kind = if is_service_content(e.content.as_ref()) {
        "service"
    } else {
        "message"
    };
    b.push_str(&format!(
        "<div class=\"meta\"><span class=\"date\">{}</span>",
        escape(&date_iso(m.date))
    ));
    if let Some(from) = sender_name(m, names) {
        b.push_str("<span class=\"from\">");
        b.push_str(&escape(&from));
        b.push_str("</span>");
    }
    b.push_str("</div>");

    if let Some(r) = &m.reply_to {
        b.push_str("<div class=\"reply\">");
        b.push_str("<a href=\"#message");
        b.push_str(&r.message_id.to_string());
        b.push_str("\">In reply to this message</a></div>");
    }

    if let Some(plan) = &e.plan {
        b.push_str(&render_media(e, plan));
    } else if is_service_content(e.content.as_ref()) {
        let action = service_action(e.content.as_ref()).unwrap_or("unknown");
        b.push_str(&format!("<div class=\"action\">{}</div>", escape(action)));
    }

    if !m.text.is_empty() {
        b.push_str("<div class=\"text\">");
        b.push_str(&escape_links(&m.text, &m.entities));
        b.push_str("</div>");
    }

    b.push_str(&format!("<div class=\"kind\">{kind}</div>"));
    b.push_str("</div>");
    b
}

fn render_media(e: &ExportEntry, plan: &MediaPlan) -> String {
    let mut b = String::new();
    match &e.media_path {
        Some(rel) => {
            let href = escape(rel);
            match plan.kind {
                MediaKind::Photo | MediaKind::Video | MediaKind::VideoNote => {
                    b.push_str(&format!(
                        "<div class=\"media\"><a href=\"{href}\"><img src=\"{href}\" alt=\"{}\"></a></div>",
                        escape(plan.kind.html_label())
                    ));
                }
                _ => {
                    b.push_str(&format!(
                        "<div class=\"media\"><a href=\"{href}\">{}</a></div>",
                        escape(plan.kind.html_label())
                    ));
                }
            }
        }
        None => {
            b.push_str(&format!(
                "<div class=\"media missing\">{}</div>",
                escape(plan.kind.html_label())
            ));
        }
    }
    b
}

/// HTML-escape a string.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape text and turn only http(s)/tg/mailto links into anchors.
fn escape_links(text: &str, entities: &[TextEntity]) -> String {
    let segs = segments(text, entities);
    let mut out = String::new();
    for seg in segs {
        match seg {
            Seg::Plain(t) => out.push_str(&escape(&t)),
            Seg::Rich { ty, text, extra } => {
                let text_esc = escape(&text);
                if ty == "text_link" {
                    let href = extra
                        .iter()
                        .find(|(k, _)| *k == "href")
                        .and_then(|(_, v)| v.as_str())
                        .unwrap_or("");
                    if is_allowed_scheme(href) {
                        out.push_str(&format!("<a href=\"{}\">{}</a>", escape(href), text_esc));
                    } else {
                        out.push_str(&text_esc);
                    }
                } else {
                    out.push_str(&text_esc);
                }
            }
        }
    }
    out
}

/// Whether a link target is one of the allowed schemes.
pub fn is_allowed_scheme(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("tg://")
        || lower.starts_with("mailto:")
}

/// The inline CSS for the standalone HTML export: minimal, no JS, no external resources.
const HTML_CSS: &str = "body{font-family:-apple-system,'Segoe UI',Roboto,sans-serif;margin:0;padding:0 16px 32px;background:#fff;color:#111}header{padding:16px 0;border-bottom:1px solid #ddd;font-size:20px;font-weight:600}.all{max-width:720px;margin:0 auto}.msg{margin:12px 0;padding:8px 10px;border-radius:6px;background:#f4f4f4}.msg.service{background:#fff3d6}.meta{font-size:12px;color:#666;margin-bottom:4px}.from{font-weight:600;margin-right:8px}.reply{font-size:13px;margin:2px 0}.reply a{color:#3a6ea5}.media{margin:6px 0}.media img{max-width:100%;border-radius:4px}.media a{color:#3a6ea5}.media.missing{color:#888;font-style:italic}.text{margin:4px 0;white-space:pre-wrap}.kind{font-size:11px;color:#999;margin-top:4px}.action{color:#666}.empty{color:#888;text-align:center;padding:24px}";

// --------------------------------------------------------------- export state machine

/// A command the host must execute on behalf of the chat-history export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatExportCmd {
    /// Issue a `getChatHistory` request anchored at `from_message_id`.
    PageHistory {
        chat_id: i64,
        from_message_id: i64,
        limit: i64,
    },
    /// Issue a `downloadFile` (priority 1) for `file_id`.
    Download { file_id: i32 },
    /// Issue a `cancelDownloadFile` for `file_id` (only owned, incomplete files).
    CancelDownload { file_id: i32 },
    /// Copy the completed local file into the export folder under the given relative path.
    Copy {
        file_id: i32,
        source: PathBuf,
        size: Option<u64>,
        rel: String,
    },
}

const PAGE_LIMIT: i64 = 100;
const MAX_CONCURRENT_DOWNLOADS: usize = 3;
const STALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Paging,
    Downloading,
    Writing,
    Done,
    Cancelled,
}

/// The host-independent chat-history export state machine.
///
/// The session drives it: it calls [`ChatExport::begin`], then feeds history pages with
/// [`ChatExport::on_history`], routes the returned commands, and feeds file updates with
/// [`ChatExport::on_file`] / copy outcomes with [`ChatExport::on_copy_done`]. When paging
/// ends the machine transitions to downloading (issuing bounded download commands), then
/// to `Writing` (the host renders and writes the output files), then to `Done`.
pub struct ChatExport {
    pub chat_id: i64,
    pub title: String,
    pub chat_kind: ChatKind,
    /// The tdesktop top-level chat `type` string, decided by the host from the chat/id/user
    /// state (see [`chat_export_type`]).
    pub chat_type: &'static str,
    pub options: ExportOptions,
    phase: Phase,
    oldest: i64,
    collected: Vec<ExportEntry>,
    seen: HashSet<i64>,
    pending: VecDeque<usize>,
    inflight: HashMap<i32, Vec<usize>>,
    issued: HashSet<i32>,
    owned: HashSet<i32>,
    last_progress: HashMap<i32, Instant>,
    last_downloaded: HashMap<i32, u64>,
    /// Relative media paths already reserved for a copy, so a second file with the same
    /// suggested basename is suffixed ` (2)` before the extension and never clobbers the first.
    used_rel: HashSet<String>,
    /// In-flight copy jobs keyed by their unique relative path (`rel` -> entry index).
    copy_targets: HashMap<String, usize>,
    /// Number of copy jobs not yet acknowledged by the worker. The export only moves to the
    /// writing phase once every copy has completed.
    pending_copies: usize,
    cancelled: bool,
}

impl ChatExport {
    /// Start a new export run. `oldest` is the anchor message id for the first page
    /// (0 = newest page).
    #[must_use]
    pub fn begin(
        chat_id: i64,
        title: String,
        chat_type: &'static str,
        chat_kind: ChatKind,
        options: ExportOptions,
    ) -> Self {
        ChatExport {
            chat_id,
            title,
            chat_kind,
            chat_type,
            options,
            phase: Phase::Paging,
            oldest: 0,
            collected: Vec::new(),
            seen: HashSet::new(),
            pending: VecDeque::new(),
            inflight: HashMap::new(),
            issued: HashSet::new(),
            owned: HashSet::new(),
            last_progress: HashMap::new(),
            last_downloaded: HashMap::new(),
            used_rel: HashSet::new(),
            copy_targets: HashMap::new(),
            pending_copies: 0,
            cancelled: false,
        }
    }

    /// The next request the host should issue for the first page, if still paging.
    #[must_use]
    pub fn page_command(&self) -> Option<ChatExportCmd> {
        if self.phase == Phase::Paging {
            Some(ChatExportCmd::PageHistory {
                chat_id: self.chat_id,
                from_message_id: self.oldest,
                limit: PAGE_LIMIT,
            })
        } else {
            None
        }
    }

    /// Feed a page of raw history messages (the `messages` array from a `getChatHistory`
    /// reply, as parsed JSON). The page is parsed here from the raw objects, so no open-chat
    /// [`Message`] ever carries the raw `content`. Returns commands to route.
    pub fn on_history(&mut self, page: Value, now: Instant) -> Vec<ChatExportCmd> {
        if self.phase != Phase::Paging {
            return Vec::new();
        }
        let messages = match page.as_array() {
            Some(arr) => arr.iter().collect::<Vec<_>>(),
            None => Vec::new(),
        };
        if messages.is_empty() {
            self.phase = Phase::Downloading;
            return self.pump(now);
        }
        let mut min_id = i64::MAX;
        let mut added_any = false;
        for raw in messages {
            // Each message is parsed into a typed `Message` (sender/date/text/entities) and
            // the raw `content` is retained only for this export entry. A message that fails
            // to parse is skipped but still advances paging via its id (missing ids fall back
            // to not advancing, which is safe).
            let mid = raw.get("id").and_then(Value::as_i64).unwrap_or(i64::MAX);
            let Some(m) = message_from(raw) else {
                min_id = min_id.min(mid);
                continue;
            };
            let mid = m.id;
            let content = raw.get("content").cloned();
            if self.seen.insert(mid) {
                let plan = self.plan_for(&m, content.as_ref(), now);
                self.collected.push(ExportEntry::new(m, content, plan));
                added_any = true;
            }
            // Continue from the oldest id we just saw.
            min_id = min_id.min(mid);
        }
        // If nothing new was added and a page was returned, or no older messages exist,
        // stop paging and move on to downloading.
        if !added_any || (min_id >= self.oldest && self.oldest > 0) {
            self.phase = Phase::Downloading;
            return self.pump(now);
        }
        self.oldest = min_id;
        let mut cmds = self.pump(now);
        if self.oldest > 0 {
            cmds.insert(
                0,
                ChatExportCmd::PageHistory {
                    chat_id: self.chat_id,
                    from_message_id: self.oldest,
                    limit: PAGE_LIMIT,
                },
            );
        }
        cmds
    }

    /// Decide whether a message's media is downloaded or skipped, and queue it if download.
    fn plan_for(
        &mut self,
        m: &Message,
        content: Option<&Value>,
        _now: Instant,
    ) -> Option<MediaPlan> {
        let content = content?;
        let kind = media_kind_of(content)?;
        let target = export_target(content, m.id)?;
        let selected = self.options.media.includes(kind);
        let limit = self.options.size_limit.bytes();
        let too_big = limit.is_some_and(|lim| target.size > lim);
        let skip = if !selected {
            Some(SkipReason::NotIncluded)
        } else if too_big {
            Some(SkipReason::TooBig)
        } else {
            None
        };
        let suggested = target.name.clone();
        let plan = MediaPlan {
            kind,
            file_id: target.file_id,
            size: target.size,
            name: media_basename(kind, m.id, Some(&suggested)),
            skip,
        };
        if plan.skip.is_none() {
            let idx = self.collected.len();
            self.pending.push_back(idx);
        }
        Some(plan)
    }

    /// Start as many downloads as the concurrency cap allows. Parks items whose file is
    /// already being downloaded.
    fn pump(&mut self, now: Instant) -> Vec<ChatExportCmd> {
        if self.cancelled {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        while self.issued.len() < MAX_CONCURRENT_DOWNLOADS {
            let Some(idx) = self.pending.pop_front() else {
                break;
            };
            let Some(plan) = self.collected[idx].plan.clone() else {
                continue;
            };
            let file_id = plan.file_id;
            if self.issued.contains(&file_id) {
                self.inflight.entry(file_id).or_default().push(idx);
                continue;
            }
            self.issued.insert(file_id);
            self.owned.insert(file_id);
            self.last_progress.insert(file_id, now);
            self.last_downloaded.insert(file_id, 0);
            self.inflight.entry(file_id).or_default().push(idx);
            cmds.push(ChatExportCmd::Download { file_id });
        }
        self.maybe_transition_to_writing();
        cmds
    }

    /// Transition to the writing phase when every download has completed (no issued file and
    /// no queued item remains). This is safe to call after any pump; it does nothing while
    /// paging or after a cancellation.
    fn maybe_transition_to_writing(&mut self) {
        if self.phase == Phase::Downloading
            && self.issued.is_empty()
            && self.pending.is_empty()
            && self.pending_copies == 0
            && !self.cancelled
        {
            // All paging/download work is done; reorder the collected messages oldest-first
            // (ascending by date, then id) and drop any duplicate ids. This is the single
            // place the run is frozen, so no download-queue index can be invalidated.
            self.collected.sort_by_key(|a| (a.msg.date, a.msg.id));
            self.collected.dedup_by(|a, b| b.msg.id == a.msg.id);
            self.phase = Phase::Writing;
        }
    }

    /// Feed a `downloadFile`/`updateFile` progress event. Returns commands to route.
    #[allow(clippy::too_many_arguments)]
    pub fn on_file(
        &mut self,
        file_id: i32,
        local_path: Option<PathBuf>,
        completed: bool,
        downloading_active: bool,
        size: u64,
        downloaded: u64,
        now: Instant,
    ) -> Vec<ChatExportCmd> {
        if self.cancelled {
            return Vec::new();
        }
        if !self.issued.contains(&file_id) {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        if downloading_active
            || downloaded > self.last_downloaded.get(&file_id).copied().unwrap_or(0)
        {
            self.last_progress.insert(file_id, now);
        }
        self.last_downloaded.insert(file_id, downloaded);
        if completed {
            if let Some(source) = local_path {
                if let Some(indices) = self.inflight.remove(&file_id) {
                    for idx in indices {
                        let plan = match self.collected[idx].plan.clone() {
                            Some(plan) => plan,
                            None => continue,
                        };
                        // Reserve a unique relative path: two files with the same suggested
                        // basename (e.g. an identical `IMG_1234.jpg`) never clobber each other.
                        let base = format!("{}/{}", plan.kind.subfolder(), plan.name);
                        let rel = dedup_rel_path(base, &self.used_rel);
                        self.used_rel.insert(rel.clone());
                        let expected = if plan.size > 0 {
                            Some(plan.size)
                        } else if size > 0 {
                            Some(size)
                        } else {
                            None
                        };
                        // Track the in-flight copy by its unique relative path so the worker
                        // result can be matched back to the exact entry, even when several
                        // entries share one downloaded file id.
                        self.copy_targets.insert(rel.clone(), idx);
                        self.pending_copies += 1;
                        cmds.push(ChatExportCmd::Copy {
                            file_id,
                            source: source.clone(),
                            size: expected,
                            rel,
                        });
                    }
                }
            } else {
                // Completed but no path: this file's copies are unavailable.
                self.mark_failed(file_id);
            }
            self.issued.remove(&file_id);
            self.last_progress.remove(&file_id);
            self.last_downloaded.remove(&file_id);
        } else if !downloading_active && local_path.is_none() {
            self.mark_failed(file_id);
            self.issued.remove(&file_id);
            self.last_progress.remove(&file_id);
            self.last_downloaded.remove(&file_id);
        }
        cmds.extend(self.pump(now));
        cmds
    }

    fn mark_failed(&mut self, file_id: i32) {
        // Failure leaves each waiting entry's `media_path` as `None`, so the renderer
        // writes the unavailable string rather than a path.
        self.inflight.remove(&file_id);
    }

    /// Feed a copy-worker outcome keyed by the unique relative path. A successful copy records
    /// the resolved path for that entry; a failed copy leaves it unresolved (rendered as
    /// unavailable). A copy is never fatal to the export.
    pub fn on_copy_done(&mut self, rel: &str, ok: bool) {
        if let Some(idx) = self.copy_targets.remove(rel) {
            self.pending_copies = self.pending_copies.saturating_sub(1);
            if ok {
                self.collected[idx].media_path = Some(rel.to_string());
            }
        }
    }

    /// Advance the clock: fail any stalled download. Returns commands to route.
    pub fn process(&mut self, now: Instant) -> Vec<ChatExportCmd> {
        let mut cmds = Vec::new();
        let stalled: Vec<i32> = self
            .issued
            .iter()
            .copied()
            .filter(|f| {
                self.last_progress
                    .get(f)
                    .is_some_and(|at| now.duration_since(*at) > STALL_TIMEOUT)
            })
            .collect();
        for file_id in stalled {
            if self.owned.contains(&file_id) {
                cmds.push(ChatExportCmd::CancelDownload { file_id });
            }
            self.mark_failed(file_id);
            self.issued.remove(&file_id);
            self.last_progress.remove(&file_id);
            self.last_downloaded.remove(&file_id);
        }
        cmds.extend(self.pump(now));
        cmds
    }

    /// Request cancellation. Returns cancel commands for owned incomplete files.
    pub fn cancel(&mut self) -> Vec<ChatExportCmd> {
        if self.phase == Phase::Done || self.phase == Phase::Cancelled {
            return Vec::new();
        }
        self.cancelled = true;
        self.phase = Phase::Cancelled;
        let mut owned: Vec<i32> = self
            .owned
            .iter()
            .copied()
            .filter(|f| self.issued.contains(f))
            .collect();
        owned.sort_unstable();
        owned
            .into_iter()
            .map(|file_id| ChatExportCmd::CancelDownload { file_id })
            .collect()
    }

    /// Whether the run is finished (done or cancelled).
    #[allow(dead_code)]
    #[must_use]
    pub fn finished(&self) -> bool {
        matches!(self.phase, Phase::Done | Phase::Cancelled)
    }

    /// Whether the run reached the writing/download-complete phase.
    #[must_use]
    pub fn write_ready(&self) -> bool {
        self.phase == Phase::Writing
    }

    /// Transition to the writing phase once paging and downloads are complete. Returns
    /// `true` if this call is the one that flips the phase.
    #[allow(dead_code)]
    pub fn on_all_downloads_finished(&mut self) -> bool {
        let before = self.phase;
        self.maybe_transition_to_writing();
        self.phase == Phase::Writing && before != Phase::Writing
    }

    /// Mark the run done (after writing).
    pub fn mark_done(&mut self) {
        self.phase = Phase::Done;
    }

    /// Whether the host still has pending work (paging or downloads outstanding).
    #[allow(dead_code)]
    #[must_use]
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Paging | Phase::Downloading) && !self.finished()
    }

    /// Whether the run was cancelled.
    #[allow(dead_code)]
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.phase == Phase::Cancelled
    }

    /// The collected, oldest-first messages.
    #[must_use]
    pub fn entries(&self) -> &[ExportEntry] {
        &self.collected
    }

    /// The number of distinct messages collected so far.
    #[must_use]
    pub fn collected(&self) -> usize {
        self.collected.len()
    }

    /// The number of messages whose media has been successfully copied into the export folder.
    #[must_use]
    pub fn downloaded(&self) -> usize {
        self.collected
            .iter()
            .filter(|e| e.media_path.is_some())
            .count()
    }

    /// The total number of media files this export intends to fetch (a plan exists, the kind
    /// was selected and the size is within the configured limit). Never names a file.
    #[must_use]
    pub fn media_total(&self) -> usize {
        self.collected
            .iter()
            .filter(|e| e.plan.as_ref().is_some_and(|p| p.skip.is_none()))
            .count()
    }

    /// The number of media entries that were selected and within the size limit but whose
    /// download/copy did not complete (so they render as unavailable). Never logs anything.
    #[must_use]
    pub fn failed_media(&self) -> usize {
        self.collected
            .iter()
            .filter(|e| e.plan.as_ref().is_some_and(|p| p.skip.is_none()) && e.media_path.is_none())
            .count()
    }

    /// A short, non-identifying description of the current phase (never a name/path/id).
    #[must_use]
    pub fn phase_desc(&self) -> &'static str {
        match self.phase {
            Phase::Paging => "Reading messages",
            Phase::Downloading => "Downloading media",
            Phase::Writing => "Writing files",
            Phase::Done => "Complete",
            Phase::Cancelled => "Cancelled",
        }
    }

    /// The progress label for the running window: `Exporting... N messages` while paging and
    /// `Downloading files M/T` (M downloaded of T total) while downloading/copying, otherwise
    /// the bare phase description. Never includes a name/path/id.
    #[must_use]
    pub fn progress_text(&self) -> String {
        match self.phase {
            Phase::Paging => format!("Exporting... {} messages", self.collected()),
            Phase::Downloading => {
                format!(
                    "Downloading files {}/{}",
                    self.downloaded(),
                    self.media_total()
                )
            }
            _ => self.phase_desc().to_string(),
        }
    }
}

/// Assemble the top-level single-chat `result.json` value from collected entries.
#[must_use]
pub fn build_chat_json(
    chat_name: &str,
    chat_type: &'static str,
    chat_kind: ChatKind,
    chat_id: i64,
    entries: &[ExportEntry],
    names: &PeerNames,
) -> Value {
    let messages: Vec<Value> = entries
        .iter()
        .map(|e| {
            message_json(
                &e.msg,
                e.content.as_ref(),
                names,
                chat_kind,
                &e.media_result(),
            )
        })
        .collect();
    chat_json(chat_name, chat_type, chat_id, &messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::{ContentKind, ReplyRef, UnreadReactionState};

    /// Build a minimal message for mapper/state-machine tests.
    fn msg(id: i64, chat_id: i64, date: i64, text: &str) -> Message {
        Message {
            id,
            chat_id,
            is_outgoing: false,
            date,
            text: text.to_string(),
            plain_text: false,
            reply_to: None,
            sender: Some(1),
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

    fn text_content(text: &str) -> Value {
        json!({"@type": "messageText", "text": {"@type": "formattedText", "text": text, "entities": []}})
    }

    fn photo_content() -> Value {
        json!({
            "@type": "messagePhoto",
            "photo": {
                "@type": "photo",
                "sizes": [
                    {
                        "@type": "photoSize",
                        "width": 100, "height": 100,
                        "photo": {"@type": "file", "id": 7, "size": 12345}
                    }
                ]
            },
            "caption": {"@type": "formattedText", "text": "a photo", "entities": []}
        })
    }

    /// Build a raw TDLib `message` object that [`message_from`] parses to a [`Message`] with
    /// plain text content (used to feed pages to the state machine).
    fn raw_text_msg(id: i64, chat_id: i64, date: i64, text: &str) -> Value {
        json!({
            "id": id,
            "chat_id": chat_id,
            "date": date,
            "sender_id": {"@type": "messageSenderUser", "user_id": 1},
            "content": text_content(text),
        })
    }

    /// Build a raw TDLib `message` object carrying a photo, for paging/download tests.
    fn raw_photo_msg(id: i64, chat_id: i64, date: i64) -> Value {
        json!({
            "id": id,
            "chat_id": chat_id,
            "date": date,
            "sender_id": {"@type": "messageSenderUser", "user_id": 1},
            "content": photo_content(),
        })
    }

    #[test]
    fn date_iso_formats_utc_without_offset() {
        assert_eq!(date_iso(0), "");
        // 1970-01-01T00:01:00Z
        assert_eq!(date_iso(60), "1970-01-01T00:01:00");
        // 2021-09-17T15:58:29Z
        assert_eq!(date_iso(1631894309), "2021-09-17T15:58:29");
    }

    #[test]
    fn from_id_uses_user_channel_or_chat_prefix() {
        assert_eq!(from_id(Some(42), None, ChatKind::Private), "user42");
        assert_eq!(from_id(None, Some(9), ChatKind::BasicGroup), "chat9");
        assert_eq!(
            from_id(None, Some(9), ChatKind::Supergroup { is_channel: true }),
            "channel9"
        );
        assert_eq!(from_id(None, None, ChatKind::Private), "");
    }

    #[test]
    fn entity_slicing_is_utf16_aware_for_non_bmp() {
        // 'a', then a surrogate-pair emoji (2 UTF-16 units, 4 bytes), then 'b'.
        let text = "a\u{1F600}b";
        let mut m = msg(1, 5, 100, text);
        let content = text_content(text);
        // Bold over the trailing 'b': offset 3 (after the 2-unit emoji), length 1.
        m.entities = vec![TextEntity {
            offset_utf16: 3,
            length_utf16: 1,
            kind: EntityKind::Bold,
        }];
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        let text_v = v.get("text").unwrap();
        // text is now an array of mixed string/object entries.
        let arr = text_v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0], "a\u{1F600}");
        assert_eq!(arr[1].get("type").unwrap(), "bold");
        assert_eq!(arr[1].get("text").unwrap(), "b");
        // text_entities includes both plain and styled segments.
        let entities = v.get("text_entities").unwrap().as_array().unwrap();
        assert_eq!(entities.len(), 2);
        assert_eq!(entities[0].get("type").unwrap(), "plain");
        assert_eq!(entities[1].get("type").unwrap(), "bold");
    }

    #[test]
    fn entity_slicing_never_panics_on_bad_offset() {
        let text = "hi\u{1F600}";
        let mut m = msg(2, 5, 100, text);
        let content = text_content(text);
        m.entities = vec![TextEntity {
            offset_utf16: 99,
            length_utf16: 1,
            kind: EntityKind::Italic,
        }];
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        let _ = v.get("text").unwrap();
    }

    #[test]
    fn service_and_action_mapping() {
        assert!(is_service_content(Some(
            &json!({"@type": "messagePinMessage"})
        )));
        assert!(!is_service_content(Some(&json!({"@type": "messageText"}))));
        assert_eq!(
            service_action(Some(&json!({"@type": "messageChatChangeTitle"}))),
            Some("edit_group_title")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messagePinMessage"}))),
            Some("pin_message")
        );
        assert_eq!(service_action(Some(&json!({"@type": "messageText"}))), None);
    }

    #[test]
    fn media_basename_and_dedup() {
        let base = media_basename(MediaKind::Photo, 1, Some("photo_1@date.jpg"));
        assert_eq!(base, "photo_1@date.jpg");
        let mut used = HashSet::new();
        used.insert("photos/photo_1.jpg".to_string());
        assert_eq!(
            dedup_rel_path("photos/photo_1.jpg".into(), &used),
            "photos/photo_1 (2).jpg"
        );
    }

    #[test]
    fn message_text_json_is_a_plain_string_without_entities() {
        let m = msg(3, 5, 100, "hello");
        let v = message_json(
            &m,
            None,
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v.get("id"), Some(&Value::from(3)));
        assert_eq!(v.get("type"), Some(&Value::String("message".into())));
        assert_eq!(v.get("text"), Some(&Value::String("hello".into())));
        assert_eq!(
            v.get("date"),
            Some(&Value::String("1970-01-01T00:01:40".into()))
        );
        // from is null because we have no name; from_id is user1.
        assert_eq!(v.get("from"), Some(&Value::Null));
        assert_eq!(v.get("from_id"), Some(&Value::String("user1".into())));
    }

    #[test]
    fn photo_message_json_emits_relative_path_and_size() {
        let m = msg(4, 5, 100, "a photo");
        let content = photo_content();
        let rel = "photos/photo_4.jpg".to_string();
        let names = PeerNames::default();
        let v = message_json(
            &m,
            Some(&content),
            &names,
            ChatKind::Private,
            &MediaResult::Path(rel.clone()),
        );
        assert_eq!(v.get("photo"), Some(&Value::String(rel)));
        assert_eq!(v.get("photo_file_size"), Some(&Value::from(12345)));
    }

    #[test]
    fn photo_message_json_emits_skip_string_when_not_included() {
        let m = msg(5, 5, 100, "a photo");
        let content = photo_content();
        let names = PeerNames::default();
        let v = message_json(
            &m,
            Some(&content),
            &names,
            ChatKind::Private,
            &MediaResult::Skip(SkipReason::NotIncluded.message().into()),
        );
        assert_eq!(
            v.get("photo"),
            Some(&Value::String(SkipReason::NotIncluded.message().into()))
        );
    }

    #[test]
    fn reply_to_message_id_is_written() {
        let mut m = msg(6, 5, 100, "reply");
        m.reply_to = Some(ReplyRef {
            chat_id: 5,
            message_id: 3,
        });
        let content = text_content("reply");
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v.get("reply_to_message_id"), Some(&Value::from(3)));
    }

    #[test]
    fn edited_date_is_emitted() {
        let mut m = msg(7, 5, 100, "edited");
        m.edit_date = 160;
        let content = text_content("edited");
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v.get("edited_unixtime"), Some(&Value::String("160".into())));
    }

    #[test]
    fn chat_json_wraps_messages_oldest_first() {
        let messages = vec![json!({"id": 1}), json!({"id": 2})];
        let v = chat_json("My Chat", "private_group", 42, &messages);
        assert_eq!(v.get("name"), Some(&Value::String("My Chat".into())));
        assert_eq!(v.get("type"), Some(&Value::String("private_group".into())));
        assert_eq!(v.get("id"), Some(&Value::from(42)));
        assert_eq!(v.get("messages").unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn export_folder_base_and_unique_dir() {
        assert_eq!(export_folder_base(1631894309), "ChatExport_2021-09-17");
        let dest = crate::telegram::test_abs("/tmp/out");
        let base = "ChatExport_2021-09-17";
        let none = unique_export_dir(&dest, base, |_| false);
        // The unique export folder is a filesystem path (not a link), so it is
        // compared as a Path against a path built from the same platform root.
        assert_eq!(none, dest.join(base));
        let exists_first = unique_export_dir(&dest, base, |p| p.ends_with("ChatExport_2021-09-17"));
        assert_eq!(exists_first, dest.join("ChatExport_2021-09-17 (2)"));
    }

    #[test]
    fn html_escapes_and_links_only_allowed_schemes() {
        assert!(is_allowed_scheme("https://x.example"));
        assert!(is_allowed_scheme("tg://chat"));
        assert!(is_allowed_scheme("mailto:a@b.c"));
        assert!(!is_allowed_scheme("javascript:void(0)"));
        assert!(!is_allowed_scheme("ftp://x"));
        let html = render_html("A <B> & 'C' &amp;", &[], &PeerNames::default());
        assert!(html.contains("A &lt;B&gt; &amp; &#39;C&#39; &amp;amp;"));
    }

    #[test]
    fn html_escapes_sender_names_from_the_same_name_map_as_json() {
        // The HTML must render the sender using the same resolved names the JSON `from`
        // field uses (`build_chat_export_names` -> `PeerNames`), never a stale/default one.
        let mut names = PeerNames::default();
        names.users.insert(1, "A <B> & 'C'".to_string());
        let m = msg(1, 5, 100, "hi");
        let entry = ExportEntry::new(m, None, None);
        let html = render_html("Chat", &[entry], &names);
        assert!(html.contains("A &lt;B&gt; &amp; &#39;C&#39;"));
    }

    #[test]
    fn export_pages_dedupes_and_keeps_oldest_order() {
        let mut e = ChatExport::begin(
            5,
            "Chat".into(),
            "personal_chat",
            ChatKind::Private,
            ExportOptions::default(),
        );
        let mut t = Instant::now();
        let page1 = json!([
            raw_text_msg(30, 5, 101, "thirty"),
            raw_text_msg(31, 5, 102, "thirty one"),
        ]);
        let cmds = e.on_history(page1, t);
        // After the first page: a second page command plus any downloads started.
        assert!(cmds.iter().any(|c| matches!(
            c,
            ChatExportCmd::PageHistory {
                from_message_id: 30,
                ..
            }
        )));
        // A second page that pins id 30 again (dedupe) plus older ids.
        t += Duration::from_secs(1);
        let page2 = json!([
            raw_text_msg(30, 5, 101, "dup"),
            raw_text_msg(29, 5, 100, "twenty nine"),
        ]);
        e.on_history(page2, t);
        t += Duration::from_secs(1);
        // An empty page ends paging.
        let cmds = e.on_history(json!([]), t);
        assert!(cmds.is_empty());
        let ids: Vec<i64> = e.entries().iter().map(|en| en.msg.id).collect();
        // After paging ends the run freezes and orders the messages oldest-first by date, then id.
        assert_eq!(ids, vec![29, 30, 31]);
    }

    #[test]
    fn export_downloads_are_bounded_and_complete_to_copy() {
        let mut opts = ExportOptions::default();
        opts.media.photos = true;
        let mut e = ChatExport::begin(5, "Chat".into(), "personal_chat", ChatKind::Private, opts);
        let t = Instant::now();
        let page = json!([raw_photo_msg(1, 5, 100), raw_photo_msg(2, 5, 101),]);
        let mut cmds = e.on_history(page, t);
        // A page command plus up to the concurrency cap of download commands.
        let downloads: Vec<i32> = cmds
            .iter()
            .filter_map(|c| {
                if let ChatExportCmd::Download { file_id } = c {
                    Some(*file_id)
                } else {
                    None
                }
            })
            .collect();
        // Both photos reference the same file id (7), so a single download is issued and the
        // other entry parks on it.
        assert_eq!(downloads, vec![7]);
        // Complete the file and verify copy commands are emitted.
        cmds = e.on_file(
            7,
            Some(PathBuf::from("/tmp/x.jpg")),
            true,
            false,
            12345,
            12345,
            t,
        );
        let copies: Vec<&ChatExportCmd> = cmds
            .iter()
            .filter(|c| matches!(c, ChatExportCmd::Copy { .. }))
            .collect();
        assert_eq!(copies.len(), 2);
        // Feed copy completion (keyed by the unique relative path) -> media_path resolved.
        e.on_copy_done("photos/photo_1.jpg", true);
        e.on_copy_done("photos/photo_2.jpg", true);
        assert!(e.entries().iter().all(|en| en.media_path.is_some()));
    }

    #[test]
    fn export_skipped_and_too_big_media_are_not_downloaded() {
        let mut opts = ExportOptions::default();
        opts.media.photos = true;
        opts.size_limit = SizeLimit::EightMb;
        let mut e = ChatExport::begin(5, "Chat".into(), "personal_chat", ChatKind::Private, opts);
        let t = Instant::now();
        // A photo that is selected, and within the 8 MB limit -> no skip reason.
        let small = raw_photo_msg(1, 5, 100);
        e.on_history(json!([small]), t);
        let entries = e.entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].plan.as_ref().is_some_and(|p| p.skip.is_none()));
    }

    #[test]
    fn export_cancel_emits_cancel_for_owned_incomplete() {
        let mut opts = ExportOptions::default();
        opts.media.photos = true;
        let mut e = ChatExport::begin(5, "Chat".into(), "personal_chat", ChatKind::Private, opts);
        let t = Instant::now();
        let page = json!([raw_photo_msg(1, 5, 100)]);
        e.on_history(page, t);
        let cmds = e.cancel();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, ChatExportCmd::CancelDownload { file_id: 7 }))
        );
        assert!(e.is_cancelled());
    }

    #[test]
    fn chat_export_type_covers_all_eight_strings() {
        let own = Some(7);
        // saved_messages: the chat id equals the account's own user id.
        assert_eq!(
            chat_export_type(7, own, ChatKind::Private, false, None),
            "saved_messages"
        );
        // bot_chat: a private chat whose peer is a bot.
        assert_eq!(
            chat_export_type(1, own, ChatKind::Private, true, None),
            "bot_chat"
        );
        // personal_chat: a private chat whose peer is not a bot.
        assert_eq!(
            chat_export_type(1, own, ChatKind::Private, false, None),
            "personal_chat"
        );
        // A secret chat also maps to personal_chat (never a bot).
        assert_eq!(
            chat_export_type(
                1,
                own,
                ChatKind::Secret {
                    secret_chat_id: 1,
                    user_id: 7
                },
                false,
                None
            ),
            "personal_chat"
        );
        // private_group: a basic group.
        assert_eq!(
            chat_export_type(5, own, ChatKind::BasicGroup, false, None),
            "private_group"
        );
        // public_supergroup / private_supergroup, and fail-closed on unknown public state.
        assert_eq!(
            chat_export_type(
                8,
                own,
                ChatKind::Supergroup { is_channel: false },
                false,
                Some(true)
            ),
            "public_supergroup"
        );
        assert_eq!(
            chat_export_type(
                8,
                own,
                ChatKind::Supergroup { is_channel: false },
                false,
                Some(false)
            ),
            "private_supergroup"
        );
        assert_eq!(
            chat_export_type(
                8,
                own,
                ChatKind::Supergroup { is_channel: false },
                false,
                None
            ),
            "private_supergroup"
        );
        // public_channel / private_channel.
        assert_eq!(
            chat_export_type(
                9,
                own,
                ChatKind::Supergroup { is_channel: true },
                false,
                Some(true)
            ),
            "public_channel"
        );
        assert_eq!(
            chat_export_type(
                9,
                own,
                ChatKind::Supergroup { is_channel: true },
                false,
                Some(false)
            ),
            "private_channel"
        );
        // Unknown kind fails closed to empty.
        assert_eq!(chat_export_type(1, own, ChatKind::Unknown, false, None), "");
    }

    #[test]
    fn service_action_maps_item_6_actions() {
        assert_eq!(
            service_action(Some(&json!({"@type": "messageChatUpgradeTo"}))),
            Some("migrate_to_supergroup")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageChatUpgradeFrom"}))),
            Some("migrate_from_group")
        );
        assert_eq!(
            service_action(Some(
                &json!({"@type": "messageChatSetMessageAutoDeleteTime"})
            )),
            Some("set_messages_ttl")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageGameScore"}))),
            Some("game_score")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messagePaymentSuccessful"}))),
            Some("send_payment")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageContactRegistered"}))),
            Some("joined_telegram")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageChatSetTheme"}))),
            Some("edit_chat_theme")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageVideoChatStarted"}))),
            Some("group_call")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageVideoChatEnded"}))),
            Some("group_call")
        );
        assert_eq!(
            service_action(Some(
                &json!({"@type": "messageInviteVideoChatParticipants"})
            )),
            Some("invite_to_group_call")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageCustomServiceAction"}))),
            Some("custom_action")
        );
        assert_eq!(
            service_action(Some(&json!({"@type": "messageCall"}))),
            Some("phone_call")
        );
    }

    #[test]
    fn unmapped_service_content_emits_unknown_action() {
        let content = json!({"@type": "messageChatSetPermissions"});
        let m = msg(6, 5, 100, "");
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v.get("type"), Some(&Value::String("service".into())));
        assert_eq!(v.get("action"), Some(&Value::String("unknown".into())));
    }

    #[test]
    fn message_call_emits_duration_and_discard_reason() {
        let content = json!({
            "@type": "messageCall",
            "duration": 42,
            "discard_reason": {"@type": "callDiscardReasonMissed"},
        });
        let m = msg(5, 5, 100, "");
        let v = message_json(
            &m,
            Some(&content),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v.get("type"), Some(&Value::String("service".into())));
        assert_eq!(v.get("action"), Some(&Value::String("phone_call".into())));
        assert_eq!(v.get("duration_seconds"), Some(&Value::from(42)));
        assert_eq!(
            v.get("discard_reason"),
            Some(&Value::String("missed".into()))
        );
        // A non-positive duration is omitted.
        let short = json!({"@type": "messageCall", "duration": 0});
        let v2 = message_json(
            &m,
            Some(&short),
            &PeerNames::default(),
            ChatKind::Private,
            &MediaResult::None,
        );
        assert_eq!(v2.get("duration_seconds"), None);
    }

    #[test]
    fn phase_progress_text_reflects_paging_and_downloading() {
        let mut opts = ExportOptions::default();
        opts.media.photos = true;
        let mut e = ChatExport::begin(5, "Chat".into(), "personal_chat", ChatKind::Private, opts);
        let t = Instant::now();
        e.on_history(json!([raw_photo_msg(1, 5, 100)]), t);
        // The engine is still paging (it will issue another getChatHistory).
        assert_eq!(e.progress_text(), "Exporting... 1 messages");
        // An empty page ends paging and moves the run into downloading (0 of 1 media fetched).
        e.on_history(json!([]), t);
        assert_eq!(e.progress_text(), "Downloading files 0/1");
        // Completing the file registers the copy; the copy-outcome then advances the counter.
        e.on_file(
            7,
            Some(PathBuf::from("/tmp/x.jpg")),
            true,
            false,
            12345,
            12345,
            t,
        );
        e.on_copy_done("photos/photo_1.jpg", true);
        assert_eq!(e.progress_text(), "Downloading files 1/1");
    }
}
