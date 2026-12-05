//! Composer media draft + album request builder (backend logic; no UI).
//!
//! This is a self-contained, headless slice for the **composer media lane**: it owns a bounded
//! draft of up to [`DEFAULT_MAX_ALBUM_ITEMS`] attachments for one chat, classifies local files
//! (extension **and** a 16-byte magic header sniff) into Photo/Video/Audio/Document, validates
//! them against a premium-aware size bound, and builds the exact pinned `td_api.tl` requests for
//! `sendMessage` (1 item) or `sendMessageAlbum` (2–10 items).
//!
//! The module never claims delivery and never touches the session/egui. It produces:
//! * validation/classification errors, and
//! * the raw `sendMessage` / `sendMessageAlbum` JSON, tagged under the `fzcm` `@extra` prefix.
//!
//! # Guarantees
//!
//! * **Chat + epoch scoped** — the lead opens a chat via [`ComposeMedia::open_chat`]; switching
//!   chat or advancing auth/epoch discards the draft (and its clipboard temp directory).
//! * **Fail-closed classification** — a file whose extension and magic header disagree is sent as
//!   a **Document** (never guessed). A file that cannot be read is rejected as `Unreadable`.
//! * **Exact album mixing** — the builder rejects an invalid album mix explicitly (photos+videos
//!   may mix; audio only with audio; documents only with documents) instead of guessing; the
//!   caption is attached to the **first** item only, and `show_caption_above_media` is fixed to
//!   `false` everywhere (the album constraint that all items share the same value).
//! * **No optimistic state** — no item state is mutated by a TDLib reply here; success/failure is
//!   reported by the controller only as a `Sent`/`Failed` command for the lead to react to.
//!
//! # Clipboard images
//!
//! [`ComposeDraft::add_clipboard_image`] takes an `arboard::ImageData` (width/height/RGBA),
//! rejects a zero dimension or an over-`max_image_pixels` (40 MP) image, and encodes it as PNG
//! into a private 0700 temp dir owned by the draft. The directory is removed on draft drop,
//! [`ComposeDraft::clear`], or when the controller resets for a chat/auth change.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! inputMessagePhoto photo:inputPhoto caption:formattedText show_caption_above_media:Bool
//!     self_destruct_type:MessageSelfDestructType has_spoiler:Bool = InputMessageContent;   // :7093
//! inputMessageVideo video:inputVideo caption:formattedText show_caption_above_media:Bool
//!     self_destruct_type:MessageSelfDestructType has_spoiler:Bool = InputMessageContent;   // :7104
//! inputMessageAnimation animation:inputAnimation caption:formattedText
//!     show_caption_above_media:Bool has_spoiler:Bool = InputMessageContent;               // :7067
//! inputMessageAudio audio:inputAudio caption:formattedText = InputMessageContent;         // :7072
//! inputMessageDocument document:inputDocument caption:formattedText = InputMessageContent; // :7077
//! inputPhoto photo:InputFile thumbnail:inputThumbnail video:InputFile
//!     added_sticker_file_ids:vector<int32> width:int32 height:int32 = InputPhoto;          // :6808
//! inputVideo video:InputFile thumbnail:inputThumbnail cover:InputFile start_timestamp:int32
//!     added_sticker_file_ids:vector<int32> duration:int32 width:int32 height:int32
//!     supports_streaming:Bool = InputVideo;                                               // :6827
//! inputAudio audio:InputFile album_cover_thumbnail:inputThumbnail duration:int32
//!     title:string performer:string = InputAudio;                                         // :6793
//! inputDocument document:InputFile thumbnail:inputThumbnail
//!     disable_content_type_detection:Bool = InputDocument;                                // :6799
//! inputFileLocal path:string = InputFile;                                                 // :361
//! sendMessage chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!     options:messageSendOptions reply_markup:ReplyMarkup
//!     input_message_content:InputMessageContent = Message;
//! sendMessageAlbum chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!     options:messageSendOptions input_message_contents:vector<InputMessageContent> = Messages; // :13806
//! ```
//!
//! The lead registers `pub mod compose_media;` and wires the controller; this module keeps no
//! state beyond its own draft.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use arboard::ImageData;
use image::ExtendedColorType;
use image::ImageEncoder;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::attachment_send;
use super::mini_apps::Epoch;

// ---------------------------------------------------------------------- tag

/// Prefix for every `@extra` token this module generates. The lead routes raw replies whose
/// `@extra` begins with this prefix to [`ComposeMedia::on_reply`].
///
/// Chosen to be neither a prefix of, nor prefixed by, any other `fz…` tag in the crate (see
/// [`tests::tag_prefixes_do_not_collide`]).
pub const TOKEN_PREFIX: &str = "fzmd";

/// Whether `extra` is one of this module's own `fzcm` correlation tags.
pub fn is_compose_media_extra(extra: &str) -> bool {
    extra
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

// ------------------------------------------------------------------ bounds

/// Default maximum number of items in one album/composer draft.
pub const DEFAULT_MAX_ALBUM_ITEMS: usize = 10;
/// Default maximum pixel count for a pasted clipboard image (40 megapixels).
pub const DEFAULT_MAX_IMAGE_PIXELS: u64 = 40_000_000;
/// Default maximum caption length (characters).
pub const DEFAULT_MAX_CAPTION_CHARS: usize = 1024;
/// Default maximum file-name length (characters).
pub const DEFAULT_MAX_NAME_CHARS: usize = 255;
/// Default timeout for an outstanding send before the controller reports a failure.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounded limits for the composer draft.
#[derive(Debug, Clone, Copy)]
pub struct ComposeLimits {
    /// Maximum accepted file size (bytes), resolved from the premium status.
    pub max_bytes: u64,
    /// Maximum accepted clipboard image area (pixels).
    pub max_image_pixels: u64,
    /// Maximum number of items in a single draft/album.
    pub max_items: usize,
    /// Maximum accepted file-name length (characters).
    pub max_name_chars: usize,
    /// Maximum accepted caption length (characters).
    pub max_caption_chars: usize,
}

impl Default for ComposeLimits {
    fn default() -> Self {
        Self {
            max_bytes: attachment_send::BASE_MAX_BYTES,
            max_image_pixels: DEFAULT_MAX_IMAGE_PIXELS,
            max_items: DEFAULT_MAX_ALBUM_ITEMS,
            max_name_chars: DEFAULT_MAX_NAME_CHARS,
            max_caption_chars: DEFAULT_MAX_CAPTION_CHARS,
        }
    }
}

impl ComposeLimits {}

// -------------------------------------------------------------------- kinds

/// The kind of a composed media item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Photo,
    Video,
    Audio,
    Document,
}

/// The concrete container detected by the 16-byte magic header sniff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Jpeg,
    Png,
    Gif,
    WebP,
    Mp4,
    Mov,
    WebM,
    Mkv,
    Mp3,
    Ogg,
    Flac,
    M4a,
}

impl Container {
    /// The `ItemKind` implied by a detected container.
    fn magic_kind(self) -> ItemKind {
        match self {
            Container::Jpeg | Container::Png | Container::WebP => ItemKind::Photo,
            Container::Gif | Container::Mp4 | Container::Mov | Container::WebM | Container::Mkv => {
                ItemKind::Video
            }
            Container::Mp3 | Container::Ogg | Container::Flac | Container::M4a => ItemKind::Audio,
        }
    }
}

// --------------------------------------------------------------------- item

/// One composed attachment. The fields are intentionally all `pub` so the lead can read any of
/// them for UI; mutation happens only through the draft methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeItem {
    pub kind: ItemKind,
    /// The container detected by magic sniffing, if any. `None` for a Document fallback or when
    /// the header is unknown/empty.
    pub container: Option<Container>,
    /// The local path to upload.
    pub path: PathBuf,
    /// The user-visible file name (basename).
    pub file_name: String,
    /// The confirmed on-disk size in bytes.
    pub size: u64,
    /// Media width (photo/video/animation), 0 if unknown.
    pub width: i32,
    /// Media height (photo/video/animation), 0 if unknown.
    pub height: i32,
    /// Media duration in seconds (video/animation/audio), 0 if unknown.
    pub duration: i32,
    /// Send-as-file: a photo/video is uploaded as a Document instead of its media type.
    pub send_as_file: bool,
    /// Spoiler (photo/video only; ignored for audio/document). Only meaningful while the item
    /// remains its media type (i.e. not send-as-file).
    pub spoiler: bool,
}

impl ComposeItem {
    /// The kind that will actually be sent after the send-as-file toggle is applied. A
    /// photo/video with `send_as_file` becomes a Document.
    pub fn effective_kind(&self) -> ItemKind {
        if self.send_as_file && matches!(self.kind, ItemKind::Photo | ItemKind::Video) {
            ItemKind::Document
        } else {
            self.kind
        }
    }

    /// Whether this video is a GIF (sent as an animation, never as an `inputMessageVideo`).
    pub fn is_animation(&self) -> bool {
        self.kind == ItemKind::Video && self.container == Some(Container::Gif)
    }

    /// Whether this item is serialized as an `inputMessageAnimation` (a GIF that is **not** toggled
    /// to send-as-file). `sendMessageAlbum` only accepts audio/document/photo/video, so an animation
    /// can never be an album member and forces the draft to be split into individual
    /// `sendMessage`s (see [`ComposeDraft::build_requests`]).
    pub fn emits_animation(&self) -> bool {
        self.is_animation() && !self.send_as_file
    }
}

/// The fully classified outcome of a local file (metadata + magic + media probes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedFile {
    pub file_name: String,
    pub size: u64,
    pub kind: ItemKind,
    pub container: Option<Container>,
    pub width: i32,
    pub height: i32,
    pub duration: i32,
}

