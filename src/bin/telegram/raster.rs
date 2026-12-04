//! Bounded raster decoding and thumbnail selection for chat photos & avatars.
//!
//! This is a pure, in-memory-friendly helper for the connected/desktop slice. It
//! has no UI and no filesystem cache of its own: callers hand it bytes (or a
//! validated local path under a trusted root) and get back bounded RGBA8 pixels,
//! plus helpers to choose which Telegram raster file to fetch.
//!
//! It deliberately reuses the already-available `image` build (only the codecs are
//! enabled) and never introduces another media engine. Supported sources are the
//! static rasters Telegram photos/avatars/thumbnails use: **JPEG, PNG and WebP**.
//! Animated formats (GIF, WebM, TGS) and MPEG4 thumbnails are out of scope —
//! thumbnails are for display, not playback.
//!
//! # Trust posture
//!
//! * Encoded size is capped at [`MAX_ENCODED_BYTES`] before any parsing, and a
//!   bounded file read never loads more than that.
//! * The container must be a recognisable JPEG/PNG/WebP header (magic); anything
//!   else is rejected as unsupported.
//! * Dimensions are read from the header *before* the pixel buffer is allocated,
//!   and both axes are capped by [`MAX_DIM`]; the decoded buffer is additionally
//!   capped by [`image::Limits`] so an untrusted file cannot cause a huge
//!   allocation.
//! * Completed paths must resolve to a regular file inside a caller-provided
//!   trusted canonical cache/files root (symlink escapes and directories are
//!   rejected; see the TOCTOU note).
//! * File identities are validated as positive `i32` (TDLib `file.id`), and sizes
//!   are 1..=[`MAX_DIM`].
//!
//! # Spoiler / secret posture
//!
//! For `messagePhoto` / `messageVideo` / `messageAnimation` we expose the caller a
//! way to decide whether to *auto-reveal*: only an explicit `has_spoiler:false`
//! and `is_secret:false` allows it. We do **not** bypass a spoiler; we leave it to
//! the UI to show a blurred/tap-to-reveal placeholder (separate spoiler support)
//! while still being able to decode the file underneath.
//!
//! # TOCTOU scope
//!
//! Path canonicalization/stat and the subsequent read are separate steps. We
//! canonicalize and stat the path, then read the canonical path for decoding; a
//! file swapped between those steps is not re-verified. Callers should run this on
//! a worker thread (it is synchronous and owns all its state).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbaImage};
use serde_json::Value;

use crate::telegram::preview::AuthEpoch;

/// Maximum encoded JPEG/PNG/WebP size we are willing to read, in bytes (8 MiB).
pub const MAX_ENCODED_BYTES: usize = 8 * 1024 * 1024;

/// Smallest permitted raster edge, inclusive.
pub const MIN_DIM: u32 = 1;

/// Largest permitted raster edge, inclusive. Caps both the header-reported
/// dimension check and the `image::Limits` guard.
pub const MAX_DIM: u32 = 4096;

/// Upper bound on the decoded RGBA8 buffer, in bytes.
pub const MAX_PIXEL_BYTES: usize = (MAX_DIM as usize) * (MAX_DIM as usize) * 4;

/// Target longest edge for the inline photo and expanded viewer (prefer a size as
/// close to this as possible without going above the decode bound).
pub const PHOTO_TARGET_EDGE: u32 = 1024;

/// The raster codecs this slice understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterFormat {
    Jpeg,
    Png,
    Webp,
    Gif,
}

impl RasterFormat {
    /// Detect the raster format from the container magic; `None` for unsupported.
    pub fn from_magic(bytes: &[u8]) -> Option<RasterFormat> {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(RasterFormat::Jpeg)
        } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some(RasterFormat::Png)
        } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes[8..12] == *b"WEBP" {
            Some(RasterFormat::Webp)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(RasterFormat::Gif)
        } else {
            None
        }
    }

    fn image_format(self) -> ImageFormat {
        match self {
            RasterFormat::Jpeg => ImageFormat::Jpeg,
            RasterFormat::Png => ImageFormat::Png,
            RasterFormat::Webp => ImageFormat::WebP,
            RasterFormat::Gif => ImageFormat::Gif,
        }
    }
}

/// A decoded raster image (CPU-side RGBA8, bound by [`MAX_PIXEL_BYTES`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major; length is always `width * height * 4`.
    pub rgba: Vec<u8>,
}

impl Raster {
    /// The number of bytes in the RGBA8 buffer (always `width * height * 4`).
    #[allow(dead_code)] // convenience accessor; used by tests/callers.
    pub fn byte_len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// Errors produced by raster decoding and file-path validation.
#[derive(Debug)]
pub enum RasterError {
    /// `file_id` was not a positive `i32`.
    NonPositiveFileId(i32),
    /// The bounded active-request set was full.
    TooManyActive { limit: usize },
    /// The encoded input exceeded [`MAX_ENCODED_BYTES`].
    OverEncodedSize { size: usize, limit: usize },
    /// The container was not a JPEG/PNG/WebP header.
    UnsupportedFormat,
    /// The container was recognisable but could not be decoded.
    Corrupt { message: String },
    /// Either axis was outside [`MIN_DIM`]..=[`MAX_DIM`].
    BadDimensions {
        width: u32,
        height: u32,
        min: u32,
        max: u32,
    },
    /// The completed local path was empty.
    EmptyLocalPath,
    /// The completed path resolved outside the trusted files root.
    PathEscapesRoot { path: PathBuf, root: PathBuf },
    /// The completed path resolved to something that is not a regular file.
    NotRegularFile { path: PathBuf },
    /// File system / IO failure.
    Io(std::io::Error),
}

impl std::fmt::Display for RasterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RasterError::NonPositiveFileId(id) => {
                write!(f, "file id {id} is not a positive i32")
            }
            RasterError::TooManyActive { limit } => {
                write!(f, "too many active raster requests (limit {limit})")
            }
            RasterError::OverEncodedSize { size, limit } => {
                write!(f, "raster is {size} bytes, over the {limit}-byte limit")
            }
            RasterError::UnsupportedFormat => write!(f, "not a JPEG/PNG/WebP raster"),
            RasterError::Corrupt { message } => write!(f, "corrupt raster: {message}"),
            RasterError::BadDimensions {
                width,
                height,
                min,
                max,
            } => write!(
                f,
                "raster is {width}x{height}; expected both axes in {min}..={max}"
            ),
            RasterError::EmptyLocalPath => write!(f, "completed path is empty"),
            RasterError::PathEscapesRoot { path, root } => {
                write!(f, "path {path:?} resolves outside root {root:?}")
            }
            RasterError::NotRegularFile { path } => {
                write!(f, "path {path:?} is not a regular file")
            }
            RasterError::Io(err) => write!(f, "raster IO error: {err}"),
        }
    }
}

