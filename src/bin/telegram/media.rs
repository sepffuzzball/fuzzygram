//! Pure `serde_json` boundary for the two media content types this slice owns.
//!
//! This module reads a TDLib `message` object whose content is `messageAnimation`
//! or `messageSticker` and produces typed, metadata-only records. It never stores
//! `local.path`, never caches bytes, and never holds secret keys. It is a
//! parsing/authorization boundary only: no catalog dependency, no downloads, and
//! it never claims to be connected.
//!
//! Integer shape per the pinned schema (`td_api.tl`):
//!   * `int53` (chat_id, message_id) is a JSON number only, and must fit in the
//!     53-bit safe-integer range.
//!   * `int64` (sticker.id, sticker.set_id) is serialized as a JSON decimal
//!     string (JSON numbers cannot hold every int64 exactly).
//!   * `int32` (file.id, width, height, duration) is a JSON number.
//!   * `double` (self_destruct_in, auto_delete_in) is a JSON number.
//!
//! Authorization is fail-closed. Every primitive gate we rely on defaults to the
//! ineligible outcome when it is missing or of the wrong type: absence of
//! `is_secret` means secret, a missing protection flag means protected, and a
//! missing/unreadable expiry timer or a present `self_destruct_type` means
//! expiring. A reusable ref is produced only when the message-level gates pass
//! AND a freshly fetched `messageProperties` for the exact same chat/message
//! confirms `can_be_saved` and that neither protection flag is set. Render-only
//! metadata may still parse and render when no durable `remote.unique_id` exists.

use serde_json::Value;

/// Largest safe integer exactly representable as an IEEE-754 double; TDLib
/// `int53`/chat and message ids must stay within `[-INT53_MAX, INT53_MAX]`.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

/// The two content types this module models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Animation,
    Sticker,
}

/// A chat_id / message_id pair that unambiguously locates the media source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaSource {
    pub chat_id: i64,
    pub message_id: i64,
}

/// The container format of a sticker, from `sticker.format` (`StickerFormat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StickerFormat {
    Webp,
    Tgs,
    Webm,
    /// A future format we do not special-case; carries the raw `@type`.
    Other(String),
}

/// A reference to the underlying remote file. We deliberately keep only what is
/// needed to later locate/download the media and never the `local.path`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileRef {
    /// TDLib numeric file id (`file.id`, int32), captured only when positive.
    pub file_id: Option<i64>,
    /// Transient remote id (`remote.id`), when nonempty. Can become stale if the
    /// source message is deleted, so it is not a durable key.
    pub remote_id: Option<String>,
    /// Durable opaque unique id (`remote.unique_id`), when nonempty. Persistent
    /// across users and application restarts; safe to persist as a local key.
    pub unique_id: Option<String>,
}

impl FileRef {
    /// Whether a durable `remote.unique_id` is present and nonempty.
    pub fn is_durable(&self) -> bool {
        self.unique_id.as_deref().is_some_and(|s| !s.is_empty())
    }

    /// The transient `remote.id`, if nonempty. Not a durable key; kept for diagnostics
    /// and only consumed by the parser's unit tests today.
    #[allow(dead_code)]
    pub fn transient_id(&self) -> Option<&str> {
        self.remote_id.as_deref().filter(|s| !s.is_empty())
    }
}

/// Metadata for an animation (`messageAnimation`) — GIF/MPEG4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationMeta {
    pub source: MediaSource,
    /// MIME type, usually "image/gif" or "video/mp4".
    pub mime: String,
    /// Original file name, as defined by the sender; may be empty.
    pub file_name: String,
    pub width: i64,
    pub height: i64,
    /// Duration in seconds (sender-defined); 0 if unknown.
    pub duration: i64,
    /// `messageAnimation.is_secret`: blurred, shown only while tapped. Defaults
    /// to true (secret) when the field is missing, so authorization fails closed.
    pub is_secret: bool,
    pub file: FileRef,
}

/// Metadata for a sticker (`messageSticker`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickerMeta {
    pub source: MediaSource,
    /// Sticker id within the set (int64 decimal string); 0 if none.
    pub id: i64,
    /// Sticker set id (int64 decimal string); 0 if the sticker is standalone.
    pub set_id: i64,
    pub width: i64,
    pub height: i64,
    /// The emoji the sticker corresponds to; `None` if unknown or empty.
    pub emoji: Option<String>,
    pub format: StickerFormat,
    pub file: FileRef,
}

/// A parsed media item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Media {
    Animation(AnimationMeta),
    Sticker(StickerMeta),
}

impl Media {
    pub fn kind(&self) -> MediaKind {
        match self {
            Media::Animation(_) => MediaKind::Animation,
            Media::Sticker(_) => MediaKind::Sticker,
        }
    }

    pub fn source(&self) -> MediaSource {
        match self {
            Media::Animation(a) => a.source,
            Media::Sticker(s) => s.source,
        }
    }