// ------------------------------------------------------------------- error

/// Why a composer draft/operation is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeError {
    /// The draft has no items.
    Empty,
    /// The draft is over the item cap.
    TooManyItems { count: usize, max: usize },
    /// A file validation error from [`attachment_send::validate_local_file`].
    Validation(attachment_send::ValidationError),
    /// A file exists and is a regular file but cannot be opened/read.
    Unreadable,
    /// The caption exceeds the character bound.
    CaptionTooLong { chars: usize, max_chars: usize },
    /// A pasted clipboard image is over the megapixel bound.
    ImageTooLarge {
        width: u32,
        height: u32,
        max_pixels: u64,
    },
    /// A pasted clipboard image has a zero dimension.
    ZeroDimension,
    /// An album would mix incompatible groups.
    InvalidMix { groups: Vec<&'static str> },
    /// The draft's clipboard temp directory could not be created.
    TempDir,
    /// Encoding the pasted image to PNG failed.
    Encode { message: String },
    /// The file path is not valid UTF-8, which `inputFileLocal` requires.
    NonUtf8Path { path: PathBuf },
}

impl std::fmt::Display for ComposeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ComposeError::Empty => write!(f, "Add at least one attachment."),
            ComposeError::TooManyItems { count, max } => {
                write!(f, "Too many attachments ({count}); limit is {max}.")
            }
            ComposeError::Validation(e) => write!(f, "{e}"),
            ComposeError::Unreadable => write!(f, "The file cannot be read."),
            ComposeError::CaptionTooLong { chars, max_chars } => {
                write!(f, "Caption is {chars} characters; limit is {max_chars}.")
            }
            ComposeError::ImageTooLarge {
                width,
                height,
                max_pixels,
            } => write!(
                f,
                "Pasted image is {width}×{height} pixels; limit is {max_pixels} pixels."
            ),
            ComposeError::ZeroDimension => write!(f, "Pasted image has no size."),
            ComposeError::InvalidMix { groups } => {
                write!(f, "Cannot group these in one album: {groups:?}.")
            }
            ComposeError::TempDir => write!(f, "Could not create a temporary folder."),
            ComposeError::Encode { message } => {
                write!(f, "Could not encode pasted image: {message}.")
            }
            ComposeError::NonUtf8Path { path } => {
                write!(f, "That file path isn't valid text: {}.", path.display())
            }
        }
    }
}

// ------------------------------------------------------------- classification

/// Best-effort read of the first `len` bytes of `path`.
fn read_head(path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; len];
    let mut count = 0;
    while count < len {
        let n = file.read(&mut buf[count..])?;
        if n == 0 {
            break;
        }
        count += n;
    }
    buf.truncate(count);
    Ok(buf)
}

/// A 16-byte magic-header sniff. Returns `None` when the bytes are not a known container.
fn sniff(bytes: &[u8]) -> Option<Container> {
    let b = bytes;
    if b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return Some(Container::Jpeg);
    }
    if b.len() >= 8 && b[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(Container::Png);
    }
    if b.len() >= 6 && (&b[0..6] == b"GIF87a" || &b[0..6] == b"GIF89a") {
        return Some(Container::Gif);
    }
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some(Container::WebP);
    }
    if b.len() >= 12 && &b[4..8] == b"ftyp" {
        let brand = &b[8..12];
        if brand == b"M4A " || brand == b"M4B " || brand == b"M4P " {
            return Some(Container::M4a);
        }
        if brand == b"qt  " {
            return Some(Container::Mov);
        }
        return Some(Container::Mp4);
    }
    if b.len() >= 4 && b[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        // EBML container (WebM or Matroska). Prefer the detected DocType when it appears in the
        // small header window; otherwise default to Matroska (a safe video fallback).
        let s = String::from_utf8_lossy(b);
        if s.contains("webm") {
            return Some(Container::WebM);
        }
        if s.contains("matroska") {
            return Some(Container::Mkv);
        }
        return Some(Container::Mkv);
    }
    if b.len() >= 3 && &b[0..3] == b"ID3" {
        return Some(Container::Mp3);
    }
    if b.len() >= 2 && b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        return Some(Container::Mp3);
    }
    if b.len() >= 4 && &b[0..4] == b"OggS" {
        return Some(Container::Ogg);
    }
    if b.len() >= 4 && b[0..4] == [0x66, 0x4C, 0x61, 0x43] {
        return Some(Container::Flac);
    }
    None
}

/// The `ItemKind` suggested by the file extension, if it is a known media extension.
fn kind_from_extension(path: &Path) -> Option<ItemKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" => Some(ItemKind::Photo),
        "gif" | "mp4" | "mov" | "webm" | "mkv" => Some(ItemKind::Video),
        "mp3" | "ogg" | "flac" | "m4a" => Some(ItemKind::Audio),
        _ => None,
    }
}

/// Combine the extension hint with the magic sniff. A disagreement is a **Document** (fail
/// closed); an absent signal on either side falls back to the available one.
fn combine_kind(ext: Option<ItemKind>, magic: Option<ItemKind>) -> ItemKind {
    match (ext, magic) {
        (Some(ext_kind), Some(magic_kind)) if ext_kind == magic_kind => ext_kind,
        (Some(_), Some(_)) => ItemKind::Document,
        (Some(ext_kind), None) => ext_kind,
        (None, Some(magic_kind)) => magic_kind,
        (None, None) => ItemKind::Document,
    }
}

/// A best-effort media header probe (dimensions + duration).
struct ProbeMeta {
    width: i32,
    height: i32,
    duration: i32,
}