impl std::error::Error for RasterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RasterError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for RasterError {
    fn from(err: std::io::Error) -> Self {
        RasterError::Io(err)
    }
}

/// The raster result type.
pub type Result<T> = std::result::Result<T, RasterError>;

/// Decode raster bytes already in memory (JPEG/PNG/WebP/GIF still).
///
/// Checks the encoded-size cap and the container magic before touching the
/// decoder, reads the header dimensions without allocating, bounds both axes and
/// the decoded allocation, then decodes to RGBA8 (alpha preserved; opaque sources
/// expand to alpha 255).
pub fn decode_bytes(bytes: &[u8]) -> Result<Raster> {
    // 1. Encoded-size cap, before parsing.
    if bytes.len() > MAX_ENCODED_BYTES {
        return Err(RasterError::OverEncodedSize {
            size: bytes.len(),
            limit: MAX_ENCODED_BYTES,
        });
    }

    // 2. Header magic (allowlisted formats only).
    let format = RasterFormat::from_magic(bytes).ok_or(RasterError::UnsupportedFormat)?;

    // 3. Header dimensions, read without allocating pixels.
    let (width, height) = declared_dimensions(bytes, format)?;

    // 4. Bound both axes.
    if !(MIN_DIM..=MAX_DIM).contains(&width) || !(MIN_DIM..=MAX_DIM).contains(&height) {
        return Err(RasterError::BadDimensions {
            width,
            height,
            min: MIN_DIM,
            max: MAX_DIM,
        });
    }

    // 5. Bound the decoded allocation.
    let pixel_bytes = (width as usize) * (height as usize) * 4;
    if pixel_bytes > MAX_PIXEL_BYTES {
        return Err(RasterError::BadDimensions {
            width,
            height,
            min: MIN_DIM,
            max: MAX_DIM,
        });
    }

    // 6. Decode with hard limits (defense-in-depth for the decoder's internal allocs).
    let mut reader = reader_for(bytes, format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIM);
    limits.max_image_height = Some(MAX_DIM);
    limits.max_alloc = Some(MAX_PIXEL_BYTES as u64);
    reader.limits(limits);

    let dynamic = reader.decode().map_err(|err| RasterError::Corrupt {
        message: err.to_string(),
    })?;

    if dynamic.width() != width || dynamic.height() != height {
        return Err(RasterError::Corrupt {
            message: format!(
                "decoded {}x{} but header declared {width}x{height}",
                dynamic.width(),
                dynamic.height()
            ),
        });
    }

    Ok(Raster {
        width,
        height,
        rgba: dynamic.to_rgba8().into_raw(),
    })
}

/// Decode a local raster file, validated against a trusted canonical files root.
///
/// The path must resolve to a regular file in an allowed TDLib cache subtree.
/// The file is then read with a hard [`MAX_ENCODED_BYTES`] cap and decoded.
#[allow(dead_code)] // public API; the worker path decodes already-validated bytes.
pub fn decode_path(path: &Path, root: &Path) -> Result<Raster> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let path = validate_path(&canonical_root, path)?;
    let bytes = read_bounded(&path, MAX_ENCODED_BYTES)?;
    decode_bytes(&bytes)
}

/// Require `path` to be an ordinary file in an allowed cache subtree.
///
/// Symlinks are resolved; a symlink that escapes the root, or a directory, is
/// rejected. Point-in-time check (see the TOCTOU note).
fn validate_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(RasterError::EmptyLocalPath);
    }
    let canonical = std::fs::canonicalize(path)?;
    if !super::client::is_preview_cache_path(root, &canonical) {
        return Err(RasterError::PathEscapesRoot {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }
    if !std::fs::metadata(&canonical)?.is_file() {
        return Err(RasterError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok(canonical)
}

/// Read at most `cap + 1` bytes from `path`, so a larger file is detected without
/// loading it all (the downstream [`decode_bytes`] rejects it as over-size).
fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    file.by_ref().take(cap as u64 + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Build an image reader for the given bytes, pinned to the detected format.
fn reader_for(bytes: &[u8], format: RasterFormat) -> ImageReader<BufReader<Cursor<&[u8]>>> {
    let mut reader = ImageReader::new(BufReader::new(Cursor::new(bytes)));
    reader.set_format(format.image_format());
    reader
}

/// Read the declared dimensions from the header without decoding.
fn declared_dimensions(bytes: &[u8], format: RasterFormat) -> Result<(u32, u32)> {
    let reader = reader_for(bytes, format);
    reader
        .into_dimensions()
        .map_err(|err| RasterError::Corrupt {
            message: err.to_string(),
        })
}

// ---------------------------------------------------------------- photo sizes

/// A validated entry from `photoSize` (TDLib `messagePhoto.photo.sizes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoSize {
    /// Positive TDLib `file.id` of the underlying file.
    pub file_id: i32,
    pub width: u32,
    pub height: u32,
    /// The `type` hint string ("t", "m", "x", ...), kept for callers.
    pub kind: String,
}

impl PhotoSize {
    /// Parse a `photoSize` object; returns `None` when the file id is non-positive
    /// or the dimensions are invalid (strict: malformed sizes are ignored).
    pub fn from_value(v: &Value) -> Option<PhotoSize> {
        let file_id = file_id(v.get("photo")?)?;
        let width = positive_dim(v, "width")?;
        let height = positive_dim(v, "height")?;
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some(PhotoSize {
            file_id,
            width,
            height,
            kind,
        })
    }
}

/// A chosen raster photo thumbnail (file identity + dimensions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhotoThumb {
    pub file_id: i32,
    pub width: u32,
    pub height: u32,
}

/// Strictly pick a thumbnail from `messagePhoto.photo.sizes`.
///
/// Malformed sizes (non-positive file id or out-of-bounds dimensions) are
/// ignored. Prefer the longest edge closest to [`PHOTO_TARGET_EDGE`] for both
/// portrait and landscape photos, breaking ties toward the smaller area.
pub fn select_photo_thumbnail(sizes: &[PhotoSize]) -> Option<PhotoThumb> {
    let valid: Vec<&PhotoSize> = sizes
        .iter()
        .filter(|s| s.file_id > 0 && in_bounds(s.width) && in_bounds(s.height))
        .collect();
    let best = valid.iter().min_by_key(|s| {
        let dist = s.width.max(s.height).abs_diff(PHOTO_TARGET_EDGE);
        (dist, s.width * s.height)
    })?;
    Some(PhotoThumb {
        file_id: best.file_id,
        width: best.width,
        height: best.height,
    })
}

/// A messagePhoto selection: whether it may be auto-revealed, plus its chosen
/// thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagePhoto {
    pub has_spoiler: bool,
    pub is_secret: bool,
    pub thumb: Option<PhotoThumb>,
}

impl MessagePhoto {
    /// Only an explicit `has_spoiler:false` and `is_secret:false` allows reveal.
    pub fn reveal(&self) -> bool {
        !self.has_spoiler && !self.is_secret
    }
}

/// Parse a `messagePhoto` content object, selecting its thumbnail.
pub fn message_photo(content: &Value) -> Option<MessagePhoto> {
    if content.get("@type").and_then(Value::as_str) != Some("messagePhoto") {
        return None;
    }
    let photo = content.get("photo")?;
    let sizes = photo.get("sizes")?.as_array()?;
    let parsed: Vec<PhotoSize> = sizes.iter().filter_map(PhotoSize::from_value).collect();
    Some(MessagePhoto {
        has_spoiler: content
            .get("has_spoiler")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        is_secret: content
            .get("is_secret")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        thumb: select_photo_thumbnail(&parsed),
    })
}

/// Decide whether a content object can be auto-revealed.
///
/// For `messagePhoto` / `messageVideo` / `messageAnimation` we require an explicit
/// `has_spoiler:false` and `is_secret:false`. Other content types have no spoiler
/// concept and are allowed. A `false` here is not a bypass: it is the signal to
/// show a spoiler placeholder and let the user reveal on demand.
pub fn content_reveal(content: &Value) -> bool {
    let kind = content.get("@type").and_then(Value::as_str);
    if !matches!(
        kind,
        Some("messagePhoto" | "messageVideo" | "messageAnimation")
    ) {
        return true;
    }
    let has_spoiler = content
        .get("has_spoiler")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let is_secret = content
        .get("is_secret")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    !has_spoiler && !is_secret
}

// ------------------------------------------------------------- thumbnails (raster)

/// A raster thumbnail identity + dimensions extracted from a media thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RasterThumb {
    pub file_id: i32,
    pub width: u32,
    pub height: u32,
    pub format: RasterFormat,
}