    pub fn file_ref(&self) -> &FileRef {
        match self {
            Media::Animation(a) => &a.file,
            Media::Sticker(s) => &s.file,
        }
    }

    /// Whether this is a secret (blurred/tap-to-view) animation. Stickers are
    /// never secret.
    pub fn is_secret(&self) -> bool {
        match self {
            Media::Animation(a) => a.is_secret,
            Media::Sticker(_) => false,
        }
    }

    /// The durable `remote.unique_id`, only when present and nonempty.
    fn unique_id(&self) -> Option<&str> {
        self.file_ref()
            .unique_id
            .as_deref()
            .filter(|s| !s.is_empty())
    }
}

/// Outcome of a parse attempt. We deliberately distinguish an unsupported
/// content type from a supported type whose metadata is broken, so the caller
/// can route each case differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaParse {
    Media(Media),
    /// The content type is not one this module models (e.g. `messagePhoto`).
    Unsupported,
    /// The content type is modelled but its metadata is missing or invalid.
    Malformed,
}

/// Message-level gates that decide whether the media may become a reusable
/// record. These are fast (available from the already-received message) and are
/// deliberately fail-closed: an absent or unknown field counts against us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveSignals {
    /// The message this signal set was parsed from, so authorization cannot be
    /// fed signals for a different message.
    pub source: MediaSource,
    /// `message.can_be_saved` must be present and true.
    pub can_be_saved: bool,
    /// Expiring: a `self_destruct_type` is present, a countdown has started
    /// (`self_destruct_in`/`auto_delete_in` > 0), or the timers are unreadable.
    pub expiring: bool,
    /// The message is ephemeral (`ephemeral_content` present, or
    /// `ephemeral_message_id` is nonzero or unreadable).
    pub ephemeral: bool,
}

impl SaveSignals {
    /// Fail-closed message-level eligibility.
    pub fn message_eligible(&self) -> bool {
        self.can_be_saved && !self.expiring && !self.ephemeral
    }

    fn fail_closed() -> Self {
        SaveSignals {
            source: MediaSource {
                chat_id: 0,
                message_id: 0,
            },
            can_be_saved: false,
            expiring: true,
            ephemeral: true,
        }
    }
}

/// The fields of a `messageProperties` we rely on for reusable-save authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveProperties {
    /// `messageProperties.can_be_saved`; false when missing or not a bool.
    pub can_be_saved: bool,
    /// `messageProperties.has_protected_content_by_current_user`; true (protected)
    /// when missing or not a bool, so authorization fails closed.
    pub protected_by_current_user: bool,
    /// `messageProperties.has_protected_content_by_other_user`; true (protected)
    /// when missing or not a bool.
    pub protected_by_other_user: bool,
}

impl SaveProperties {
    /// Fail-closed: a reusable record requires `can_be_saved` and neither
    /// protection flag.
    pub fn allows_reuse(&self) -> bool {
        self.can_be_saved && !self.protected_by_current_user && !self.protected_by_other_user
    }

    fn fail_closed() -> Self {
        SaveProperties {
            can_be_saved: false,
            protected_by_current_user: true,
            protected_by_other_user: true,
        }
    }
}

/// A freshly fetched `messageProperties` paired with the source it was fetched
/// for, so we can enforce the "exact same source" requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshProperties {
    pub source: MediaSource,
    pub props: SaveProperties,
}

/// A durable, persisted reference, produced only by fail-closed authorization.
/// It intentionally omits the transient `file.id` and carries only what is safe
/// to persist: the source, the media kind, and the durable `remote.unique_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReusableRef {
    pub source: MediaSource,
    pub kind: MediaKind,
    /// Durable opaque `remote.unique_id`; guaranteed nonempty.
    pub unique_id: String,
}

// ------------------------------------------------------------------ parsing

/// Parse a whole TDLib `message` object into typed media metadata.
pub fn parse_media(message: &Value) -> MediaParse {
    if type_str(message) != Some("message") {
        return MediaParse::Malformed;
    }
    let Some(chat_id) = int53(message, "chat_id") else {
        return MediaParse::Malformed;
    };
    let Some(message_id) = int53(message, "id") else {
        return MediaParse::Malformed;
    };
    let Some(content) = message.get("content") else {
        return MediaParse::Malformed;
    };
    let Some(kind) = type_str(content) else {
        return MediaParse::Malformed;
    };
    let source = MediaSource {
        chat_id,
        message_id,
    };
    match kind {
        "messageAnimation" => match parse_animation(source, content) {
            Some(m) => MediaParse::Media(Media::Animation(m)),
            None => MediaParse::Malformed,
        },
        "messageSticker" => match parse_sticker(source, content) {
            Some(m) => MediaParse::Media(Media::Sticker(m)),
            None => MediaParse::Malformed,
        },
        _ => MediaParse::Unsupported,
    }
}