/// The ffprobe binary, chosen by precedence: `FUZZYGRAM_FFPROBE`, else the sibling
/// `ffprobe` of an env-set `FUZZYGRAM_FFMPEG` (when that sibling is a file), else a
/// bundled `ffprobe` next to the executable, else the sibling of
/// [`super::voice_record::ffmpeg_path`], else `/usr/bin/ffprobe`. A user-chosen
/// `ffmpeg` is never paired with a different `ffprobe`.
fn ffprobe_path() -> PathBuf {
    let ffprobe_env = std::env::var_os("FUZZYGRAM_FFPROBE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let ffmpeg_env = std::env::var_os("FUZZYGRAM_FFMPEG")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let bundled = crate::telegram::app_paths::bundled_ffprobe();
    let resolved = super::voice_record::ffmpeg_path();
    super::voice_record::pick_ffprobe(
        ffprobe_env.as_deref(),
        ffmpeg_env.as_deref(),
        bundled.as_deref(),
        &resolved,
    )
    .unwrap_or_else(|| PathBuf::from("/usr/bin/ffprobe"))
}

/// Maximum bytes we read from ffprobe's stdout. ffprobe metadata is a few hundred bytes for a
/// single entry, so this is a defensive ceiling against pathological output, never a real limit.
const MAX_FFPROBE_OUTPUT: usize = 256 * 1024;
/// Hard cap on ffprobe runtime so a hung probe never blocks a send or the UI thread. On timeout the
/// child is killed and reaped so no zombie process remains.
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Probe media metadata via ffprobe. **Never fails**: returns `None` when ffprobe is absent, fails,
/// hangs (killed after [`FFPROBE_TIMEOUT`]), or yields nothing usable. Used for video dims/duration
/// and audio duration.
///
/// The probe is bounded in every way: a `-protocol_whitelist file` forbids network/demuxer
/// probing, stdout is read up to [`MAX_FFPROBE_OUTPUT`], and a hard timeout kills/reaps the child.
fn probe_meta(path: &Path) -> Option<ProbeMeta> {
    let ffprobe = ffprobe_path();
    if !ffprobe.is_file() {
        return None;
    }
    let mut child = ProcessCommand::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "json",
            "-protocol_whitelist",
            "file",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Poll for exit with a bounded deadline; on timeout kill and reap.
    let deadline = Instant::now() + FFPROBE_TIMEOUT;
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait(); // reap so no zombie is left behind
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    if !status.success() {
        return None;
    }
    // Read at most MAX_FFPROBE_OUTPUT bytes of stdout (bounded; never unbounded).
    use std::io::Read;
    let mut buf = Vec::with_capacity(MAX_FFPROBE_OUTPUT.min(4096));
    if let Some(stdout) = child.stdout.take() {
        let mut limited = stdout.take(MAX_FFPROBE_OUTPUT as u64);
        let _ = limited.read_to_end(&mut buf);
    }
    let v: Value = serde_json::from_slice(&buf).ok()?;
    let width = v
        .pointer("/streams/0/width")
        .and_then(Value::as_i64)
        .map(|n| n.clamp(0, i32::MAX as i64) as i32)
        .unwrap_or(0);
    let height = v
        .pointer("/streams/0/height")
        .and_then(Value::as_i64)
        .map(|n| n.clamp(0, i32::MAX as i64) as i32)
        .unwrap_or(0);
    let duration = v
        .pointer("/format/duration")
        .and_then(|d| {
            d.as_f64()
                .or_else(|| d.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .map(|d| d.max(0.0).round() as i32)
        .unwrap_or(0);
    Some(ProbeMeta {
        width,
        height,
        duration,
    })
}

/// Best-effort image dimensions (header-only, never decodes the full image). `None` when the
/// file is not an image we can read.
fn read_dims(path: &Path) -> Option<(u32, u32)> {
    let reader = image::ImageReader::open(path).ok()?;
    let reader = reader.with_guessed_format().ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    Some((w, h))
}

/// `ffprobe`-based media metadata, or `None` when unavailable.
fn probe_dims_and_duration(
    kind: ItemKind,
    container: Option<Container>,
    path: &Path,
) -> (i32, i32, i32) {
    match kind {
        ItemKind::Photo => {
            let (w, h) = read_dims(path).unwrap_or((0, 0));
            (w as i32, h as i32, 0)
        }
        ItemKind::Video if container == Some(Container::Gif) => {
            let (w, h) = read_dims(path).unwrap_or((0, 0));
            (w as i32, h as i32, 0)
        }
        ItemKind::Video => probe_meta(path)
            .map(|m| (m.width, m.height, m.duration))
            .unwrap_or((0, 0, 0)),
        ItemKind::Audio => probe_meta(path)
            .map(|m| (0, 0, m.duration))
            .unwrap_or((0, 0, 0)),
        ItemKind::Document => (0, 0, 0),
    }
}

/// Classify a local file (metadata + magic + media probes). Safe to call on any thread; this is
/// the documented **worker contract**: run it off the UI thread, then feed the result in via
/// [`ComposeDraft::add_path`].
pub fn classify_path(path: &Path, limits: ComposeLimits) -> Result<ClassifiedFile, ComposeError> {
    let file_limits = attachment_send::FileLimits {
        max_bytes: limits.max_bytes,
        max_name_chars: limits.max_name_chars,
        max_caption_chars: limits.max_caption_chars,
    };
    let meta = attachment_send::validate_local_file(path, file_limits)
        .map_err(ComposeError::Validation)?;
    let head = read_head(path, 16).map_err(|_| ComposeError::Unreadable)?;
    let container = sniff(&head);
    let ext_kind = kind_from_extension(path);
    let magic_kind = container.map(Container::magic_kind);
    let kind = combine_kind(ext_kind, magic_kind);
    let (width, height, duration) = probe_dims_and_duration(kind, container, path);
    Ok(ClassifiedFile {
        file_name: meta.file_name,
        size: meta.bytes,
        kind,
        container,
        width,
        height,
        duration,
    })
}

// -------------------------------------------------------------------- draft

/// Bounded composition state for one chat. Owns the optional clipboard temp dir; it is removed
/// on drop/clear, so a pasted image never leaks to disk.
pub struct ComposeDraft {
    limits: ComposeLimits,
    items: Vec<ComposeItem>,
    caption: String,
    clipboard_dir: Option<TempDir>,
    /// Monotonic counter for clipboard temp-file names. Never reused within a draft, so each pasted
    /// image owns a unique file even after items are removed (a pattern like paste/remove/paste must
    /// not overwrite the earlier image's bytes on disk).
    clipboard_counter: u64,
}

impl ComposeDraft {
    /// A blank draft under `limits`.
    pub fn new(limits: ComposeLimits) -> Self {
        Self {
            limits,
            items: Vec::new(),
            caption: String::new(),
            clipboard_dir: None,
            clipboard_counter: 0,
        }
    }

    /// The draft bounds.
    pub fn limits(&self) -> &ComposeLimits {
        &self.limits
    }

    /// The ordered items.
    pub fn items(&self) -> &[ComposeItem] {
        &self.items
    }

    /// The number of items currently staged.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no items are staged.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The draft caption. This is attached to the **first** item only when sent.
    pub fn caption(&self) -> &str {
        &self.caption
    }

    /// Set the caption.
    pub fn set_caption(&mut self, caption: impl Into<String>) {
        self.caption = caption.into();
    }

    /// Whether the caption is within the character bound.
    pub fn caption_bounded(&self) -> bool {
        self.caption.chars().count() <= self.limits.max_caption_chars
    }

    /// Classify and stage a local file path. Runs the (cheap) classification **synchronously** on
    /// the caller's thread; to keep the UI thread free for genuinely large files, run
    /// [`classify_path`] on a worker thread and feed the result in via [`add_classified`](Self::add_classified)
    /// instead. Kept as the synchronous fallback (exercised by the unit tests) now that the
    /// session stages files through `add_classified`.
    #[cfg_attr(not(test), allow(dead_code))] // synchronous fallback; the session uses add_classified.
    pub fn add_path(&mut self, path: PathBuf) -> Result<(), ComposeError> {
        if self.items.len() >= self.limits.max_items {
            return Err(ComposeError::TooManyItems {
                count: self.items.len(),
                max: self.limits.max_items,
            });
        }
        let cf = classify_path(&path, self.limits)?;
        self.push_classified(path, cf)
    }

    /// Stage a **pre-classified** local file. This is the safe worker entry: run [`classify_path`] on
    /// a background thread, then call this on the UI thread with the result. No file re-reading or
    /// re-probing happens here; only the item cap and UTF-8 path are validated.
    #[cfg_attr(not(test), allow(dead_code))] // worker entry the session calls once integration lands.
    pub fn add_classified(
        &mut self,
        path: PathBuf,
        cf: ClassifiedFile,
    ) -> Result<(), ComposeError> {
        if self.items.len() >= self.limits.max_items {
            return Err(ComposeError::TooManyItems {
                count: self.items.len(),
                max: self.limits.max_items,
            });
        }
        self.push_classified(path, cf)
    }

    /// Push a classified item after validating the cap and (for `inputFileLocal`) the UTF-8 path.
    fn push_classified(&mut self, path: PathBuf, cf: ClassifiedFile) -> Result<(), ComposeError> {
        if self.items.len() >= self.limits.max_items {
            return Err(ComposeError::TooManyItems {
                count: self.items.len(),
                max: self.limits.max_items,
            });
        }
        if path.to_str().is_none() {
            return Err(ComposeError::NonUtf8Path { path });
        }
        self.items.push(ComposeItem {
            kind: cf.kind,
            container: cf.container,
            path,
            file_name: cf.file_name,
            size: cf.size,
            width: cf.width,
            height: cf.height,
            duration: cf.duration,
            send_as_file: false,
            spoiler: false,
        });
        Ok(())
    }

    /// Stage a pasted clipboard RGBA image. Rejects a zero dimension or an over-limit area, then
    /// encodes it as PNG into the draft's private temp dir (0700).
    pub fn add_clipboard_image(&mut self, image: &ImageData<'_>) -> Result<(), ComposeError> {
        if image.width == 0 || image.height == 0 {
            return Err(ComposeError::ZeroDimension);
        }
        let width = u32::try_from(image.width).map_err(|_| ComposeError::ZeroDimension)?;
        let height = u32::try_from(image.height).map_err(|_| ComposeError::ZeroDimension)?;
        let pixels = width as u64 * height as u64;
        if pixels > self.limits.max_image_pixels {
            return Err(ComposeError::ImageTooLarge {
                width,
                height,
                max_pixels: self.limits.max_image_pixels,
            });
        }
        if self.items.len() >= self.limits.max_items {
            return Err(ComposeError::TooManyItems {
                count: self.items.len(),
                max: self.limits.max_items,
            });
        }
        // A monotonic counter (never `items.len()`, which shrinks on remove) plus an exclusive
        // `create_new` (instead of `File::create`'s truncate) guarantees each paste owns a unique
        // file. A paste/remove/paste sequence must never overwrite an earlier image's bytes.
        let n = self.clipboard_counter;
        self.clipboard_counter += 1;
        let dir = self.ensure_clipboard_dir()?;
        let file_name = format!("clipboard-{n}.png");
        let path = dir.path().join(&file_name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| ComposeError::Encode {
                message: e.to_string(),
            })?;
        let mut writer = BufWriter::new(file);
        image::codecs::png::PngEncoder::new(&mut writer)
            .write_image(
                image.bytes.as_ref(),
                width,
                height,
                ExtendedColorType::Rgba8,
            )
            .map_err(|e| ComposeError::Encode {
                message: e.to_string(),
            })?;
        let _ = writer.flush();
        let size = std::fs::metadata(&path)
            .map(|m| m.len())
            .unwrap_or_default();
        self.items.push(ComposeItem {
            kind: ItemKind::Photo,
            container: Some(Container::Png),
            path,
            file_name,
            size,
            width: width as i32,
            height: height as i32,
            duration: 0,
            send_as_file: false,
            spoiler: false,
        });
        Ok(())
    }

    /// Remove the item at `index`, deleting its clipboard temp file if it lives in the draft's
    /// private temp dir. Returns whether something was removed.
    pub fn remove(&mut self, index: usize) -> bool {
        if index < self.items.len() {
            let item = self.items.remove(index);
            if let Some(dir) = self.clipboard_dir.as_ref()
                && item.path.starts_with(dir.path())
            {
                let _ = std::fs::remove_file(&item.path);
            }
            true
        } else {
            false
        }
    }

    /// Move the item at `from` to `to`. Returns whether the order changed.
    #[cfg_attr(not(test), allow(dead_code))] // reorder affordance; covered by unit tests.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.items.len() || to >= self.items.len() {
            return false;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        true
    }

    /// Toggle send-as-file on the item at `index`.
    pub fn set_send_as_file(&mut self, index: usize, value: bool) -> bool {
        if let Some(item) = self.items.get_mut(index) {
            // Only meaningful for a photo/video, but harmless to store elsewhere.
            item.send_as_file = value;
            true
        } else {
            false
        }
    }

    /// Toggle the spoiler flag on the item at `index`. Stored even on non-photo/video items but
    /// only emitted when the item stays its media type.
    pub fn set_spoiler(&mut self, index: usize, value: bool) -> bool {
        if let Some(item) = self.items.get_mut(index) {
            item.spoiler = value;
            true
        } else {
            false
        }
    }

    /// Drop every item and the caption, removing the clipboard temp dir.
    #[cfg_attr(not(test), allow(dead_code))] // "clear composer" affordance the session may call.
    pub fn clear(&mut self) {
        self.items.clear();
        self.caption.clear();
        self.clipboard_dir = None;
    }

    /// Whether the draft may be dispatched.
    pub fn can_send(&self) -> Result<(), ComposeError> {
        if self.items.is_empty() {
            return Err(ComposeError::Empty);
        }
        if self.items.len() > self.limits.max_items {
            return Err(ComposeError::TooManyItems {
                count: self.items.len(),
                max: self.limits.max_items,
            });
        }
        if !self.caption_bounded() {
            return Err(ComposeError::CaptionTooLong {
                chars: self.caption.chars().count(),
                max_chars: self.limits.max_caption_chars,
            });
        }
        // An animation (GIF) can never be an album member, so a multi-item draft containing one is
        // sent as separate `sendMessage`s — no album mixing rule applies (each is its own message).
        if self.items.len() >= 2 && self.items.iter().any(|item| item.emits_animation()) {
            Ok(())
        } else {
            self.valid_mix()
        }
    }

    /// Build the request(s) to send the draft. Returns **one JSON per TDLib request**, all tagged with
    /// the same `extra` (the caller owns it): `sendMessage` for a single item; `sendMessageAlbum`
    /// for 2–10 **albumable** items; a `sendMessage` per item when a multi-item draft contains a GIF
    /// animation (which `sendMessageAlbum` cannot accept), where the albumable run(s) are still
    /// grouped into an album and each GIF is sent on its own.
    pub fn build_requests(&self, chat_id: i64, extra: &str) -> Result<Vec<String>, ComposeError> {
        self.can_send()?;
        if self.items.len() == 1 {
            let content = self.content_for(0, &self.caption);
            return Ok(vec![send_message_json(chat_id, content, extra).to_string()]);
        }
        if self.items.iter().any(|item| item.emits_animation()) {
            return self.build_split_requests(chat_id, extra);
        }
        let contents: Vec<Value> = (0..self.items.len())
            .map(|i| {
                let caption = if i == 0 { self.caption.as_str() } else { "" };
                self.content_for(i, caption)
            })
            .collect();
        Ok(vec![send_album_json(chat_id, contents, extra).to_string()])
    }

    /// Build requests for a multi-item draft containing a GIF animation. Albumable runs (contiguous
    /// non-animation items of a single mixing group) are grouped into `sendMessageAlbum`s; every GIF
    /// animation is sent as its own `sendMessage`. The caption is attached to the first item of the
    /// draft only (global index 0).
    fn build_split_requests(&self, chat_id: i64, extra: &str) -> Result<Vec<String>, ComposeError> {
        let mut out = Vec::new();
        let mut run: Vec<usize> = Vec::new();
        let mut run_group: Option<AlbumGroup> = None;
        // A helper to flush a pending albumable run. A run of two or more becomes an album; a lone
        // item becomes its own `sendMessage`. `out` is passed in rather than captured so the loop can
        // also push directly (no double mutable borrow).
        let flush =
            |run: &mut Vec<usize>, run_group: &mut Option<AlbumGroup>, out: &mut Vec<String>| {
                if run.len() >= 2 {
                    let contents: Vec<Value> = run
                        .iter()
                        .map(|&gi| {
                            let caption = if gi == 0 { self.caption.as_str() } else { "" };
                            self.content_for(gi, caption)
                        })
                        .collect();
                    out.push(send_album_json(chat_id, contents, extra).to_string());
                } else if run.len() == 1 {
                    let gi = run[0];
                    let caption = if gi == 0 { self.caption.as_str() } else { "" };
                    let content = self.content_for(gi, caption);
                    out.push(send_message_json(chat_id, content, extra).to_string());
                }
                run.clear();
                *run_group = None;
            };
        for (i, item) in self.items.iter().enumerate() {
            if item.emits_animation() {
                flush(&mut run, &mut run_group, &mut out);
                let caption = if i == 0 { self.caption.as_str() } else { "" };
                let content = self.content_for(i, caption);
                // `flush` no longer captures `out`, so this direct push is allowed.
                out.push(send_message_json(chat_id, content, extra).to_string());
            } else {
                let group = AlbumGroup::of(item.effective_kind());
                if let Some(existing) = run_group
                    && existing != group
                {
                    flush(&mut run, &mut run_group, &mut out);
                }
                run_group = Some(group);
                run.push(i);
            }
        }
        flush(&mut run, &mut run_group, &mut out);
        Ok(out)
    }

    /// Validate the album mixing rule. Returns the offending groups on a bad mix.
    fn valid_mix(&self) -> Result<(), ComposeError> {
        let groups: Vec<AlbumGroup> = self
            .items
            .iter()
            .map(|item| AlbumGroup::of(item.effective_kind()))
            .collect();
        let first = groups[0];
        if groups.iter().all(|g| *g == first) {
            Ok(())
        } else {
            Err(ComposeError::InvalidMix {
                groups: groups.iter().map(|g| g.label()).collect(),
            })
        }
    }

    /// Build the `InputMessageContent` for the item at `index`, using the caller-resolved `caption`
    /// (the draft's caption is attached to the **first** item only, index 0; every other item passes
    /// `""`). `show_caption_above_media` is fixed to `false` everywhere so an album is always valid
    /// against the "all items share the same value" constraint.
    fn content_for(&self, index: usize, caption: &str) -> Value {
        let item = &self.items[index];
        let show_above = false;
        match item.effective_kind() {
            ItemKind::Photo => input_message_photo(item, caption, show_above, item.spoiler),
            ItemKind::Video => {
                if item.is_animation() {
                    input_message_animation(item, caption, show_above, item.spoiler)
                } else {
                    input_message_video(item, caption, show_above, item.spoiler)
                }
            }
            ItemKind::Audio => input_message_audio(item, caption),
            ItemKind::Document => input_message_document(item, caption),
        }
    }

    fn ensure_clipboard_dir(&mut self) -> Result<&TempDir, ComposeError> {
        if self.clipboard_dir.is_none() {
            let dir = tempfile::Builder::new()
                .prefix("fzcompose-")
                .tempdir()
                .map_err(|_| ComposeError::TempDir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
            }
            self.clipboard_dir = Some(dir);
        }
        Ok(self.clipboard_dir.as_ref().expect("just set above"))
    }
}

/// The album group an item belongs to after the send-as-file toggle. Photos+videos share the
/// "media" group and may mix; audio and document each form their own group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlbumGroup {
    Media,
    Audio,
    Document,
}

impl AlbumGroup {
    fn of(kind: ItemKind) -> Self {
        match kind {
            ItemKind::Photo | ItemKind::Video => AlbumGroup::Media,
            ItemKind::Audio => AlbumGroup::Audio,
            ItemKind::Document => AlbumGroup::Document,
        }
    }

    fn label(self) -> &'static str {
        match self {
            AlbumGroup::Media => "photo/video",
            AlbumGroup::Audio => "audio",
            AlbumGroup::Document => "document",
        }
    }
}

// ------------------------------------------------------------------ builders

pub(super) fn input_file_local(path: &Path) -> Value {
    // Paths are validated as UTF-8 at add time (only `to_str()` is infallible for `inputFileLocal`);
    // `to_string_lossy` would silently corrupt a non-UTF-8 name.
    let path = path
        .to_str()
        .expect("composer validates paths as UTF-8 before building");
    json!({ "@type": "inputFileLocal", "path": path })
}

fn formatted_text(text: &str) -> Value {
    json!({ "@type": "formattedText", "text": text, "entities": [] })
}

fn input_photo(item: &ComposeItem) -> Value {
    json!({
        "@type": "inputPhoto",
        "photo": input_file_local(&item.path),
        "thumbnail": null,
        "video": null,
        "added_sticker_file_ids": [],
        "width": item.width,
        "height": item.height,
    })
}

fn input_video(item: &ComposeItem) -> Value {
    json!({
        "@type": "inputVideo",
        "video": input_file_local(&item.path),
        "thumbnail": null,
        "cover": null,
        "start_timestamp": 0,
        "added_sticker_file_ids": [],
        "duration": item.duration,
        "width": item.width,
        "height": item.height,
        "supports_streaming": true,
    })
}

fn input_animation(item: &ComposeItem) -> Value {
    json!({
        "@type": "inputAnimation",
        "animation": input_file_local(&item.path),
        "thumbnail": null,
        "added_sticker_file_ids": [],
        "duration": item.duration,
        "width": item.width,
        "height": item.height,
    })
}

fn input_audio(item: &ComposeItem) -> Value {
    json!({
        "@type": "inputAudio",
        "audio": input_file_local(&item.path),
        "album_cover_thumbnail": null,
        "duration": item.duration,
        "title": "",
        "performer": "",
    })
}

fn input_document(item: &ComposeItem) -> Value {
    json!({
        "@type": "inputDocument",
        "document": input_file_local(&item.path),
        "thumbnail": null,
        "disable_content_type_detection": item.send_as_file,
    })
}

fn input_message_photo(
    item: &ComposeItem,
    caption: &str,
    show_above: bool,
    spoiler: bool,
) -> Value {
    json!({
        "@type": "inputMessagePhoto",
        "photo": input_photo(item),
        "caption": formatted_text(caption),
        "show_caption_above_media": show_above,
        "self_destruct_type": null,
        "has_spoiler": spoiler,
    })
}

fn input_message_video(
    item: &ComposeItem,
    caption: &str,
    show_above: bool,
    spoiler: bool,
) -> Value {
    json!({
        "@type": "inputMessageVideo",
        "video": input_video(item),
        "caption": formatted_text(caption),
        "show_caption_above_media": show_above,
        "self_destruct_type": null,
        "has_spoiler": spoiler,
    })
}

fn input_message_animation(
    item: &ComposeItem,
    caption: &str,
    show_above: bool,
    spoiler: bool,
) -> Value {
    json!({
        "@type": "inputMessageAnimation",
        "animation": input_animation(item),
        "caption": formatted_text(caption),
        "show_caption_above_media": show_above,
        "has_spoiler": spoiler,
    })
}

fn input_message_audio(item: &ComposeItem, caption: &str) -> Value {
    json!({
        "@type": "inputMessageAudio",
        "audio": input_audio(item),
        "caption": formatted_text(caption),
    })
}

fn input_message_document(item: &ComposeItem, caption: &str) -> Value {
    json!({
        "@type": "inputMessageDocument",
        "document": input_document(item),
        "caption": formatted_text(caption),
    })
}

fn send_message_json(chat_id: i64, content: Value, extra: &str) -> Value {
    json!({
        "@type": "sendMessage",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": null,
        "reply_to": null,
        "options": attachment_send::message_send_options(),
        "reply_markup": null,
        "input_message_content": content,
    })
}

fn send_album_json(chat_id: i64, contents: Vec<Value>, extra: &str) -> Value {
    json!({
        "@type": "sendMessageAlbum",
        "@extra": extra,
        "chat_id": chat_id,
        "topic_id": null,
        "reply_to": null,
        "options": attachment_send::message_send_options(),
        "input_message_contents": contents,
    })
}

// ----------------------------------------------------------------- controller

/// Configuration for the [`ComposeMedia`] controller.
#[derive(Debug, Clone)]
pub struct ComposeConfig {
    pub limits: ComposeLimits,
    /// Timeout for an outstanding send before the controller reports `Failed`.
    pub send_timeout: Duration,
}

impl Default for ComposeConfig {
    fn default() -> Self {
        Self {
            limits: ComposeLimits::default(),
            send_timeout: DEFAULT_SEND_TIMEOUT,
        }
    }
}

/// An output side-effect the lead must act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim (`sendMessage` / `sendMessageAlbum`).
    Send(String),
    /// The draft was invalid (e.g. caption too long, bad album mix); nothing was sent and the
    /// draft is retained so the lead can surface the message.
    Invalid { error: ComposeError },
    /// The send completed; the draft was cleared and clipboard temp files removed.
    Sent { chat_id: i64 },
    /// The send failed; the draft is retained so the user can retry.
    Failed { chat_id: i64, message: String },
}