/// Extract a raster thumbnail (JPEG/PNG/WebP/GIF first frame) from media.
///
/// Handles `messageVideo.video.thumbnail`, `messageAnimation.animation.thumbnail`
/// and `messageSticker.sticker.thumbnail`. MPEG4, TGS and WebM thumbnails
/// are ignored — thumbnail display is not playback.
pub fn raster_thumbnail(content: &Value) -> Option<RasterThumb> {
    let thumb = match content.get("@type").and_then(Value::as_str)? {
        "messageVideo" => content.pointer("/video/thumbnail"),
        "messageAnimation" => content.pointer("/animation/thumbnail"),
        "messageSticker" => content.pointer("/sticker/thumbnail"),
        _ => return None,
    }?;
    thumbnail_from_obj(thumb)
}

/// If Telegram supplies an actual GIF rather than an MP4 animation, the
/// bounded raster worker can use its first frame when there is no cover.
pub fn native_gif_cover(content: &Value) -> Option<RasterThumb> {
    if content.get("@type")?.as_str()? != "messageAnimation" {
        return None;
    }
    let animation = content.get("animation")?;
    if animation.get("mime_type")?.as_str()? != "image/gif" {
        return None;
    }
    Some(RasterThumb {
        file_id: file_id(animation.get("animation")?)?,
        width: positive_dim(animation, "width")?,
        height: positive_dim(animation, "height")?,
        format: RasterFormat::Gif,
    })
}

/// Validate a `thumbnail` object and return its raster identity.
pub(super) fn thumbnail_from_obj(v: &Value) -> Option<RasterThumb> {
    let format = thumbnail_format(v.get("format")?)?;
    let file_id = file_id(v.get("file")?)?;
    let width = positive_dim(v, "width")?;
    let height = positive_dim(v, "height")?;
    Some(RasterThumb {
        file_id,
        width,
        height,
        format,
    })
}

fn thumbnail_format(v: &Value) -> Option<RasterFormat> {
    match v.get("@type").and_then(Value::as_str)? {
        "thumbnailFormatJpeg" => Some(RasterFormat::Jpeg),
        "thumbnailFormatPng" => Some(RasterFormat::Png),
        "thumbnailFormatWebp" => Some(RasterFormat::Webp),
        "thumbnailFormatGif" => Some(RasterFormat::Gif),
        _ => None,
    }
}

// --------------------------------------------------------------------- avatars

/// A small avatar file identity: the positive file id plus an optional durable
/// `remote.unique_id` for cache keying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasterFileRef {
    pub file_id: i32,
    pub unique_id: Option<String>,
}

/// Extract the small avatar file identity from a user/chat photo object.
///
/// Handles `profilePhoto` / `chatPhotoInfo` (`small:file`) and `chatPhoto`
/// (chooses the smallest valid entry from `sizes`). Returns `None` when no small
/// file can be positively identified.
pub fn small_avatar_file(value: &Value) -> Option<RasterFileRef> {
    if let Some(small) = value.get("small") {
        return file_ref(small);
    }
    if let Some(sizes) = value.get("sizes").and_then(Value::as_array) {
        let smallest = sizes
            .iter()
            .filter_map(PhotoSize::from_value)
            .filter(|s| s.file_id > 0)
            .min_by_key(|s| (s.width, s.height))?;
        return Some(RasterFileRef {
            file_id: smallest.file_id,
            unique_id: None,
        });
    }
    None
}

// ------------------------------------------------------------------ value helpers

/// Parse a positive i32 TDLib file id from a `file` object.
fn file_id(v: &Value) -> Option<i32> {
    if v.get("@type").and_then(Value::as_str) != Some("file") {
        return None;
    }
    let id = i32::try_from(v.get("id")?.as_i64()?).ok()?;
    (id > 0).then_some(id)
}