/// Parse the message-level reusable-save gates from a `message` object, binding
/// them to that message's source.
pub fn parse_save_signals(message: &Value) -> SaveSignals {
    if type_str(message) != Some("message") {
        return SaveSignals::fail_closed();
    }
    let source = match (int53(message, "chat_id"), int53(message, "id")) {
        (Some(chat_id), Some(message_id)) => MediaSource {
            chat_id,
            message_id,
        },
        _ => return SaveSignals::fail_closed(),
    };
    let can_be_saved = bool_field(message, "can_be_saved").unwrap_or(false);
    let expiring = self_destruct_active(message);
    let ephemeral_content = message
        .get("ephemeral_content")
        .is_some_and(|e| !e.is_null());
    let ephemeral = ephemeral_content || int_field(message, "ephemeral_message_id") != Some(0);
    SaveSignals {
        source,
        can_be_saved,
        expiring,
        ephemeral,
    }
}

/// Parse the authorization-relevant fields of a `messageProperties` object.
/// Anything that is not a `messageProperties` yields a fail-closed result.
pub fn parse_save_properties(v: &Value) -> SaveProperties {
    if type_str(v) != Some("messageProperties") {
        return SaveProperties::fail_closed();
    }
    SaveProperties {
        can_be_saved: bool_field(v, "can_be_saved").unwrap_or(false),
        protected_by_current_user: bool_field(v, "has_protected_content_by_current_user")
            .unwrap_or(true),
        protected_by_other_user: bool_field(v, "has_protected_content_by_other_user")
            .unwrap_or(true),
    }
}

/// Expiring when a `self_destruct_type` is present, when a countdown is running,
/// or when the countdown fields cannot be read (fail closed).
fn self_destruct_active(message: &Value) -> bool {
    let has_self_destruct_type = message
        .get("self_destruct_type")
        .is_some_and(|t| !t.is_null());
    let sd = message.get("self_destruct_in").and_then(Value::as_f64);
    let ad = message.get("auto_delete_in").and_then(Value::as_f64);
    let countdown = match (sd, ad) {
        (Some(sd), Some(ad)) => sd != 0.0 || ad != 0.0,
        _ => true,
    };
    has_self_destruct_type || countdown
}

fn parse_animation(source: MediaSource, content: &Value) -> Option<AnimationMeta> {
    let anim = content.get("animation")?;
    let width = int_field(anim, "width")?;
    let height = int_field(anim, "height")?;
    Some(AnimationMeta {
        source,
        mime: str_field(anim, "mime_type").unwrap_or("").to_string(),
        file_name: str_field(anim, "file_name").unwrap_or("").to_string(),
        width,
        height,
        duration: int_field(anim, "duration").unwrap_or(0),
        // Missing means secret (fail closed).
        is_secret: bool_field(content, "is_secret").unwrap_or(true),
        file: file_ref(anim.get("animation")),
    })
}

fn parse_sticker(source: MediaSource, content: &Value) -> Option<StickerMeta> {
    let st = content.get("sticker")?;
    let format = sticker_format(st.get("format"))?;
    Some(StickerMeta {
        source,
        id: int64_str(st, "id")?,
        set_id: int64_str(st, "set_id")?,
        width: int_field(st, "width")?,
        height: int_field(st, "height")?,
        emoji: str_field(st, "emoji")
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        format,
        file: file_ref(st.get("sticker")),
    })
}

fn sticker_format(v: Option<&Value>) -> Option<StickerFormat> {
    match v.and_then(type_str) {
        Some("stickerFormatWebp") => Some(StickerFormat::Webp),
        Some("stickerFormatTgs") => Some(StickerFormat::Tgs),
        Some("stickerFormatWebm") => Some(StickerFormat::Webm),
        Some(other) => Some(StickerFormat::Other(other.to_string())),
        None => None,
    }
}

/// Build a `FileRef` without ever capturing `local.path`. A null/missing nested
/// object (e.g. `remote`) is treated as absent, which is valid per JSON.
fn file_ref(v: Option<&Value>) -> FileRef {
    let Some(v) = v else {
        return FileRef::default();
    };
    FileRef {
        file_id: int_field(v, "id").filter(|id| *id > 0 && *id <= i32::MAX as i64),
        remote_id: v
            .get("remote")
            .and_then(|r| str_field(r, "id"))
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        unique_id: v
            .get("remote")
            .and_then(|r| str_field(r, "unique_id"))
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
    }
}

// ------------------------------------------------------------- authorization

impl Media {
    /// Fail-closed reusable-save authorization.
    ///
    /// Returns a `ReusableRef` only when all of the following hold:
    ///   1. `signals` were parsed from this exact message (`signals.source`);
    ///   2. the message-level gates pass and the media is not a secret animation;
    ///   3. a fresh `FreshProperties` is present for this exact source;
    ///   4. that `messageProperties` allows reuse (`can_be_saved` and neither
    ///      protection flag set);
    ///   5. a nonempty durable `remote.unique_id` is available.
    ///
    /// Render-only metadata (without a durable ref) still parses fine; it just
    /// yields no `ReusableRef` here.
    pub fn reusable_ref(
        &self,
        signals: &SaveSignals,
        fresh: Option<FreshProperties>,
    ) -> Option<ReusableRef> {
        if signals.source != self.source() {
            return None;
        }
        if !signals.message_eligible() || self.is_secret() {
            return None;
        }
        let fresh = fresh?;
        if fresh.source != self.source() || !fresh.props.allows_reuse() {
            return None;
        }
        let unique_id = self.unique_id()?;
        if unique_id.is_empty() {
            return None;
        }
        Some(ReusableRef {
            source: self.source(),
            kind: self.kind(),
            unique_id: unique_id.to_string(),
        })
    }
}