/// A not-yet-correlated send request. When a draft is dispatched, its submitted items (and the
/// ownership of any clipboard temp files) are moved into a [`SendSnapshot`] held here; the live
/// draft is cleared so the user can keep composing. The snapshot is dropped on success (freeing the
/// temp files) or restored into the live draft on failure/timeout (so the user can retry).
struct PendingSend {
    token: String,
    chat_id: i64,
    deadline: Instant,
    /// How many sub-requests are still awaiting a reply (an album is 1; a split GIF draft is >1).
    remaining: usize,
    /// Whether any sub-request replied with an `error`.
    had_error: bool,
    /// The submitted payload, kept so a failed send can be restored verbatim for retry.
    snapshot: Option<SendSnapshot>,
}

/// An in-flight draft payload moved out of the live draft at dispatch time.
struct SendSnapshot {
    items: Vec<ComposeItem>,
    caption: String,
    clipboard: Option<TempDir>,
}

impl SendSnapshot {
    /// Restore the snapshot back into the live draft (used on failure or timeout so the user can
    /// retry). Consumes the snapshot, transferring ownership of any clipboard temp dir back.
    fn restore(self, draft: &mut ComposeDraft) {
        draft.items = self.items;
        draft.caption = self.caption;
        draft.clipboard_dir = self.clipboard;
    }
}