/// Parse a `file` object into a [`RasterFileRef`].
fn file_ref(v: &Value) -> Option<RasterFileRef> {
    let file_id = file_id(v)?;
    let unique_id = v
        .get("remote")
        .and_then(|r| r.get("unique_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    Some(RasterFileRef { file_id, unique_id })
}

/// Positive width/height within bounds.
fn positive_dim(v: &Value, key: &str) -> Option<u32> {
    let n = v.get(key)?.as_i64()?;
    let n = u32::try_from(n).ok()?;
    (n > 0).then_some(n)
}

fn in_bounds(n: u32) -> bool {
    (MIN_DIM..=MAX_DIM).contains(&n)
}

// ------------------------------------------------------------- preview pipeline

/// Largest edge we will **store/display** for an inline raster or avatar. Even
/// though we may decode up to [`MAX_DIM`], we immediately downscale to this budget
/// so a huge photo never fills the (bounded) texture cache with uncompressed
/// pixels. This is intentionally smaller than [`MAX_DIM`].
pub const MAX_DISPLAY_DIM: u32 = 1024;

/// Low priority for **automatic** raster previews (photos, media covers, avatars):
/// they are scheduled for visible rows only and must not preempt user-initiated
/// requests. TDLib schedules higher priorities first.
pub const AUTO_PRIORITY: i32 = 1;

/// Higher priority for a **manual** user action (an explicit retry of a failed
/// preview), so it is scheduled before the background auto batch.
pub const RETRY_PRIORITY: i32 = 32;

/// Download from the start of the file.
pub const DEFAULT_OFFSET: i64 = 0;
/// A finite download limit: we only ever decode a bounded raster ([`MAX_ENCODED_BYTES`]),
/// so we never ask TDLib to pull more than one byte past that cap. This stops a huge
/// source image from being downloaded whole before being declared un-decodable.
pub const DEFAULT_LIMIT: i64 = (MAX_ENCODED_BYTES as i64) + 1;
/// Return the file state immediately; completion arrives via `updateFile`.
pub const DEFAULT_SYNCHRONOUS: bool = false;

const DEFAULT_WORKERS: usize = 2;
const DEFAULT_MAX_JOBS: usize = 8;
const DEFAULT_MAX_RESULTS: usize = 32;
const DEFAULT_MAX_ACTIVE: usize = 64;
/// How long an active request may wait for its download to complete before it is
/// dropped from the (bounded) active set.
const PENDING_TIMEOUT: Duration = Duration::from_secs(30);

/// Opaque identity of a single raster preview/avatar request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RasterRequestId(pub u64);

/// A `downloadFile` command for the session to serialize and send to TDLib. This
/// module never issues network calls itself.
#[derive(Debug, Clone)]
pub struct RasterCommand {
    pub file_id: i32,
    pub priority: i32,
    pub offset: i64,
    pub limit: i64,
    pub synchronous: bool,
    /// Value to place in the TDLib `@extra`; the matching reply echoes it.
    pub extra: String,
    /// Local identity used to correlate the reply/update to the request.
    pub request_id: RasterRequestId,
}

impl RasterCommand {
    /// Render the TDLib JSON for `downloadFile`, to be sent by the session.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "@type": "downloadFile",
            "file_id": self.file_id,
            "priority": self.priority,
            "offset": self.offset,
            "limit": self.limit,
            "synchronous": self.synchronous,
            "@extra": self.extra,
        })
        .to_string()
    }
}

/// The identity fields carried on every result, so the caller can ignore stale
/// or cancelled items the controller has already filtered.
///
/// `outcome` is not `Clone`/`PartialEq` because it may carry a [`RasterError`]
/// (which may wrap an `std::io::Error`); compare via the fields or `matches!`.
#[derive(Debug)]
pub struct RasterResult {
    pub request_id: RasterRequestId,
    pub epoch: AuthEpoch,
    /// The file this decode was for; useful for callers that need to correlate.
    #[allow(dead_code)] // public API; the connected UI correlates via request_id.
    pub file_id: i32,
    pub outcome: Result<Raster>,
}

#[derive(Debug)]
struct DecodeJob {
    request_id: RasterRequestId,
    epoch: AuthEpoch,
    file_id: i32,
    path: PathBuf,
    /// The display budget this job must downscale to before returning.
    max_display_dim: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestStatus {
    /// The `downloadFile` was requested but completion has not been seen.
    AwaitingDownload,
    /// Completion seen and a decode job was enqueued; a result is expected.
    Decoding,
    /// The decode job could not be enqueued (queue full) — best-effort dropped.
    Dropped,
}

#[derive(Debug)]
struct ActiveRequest {
    file_id: i32,
    epoch: AuthEpoch,
    extra: String,
    status: RequestStatus,
    created_at: Instant,
}

/// A bounded, credential-free raster decode controller.
///
/// It owns all state and a small fixed worker pool. It is `Send` and is intended
/// to be driven from the session/GUI thread while the workers decode off the UI
/// thread. It mirrors [`crate::telegram::preview::PreviewController`]'s contract
/// and reuses the same [`AuthEpoch`] sentinel, so a session can run both against
/// the same epoch and both are invalidated together on re-authentication.
pub struct RasterController {
    epoch: AuthEpoch,
    next_request_id: u64,
    active: HashMap<RasterRequestId, ActiveRequest>,
    job_tx: Option<SyncSender<DecodeJob>>,
    // Kept (in addition to the workers' clones) so the result channel is kept
    // open from the controller side, and so tests can inject results directly.
    #[cfg(test)]
    result_tx: SyncSender<RasterResult>,
    result_rx: Receiver<RasterResult>,
    max_active: usize,
    max_display_dim: u32,
}

impl RasterController {
    /// Build a controller with default worker/capacity settings.
    pub fn new(files_root: impl Into<PathBuf>) -> Self {
        Self::with_capacity(
            files_root,
            DEFAULT_WORKERS,
            DEFAULT_MAX_JOBS,
            DEFAULT_MAX_RESULTS,
            DEFAULT_MAX_ACTIVE,
            MAX_DISPLAY_DIM,
        )
    }

    /// Build a controller with explicit worker count and queue capacities.
    pub fn with_capacity(
        files_root: impl Into<PathBuf>,
        workers: usize,
        max_jobs: usize,
        max_results: usize,
        max_active: usize,
        max_display_dim: u32,
    ) -> Self {
        let files_root = files_root.into();
        let workers = workers.max(1);
        let max_jobs = max_jobs.max(1);
        let max_results = max_results.max(1);
        let max_display_dim = max_display_dim.max(1);

        let (job_tx, job_rx) = sync_channel::<DecodeJob>(max_jobs);
        let (result_tx, result_rx) = sync_channel::<RasterResult>(max_results);
        let job_rx = Arc::new(Mutex::new(job_rx));

        for _ in 0..workers {
            let rx = Arc::clone(&job_rx);
            let tx = result_tx.clone();
            let root = files_root.clone();
            thread::spawn(move || worker(rx, tx, root));
        }

        RasterController {
            epoch: AuthEpoch(0),
            next_request_id: 1,
            active: HashMap::new(),
            job_tx: Some(job_tx),
            #[cfg(test)]
            result_tx,
            result_rx,
            max_active,
            max_display_dim,
        }
    }