// ------------------------------------------------------------- value helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn bool_field(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

/// Strict numeric `int32` (and other JSON-number scalars): number only.
fn int_field(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Strict decimal-string `int64` (sticker ids): string only.
fn int64_str(v: &Value, key: &str) -> Option<i64> {
    v.get(key)?.as_str()?.parse().ok()
}

/// Strict numeric `int53` (chat/message ids): JSON number only, in range.
fn int53(v: &Value, key: &str) -> Option<i64> {
    let n = match v.get(key)? {
        Value::Number(n) => n,
        _ => return None,
    };
    let x = n.as_i64()?;
    (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn v(raw: &str) -> Value {
        serde_json::from_str(raw).expect("fixture must be valid JSON")
    }

    fn anim(raw: &str) -> AnimationMeta {
        match parse_media(&v(raw)) {
            MediaParse::Media(Media::Animation(a)) => a,
            other => panic!("expected Media::Animation, got {other:?}"),
        }
    }

    fn stick(raw: &str) -> StickerMeta {
        match parse_media(&v(raw)) {
            MediaParse::Media(Media::Sticker(s)) => s,
            other => panic!("expected Media::Sticker, got {other:?}"),
        }
    }

    /// A well-formed animation message with a durable file ref.
    const ANIMATION: &str = r#"{
        "@type":"message",
        "id":9007199254740991,
        "chat_id":123456789012345,
        "date":1699999999,
        "is_outgoing":false,
        "can_be_saved":true,
        "self_destruct_in":0.0,
        "auto_delete_in":0.0,
        "ephemeral_message_id":0,
        "content":{
            "@type":"messageAnimation",
            "animation":{
                "@type":"animation",
                "duration":2,
                "width":240,
                "height":180,
                "file_name":"cat.gif",
                "mime_type":"image/gif",
                "has_stickers":false,
                "minithumbnail":{"@type":"minithumbnail","width":20,"height":15,"data":"AA=="},
                "thumbnail":{"@type":"thumbnail","format":{"@type":"thumbnailFormatJpeg"},"width":100,"height":80,"file":{"@type":"file","id":1,"size":1000,"local":{"@type":"localFile","path":"/tmp/x"},"remote":{"@type":"remoteFile","id":"remote-1","unique_id":"unique-1"}}},
                "animation":{"@type":"file","id":42,"size":2048,"local":{"@type":"localFile","path":"/tmp/cat.gif"},"remote":{"@type":"remoteFile","id":"remote-42","unique_id":"unique-cat"}}
            },
            "caption":{"@type":"formattedText","text":"","entities":[]},
            "show_caption_above_media":false,
            "has_spoiler":false,
            "is_secret":false
        }
    }"#;

    #[test]
    fn parses_animation_with_source_and_durable_ref() {
        let a = anim(ANIMATION);
        assert_eq!(a.source.chat_id, 123456789012345);
        assert_eq!(a.source.message_id, 9007199254740991);
        assert_eq!(a.mime, "image/gif");
        assert_eq!(a.file_name, "cat.gif");
        assert_eq!(a.width, 240);
        assert_eq!(a.height, 180);
        assert_eq!(a.duration, 2);
        assert!(!a.is_secret);
        // Only file-level data is kept; the `local.path` is never captured.
        assert_eq!(a.file.file_id, Some(42));
        assert_eq!(a.file.remote_id.as_deref(), Some("remote-42"));
        assert_eq!(a.file.unique_id.as_deref(), Some("unique-cat"));
        assert!(a.file.is_durable());
        assert_eq!(a.file.transient_id(), Some("remote-42"));
    }

    #[test]
    fn animation_source_binding_roundtrips() {
        let a = anim(ANIMATION);
        let m = Media::Animation(a.clone());
        assert_eq!(m.source(), a.source);
        assert_eq!(m.kind(), MediaKind::Animation);
        assert_eq!(m.file_ref().file_id, Some(42));
        assert_eq!(m.file_ref().unique_id.as_deref(), Some("unique-cat"));
        assert!(m.file_ref().is_durable());
        assert!(!m.is_secret());
    }

    const STICKER_WEBP: &str = r#"{
        "@type":"message",
        "id":17,
        "chat_id":5,
        "date":1,
        "is_outgoing":false,
        "can_be_saved":true,
        "self_destruct_in":0.0,
        "auto_delete_in":0.0,
        "ephemeral_message_id":0,
        "content":{
            "@type":"messageSticker",
            "sticker":{
                "@type":"sticker",
                "id":"9007199254740993",
                "set_id":"123456789012345",
                "width":512,
                "height":512,
                "emoji":"😀",
                "format":{"@type":"stickerFormatWebp"},
                "full_type":{"@type":"stickerFullTypeRegular"},
                "thumbnail":{"@type":"thumbnail","format":{"@type":"thumbnailFormatWebp"},"width":64,"height":64,"file":{"@type":"file","id":7,"size":10,"local":{"@type":"localFile","path":"/tmp/s"},"remote":{"@type":"remoteFile","id":"r7","unique_id":"u7"}}},
                "sticker":{"@type":"file","id":8,"size":20,"local":{"@type":"localFile","path":"/tmp/st"},"remote":{"@type":"remoteFile","id":"r8","unique_id":"u8"}}
            },
            "is_premium":false
        }
    }"#;

    #[test]
    fn parses_sticker_webp_with_int64_decimal_ids() {
        let s = stick(STICKER_WEBP);
        assert_eq!(s.source.chat_id, 5);
        assert_eq!(s.source.message_id, 17);
        // int64 ids come as decimal strings and are parsed exactly.
        assert_eq!(s.id, 9007199254740993);
        assert_eq!(s.set_id, 123456789012345);
        assert_eq!(s.width, 512);
        assert_eq!(s.height, 512);
        assert_eq!(s.emoji.as_deref(), Some("😀"));
        assert_eq!(s.format, StickerFormat::Webp);
        assert_eq!(s.file.file_id, Some(8));
        assert_eq!(s.file.unique_id.as_deref(), Some("u8"));
        assert!(s.file.is_durable());
    }

    #[test]
    fn parses_unknown_sticker_format_as_other() {
        let raw = STICKER_WEBP.replace("\"stickerFormatWebp\"", "\"stickerFormatNewVariant\"");
        assert_eq!(
            stick(&raw).format,
            StickerFormat::Other("stickerFormatNewVariant".into())
        );
    }

    #[test]
    fn sticker_format_variants_tgs_and_webm() {
        let tgs = STICKER_WEBP.replace("\"stickerFormatWebp\"", "\"stickerFormatTgs\"");
        assert_eq!(stick(&tgs).format, StickerFormat::Tgs);
        let webm = STICKER_WEBP.replace("\"stickerFormatWebp\"", "\"stickerFormatWebm\"");
        assert_eq!(stick(&webm).format, StickerFormat::Webm);
    }

    #[test]
    fn sticker_with_zero_ids_is_valid() {
        let raw = STICKER_WEBP
            .replace("\"id\":\"9007199254740993\"", "\"id\":\"0\"")
            .replace("\"set_id\":\"123456789012345\"", "\"set_id\":\"0\"");
        let s = stick(&raw);
        assert_eq!(s.id, 0);
        assert_eq!(s.set_id, 0);
    }

    #[test]
    fn empty_emoji_is_none() {
        let raw = STICKER_WEBP.replace("\"emoji\":\"😀\"", "\"emoji\":\"\"");
        assert_eq!(stick(&raw).emoji, None);
    }

    #[test]
    fn unsupported_content_type_is_distinct() {
        for raw in [
            r#"{"@type":"message","id":1,"chat_id":1,"content":{"@type":"messagePhoto"}}"#,
            r#"{"@type":"message","id":1,"chat_id":1,"content":{"@type":"messageDocument"}}"#,
            r#"{"@type":"message","id":1,"chat_id":1,"content":{"@type":"messageText","text":{"@type":"formattedText","text":"hi","entities":[]}}}"#,
        ] {
            assert_eq!(parse_media(&v(raw)), MediaParse::Unsupported, "raw: {raw}");
        }
    }

    #[test]
    fn malformed_metadata_is_distinct_from_unsupported() {
        // Recognized type but missing `animation`.
        assert_eq!(
            parse_media(&v(
                r#"{"@type":"message","id":1,"chat_id":1,"content":{"@type":"messageAnimation"}}"#
            )),
            MediaParse::Malformed
        );
        // Recognized type but missing width.
        let anim_no_width = r#"{
            "@type":"message","id":1,"chat_id":1,
            "content":{"@type":"messageAnimation","animation":{"@type":"animation","height":10}}
        }"#;
        assert_eq!(parse_media(&v(anim_no_width)), MediaParse::Malformed);
        // Sticker missing `format`.
        let stick_no_format = r#"{
            "@type":"message","id":1,"chat_id":1,
            "content":{"@type":"messageSticker","sticker":{"@type":"sticker","id":"1","set_id":"1","width":1,"height":1}}
        }"#;
        assert_eq!(parse_media(&v(stick_no_format)), MediaParse::Malformed);
    }

    #[test]
    fn missing_source_or_content_is_malformed() {
        assert_eq!(
            parse_media(&v(
                r#"{"@type":"message","id":1,"content":{"@type":"messagePhoto"}}"#
            )),
            MediaParse::Malformed
        );
        assert_eq!(
            parse_media(&v(
                r#"{"@type":"message","chat_id":1,"content":{"@type":"messagePhoto"}}"#
            )),
            MediaParse::Malformed
        );
        assert_eq!(
            parse_media(&v(r#"{"@type":"message","id":1,"chat_id":1}"#)),
            MediaParse::Malformed
        );
        assert_eq!(
            parse_media(&v(r#"{"@type":"message","id":1,"chat_id":1,"content":{}}"#)),
            MediaParse::Malformed
        );
    }

    #[test]
    fn invalid_numeric_fields_are_malformed() {
        let bad_id = STICKER_WEBP.replace("\"id\":\"9007199254740993\"", "\"id\":\"abc\"");
        assert_eq!(parse_media(&v(&bad_id)), MediaParse::Malformed);
        let bad_width = ANIMATION.replace("\"width\":240", "\"width\":\"wide\"");
        assert_eq!(parse_media(&v(&bad_width)), MediaParse::Malformed);
    }

    #[test]
    fn out_of_range_int53_ids_are_malformed() {
        // One past the safe-integer range for the message id.
        let raw = r#"{"@type":"message","id":9007199254740992,"chat_id":5,"content":{"@type":"messagePhoto"}}"#;
        assert_eq!(parse_media(&v(raw)), MediaParse::Malformed);
        // Out-of-range chat id.
        let raw = r#"{"@type":"message","id":5,"chat_id":9007199254740992,"content":{"@type":"messagePhoto"}}"#;
        assert_eq!(parse_media(&v(raw)), MediaParse::Malformed);
        // String ids are rejected for int53.
        let raw = r#"{"@type":"message","id":"5","chat_id":5,"content":{"@type":"messagePhoto"}}"#;
        assert_eq!(parse_media(&v(raw)), MediaParse::Malformed);
    }

    #[test]
    fn in_range_negative_chat_id_parses() {
        let raw = STICKER_WEBP.replace("\"chat_id\":5", "\"chat_id\":-5");
        let s = stick(&raw);
        assert_eq!(s.source.chat_id, -5);
        assert_eq!(s.source.message_id, 17);
    }

    #[test]
    fn non_positive_file_id_is_not_stored() {
        let raw = r#"{"@type":"message","id":1,"chat_id":1,"content":{"@type":"messageSticker","sticker":{"@type":"sticker","id":"1","set_id":"1","width":1,"height":1,"format":{"@type":"stickerFormatWebp"},"sticker":{"@type":"file","id":0,"size":1,"local":{"@type":"localFile","path":"/tmp/s"},"remote":{"@type":"remoteFile","id":"r","unique_id":"u"}}}}}"#;
        let s = stick(raw);
        assert_eq!(s.file.file_id, None);
        assert!(s.file.is_durable());
    }

    #[test]
    fn missing_remote_leaves_render_only_metadata() {
        let raw = r#"{
            "@type":"message","id":1,"chat_id":1,
            "content":{"@type":"messageAnimation",
                "animation":{"@type":"animation","duration":1,"width":10,"height":10,"mime_type":"image/gif","file_name":"a.gif",
                    "animation":{"@type":"file","id":9,"size":1,"local":{"@type":"localFile","path":"/tmp/a"},"remote":{"@type":"remoteFile","id":"","unique_id":""}}}
            }
        }"#;
        let a = anim(raw);
        assert_eq!(a.file.file_id, Some(9));
        assert_eq!(a.file.remote_id, None);
        assert_eq!(a.file.unique_id, None);
        assert!(!a.file.is_durable());
        assert_eq!(a.file.transient_id(), None);
    }

    #[test]
    fn transient_remote_id_is_kept_separately() {
        let raw = ANIMATION.replace("\"unique_id\":\"unique-cat\"", "\"unique_id\":\"\"");
        let a = anim(&raw);
        assert!(!a.file.is_durable());
        assert_eq!(a.file.transient_id(), Some("remote-42"));
        assert_eq!(a.file.unique_id, None);
    }

    #[test]
    fn absent_file_object_is_tolerated() {
        let raw = r#"{
            "@type":"message","id":1,"chat_id":1,
            "content":{"@type":"messageSticker",
                "sticker":{"@type":"sticker","id":"1","set_id":"2","width":1,"height":1,"format":{"@type":"stickerFormatWebp"}}
            }
        }"#;
        let s = stick(raw);
        assert_eq!(s.file, FileRef::default());
        assert!(!s.file.is_durable());
    }

    #[test]
    fn secret_animation_is_marked() {
        let raw = ANIMATION.replace("\"is_secret\":false", "\"is_secret\":true");
        let m = match parse_media(&v(&raw)) {
            MediaParse::Media(Media::Animation(a)) => Media::Animation(a),
            other => panic!("expected animation, got {other:?}"),
        };
        assert!(m.is_secret());
        let m = match parse_media(&v(STICKER_WEBP)) {
            MediaParse::Media(x) => x,
            other => panic!("expected media, got {other:?}"),
        };
        assert!(!m.is_secret());
    }

    #[test]
    fn missing_is_secret_defaults_to_secret() {
        let raw = ANIMATION.replace(",\n            \"is_secret\":false", "");
        let m = match parse_media(&v(&raw)) {
            MediaParse::Media(Media::Animation(a)) => Media::Animation(a),
            other => panic!("expected animation, got {other:?}"),
        };
        assert!(
            m.is_secret(),
            "missing is_secret must fail closed to secret"
        );
    }

    #[test]
    fn save_signals_require_explicit_can_be_saved() {
        assert!(parse_save_signals(&v(ANIMATION)).message_eligible());
        let no_can = ANIMATION.replace("\"can_be_saved\":true,", "");
        assert!(!parse_save_signals(&v(&no_can)).message_eligible());
        let false_can = ANIMATION.replace("\"can_be_saved\":true", "\"can_be_saved\":false");
        assert!(!parse_save_signals(&v(&false_can)).message_eligible());
        // Wrong-typed can_be_saved fails closed to not eligible.
        let str_can = ANIMATION.replace("\"can_be_saved\":true", "\"can_be_saved\":\"true\"");
        assert!(!parse_save_signals(&v(&str_can)).message_eligible());
    }

    #[test]
    fn save_signals_gate_expiry_and_ephemeral() {
        let sd = ANIMATION.replace("\"self_destruct_in\":0.0", "\"self_destruct_in\":30.0");
        let sig = parse_save_signals(&v(&sd));
        assert!(sig.expiring);
        assert!(!sig.message_eligible());

        // Present self_destruct_type is ineligible even before the timer starts.
        let sdt = ANIMATION.replace(
            "\"ephemeral_message_id\":0,",
            "\"ephemeral_message_id\":0,\"self_destruct_type\":{\"@type\":\"messageSelfDestructType\"},",
        );
        assert!(!parse_save_signals(&v(&sdt)).message_eligible());

        // Auto-delete scheduled.
        let ad = ANIMATION.replace("\"auto_delete_in\":0.0", "\"auto_delete_in\":60.0");
        assert!(!parse_save_signals(&v(&ad)).message_eligible());

        // Missing countdown timers fail closed to expiring.
        let no_timers = ANIMATION
            .replace("\"self_destruct_in\":0.0,", "")
            .replace("\"auto_delete_in\":0.0,", "");
        assert!(parse_save_signals(&v(&no_timers)).expiring);

        // Ephemeral content present.
        let ep = ANIMATION.replace(
            "\"ephemeral_message_id\":0,",
            "\"ephemeral_message_id\":7,\"ephemeral_content\":{\"@type\":\"ephemeralMessageContent\",\"can_be_saved\":true,\"content\":{\"@type\":\"messageAnimation\",\"animation\":{\"@type\":\"animation\",\"duration\":1,\"width\":10,\"height\":10}}},",
        );
        let sig = parse_save_signals(&v(&ep));
        assert!(sig.ephemeral);
        assert!(!sig.message_eligible());

        let no_ephemeral_id = ANIMATION.replace("\"ephemeral_message_id\":0,", "");
        assert!(!parse_save_signals(&v(&no_ephemeral_id)).message_eligible());
        let wrong_id = ANIMATION.replace(
            "\"ephemeral_message_id\":0",
            "\"ephemeral_message_id\":\"0\"",
        );
        assert!(!parse_save_signals(&v(&wrong_id)).message_eligible());
    }

    #[test]
    fn save_properties_fail_closed_on_missing_wrong_type_and_wrong_flags() {
        // Valid messageProperties allows reuse.
        let props = parse_save_properties(&v(r#"{
            "@type":"messageProperties",
            "can_be_saved":true,
            "has_protected_content_by_current_user":false,
            "has_protected_content_by_other_user":false
        }"#));
        assert!(props.allows_reuse());

        // Missing fields default to the fail-closed outcome.
        let empty = parse_save_properties(&v(r#"{"@type":"messageProperties"}"#));
        assert!(!empty.allows_reuse());
        assert!(!empty.can_be_saved);
        assert!(empty.protected_by_current_user);
        assert!(empty.protected_by_other_user);

        // Missing protection flags cannot be trusted: fail closed.
        let missing_prot =
            parse_save_properties(&v(r#"{"@type":"messageProperties","can_be_saved":true}"#));
        assert!(!missing_prot.allows_reuse());

        // Wrong object type -> fail closed.
        let wrong = parse_save_properties(&v(r#"{"@type":"error","code":404}"#));
        assert!(!wrong.allows_reuse());

        // Wrong-typed flags -> fail closed.
        let str_flags = parse_save_properties(&v(r#"{
            "@type":"messageProperties",
            "can_be_saved":"true",
            "has_protected_content_by_current_user":"false",
            "has_protected_content_by_other_user":"false"
        }"#));
        assert!(!str_flags.allows_reuse());

        // A protection flag set means not reusable.
        let protected = parse_save_properties(&v(r#"{
            "@type":"messageProperties",
            "can_be_saved":true,
            "has_protected_content_by_current_user":true,
            "has_protected_content_by_other_user":false
        }"#));
        assert!(!protected.allows_reuse());
    }

    fn matching_fresh() -> Option<FreshProperties> {
        Some(FreshProperties {
            source: MediaSource {
                chat_id: 123456789012345,
                message_id: 9007199254740991,
            },
            props: SaveProperties {
                can_be_saved: true,
                protected_by_current_user: false,
                protected_by_other_user: false,
            },
        })
    }

    #[test]
    fn reusable_ref_authorizes_when_all_gates_pass() {
        let m = Media::Animation(anim(ANIMATION));
        let signals = parse_save_signals(&v(ANIMATION));
        let r = m.reusable_ref(&signals, matching_fresh());
        let r = r.expect("expected a reusable ref");
        assert_eq!(r.source.chat_id, 123456789012345);
        assert_eq!(r.source.message_id, 9007199254740991);
        assert_eq!(r.kind, MediaKind::Animation);
        assert_eq!(r.unique_id, "unique-cat");
    }

    #[test]
    fn reusable_ref_requires_fresh_properties() {
        let m = Media::Animation(anim(ANIMATION));
        let signals = parse_save_signals(&v(ANIMATION));
        assert_eq!(m.reusable_ref(&signals, None), None);
    }

    #[test]
    fn reusable_ref_rejects_signal_source_mismatch() {
        let m = Media::Animation(anim(ANIMATION));
        // Signals parsed from a different message (sticker source) must be rejected.
        let other_signals = parse_save_signals(&v(STICKER_WEBP));
        assert_eq!(m.reusable_ref(&other_signals, matching_fresh()), None);
    }

    #[test]
    fn reusable_ref_rejects_mismatched_fresh_source() {
        let m = Media::Animation(anim(ANIMATION));
        let signals = parse_save_signals(&v(ANIMATION));
        let wrong = FreshProperties {
            source: MediaSource {
                chat_id: 1,
                message_id: 2,
            },
            props: SaveProperties {
                can_be_saved: true,
                protected_by_current_user: false,
                protected_by_other_user: false,
            },
        };
        assert_eq!(m.reusable_ref(&signals, Some(wrong)), None);
    }

    #[test]
    fn reusable_ref_rejects_protection_and_can_not_saved() {
        let m = Media::Animation(anim(ANIMATION));
        let signals = parse_save_signals(&v(ANIMATION));
        let mut props = SaveProperties {
            can_be_saved: true,
            protected_by_current_user: false,
            protected_by_other_user: false,
        };

        props.can_be_saved = false;
        assert_eq!(
            m.reusable_ref(
                &signals,
                Some(FreshProperties {
                    source: m.source(),
                    props: props.clone(),
                })
            ),
            None
        );

        props.can_be_saved = true;
        props.protected_by_current_user = true;
        assert_eq!(
            m.reusable_ref(
                &signals,
                Some(FreshProperties {
                    source: m.source(),
                    props: props.clone(),
                })
            ),
            None
        );

        props.protected_by_current_user = false;
        props.protected_by_other_user = true;
        assert_eq!(
            m.reusable_ref(
                &signals,
                Some(FreshProperties {
                    source: m.source(),
                    props,
                })
            ),
            None
        );
    }

    #[test]
    fn reusable_ref_rejects_secret_animation_and_missing_durable_ref() {
        let signals = parse_save_signals(&v(ANIMATION));

        let secret = ANIMATION.replace("\"is_secret\":false", "\"is_secret\":true");
        let sm = match parse_media(&v(&secret)) {
            MediaParse::Media(x) => x,
            other => panic!("expected media, got {other:?}"),
        };
        let fm = matching_fresh().map(|mut f| {
            f.source = sm.source();
            f
        });
        assert_eq!(sm.reusable_ref(&signals, fm), None);

        let st = Media::Sticker(stick(STICKER_WEBP));
        let st_signals = parse_save_signals(&v(STICKER_WEBP));
        let sfresh = Some(FreshProperties {
            source: st.source(),
            props: SaveProperties {
                can_be_saved: true,
                protected_by_current_user: false,
                protected_by_other_user: false,
            },
        });
        let r = st.reusable_ref(&st_signals, sfresh);
        let r = r.expect("sticker should authorize");
        assert_eq!(r.kind, MediaKind::Sticker);

        let no_durable = ANIMATION.replace("\"unique_id\":\"unique-cat\"", "\"unique_id\":\"\"");
        let m2 = match parse_media(&v(&no_durable)) {
            MediaParse::Media(x) => x,
            other => panic!("expected media, got {other:?}"),
        };
        assert_eq!(m2.reusable_ref(&signals, matching_fresh()), None);
    }
}