/// Chat- and epoch-scoped composer controller. The lead advances auth via
/// [`set_auth_ready`](ComposeMedia::set_auth_ready)/[`set_auth_not_ready`](ComposeMedia::set_auth_not_ready),
/// opens a chat via [`open_chat`](ComposeMedia::open_chat), mutates the draft via
/// [`draft_mut`](ComposeMedia::draft_mut), dispatches via [`send`](ComposeMedia::send), routes raw
/// replies via [`on_reply`](ComposeMedia::on_reply), and calls [`tick`](ComposeMedia::tick) per
/// frame for bounded send timeouts.
pub struct ComposeMedia {
    cfg: ComposeConfig,
    ready: bool,
    epoch: Epoch,
    chat_id: Option<i64>,
    draft: ComposeDraft,
    pending: Option<PendingSend>,
    next_token: u64,
}

impl Default for ComposeMedia {
    fn default() -> Self {
        Self::new(ComposeConfig::default())
    }
}

impl ComposeMedia {
    /// Build a composer controller.
    pub fn new(cfg: ComposeConfig) -> Self {
        let limits = cfg.limits;
        Self {
            cfg,
            ready: false,
            epoch: Epoch(0),
            chat_id: None,
            draft: ComposeDraft::new(limits),
            pending: None,
            next_token: 0,
        }
    }

    /// The current authenticated epoch.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// Whether auth is ready.
    #[cfg_attr(not(test), allow(dead_code))] // used by the session gate in tests; public accessor.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The chat whose draft is active, if any.
    #[cfg_attr(not(test), allow(dead_code))] // covered by unit tests; public accessor.
    pub fn chat_id(&self) -> Option<i64> {
        self.chat_id
    }

    /// The active draft (read-only).
    pub fn draft(&self) -> &ComposeDraft {
        &self.draft
    }

    /// The active draft (mutable). Mutate items/caption directly, then call [`send`](Self::send).
    pub fn draft_mut(&mut self) -> &mut ComposeDraft {
        &mut self.draft
    }