    /// Whether any request is still pending (awaiting a download or being decoded).
    /// Used to schedule bounded repaints while previews are in flight, and to stop
    /// repainting once the active set drains (idle state).
    pub fn has_pending_work(&self) -> bool {
        !self.active.is_empty()
    }

    #[allow(dead_code)] // public API; the connected UI tracks via drain_results.
    pub fn is_pending(&self, id: RasterRequestId) -> bool {
        self.active.contains_key(&id)
    }

    /// Set the auth epoch, dropping all active requests from older epochs.
    ///
    /// Any in-flight decode from an older epoch is ignored when results are
    /// drained (its identity no longer matches).
    pub fn set_epoch(&mut self, epoch: AuthEpoch) {
        if epoch == self.epoch {
            return;
        }
        self.epoch = epoch;
        self.active.retain(|_, req| req.epoch == epoch);
    }

    /// Cancel a single request; any later result for it is ignored.
    pub fn cancel(&mut self, request_id: RasterRequestId) {
        self.active.remove(&request_id);
    }

    /// Cancel every active request.
    pub fn cancel_all(&mut self) {
        self.active.clear();
    }

    /// Request a raster decode for `file_id`.
    ///
    /// `file_id` must be a positive `i32` (TDLib `file.id`). Returns the
    /// `downloadFile` command to send; the command's `extra` is what the matching
    /// reply will echo.
    pub fn request(&mut self, file_id: i32, priority: i32) -> Result<RasterCommand> {
        if file_id <= 0 {
            return Err(RasterError::NonPositiveFileId(file_id));
        }
        self.prune();
        if self.active.len() >= self.max_active {
            return Err(RasterError::TooManyActive {
                limit: self.max_active,
            });
        }

        let request_id = RasterRequestId(self.next_request_id);
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let extra = format!("fzi:{}:{}", self.epoch.0, request_id.0);
        self.active.insert(
            request_id,
            ActiveRequest {
                file_id,
                epoch: self.epoch,
                extra: extra.clone(),
                status: RequestStatus::AwaitingDownload,
                created_at: Instant::now(),
            },
        );

        Ok(RasterCommand {
            file_id,
            priority,
            offset: DEFAULT_OFFSET,
            limit: DEFAULT_LIMIT,
            synchronous: DEFAULT_SYNCHRONOUS,
            extra,
            request_id,
        })
    }

    /// Queue an already completed TDLib file without issuing a second download.
    /// The same bounded worker validates the path and decodes it.
    pub fn decode_cached(&mut self, file_id: i32, path: PathBuf) -> Result<RasterRequestId> {
        let id = self.request(file_id, AUTO_PRIORITY)?.request_id;
        self.enqueue_decode(id, path);
        Ok(id)
    }

    /// Handle a tagged `downloadFile` reply, accepting only if `extra` matches an
    /// active request AND `file.id` matches that request's `file_id`.
    pub fn handle_download_reply(&mut self, extra: &str, file: &crate::telegram::preview::TdFile) {
        if file.id <= 0 {
            return;
        }
        let Some(id) = self
            .active
            .iter()
            .find(|(_, req)| req.extra == extra)
            .map(|(id, _)| *id)
        else {
            return;
        };
        if self.active[&id].file_id != file.id {
            return;
        }
        self.handle_file(id, file);
    }