    /// Whether a send is still waiting on a reply.
    #[cfg_attr(not(test), allow(dead_code))] // covered by unit tests; not consulted by the session.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Mark auth not ready: drop the draft and any pending send.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending = None;
        self.chat_id = None;
        self.draft = ComposeDraft::new(self.cfg.limits);
        Vec::new()
    }

    /// Mark auth ready, advancing to a fresh epoch and discarding all prior state.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending = None;
        self.chat_id = None;
        self.draft = ComposeDraft::new(self.cfg.limits);
        Vec::new()
    }

    /// Open `chat_id`'s composer. Switching chats discards the *unsent* draft (and its clipboard temp
    /// files); a send that is still in flight is **not** cancelled here — its snapshot (which owns the
    /// submitted items' temp files) lives on so TDLib can finish reading them before the reply is
    /// correlated. Re-opening the same chat keeps the current draft.
    pub fn open_chat(&mut self, chat_id: i64) -> Vec<Command> {
        if !self.ready || self.chat_id == Some(chat_id) {
            return Vec::new();
        }
        self.chat_id = Some(chat_id);
        self.draft = ComposeDraft::new(self.cfg.limits);
        Vec::new()
    }

    /// Build and (correlate) a send for the active chat. Returns the request to send, or an
    /// [`Command::Invalid`] when the draft cannot be sent. Nothing is sent if not ready, no chat
    /// is open, or a send is already in flight.
    pub fn send(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let Some(chat) = self.chat_id else {
            return Vec::new();
        };
        if self.pending.is_some() {
            return Vec::new();
        }
        let token = self.fresh_token();
        match self.draft.build_requests(chat, &token) {
            Ok(requests) => {
                // Move the submitted draft (and ownership of any clipboard temp files) into a
                // snapshot keyed by the token, then clear the live draft so the user can keep
                // composing. The snapshot is dropped on success or restored on failure/timeout.
                let snapshot = SendSnapshot {
                    items: std::mem::take(&mut self.draft.items),
                    caption: std::mem::take(&mut self.draft.caption),
                    clipboard: self.draft.clipboard_dir.take(),
                };
                let remaining = requests.len();
                self.pending = Some(PendingSend {
                    token: token.clone(),
                    chat_id: chat,
                    deadline: Instant::now() + self.cfg.send_timeout,
                    remaining,
                    had_error: false,
                    snapshot: Some(snapshot),
                });
                requests.into_iter().map(Command::Send).collect()
            }
            Err(error) => vec![Command::Invalid { error }],
        }
    }

    /// Route a raw TDLib reply carrying a `fzcm` `@extra`. A `message`/`messages` reply means a
    /// sub-request completed; when **all** sub-requests for the token have answered, the draft send is
    /// considered done (a `Sent` command, snapshot dropped). An `error` reply marks the send failed
    /// (snapshot restored so the user can retry). A split GIF draft has several replies sharing one
    /// token; the controller waits for `remaining` of them before concluding.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str).map(str::to_owned) else {
            return Vec::new();
        };
        if !is_compose_media_extra(&extra) {
            return Vec::new();
        }
        let Some(pending) = self.pending.as_mut() else {
            return Vec::new();
        };
        if pending.token != extra {
            return Vec::new();
        }
        let mut complete = false;
        match type_str(&v) {
            Some("message") | Some("messages") => {
                pending.remaining -= 1;
                if pending.remaining == 0 {
                    complete = true;
                }
            }
            Some("error") => {
                pending.remaining -= 1;
                pending.had_error = true;
                if pending.remaining == 0 {
                    complete = true;
                }
            }
            _ => return Vec::new(),
        }
        if !complete {
            return Vec::new();
        }
        let pending = self
            .pending
            .take()
            .expect("pending exists before conclusion");
        if pending.had_error {
            let message = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("send failed")
                .to_string();
            if let Some(snapshot) = pending.snapshot {
                snapshot.restore(&mut self.draft);
            }
            vec![Command::Failed {
                chat_id: pending.chat_id,
                message,
            }]
        } else {
            // Success: drop the snapshot, freeing any clipboard temp files.
            let _ = pending.snapshot;
            vec![Command::Sent {
                chat_id: pending.chat_id,
            }]
        }
    }

    /// Advance the clock: report a timed-out send as failed, restoring the snapshot so the user can
    /// retry (the draft reappears with the submitted items).
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        if let Some(p) = self.pending.as_ref()
            && p.deadline <= now
        {
            let chat = p.chat_id;
            let pending = self.pending.take().expect("checked above");
            if let Some(snapshot) = pending.snapshot {
                snapshot.restore(&mut self.draft);
            }
            return vec![Command::Failed {
                chat_id: chat,
                message: "send timed out".to_string(),
            }];
        }
        Vec::new()
    }

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{}", self.next_token);
        self.next_token += 1;
        token
    }
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type").and_then(Value::as_str)
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use std::fs;

    // ----------------------------------------------------------- test helpers

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("fuzzygram-compose").join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write a bytes payload to a fresh temp file and return its absolute path.
    fn temp_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    fn png_bytes() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0,
        ]
    }

    fn mp4_bytes() -> Vec<u8> {
        let mut b = vec![0; 16];
        b[4..8].copy_from_slice(b"ftyp");
        b[8..12].copy_from_slice(b"mp42");
        b
    }

    fn m4a_bytes() -> Vec<u8> {
        let mut b = vec![0; 16];
        b[4..8].copy_from_slice(b"ftyp");
        b[8..12].copy_from_slice(b"M4A ");
        b
    }

    fn gif_bytes() -> Vec<u8> {
        let mut b = vec![0; 16];
        b[0..6].copy_from_slice(b"GIF89a");
        b
    }

    fn draft() -> ComposeDraft {
        ComposeDraft::new(ComposeLimits::default())
    }

    // ------------------------------------------------------------ tag prefix

    #[test]
    fn tag_prefixes_do_not_collide() {
        // The full set of `fz…` tags in the crate (as of `bot_menu::tests`). `fzcm` is already in
        // that list; this module's tag must be NEITHER a prefix of, NOR prefixed by, any other.
        let existing: &[&str] = &[
            "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp",
            "fzci", "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzib", "fzkb", "fzma", "fzcl", "fzcm",
            "fzcf", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw", "fzx", "fzce", "fztg", "fzra",
            "fzbr", "fzup",
        ];
        for tag in existing {
            if *tag == TOKEN_PREFIX {
                continue;
            }
            assert!(
                !(tag.starts_with(TOKEN_PREFIX) || TOKEN_PREFIX.starts_with(tag)),
                "{TOKEN_PREFIX} collides with {tag}"
            );
        }
    }

    #[test]
    fn is_compose_media_extra_prefix() {
        assert!(is_compose_media_extra("fzmd0"));
        assert!(is_compose_media_extra("fzmd123"));
        assert!(!is_compose_media_extra("fzmd"));
        assert!(!is_compose_media_extra("fzmd1a"));
        assert!(!is_compose_media_extra("fz0"));
        assert!(!is_compose_media_extra(""));
    }

    // ------------------------------------------------------------- classification

    #[test]
    fn classifies_by_extension_and_magic() {
        let dir = temp_dir("classify-ok");
        let p = temp_file(&dir, "pic.png", &png_bytes());
        let cf = classify_path(&p, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Photo);
        assert_eq!(cf.container, Some(Container::Png));
        assert_eq!(cf.file_name, "pic.png");
    }

    #[test]
    fn extension_and_magic_disagreement_is_document() {
        let dir = temp_dir("classify-mismatch");
        // .jpg extension but a real MP4 body -> Document, never guessed.
        let p = temp_file(&dir, "weird.jpg", &mp4_bytes());
        let cf = classify_path(&p, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Document);
    }

    #[test]
    fn unknown_extension_uses_magic_only() {
        let dir = temp_dir("classify-noext");
        let p = temp_file(&dir, "clip", &png_bytes());
        let cf = classify_path(&p, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Photo);
    }

    #[test]
    fn gif_is_video_animation() {
        let dir = temp_dir("classify-gif");
        let p = temp_file(&dir, "a.gif", &gif_bytes());
        let cf = classify_path(&p, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Video);
        assert_eq!(cf.container, Some(Container::Gif));
        let mut d = draft();
        d.add_path(p).unwrap();
        assert!(d.items()[0].is_animation());
    }

    #[test]
    fn m4a_container_is_audio() {
        let dir = temp_dir("classify-m4a");
        let p = temp_file(&dir, "t.m4a", &m4a_bytes());
        let cf = classify_path(&p, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Audio);
    }

    #[test]
    fn rejects_unreadable_and_oversized() {
        let dir = temp_dir("classify-bad");
        let dir_path = dir.clone();
        let err = classify_path(&dir_path, ComposeLimits::default()).unwrap_err();
        assert!(matches!(err, ComposeError::Validation(_)));

        let big = temp_file(&dir, "big.bin", &[0u8; 1000]);
        let limits = ComposeLimits {
            max_bytes: 100,
            ..ComposeLimits::default()
        };
        let err = classify_path(&big, limits).unwrap_err();
        assert!(matches!(
            err,
            ComposeError::Validation(attachment_send::ValidationError::TooLarge {
                bytes: 1000,
                max_bytes: 100
            })
        ));
    }

    // --------------------------------------------------------------- draft ops

    #[test]
    fn draft_add_reorder_remove_and_cap() {
        let dir = temp_dir("draft-ops");
        let mut d = draft();
        d.set_caption("hello");
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.add_path(temp_file(&dir, "b.png", &png_bytes())).unwrap();
        d.add_path(temp_file(&dir, "c.png", &png_bytes())).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d.caption(), "hello");

        // Reorder
        assert!(d.move_item(0, 2));
        assert_eq!(d.items()[2].file_name, "a.png");
        assert!(!d.move_item(0, 0));
        assert!(!d.move_item(0, 99));

        // remove
        assert!(d.remove(0));
        assert_eq!(d.len(), 2);
        assert!(!d.remove(99));

        // cap
        let mut capped = draft();
        for i in 0..ComposeLimits::default().max_items {
            capped
                .add_path(temp_file(&dir, &format!("cap-{i}.png"), &png_bytes()))
                .unwrap();
        }
        let err = capped
            .add_path(temp_file(&dir, "over.png", &png_bytes()))
            .unwrap_err();
        assert!(matches!(err, ComposeError::TooManyItems { count, max } if count == max));
    }

    #[test]
    fn send_as_file_and_spoiler_toggles() {
        let dir = temp_dir("draft-toggles");
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.set_spoiler(0, true);
        assert!(d.items()[0].spoiler);
        d.set_send_as_file(0, true);
        assert_eq!(d.items()[0].effective_kind(), ItemKind::Document);
        // A photo with send_as_file becomes a Document => not an album media group member.
        assert_eq!(
            AlbumGroup::of(d.items()[0].effective_kind()),
            AlbumGroup::Document
        );
        // Setting on an out-of-range index is a no-op.
        assert!(!d.set_spoiler(9, true));
    }

    // --------------------------------------------------------------- album rules

    #[test]
    fn build_single_send_message() {
        let dir = temp_dir("build-single");
        let mut d = draft();
        d.set_caption("A caption");
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        let jsons = d.build_requests(42, "fzmd0").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "fzmd0");
        assert_eq!(v["chat_id"], 42);
        let content = &v["input_message_content"];
        assert_eq!(content["@type"], "inputMessagePhoto");
        assert_eq!(content["photo"]["@type"], "inputPhoto");
        assert_eq!(content["photo"]["photo"]["@type"], "inputFileLocal");
        assert_eq!(content["caption"]["text"], "A caption");
        assert_eq!(content["show_caption_above_media"], false);
        assert_eq!(content["has_spoiler"], false);
        assert!(content["self_destruct_type"].is_null());
        assert!(content["photo"]["thumbnail"].is_null());
        assert!(content["photo"]["video"].is_null());
    }

    #[test]
    fn build_album_mixes_photo_and_video() {
        let dir = temp_dir("build-album");
        let mut d = draft();
        d.set_caption("First only");
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.add_path(temp_file(&dir, "b.mp4", &mp4_bytes())).unwrap();
        let jsons = d.build_requests(7, "fzmd1").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["@type"], "sendMessageAlbum");
        assert_eq!(v["chat_id"], 7);
        let contents = v["input_message_contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0]["@type"], "inputMessagePhoto");
        assert_eq!(contents[0]["caption"]["text"], "First only");
        // The second item carries an empty caption (first item only).
        assert_eq!(contents[1]["caption"]["text"], "");
        assert_eq!(contents[1]["@type"], "inputMessageVideo");
        assert_eq!(contents[1]["video"]["@type"], "inputVideo");
        assert_eq!(contents[1]["video"]["supports_streaming"], true);
        // Both items must share show_caption_above_media (a hard album constraint).
        assert_eq!(
            contents[0]["show_caption_above_media"],
            contents[1]["show_caption_above_media"]
        );
    }

    #[test]
    fn album_mixing_rule_rejects_bad_mix() {
        let dir = temp_dir("build-mix");
        // Photo + audio: invalid.
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.add_path(temp_file(&dir, "b.mp3", b"ID3")).unwrap();
        let err = d.build_requests(7, "x").unwrap_err();
        assert!(matches!(err, ComposeError::InvalidMix { .. }));
        assert!(err.to_string().contains("photo/video"));
        assert!(err.to_string().contains("audio"));

        // Document (send-as-file photo) + audio: invalid.
        let mut d2 = draft();
        d2.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d2.set_send_as_file(0, true);
        d2.add_path(temp_file(&dir, "b.mp3", b"ID3")).unwrap();
        assert!(matches!(
            d2.build_requests(7, "x"),
            Err(ComposeError::InvalidMix { .. })
        ));

        // Document (send-as-file photo) + genuine document: valid.
        let mut d3 = draft();
        d3.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d3.set_send_as_file(0, true);
        d3.add_path(temp_file(&dir, "b.pdf", &[0u8; 8])).unwrap();
        assert!(d3.build_requests(7, "x").is_ok());
    }

    #[test]
    fn send_as_file_turns_photo_into_document_builder() {
        let dir = temp_dir("build-saf");
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.set_send_as_file(0, true);
        let jsons = d.build_requests(1, "fzmd2").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["input_message_content"]["@type"], "inputMessageDocument");
        assert_eq!(
            v["input_message_content"]["document"]["disable_content_type_detection"],
            true
        );
    }

    #[test]
    fn spoiler_only_emitted_for_media_not_document() {
        let dir = temp_dir("build-spoiler");
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        d.set_spoiler(0, true);
        let jsons = d.build_requests(1, "x").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["input_message_content"]["has_spoiler"], true);

        // If it becomes a document, no spoiler field; the document builder is used.
        d.set_send_as_file(0, true);
        let jsons = d.build_requests(1, "x").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["input_message_content"]["@type"], "inputMessageDocument");
    }

    #[test]
    fn empty_and_caption_too_long_are_rejected() {
        let mut d = draft();
        assert!(matches!(d.can_send(), Err(ComposeError::Empty)));
        d.set_caption("x".repeat(DEFAULT_MAX_CAPTION_CHARS + 1));
        let dir = temp_dir("build-caption");
        d.add_path(temp_file(&dir, "a.png", &png_bytes())).unwrap();
        let err = d.build_requests(1, "x").unwrap_err();
        assert!(matches!(err, ComposeError::CaptionTooLong { .. }));
    }

    #[test]
    fn gif_sends_as_animation() {
        let dir = temp_dir("build-gif");
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.gif", &gif_bytes())).unwrap();
        let jsons = d.build_requests(1, "x").unwrap();
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["input_message_content"]["@type"], "inputMessageAnimation");
        assert_eq!(
            v["input_message_content"]["animation"]["@type"],
            "inputAnimation"
        );
    }

    #[test]
    fn gif_in_multi_item_draft_is_split_not_albumed() {
        let dir = temp_dir("build-gif-mix");
        let mut d = draft();
        d.set_caption("caption");
        // GIF (animation) cannot be an album member; the photos after it must be a separate album.
        d.add_path(temp_file(&dir, "a.gif", &gif_bytes())).unwrap();
        d.add_path(temp_file(&dir, "b.png", &png_bytes())).unwrap();
        d.add_path(temp_file(&dir, "c.png", &png_bytes())).unwrap();
        let jsons = d.build_requests(7, "fzmd1").unwrap();
        assert_eq!(jsons.len(), 2, "gif sent alone, photos as an album");
        let v0: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v0["@type"], "sendMessage");
        assert_eq!(
            v0["input_message_content"]["@type"],
            "inputMessageAnimation"
        );
        // The caption is attached to the first item of the draft only (the GIF).
        assert_eq!(v0["input_message_content"]["caption"]["text"], "caption");
        let v1: Value = serde_json::from_str(&jsons[1]).unwrap();
        assert_eq!(v1["@type"], "sendMessageAlbum");
        let contents = v1["input_message_contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(
            contents[0]["caption"]["text"], "",
            "second item carries no caption"
        );
        // Both requests share the same correlation token so the controller can resolve them together.
        assert_eq!(v0["@extra"], v1["@extra"]);
    }

    #[test]
    fn gif_send_as_file_becomes_document_and_can_album() {
        let dir = temp_dir("build-gif-saf");
        let mut d = draft();
        d.add_path(temp_file(&dir, "a.gif", &gif_bytes())).unwrap();
        d.set_send_as_file(0, true); // GIF now sent as a Document, so it is albumable.
        d.add_path(temp_file(&dir, "b.pdf", &[0u8; 8])).unwrap();
        let jsons = d.build_requests(3, "x").unwrap();
        assert_eq!(jsons.len(), 1, "documents can be grouped in an album");
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["@type"], "sendMessageAlbum");
        assert_eq!(v["input_message_contents"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn add_classified_worker_entry_stages_without_reprobing() {
        let dir = temp_dir("classified");
        let path = temp_file(&dir, "a.png", &png_bytes());
        // Simulate the worker contract: classify off-thread, then stage the result on the UI thread.
        let cf = classify_path(&path, ComposeLimits::default()).unwrap();
        let mut d = draft();
        d.add_classified(path, cf).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d.items()[0].kind, ItemKind::Photo);
        // A pre-built Doc classification is staged as-is (the cap is still enforced).
        let mut d2 = draft();
        d2.add_path(temp_file(&dir, "b.pdf", &[0u8; 8])).unwrap();
        let bad = ClassifiedFile {
            file_name: "c.pdf".to_string(),
            size: 8,
            kind: ItemKind::Document,
            container: None,
            width: 0,
            height: 0,
            duration: 0,
        };
        d2.add_classified(temp_file(&dir, "c.pdf", &[0u8; 8]), bad)
            .unwrap();
        assert_eq!(d2.len(), 2);
        assert_eq!(d2.items()[1].kind, ItemKind::Document);
    }

    #[test]
    fn probe_meta_never_fails_for_missing_ffprobe() {
        // A missing/hung ffprobe must never make classification fail; it yields no metadata instead.
        // We point the override at a non-existent binary so the result is deterministic on any host.
        let prior = std::env::var_os("FUZZYGRAM_FFPROBE");
        unsafe { std::env::set_var("FUZZYGRAM_FFPROBE", "/no/such/ffprobe-binary") };
        let dir = temp_dir("probe-missing");
        let path = temp_file(&dir, "a.mp4", &mp4_bytes());
        let cf = classify_path(&path, ComposeLimits::default()).unwrap();
        assert_eq!(cf.kind, ItemKind::Video);
        // Width/height/duration fall back to 0 (never a hard error).
        assert_eq!((cf.width, cf.height, cf.duration), (0, 0, 0));
        match prior {
            Some(p) => unsafe { std::env::set_var("FUZZYGRAM_FFPROBE", p) },
            None => unsafe { std::env::remove_var("FUZZYGRAM_FFPROBE") },
        }
    }

    // ----------------------------------------------------------- clipboard paste

    #[test]
    fn clipboard_paste_rejects_zero_dims_and_oversize() {
        let mut d = draft();
        let zero = ImageData {
            width: 0,
            height: 3,
            bytes: Cow::Owned(vec![0u8; 0]),
        };
        assert!(matches!(
            d.add_clipboard_image(&zero),
            Err(ComposeError::ZeroDimension)
        ));

        let limits = ComposeLimits {
            max_image_pixels: 4,
            ..ComposeLimits::default()
        };
        let mut d2 = ComposeDraft::new(limits);
        let big = ImageData {
            width: 3,
            height: 3,
            bytes: Cow::Owned(vec![0u8; 3 * 3 * 4]),
        };
        assert!(matches!(
            d2.add_clipboard_image(&big),
            Err(ComposeError::ImageTooLarge {
                width: 3,
                height: 3,
                max_pixels: 4
            })
        ));
    }

    #[test]
    fn clipboard_paste_encodes_png_into_private_dir() {
        let mut d = draft();
        let img = ImageData {
            width: 2,
            height: 2,
            bytes: Cow::Owned(vec![0u8; 2 * 2 * 4]),
        };
        d.add_clipboard_image(&img).unwrap();
        assert_eq!(d.len(), 1);
        let item = &d.items()[0];
        assert_eq!(item.kind, ItemKind::Photo);
        assert_eq!(item.container, Some(Container::Png));
        assert_eq!(item.width, 2);
        assert_eq!(item.height, 2);
        assert!(item.path.exists());
        assert!(item.path.extension().is_some_and(|e| e == "png"));
        // The temp dir is private (0700 on unix).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = item.path.parent().unwrap();
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "clipboard temp dir must be 0700");
        }
        // Clearing drops the temp dir.
        let dir_path = item.path.parent().unwrap().to_path_buf();
        d.clear();
        assert!(d.is_empty());
        assert!(
            !dir_path.exists(),
            "clipboard temp dir must be removed on clear"
        );
    }

    #[test]
    fn clipboard_paste_remove_paste_does_not_overwrite() {
        let mut d = draft();
        let a = ImageData {
            width: 1,
            height: 1,
            bytes: Cow::Owned(vec![1u8; 4]),
        };
        let b = ImageData {
            width: 1,
            height: 1,
            bytes: Cow::Owned(vec![2u8; 4]),
        };
        let c = ImageData {
            width: 1,
            height: 1,
            bytes: Cow::Owned(vec![3u8; 4]),
        };
        d.add_clipboard_image(&a).unwrap();
        d.add_clipboard_image(&b).unwrap();
        // Remove the first paste; the second is now index 0. A naive index-based file name would
        // reuse `clipboard-<len>.png` and overwrite B's file. Here each paste owns a unique file.
        assert!(d.remove(0));
        assert_eq!(d.len(), 1);
        d.add_clipboard_image(&c).unwrap();
        assert_eq!(d.len(), 2);
        let b_path = &d.items()[0].path;
        let c_path = &d.items()[1].path;
        assert_ne!(b_path, c_path, "each paste must own a distinct temp file");
        let b_bytes = fs::read(b_path).unwrap();
        let c_bytes = fs::read(c_path).unwrap();
        assert_ne!(b_bytes, c_bytes, "B's file must not be overwritten by C");
        // B's file content is a valid PNG (not truncated by a create_new failure).
        assert!(b_bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
    }

    // APFS rejects a non-UTF-8 filename ("Illegal byte sequence"), so this
    // sub-second-UTF-8 test cannot create its file there; the subject (a non-UTF-8
    // path is rejected and never staged) is only exercised on filesystems that
    // accept non-UTF-8 names.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_path_is_rejected_and_not_staged() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = temp_dir("nonutf8");
        // 0xE9 on its own is an invalid UTF-8 sequence, so `to_str()` yields None.
        let p = dir.join(OsStr::from_bytes(b"caf\xE9.png"));
        fs::write(&p, png_bytes()).unwrap();
        let mut d = draft();
        // Stage one valid item so the draft is sendable; the bad path must be rejected without being
        // staged and without ever reaching the JSON builder (which would panic on a lossy path).
        d.add_path(temp_file(&dir, "ok.png", &png_bytes())).unwrap();
        let err = d.add_path(p.clone()).unwrap_err();
        assert!(matches!(err, ComposeError::NonUtf8Path { .. }));
        assert_eq!(d.len(), 1, "the non-UTF-8 path must not be staged");
        // The builder sees only the valid item and must not panic when serializing paths.
        let jsons = d.build_requests(1, "x").unwrap();
        assert_eq!(jsons.len(), 1);
        let v: Value = serde_json::from_str(&jsons[0]).unwrap();
        assert_eq!(v["input_message_content"]["@type"], "inputMessagePhoto");
    }

    // ----------------------------------------------------------------- controller

    fn controller() -> ComposeMedia {
        ComposeMedia::new(ComposeConfig::default())
    }

    fn ready(c: &mut ComposeMedia) {
        c.set_auth_ready();
    }

    #[test]
    fn open_chat_scopes_and_resets_draft() {
        let mut c = controller();
        ready(&mut c);
        assert_eq!(c.chat_id(), None);
        c.open_chat(5);
        c.open_chat(5);
        assert_eq!(c.chat_id(), Some(5));
        c.open_chat(6);
        assert_eq!(c.chat_id(), Some(6));
        // Not ready: open_chat is a no-op.
        let mut c2 = controller();
        c2.open_chat(5);
        assert_eq!(c2.chat_id(), None);
    }

    #[test]
    fn send_builds_then_clears_on_success() {
        let dir = temp_dir("ctrl-ok");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        let cmds = c.send();
        assert_eq!(cmds.len(), 1);
        let Command::Send(json) = &cmds[0] else {
            panic!("expected Send")
        };
        let v: Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        let extra = v["@extra"].as_str().unwrap().to_string();
        assert!(c.has_pending());

        // A second send while pending is a no-op.
        assert!(c.send().is_empty());

        // Correlated success clears the draft.
        let reply = json!({
            "@type": "message",
            "@extra": extra,
            "id": 1,
            "chat_id": 9,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": ""}},
        })
        .to_string();
        let out = c.on_reply(&reply);
        assert!(matches!(&out[..], [Command::Sent { chat_id: 9 }]));
        assert!(c.draft().is_empty());
        assert!(!c.has_pending());
    }

    #[test]
    fn send_failure_retains_draft() {
        let dir = temp_dir("ctrl-fail");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        let Command::Send(json) = &c.send()[0] else {
            panic!()
        };
        let extra = serde_json::from_str::<Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        let err = json!({
            "@type": "error",
            "@extra": extra,
            "code": 400,
            "message": "bad",
        })
        .to_string();
        let out = c.on_reply(&err);
        assert!(matches!(&out[..], [Command::Failed { chat_id: 9, message }] if message == "bad"));
        assert_eq!(c.draft().len(), 1, "draft retained for retry");
        assert!(!c.has_pending());
    }

    #[test]
    fn invalid_draft_reports_error_without_sending() {
        let dir = temp_dir("ctrl-invalid");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        // Caption too long.
        c.draft_mut()
            .set_caption("x".repeat(DEFAULT_MAX_CAPTION_CHARS + 1));
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        let out = c.send();
        assert!(
            matches!(&out[..], [Command::Invalid { error }] if matches!(error, ComposeError::CaptionTooLong { .. }))
        );
        assert!(!c.has_pending());
        assert_eq!(c.draft().len(), 1);
    }

    #[test]
    fn tick_reports_timeout_and_clears_pending() {
        let dir = temp_dir("ctrl-timeout");
        let mut c = ComposeMedia::new(ComposeConfig {
            send_timeout: Duration::from_secs(1),
            ..ComposeConfig::default()
        });
        ready(&mut c);
        c.open_chat(3);
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        assert_eq!(c.send().len(), 1);
        assert!(c.has_pending());
        let now = Instant::now() + Duration::from_secs(2);
        let out = c.tick(now);
        assert!(matches!(&out[..], [Command::Failed { chat_id: 3, .. }]));
        assert!(!c.has_pending());
        assert_eq!(c.draft().len(), 1, "draft retained on timeout");
    }

    #[test]
    fn auth_reset_discards_draft_and_rejects_send() {
        let dir = temp_dir("ctrl-auth");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(5);
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        assert_eq!(c.draft().len(), 1);
        c.set_auth_not_ready();
        assert!(c.draft().is_empty());
        assert!(c.send().is_empty(), "not ready => no send");
        c.set_auth_ready();
        assert_eq!(c.epoch(), Epoch(2));
        // Open and build again.
        c.open_chat(5);
        c.draft_mut()
            .add_path(temp_file(&dir, "b.png", &png_bytes()))
            .unwrap();
        assert_eq!(c.send().len(), 1);
    }

    #[test]
    fn foreign_reply_is_ignored() {
        let mut c = controller();
        ready(&mut c);
        c.open_chat(1);
        let reply = json!({"@type": "message", "@extra": "fzr0"}).to_string();
        assert!(c.on_reply(&reply).is_empty());
        // Non-`fzcm` reply does not steal pending.
        let mut c2 = controller();
        ready(&mut c2);
        c2.open_chat(1);
        let dir = temp_dir("ctrl-foreign");
        c2.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        assert_eq!(c2.send().len(), 1);
        assert!(c2.on_reply(&reply).is_empty());
        assert!(c2.has_pending());
    }

    /// Extract the `@extra` token from a controller's single `Command::Send`.
    fn send_extra(c: &mut ComposeMedia) -> (String, i64) {
        let cmds = c.send();
        assert_eq!(cmds.len(), 1);
        let Command::Send(json) = &cmds[0] else {
            panic!("expected Send")
        };
        let v: Value = serde_json::from_str(json).unwrap();
        let extra = v["@extra"].as_str().unwrap().to_string();
        let chat = v["chat_id"].as_i64().unwrap();
        (extra, chat)
    }

    #[test]
    fn send_snapshots_draft_and_restores_on_failure() {
        let dir = temp_dir("ctrl-snap-fail");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        c.draft_mut().set_caption("hello");
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        let (extra, _) = send_extra(&mut c);

        // At dispatch the live draft is cleared and moved into the snapshot; edits are kept separate.
        assert!(c.draft().is_empty());
        assert!(c.has_pending());

        // A failure reply restores the snapshot verbatim so the user can retry.
        let err =
            json!({"@type": "error", "@extra": extra, "code": 400, "message": "boom"}).to_string();
        let out = c.on_reply(&err);
        assert!(matches!(&out[..], [Command::Failed { chat_id: 9, message }] if message == "boom"));
        assert_eq!(c.draft().len(), 1);
        assert_eq!(c.draft().caption(), "hello");
        assert!(!c.has_pending());
    }

    #[test]
    fn send_keeps_edits_made_after_dispatch_on_success() {
        let dir = temp_dir("ctrl-snap-ok");
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        c.draft_mut()
            .add_path(temp_file(&dir, "a.png", &png_bytes()))
            .unwrap();
        let (extra, _) = send_extra(&mut c);
        // Start composing the next message while the first is in flight.
        c.draft_mut()
            .add_path(temp_file(&dir, "b.png", &png_bytes()))
            .unwrap();
        assert_eq!(c.draft().len(), 1, "new edits are kept in the live draft");

        // Success reply drops the snapshot and preserves the user's new edits.
        let reply = json!({"@type": "message", "@extra": extra, "id": 1, "chat_id": 9}).to_string();
        let out = c.on_reply(&reply);
        assert!(matches!(&out[..], [Command::Sent { chat_id: 9 }]));
        assert_eq!(c.draft().len(), 1, "post-dispatch edit survives");
        assert!(!c.has_pending());
    }

    #[test]
    fn pending_snapshot_tempdir_survives_chat_switch_until_reply() {
        let mut c = controller();
        ready(&mut c);
        c.open_chat(9);
        let img = ImageData {
            width: 1,
            height: 1,
            bytes: Cow::Owned(vec![0u8; 4]),
        };
        c.draft_mut().add_clipboard_image(&img).unwrap();
        let temp_dir_path = c.draft().items()[0].path.parent().unwrap().to_path_buf();
        assert!(temp_dir_path.exists());
        let (extra, _) = send_extra(&mut c);

        // Switching chats must not cancel the in-flight send or delete the snapshot's temp files.
        c.open_chat(10);
        assert!(c.has_pending(), "pending send survives a chat switch");
        assert!(
            temp_dir_path.exists(),
            "clipboard temp dir must live until the reply"
        );

        // Resolving success drops the snapshot (and its temp dir).
        let reply =
            json!({"@type": "message", "@extra": extra, "id": 1, "chat_id": 10}).to_string();
        let out = c.on_reply(&reply);
        assert!(matches!(&out[..], [Command::Sent { chat_id: 9 }]));
        assert!(!c.has_pending());
        assert!(
            !temp_dir_path.exists(),
            "clipboard temp dir must be removed once the send resolves"
        );
    }
}