    /// Handle an `updateFile` update, accepting only if there is an active request
    /// whose `file_id` equals `file.id`.
    pub fn handle_update_file(&mut self, file: &crate::telegram::preview::TdFile) {
        if file.id <= 0 {
            return;
        }
        let ids: Vec<RasterRequestId> = self
            .active
            .iter()
            .filter(|(_, req)| {
                req.file_id == file.id && req.status == RequestStatus::AwaitingDownload
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.handle_file(id, file);
        }
    }

    fn handle_file(&mut self, id: RasterRequestId, file: &crate::telegram::preview::TdFile) {
        if file.size >= DEFAULT_LIMIT
            || (file.download_offset == DEFAULT_OFFSET
                && file.downloaded_prefix_size >= DEFAULT_LIMIT)
        {
            // Reaching the sentinel limit confirms oversize, not a complete file.
            // Never pass partially downloaded data to the decoder.
            self.active.remove(&id);
        } else if file.download_completed {
            self.complete(id, file);
        }
    }

    /// Drain any completed, current results (bounded, non-blocking).
    ///
    /// Results whose epoch is stale, or whose request was cancelled/removed, are
    /// silently dropped.
    pub fn drain_results(&mut self) -> Vec<RasterResult> {
        let mut out = Vec::new();
        while let Ok(result) = self.result_rx.try_recv() {
            let accept = result.epoch == self.epoch
                && matches!(
                    self.active.get(&result.request_id),
                    Some(req) if req.status == RequestStatus::Decoding
                );
            if accept {
                self.active.remove(&result.request_id);
                out.push(result);
            }
        }
        self.prune();
        out
    }

    /// Internal: move one request from awaiting-download to decoding.
    fn complete(&mut self, id: RasterRequestId, file: &crate::telegram::preview::TdFile) {
        self.enqueue_decode(
            id,
            PathBuf::from(file.local_path.clone().unwrap_or_default()),
        );
    }

    fn enqueue_decode(&mut self, id: RasterRequestId, path: PathBuf) {
        let Some(req) = self.active.get_mut(&id) else {
            return;
        };
        if req.status != RequestStatus::AwaitingDownload {
            return;
        }
        let job = DecodeJob {
            request_id: id,
            epoch: req.epoch,
            file_id: req.file_id,
            path,
            max_display_dim: self.max_display_dim,
        };
        let enqueued = self
            .job_tx
            .as_ref()
            .map(|tx| tx.try_send(job).is_ok())
            .unwrap_or(false);
        req.status = if enqueued {
            RequestStatus::Decoding
        } else {
            RequestStatus::Dropped
        };
    }

    /// Internal: drop requests that are finished, dropped, or overdue.
    fn prune(&mut self) {
        let now = Instant::now();
        self.active.retain(|_, req| match req.status {
            RequestStatus::Dropped => false,
            RequestStatus::AwaitingDownload => now.duration_since(req.created_at) < PENDING_TIMEOUT,
            RequestStatus::Decoding => now.duration_since(req.created_at) < PENDING_TIMEOUT,
        });
    }

    /// Internal test helper: inject a result as a worker would.
    #[cfg(test)]
    fn feed_result(&self, result: RasterResult) {
        self.result_tx.try_send(result).expect("test result queue");
    }
}

/// One worker-loop iteration: pull a job, validate/read/decode/downscale, and push
/// a result. Results are sent blocking so a bounded result buffer applies
/// backpressure. Dropping the controller disconnects both channels, so the
/// workers exit without making shutdown wait for I/O or decoding.
fn worker(rx: Arc<Mutex<Receiver<DecodeJob>>>, tx: SyncSender<RasterResult>, root: PathBuf) {
    loop {
        let job = {
            let guard = rx.lock().expect("job receiver mutex");
            match guard.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };
        let result = RasterResult {
            request_id: job.request_id,
            epoch: job.epoch,
            file_id: job.file_id,
            outcome: process_job(&root, &job),
        };
        if tx.send(result).is_err() {
            break;
        }
    }
}

/// Validate the completed path and decode the bounded raster bytes.
///
/// This is the synchronous core of a worker iteration; it is also directly
/// callable in tests without spawning threads.
fn process_job(root: &Path, job: &DecodeJob) -> Result<Raster> {
    let root = std::fs::canonicalize(root)?;
    let path = validate_path(&root, &job.path)?;
    let bytes = read_bounded(&path, MAX_ENCODED_BYTES)?;
    let raster = decode_bytes(&bytes)?;
    Ok(downscale(raster, job.max_display_dim))
}

/// Downscale a decoded raster to a display budget, returning it unchanged if it
/// already fits. This holds the stored/uploaded pixels to a strict bound so large
/// photos can never fill the bounded texture cache.
fn downscale(raster: Raster, max_dim: u32) -> Raster {
    let Raster {
        width,
        height,
        rgba,
    } = raster;
    if width <= max_dim && height <= max_dim {
        return Raster {
            width,
            height,
            rgba,
        };
    }
    let scale = (max_dim as f32 / width as f32).min(max_dim as f32 / height as f32);
    let nw = ((width as f32 * scale).round() as u32).max(1);
    let nh = ((height as f32 * scale).round() as u32).max(1);
    match RgbaImage::from_raw(width, height, rgba) {
        Some(img) => {
            let dynimg: DynamicImage = DynamicImage::ImageRgba8(img);
            let resized = dynimg.resize(nw, nh, FilterType::Triangle);
            let rgba = resized.to_rgba8().into_raw();
            Raster {
                width: nw,
                height: nh,
                rgba,
            }
        }
        None => Raster {
            width,
            height,
            rgba: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::{jpeg::JpegEncoder, png::PngEncoder, webp::WebPEncoder};
    use image::{ExtendedColorType, ImageEncoder};
    use serde_json::json;

    /// A 4x4 RGBA source: red corner, blue corner, rest transparent.
    fn px4() -> Vec<u8> {
        let mut px = vec![0u8; 4 * 4 * 4];
        px[0..4].copy_from_slice(&[255, 0, 0, 255]);
        let last = 4 * 4 * 4 - 4;
        px[last..last + 4].copy_from_slice(&[0, 0, 255, 255]);
        px
    }

    fn encode_png(px: &[u8], w: u32, h: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(px, w, h, ExtendedColorType::Rgba8)
            .expect("png encode");
        bytes
    }

    fn encode_jpeg(px: &[u8], w: u32, h: u32) -> Vec<u8> {
        // JPEG has no alpha; strip to RGB before encoding.
        let rgb: Vec<u8> = px
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .write_image(&rgb, w, h, ExtendedColorType::Rgb8)
            .expect("jpeg encode");
        bytes
    }

    fn encode_webp(px: &[u8], w: u32, h: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        WebPEncoder::new_lossless(&mut bytes)
            .write_image(px, w, h, ExtendedColorType::Rgba8)
            .expect("webp encode");
        bytes
    }

    #[test]
    fn decodes_png_losslessly_preserving_alpha() {
        let px = px4();
        let r = decode_bytes(&encode_png(&px, 4, 4)).expect("png decodes");
        assert_eq!((r.width, r.height), (4, 4));
        assert_eq!(r.rgba, px, "PNG must be lossless");
    }

    #[test]
    fn decodes_webp_losslessly_preserving_alpha() {
        let px = px4();
        let r = decode_bytes(&encode_webp(&px, 4, 4)).expect("webp decodes");
        assert_eq!((r.width, r.height), (4, 4));
        assert_eq!(r.rgba, px, "WebP must be lossless");
    }

    #[test]
    fn decodes_jpeg_expanding_to_rgba() {
        let px = px4();
        let r = decode_bytes(&encode_jpeg(&px, 4, 4)).expect("jpeg decodes");
        assert_eq!((r.width, r.height), (4, 4));
        assert_eq!(r.rgba.len(), 4 * 4 * 4);
        // JPEG is lossy but red-dominant and fully opaque.
        assert!(r.rgba[0] > 100, "first pixel should be red-dominant");
        assert_eq!(r.rgba[3], 255, "jpeg has no alpha; expanded to opaque");
        assert_eq!(r.byte_len(), 4 * 4 * 4);
    }

    #[test]
    fn rejects_oversize_encoded() {
        let mut big = vec![0u8; MAX_ENCODED_BYTES + 1];
        big[0..3].copy_from_slice(&[0xFF, 0xD8, 0xFF]); // JPEG magic so only the size gate triggers
        assert!(matches!(
            decode_bytes(&big),
            Err(RasterError::OverEncodedSize { .. })
        ));
    }

    #[test]
    fn rejects_non_raster_magic() {
        // PNG signature is recognised but the payload is too short to decode.
        assert!(matches!(
            decode_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\r"),
            Err(RasterError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_bytes(b"GIF87a...."),
            Err(RasterError::Corrupt { .. })
        ));
        assert!(matches!(
            decode_bytes(b"short"),
            Err(RasterError::UnsupportedFormat)
        ));
    }

    #[test]
    fn decodes_the_first_frame_of_a_gif() {
        let mut encoded = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut encoded);
            for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
                let image = RgbaImage::from_pixel(2, 2, image::Rgba(color));
                encoder.encode_frame(image::Frame::new(image)).unwrap();
            }
        }
        let frame = decode_bytes(&encoded).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(&frame.rgba[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn worker_loads_media_from_the_pinned_tdlib_database_cache_subtrees() {
        let temp = TempRoot::new();
        let root = temp.path().join("files");
        let db = temp.path().join("tdlib");
        std::fs::create_dir_all(&root).unwrap();
        let image = encode_png(&[10, 20, 30, 255], 1, 1);
        let mut job = DecodeJob {
            request_id: RasterRequestId(1),
            epoch: AuthEpoch(1),
            file_id: 1,
            path: PathBuf::new(),
            max_display_dim: 24,
        };
        for subtree in ["profile_photos", "thumbnails", "stickers"] {
            let cache = db.join(subtree);
            std::fs::create_dir_all(&cache).unwrap();
            job.path = cache.join("fixture.png");
            std::fs::write(&job.path, &image).unwrap();
            assert_eq!(process_job(&root, &job).unwrap().rgba, [10, 20, 30, 255]);
        }
        job.path = db.join("fixture.png");
        std::fs::write(&job.path, &image).unwrap();
        assert!(matches!(
            process_job(&root, &job),
            Err(RasterError::PathEscapesRoot { .. })
        ));
        #[cfg(unix)]
        {
            let alias = db.join("stickers").join("escape.png");
            std::os::unix::fs::symlink(&job.path, &alias).unwrap();
            job.path = alias;
            assert!(matches!(
                process_job(&root, &job),
                Err(RasterError::PathEscapesRoot { .. })
            ));
        }
    }

    #[test]
    fn detects_formats_from_magic() {
        assert_eq!(
            RasterFormat::from_magic(&[0xFF, 0xD8, 0xFF]),
            Some(RasterFormat::Jpeg)
        );
        assert_eq!(
            RasterFormat::from_magic(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
            Some(RasterFormat::Png)
        );
        let webp = b"RIFF\x00\x00\x00\x00WEBP";
        assert_eq!(RasterFormat::from_magic(webp), Some(RasterFormat::Webp));
    }

    #[test]
    fn photo_size_requires_positive_id_and_dimensions() {
        let good = serde_json::json!({
            "@type": "photoSize", "type": "m", "width": 100, "height": 100,
            "photo": {"@type": "file", "id": 7}
        });
        assert!(PhotoSize::from_value(&good).is_some());

        let bad_id = serde_json::json!({
            "@type": "photoSize", "type": "m", "width": 100, "height": 100,
            "photo": {"@type": "file", "id": 0}
        });
        assert!(PhotoSize::from_value(&bad_id).is_none());

        let bad_dim = serde_json::json!({
            "@type": "photoSize", "type": "m", "width": 0, "height": 100,
            "photo": {"@type": "file", "id": 7}
        });
        assert!(PhotoSize::from_value(&bad_dim).is_none());
    }

    #[test]
    fn select_photo_thumbnail_prefers_near_target_and_skips_bad() {
        let sizes = vec![
            // Malformed, must be skipped.
            PhotoSize {
                file_id: 0,
                width: 10,
                height: 10,
                kind: "bad".into(),
            },
            PhotoSize {
                file_id: 1,
                width: 32,
                height: 32,
                kind: "t".into(),
            },
            PhotoSize {
                file_id: 2,
                width: 256,
                height: 256,
                kind: "m".into(),
            },
            PhotoSize {
                file_id: 3,
                width: 800,
                height: 1200,
                kind: "w".into(),
            },
        ];
        let thumb = select_photo_thumbnail(&sizes).expect("a thumb is chosen");
        assert_eq!(
            thumb.file_id, 3,
            "should pick the size nearest the target longest edge"
        );
        assert_eq!(thumb.height, 1200);
    }

    #[test]
    fn photo_size_file_id_within_int32_is_positively_required() {
        // An id beyond i32 must be ignored.
        let big = serde_json::json!({
            "@type": "photoSize", "type": "m", "width": 10, "height": 10,
            "photo": {"@type": "file", "id": 3_000_000_000i64}
        });
        assert!(PhotoSize::from_value(&big).is_none());
    }

    #[test]
    fn message_photo_selects_and_respects_spoiler() {
        let content = serde_json::json!({
            "@type": "messagePhoto",
            "has_spoiler": false,
            "is_secret": false,
            "photo": {"@type": "photo", "sizes": [
                {"@type": "photoSize", "type": "t", "width": 32, "height": 32,
                 "photo": {"@type": "file", "id": 1}},
                {"@type": "photoSize", "type": "m", "width": 256, "height": 256,
                 "photo": {"@type": "file", "id": 2}},
            ]}
        });
        let p = message_photo(&content).expect("photo parses");
        assert!(p.reveal(), "not spoiler/secret -> reveal");
        assert_eq!(p.thumb.map(|t| t.file_id), Some(2));

        // A spoiler hides the auto-reveal without dropping the file.
        let spoiler = content
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>();
        let mut spoiler = spoiler;
        spoiler.insert("has_spoiler".into(), serde_json::json!(true));
        let spoiler = Value::Object(spoiler);
        let p = message_photo(&spoiler).expect("photo still parses");
        assert!(!p.reveal(), "spoiler must block auto-reveal");
        let mut unknown = content.clone();
        unknown.as_object_mut().unwrap().remove("is_secret");
        assert!(!message_photo(&unknown).unwrap().reveal());
    }

    #[test]
    fn content_reveal_is_strict_and_other_types_allowed() {
        assert!(!content_reveal(&serde_json::json!({
            "@type": "messageVideo", "has_spoiler": true, "is_secret": false
        })));
        assert!(!content_reveal(&serde_json::json!({
            "@type": "messageAnimation", "has_spoiler": false, "is_secret": true
        })));
        assert!(!content_reveal(&serde_json::json!({
            "@type": "messageAnimation", "has_spoiler": false
        })));
        assert!(content_reveal(&serde_json::json!({
            "@type": "messagePhoto", "has_spoiler": false, "is_secret": false
        })));
        assert!(content_reveal(
            &serde_json::json!({"@type": "messageSticker"})
        ));
        assert!(content_reveal(&serde_json::json!({"@type": "messageText"})));
    }

    #[test]
    fn raster_thumbnail_extracts_only_static_formats() {
        let video = serde_json::json!({
            "@type": "messageVideo",
            "video": {"@type": "video", "thumbnail": {
                "@type": "thumbnail",
                "format": {"@type": "thumbnailFormatJpeg"},
                "width": 100, "height": 80,
                "file": {"@type": "file", "id": 42}
            }}
        });
        let t = raster_thumbnail(&video).expect("jpeg thumb accepted");
        assert_eq!(t.file_id, 42);
        assert_eq!((t.width, t.height), (100, 80));
        assert_eq!(t.format, RasterFormat::Jpeg);

        // GIF / MPEG4 / TGS / WebM thumbnails are not rasters -> None.
        for fmt in [
            "thumbnailFormatMpeg4",
            "thumbnailFormatTgs",
            "thumbnailFormatWebm",
        ] {
            let v = serde_json::json!({
                "@type": "messageVideo",
                "video": {"@type": "video", "thumbnail": {
                    "@type": "thumbnail",
                    "format": {"@type": fmt},
                    "width": 1, "height": 1,
                    "file": {"@type": "file", "id": 99}
                }}
            });
            assert!(raster_thumbnail(&v).is_none(), "{fmt} must be rejected");
        }
    }

    #[test]
    fn raster_thumbnail_handles_animation_and_sticker() {
        let anim = serde_json::json!({
            "@type": "messageAnimation",
            "animation": {"@type": "animation", "thumbnail": {
                "@type": "thumbnail",
                "format": {"@type": "thumbnailFormatPng"},
                "width": 64, "height": 64,
                "file": {"@type": "file", "id": 11}
            }}
        });
        assert_eq!(
            raster_thumbnail(&anim).map(|t| (t.file_id, t.format)),
            Some((11, RasterFormat::Png))
        );

        let st = serde_json::json!({
            "@type": "messageSticker",
            "sticker": {"@type": "sticker", "thumbnail": {
                "@type": "thumbnail",
                "format": {"@type": "thumbnailFormatWebp"},
                "width": 32, "height": 32,
                "file": {"@type": "file", "id": 22}
            }}
        });
        assert_eq!(raster_thumbnail(&st).map(|t| t.file_id), Some(22));
    }

    #[test]
    fn small_avatar_file_prefers_small_file_or_smallest_size() {
        let profile = serde_json::json!({
            "@type": "profilePhoto",
            "small": {"@type": "file", "id": 5,
                      "remote": {"@type": "remoteFile", "unique_id": "u-5"}},
            "big": {"@type": "file", "id": 6}
        });
        let r = small_avatar_file(&profile).expect("small file");
        assert_eq!(r.file_id, 5);
        assert_eq!(r.unique_id.as_deref(), Some("u-5"));
        assert!(r.file_id > 0);

        // chatPhoto has only `sizes`: choose the smallest valid size.
        let chat = serde_json::json!({
            "@type": "chatPhoto",
            "sizes": [
                {"@type": "photoSize", "type": "m", "width": 128, "height": 128,
                 "photo": {"@type": "file", "id": 8}},
                {"@type": "photoSize", "type": "t", "width": 32, "height": 32,
                 "photo": {"@type": "file", "id": 9}},
            ]
        });
        let r = small_avatar_file(&chat).expect("chat small size");
        assert_eq!(r.file_id, 9, "must choose the smallest size");

        assert!(small_avatar_file(&serde_json::json!({"@type": "profilePhoto"})).is_none());
    }

    #[test]
    fn path_validation_rejects_escape_and_non_regular() {
        let root = TempRoot::new();
        // Real file inside root decodes.
        let inside = root.path().join("a.png");
        std::fs::write(&inside, encode_png(&px4(), 4, 4)).unwrap();
        let r = decode_path(&inside, root.path()).expect("inside decodes");
        assert_eq!((r.width, r.height), (4, 4));

        // Directory is not a regular file.
        let dir = root.path().join("subdir");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            decode_path(&dir, root.path()),
            Err(RasterError::NotRegularFile { .. })
        ));

        // A path outside the root (empty local path indistinguishable -> empty) and
        // an explicitly escaping path.
        let outside = root.ephemeral_outside();
        std::fs::write(&outside, encode_png(&px4(), 4, 4)).unwrap();
        assert!(matches!(
            decode_path(&outside, root.path()),
            Err(RasterError::PathEscapesRoot { .. })
        ));

        assert!(matches!(
            decode_path(std::path::Path::new(""), root.path()),
            Err(RasterError::EmptyLocalPath)
        ));
    }

    #[test]
    fn controller_correlates_download_and_discards_results_after_epoch_change() {
        use crate::telegram::preview::TdFile;
        let root = TempRoot::new();
        let mut controller = RasterController::new(root.path());
        let path = root.path().join("photo.png");
        std::fs::write(&path, encode_png(&px4(), 4, 4)).unwrap();
        let request = controller.request(23, AUTO_PRIORITY).unwrap();
        let reply = json!({
            "@type": "file",
            "@extra": request.extra,
            "id": 23,
            "local": {"is_downloading_completed": false},
        });
        assert!(matches!(
            crate::telegram::parse::parse_update(&reply.to_string()),
            Some(crate::telegram::model::TgEvent::FileReply { extra, .. }) if extra == request.extra
        ));
        let mut file = TdFile {
            id: 23,
            size: 80,
            local_path: Some(path.into_os_string().into_string().unwrap()),
            download_completed: false,
            downloaded_prefix_size: 12,
            download_offset: 0,
        };
        controller.handle_download_reply(&request.extra, &file);
        assert_eq!(
            controller.active[&request.request_id].status,
            RequestStatus::AwaitingDownload
        );
        file.download_completed = true;
        controller.handle_download_reply("fzi:wrong", &file);
        assert_eq!(
            controller.active[&request.request_id].status,
            RequestStatus::AwaitingDownload
        );
        file.id = 24;
        controller.handle_download_reply(&request.extra, &file);
        assert_eq!(
            controller.active[&request.request_id].status,
            RequestStatus::AwaitingDownload
        );
        file.id = 23;
        controller.handle_download_reply(&request.extra, &file);
        assert_eq!(
            controller.active[&request.request_id].status,
            RequestStatus::Decoding
        );
        controller.set_epoch(AuthEpoch(1));
        controller.feed_result(RasterResult {
            request_id: request.request_id,
            epoch: AuthEpoch(0),
            file_id: 23,
            outcome: Ok(decode_bytes(&encode_png(&px4(), 4, 4)).unwrap()),
        });
        assert!(controller.drain_results().is_empty());
        assert!(!controller.has_pending_work());
    }

    #[test]
    fn controller_does_not_decode_a_download_at_the_size_sentinel() {
        use crate::telegram::preview::TdFile;
        let root = TempRoot::new();
        let mut controller = RasterController::new(root.path());
        let request = controller.request(23, AUTO_PRIORITY).unwrap();
        controller.handle_update_file(&TdFile {
            id: 23,
            size: 0,
            local_path: None,
            download_completed: true,
            downloaded_prefix_size: DEFAULT_LIMIT,
            download_offset: 0,
        });
        assert!(!controller.is_pending(request.request_id));
        assert!(controller.drain_results().is_empty());
    }

    /// A helper temp root. The "outside" probe file lives outside `path()` so the
    /// escape-rejection test can build a real path that must be refused.
    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "fuzzygram-raster-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create root");
            TempRoot(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn outside_path() -> std::path::PathBuf {
            std::env::temp_dir().join(format!("fuzzygram-raster-outside-{}", std::process::id()))
        }
        fn ephemeral_outside(&self) -> std::path::PathBuf {
            Self::outside_path()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_file(Self::outside_path());
        }
    }
}
