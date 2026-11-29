#![allow(dead_code)]
// Public API for the sponsored media adapter; the binary crate does not call it yet (same
// pattern as document.rs / sponsored.rs).

//! Typed sponsored-media identities and a bounded readiness tracker.
//!
//! This is the media slice of the sponsored integration, kept as a standalone
//! adapter so the session can drive raster/playback from exact file ids without
//! lowering any display gate. It is deliberately independent of the egui card
//! and of TDLib: it only describes files and their readiness, and never claims a
//! roster is displayable.
//!
//! # What it extracts
//!
//! From the pinned TDLib `sponsoredMessage.content` it extracts two *separate*
//! identities per ad:
//!
//! * the **full media** file (`messagePhoto` largest size / `messageAnimation`
//!   animation / `messageVideo` video) that must be fully downloaded before an
//!   impression is sent, and
//! * an optional **display thumbnail** placeholder file (smallest distinct photo
//!   size, or `animation`/`video` `thumbnail`) that may be rastered before the
//!   full media is ready.
//!
//! These readiness states are tracked **independently** — a thumbnail may be
//! ready while the full media is still downloading, and vice versa.
//!
//! # The pinned schema this mirrors
//!
//! ```text
//! sponsoredMessage content:MessageContent ...
//! messagePhoto photo:photo caption:formattedText ...
//! messageAnimation animation:animation caption:formattedText ...
//! messageVideo video:video alternative_videos:vector<alternativeVideo> ...
//! photo has_stickers:Bool minithumbnail:minithumbnail sizes:vector<photoSize> = Photo;
//! animation ... thumbnail:thumbnail animation:file = Animation;
//! video ... thumbnail:thumbnail video:file = Video;
//! thumbnail format:ThumbnailFormat width:int32 height:int32 file:file = Thumbnail;
//! file id:int32 size:int53 expected_size:int53 local:localFile remote:remoteFile = File;
//! localFile path:string ... is_downloading_completed:Bool ... = LocalFile;
//! ```
//!
//! # Correctness contract
//!
//! * **Separate readiness** — full-media and thumbnail readiness are distinct
//!   booleans; an impression must use the full-media one (never the thumbnail),
//!   so no gate is lowered.
//! * **Strict bounds** — the number of tracked media messages and the number of
//!   remembered ready files are both capped (FIFO eviction); a hostile roster
//!   cannot grow memory without bound.
//! * **Deadlines** — a file that is not ready within
//!   [`Config::download_timeout`] is reported by [`SponsoredMediaTracker::tick`]
//!   so the caller can re-request the download. A not-ready file never becomes
//!   ready on its own, so the gate stays closed.
//! * **Correlation** — [`SponsoredMediaTracker::on_file_state`] only affects a
//!   tracked entry whose full or thumbnail file id matches the reported file;
//!   unrelated ready downloads are ignored. An invalidation also removes any
//!   remembered completion, including after its card has closed.
//! * **Cached-file validation** — a file is only "ready" when TDLib reports it
//!   fully downloaded with a non-empty local path ([`validate_cached`]); a
//!   merely-started or path-less file is never counted as displayable.
//! * **Raster/playback compatible** — the exposed ids are exactly what the
//!   raster (static decode) and playback (animation/video autoplay) coordinators
//!   consume; this module never opens a file or decodes anything itself.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{SponsoredContent, SponsoredMessage};

// ---------------------------------------------------------------- defaults

/// Default cap on the number of concurrently tracked sponsored media messages.
pub const DEFAULT_MAX_TRACKED: usize = 128;
/// Default cap on globally-remembered ready file ids (FIFO eviction).
pub const DEFAULT_MAX_READY_FILES: usize = 1024;
/// Default time after which a not-yet-ready media file is reported as timed out.
pub const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the sponsored media adapter. All values are permissive safe
/// defaults; the lead may tune them but never needs to.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of tracked sponsored media messages.
    pub max_tracked: usize,
    /// Maximum number of remembered ready file ids (FIFO eviction).
    pub max_ready_files: usize,
    /// Time before a pending file is reported as timed out.
    pub download_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_tracked: DEFAULT_MAX_TRACKED,
            max_ready_files: DEFAULT_MAX_READY_FILES,
            download_timeout: DEFAULT_DOWNLOAD_TIMEOUT,
        }
    }
}

// ------------------------------------------------------------- media kinds

/// The supported media kind of a sponsored ad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsoredMediaKind {
    Photo,
    Animation,
    Video,
}

impl SponsoredMediaKind {
    /// A short stable label for logging/telemetry.
    pub fn label(self) -> &'static str {
        match self {
            SponsoredMediaKind::Photo => "photo",
            SponsoredMediaKind::Animation => "animation",
            SponsoredMediaKind::Video => "video",
        }
    }
}

// ----------------------------------------------------------- media identity

/// The typed display/download identities for one sponsored media ad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsoredMediaIdentity {
    pub kind: SponsoredMediaKind,
    /// The full media file to download for actual display/playback. This is the
    /// identity handed to the playback coordinator (animation/video) or the
    /// raster decoder (photo). An impression is only valid once this is ready.
    pub full_file_id: i64,
    /// An optional placeholder thumbnail file (raster-able) shown before the full
    /// media is ready. Distinct from `full_file_id`; may be `None`.
    pub thumbnail_file_id: Option<i64>,
}

impl SponsoredMediaIdentity {
    /// Directly build an identity.
    pub fn new(
        kind: SponsoredMediaKind,
        full_file_id: i64,
        thumbnail_file_id: Option<i64>,
    ) -> Self {
        SponsoredMediaIdentity {
            kind,
            full_file_id,
            thumbnail_file_id,
        }
    }

    /// Extract an identity from a raw pinned-DDLib `MessageContent` value. This is
    /// the canonical schema-based extraction; it returns `None` for text or any
    /// unrecognized content, and for media that carries no file id.
    pub fn from_content_value(v: &Value) -> Option<Self> {
        let kind = type_str(v)?;
        match kind {
            "messagePhoto" => {
                let photo = v.get("photo")?;
                let full = photo_largest_file(photo)?;
                let thumb = photo_thumbnail_file(photo);
                Some(SponsoredMediaIdentity::new(
                    SponsoredMediaKind::Photo,
                    full,
                    thumb,
                ))
            }
            "messageAnimation" => {
                let animation = v.get("animation")?;
                let full = pointer_i64(animation, "/animation/id")?;
                let thumb = pointer_i64(animation, "/thumbnail/file/id");
                Some(SponsoredMediaIdentity::new(
                    SponsoredMediaKind::Animation,
                    full,
                    thumb,
                ))
            }
            "messageVideo" => {
                let video = v.get("video")?;
                let full = pointer_i64(video, "/video/id")?;
                let thumb = pointer_i64(video, "/thumbnail/file/id");
                Some(SponsoredMediaIdentity::new(
                    SponsoredMediaKind::Video,
                    full,
                    thumb,
                ))
            }
            _ => None,
        }
    }

    /// Extract an identity from an already-parsed [`SponsoredContent`]. This is
    /// the runtime-equivalent of [`Self::from_content_value`]; it reads the full
    /// media file id and the separately-parsed thumbnail file id.
    pub fn from_content(content: &SponsoredContent) -> Option<Self> {
        let identity = match content {
            SponsoredContent::Photo {
                file_id: Some(full),
                thumbnail_file_id,
                ..
            } => SponsoredMediaIdentity::new(SponsoredMediaKind::Photo, *full, *thumbnail_file_id),
            SponsoredContent::Animation {
                file_id: Some(full),
                thumbnail_file_id,
                ..
            } => SponsoredMediaIdentity::new(
                SponsoredMediaKind::Animation,
                *full,
                *thumbnail_file_id,
            ),
            SponsoredContent::Video {
                file_id: Some(full),
                thumbnail_file_id,
                ..
            } => SponsoredMediaIdentity::new(SponsoredMediaKind::Video, *full, *thumbnail_file_id),
            _ => return None,
        };
        Some(identity)
    }

    /// Extract an identity from a whole sponsored message.
    pub fn from_message(msg: &SponsoredMessage) -> Option<Self> {
        Self::from_content(&msg.content)
    }

    /// Whether this ad requires a separate thumbnail before the full media is
    /// ready. Text ads do not reach this type (they return `None`).
    pub fn has_separate_thumbnail(&self) -> bool {
        self.thumbnail_file_id.is_some()
    }
}

// ------------------------------------------------------------- file state

/// A snapshot of a TDLib `updateFile` (the `file.local` half) used for cached
/// file validation. The adapter never fetches this itself; the caller feeds it
/// from the TDLib file update stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub id: i64,
    pub path: Option<String>,
    pub is_downloading_completed: bool,
    pub size: i64,
    pub expected_size: i64,
}

impl FileState {
    /// Construct a file-state snapshot.
    pub fn new(
        id: i64,
        path: Option<String>,
        is_downloading_completed: bool,
        size: i64,
        expected_size: i64,
    ) -> Self {
        FileState {
            id,
            path,
            is_downloading_completed,
            size,
            expected_size,
        }
    }

    /// A file is a usable cached copy only when TDLib confirms the download is
    /// complete, a local path is present, and a non-zero size (if known) was
    /// actually written. This is the single validation point; nothing is treated
    /// as ready otherwise.
    pub fn is_local_ready(&self) -> bool {
        self.is_downloading_completed
            && self.path.as_ref().is_some_and(|p| !p.is_empty())
            && self.size > 0
    }
}

/// Validate a TDLib file update as a fully downloaded local cache entry. Mirrors
/// [`FileState::is_local_ready`] as a free function so the policy is trivially
/// testable and reusable.
pub fn validate_cached(state: &FileState) -> bool {
    state.is_local_ready()
}

// ------------------------------------------------------ tracker internals

/// A tracked media message key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaKey {
    pub chat_id: i64,
    pub message_id: i64,
}

impl MediaKey {
    pub fn new(chat_id: i64, message_id: i64) -> Self {
        MediaKey {
            chat_id,
            message_id,
        }
    }
}

/// The current readiness snapshot for a sponsored media message.
#[derive(Debug, Clone)]
pub struct MediaReadiness {
    pub identity: SponsoredMediaIdentity,
    pub thumbnail_ready: bool,
    pub full_ready: bool,
}

impl MediaReadiness {
    /// Something raster-able/playable is available right now (full media, or a
    /// genuine placeholder thumbnail). Used only for deciding whether to render a
    /// placeholder — never for an impression.
    pub fn display_ready(&self) -> bool {
        self.full_ready || (self.thumbnail_ready && self.identity.thumbnail_file_id.is_some())
    }

    /// The full media is fully downloaded. This is the *only* readiness that may
    /// authorize an impression; a ready thumbnail alone must never lower the gate.
    pub fn impression_ready(&self) -> bool {
        self.full_ready
    }
}

#[derive(Debug, Clone)]
struct MediaEntry {
    identity: SponsoredMediaIdentity,
    thumbnail_ready: bool,
    full_ready: bool,
    thumbnail_deadline: Option<Instant>,
    full_deadline: Option<Instant>,
}

impl MediaEntry {
    fn full_file_id(&self) -> i64 {
        self.identity.full_file_id
    }

    fn thumbnail_file_id(&self) -> Option<i64> {
        self.identity.thumbnail_file_id
    }
}

// ---------------------------------------------------------------- tracker

/// A bounded tracker of sponsored-media identities and their independent
/// full/thumbnail readiness. All state is capped, and every update is correlated
/// by exact file id.
pub struct SponsoredMediaTracker {
    cfg: Config,
    entries: HashMap<MediaKey, MediaEntry>,
    order: VecDeque<MediaKey>,
    ready_files: VecDeque<i64>,
    ready_set: HashSet<i64>,
}

impl Default for SponsoredMediaTracker {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl SponsoredMediaTracker {
    pub fn new(cfg: Config) -> Self {
        SponsoredMediaTracker {
            cfg,
            entries: HashMap::new(),
            order: VecDeque::new(),
            ready_files: VecDeque::new(),
            ready_set: HashSet::new(),
        }
    }

    // ------------------------------------------------------------- queries

    pub fn tracked_count(&self) -> usize {
        self.entries.len()
    }

    pub fn identity(&self, chat_id: i64, message_id: i64) -> Option<&SponsoredMediaIdentity> {
        self.entries
            .get(&MediaKey::new(chat_id, message_id))
            .map(|e| &e.identity)
    }

    pub fn readiness(&self, chat_id: i64, message_id: i64) -> Option<MediaReadiness> {
        self.entries
            .get(&MediaKey::new(chat_id, message_id))
            .map(|e| MediaReadiness {
                identity: e.identity.clone(),
                thumbnail_ready: e.thumbnail_ready,
                full_ready: e.full_ready,
            })
    }

    pub fn is_full_ready(&self, chat_id: i64, message_id: i64) -> bool {
        self.readiness(chat_id, message_id)
            .is_some_and(|r| r.impression_ready())
    }

    pub fn is_thumbnail_ready(&self, chat_id: i64, message_id: i64) -> bool {
        self.readiness(chat_id, message_id)
            .is_some_and(|r| r.thumbnail_ready && r.identity.thumbnail_file_id.is_some())
    }

    pub fn file_is_ready(&self, file_id: i64) -> bool {
        self.ready_set.contains(&file_id)
    }

    // ------------------------------------------------------------ mutations

    /// Register (or update) a sponsored media message. Returns the extracted
    /// identity, or `None` when the content carries no (or no-file) media — such
    /// messages are not tracked. A message already registered is demodded (its
    /// entry is refreshed but its readiness is preserved for already-ready ids).
    pub fn register(
        &mut self,
        chat_id: i64,
        message_id: i64,
        content: &SponsoredContent,
    ) -> Option<SponsoredMediaIdentity> {
        let identity = SponsoredMediaIdentity::from_content(content)?;
        let key = MediaKey::new(chat_id, message_id);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.cfg.max_tracked {
            self.evict_one();
        }
        let now = Instant::now();
        let full_ready = self.ready_set.contains(&identity.full_file_id);
        let thumb_ready = identity
            .thumbnail_file_id
            .is_some_and(|f| self.ready_set.contains(&f));
        let entry = MediaEntry {
            identity: identity.clone(),
            thumbnail_ready: thumb_ready,
            full_ready,
            thumbnail_deadline: if thumb_ready || identity.thumbnail_file_id.is_none() {
                None
            } else {
                Some(now + self.cfg.download_timeout)
            },
            full_deadline: if full_ready {
                None
            } else {
                Some(now + self.cfg.download_timeout)
            },
        };
        self.order.retain(|k| *k != key);
        self.order.push_back(key);
        self.entries.insert(key, entry);
        Some(identity)
    }

    pub fn unregister(&mut self, chat_id: i64, message_id: i64) {
        let key = MediaKey::new(chat_id, message_id);
        self.entries.remove(&key);
        self.order.retain(|k| *k != key);
    }

    /// Drop all tracked media and remembered ready files (e.g. on auth loss/reset).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.ready_files.clear();
        self.ready_set.clear();
    }

    /// Forget a single message id (e.g. chat closed); the ready-file memory is
    /// retained so a closed chat's cache is still valid if it reopens.
    pub fn forget(&mut self, chat_id: i64, message_id: i64) {
        self.unregister(chat_id, message_id);
    }

    /// Feed a TDLib file update. Only affects a tracked entry whose full or
    /// thumbnail file id matches; the readiness is set independently for the
    /// matched half, and a tracked file is remembered (bounded) when validated.
    pub fn on_file_state(&mut self, state: &FileState) {
        let ready = validate_cached(state);
        let tracked = self.entries.values().any(|entry| {
            entry.full_file_id() == state.id || entry.thumbnail_file_id() == Some(state.id)
        });
        if !ready {
            // A subsequent TDLib update can invalidate a previously downloaded
            // file. Do not restore that stale readiness when registering a card.
            self.ready_set.remove(&state.id);
            self.ready_files.retain(|id| *id != state.id);
        } else if tracked {
            self.remember_ready(state.id);
        }
        let timeout = self.cfg.download_timeout;
        for entry in self.entries.values_mut() {
            if entry.full_file_id() == state.id {
                entry.full_ready = ready;
                entry.full_deadline = if ready {
                    None
                } else {
                    Some(Instant::now() + timeout)
                };
            }
            if entry.thumbnail_file_id() == Some(state.id) {
                entry.thumbnail_ready = ready;
                entry.thumbnail_deadline = if ready {
                    None
                } else {
                    Some(Instant::now() + timeout)
                };
            }
        }
    }

    /// Convenience: mark a single file id as fully downloaded/ready.
    pub fn on_file_ready(&mut self, file_id: i64) {
        self.remember_ready(file_id);
        for entry in self.entries.values_mut() {
            if entry.full_file_id() == file_id {
                entry.full_ready = true;
                entry.full_deadline = None;
            }
            if entry.thumbnail_file_id() == Some(file_id) {
                entry.thumbnail_ready = true;
                entry.thumbnail_deadline = None;
            }
        }
    }

    /// Seed a file id as already ready (e.g. from a prior session's TDLib cache).
    /// Any tracked media referencing it immediately becomes ready.
    pub fn remember_ready(&mut self, file_id: i64) {
        if self.ready_set.contains(&file_id) {
            return;
        }
        if self.ready_files.len() >= self.cfg.max_ready_files
            && let Some(old) = self.ready_files.pop_front()
        {
            self.ready_set.remove(&old);
        }
        self.ready_files.push_back(file_id);
        self.ready_set.insert(file_id);
    }

    /// Advance and report files whose download deadline elapsed. A timed-out file
    /// is still not ready (the gate stays closed) — this is only a signal to
    /// issue a fresh download. The deadline is re-armed so a caller that ignores
    /// the signal is not spammed more than once per timeout window.
    pub fn tick(&mut self, now: Instant) -> Vec<MediaKey> {
        let mut out = Vec::new();
        for (key, entry) in self.entries.iter_mut() {
            let mut timed = false;
            if !entry.full_ready && entry.full_deadline.is_some_and(|d| d <= now) {
                entry.full_deadline = Some(now + self.cfg.download_timeout);
                timed = true;
            }
            if !entry.thumbnail_ready && entry.thumbnail_deadline.is_some_and(|d| d <= now) {
                entry.thumbnail_deadline = Some(now + self.cfg.download_timeout);
                timed = true;
            }
            if timed {
                out.push(*key);
            }
        }
        out
    }

    fn evict_one(&mut self) {
        while self.entries.len() >= self.cfg.max_tracked {
            if let Some(key) = self.order.pop_front() {
                self.entries.remove(&key);
            } else {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------- helpers

/// JSON `@type` of a value, if present.
fn type_str(v: &Value) -> Option<&str> {
    v.get("@type").and_then(Value::as_str)
}

/// Integer field reading that accepts either a JSON number or a JSON string, as
/// TDLib may emit either for int64/int53 fields.
fn val_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Read an integer at a `/a/b` pointer.
fn pointer_i64(v: &Value, path: &str) -> Option<i64> {
    v.pointer(path).and_then(val_i64)
}

/// Collect `(area, file_id)` for every valid photo size.
fn photo_sizes(v: &Value) -> Vec<(i64, i64)> {
    let Some(sizes) = v.get("sizes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for size in sizes {
        let (Some(w), Some(h), Some(id)) = (
            size.get("width").and_then(Value::as_u64),
            size.get("height").and_then(Value::as_u64),
            size.pointer("/photo/id").and_then(val_i64),
        ) else {
            continue;
        };
        let area = (w as i64).saturating_mul(h as i64);
        out.push((area, id));
    }
    out
}

/// The largest (by area) photo size `file.id`, if any valid size exists.
fn photo_largest_file(v: &Value) -> Option<i64> {
    photo_sizes(v)
        .into_iter()
        .max_by_key(|(area, _)| *area)
        .map(|(_, id)| id)
}

/// A distinct smallest photo size `file.id`, or `None` when there is no separate
/// smaller placeholder (only a single size, or the smallest equals the largest).
fn photo_thumbnail_file(v: &Value) -> Option<i64> {
    let sizes = photo_sizes(v);
    let full = sizes
        .iter()
        .max_by_key(|(area, _)| *area)
        .map(|(_, id)| *id);
    let thumb = sizes
        .iter()
        .min_by_key(|(area, _)| *area)
        .map(|(_, id)| *id);
    match (full, thumb) {
        (Some(f), Some(t)) if f != t && sizes.len() >= 2 => Some(t),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::sponsored::{Sponsor, SponsoredContent, SponsoredMessage};
    use std::time::{Duration, Instant};

    fn photo_content_value() -> Value {
        serde_json::json!({
            "@type": "messagePhoto",
            "photo": {"@type": "photo", "sizes": [
                {"@type": "photoSize", "width": 200, "height": 200, "photo": {"@type": "file", "id": 22}},
                {"@type": "photoSize", "width": 50, "height": 50, "photo": {"@type": "file", "id": 23}}
            ]}
        })
    }

    fn animation_content_value() -> Value {
        serde_json::json!({
            "@type": "messageAnimation",
            "animation": {
                "@type": "animation",
                "animation": {"@type": "file", "id": 31},
                "thumbnail": {"@type": "thumbnail", "file": {"@type": "file", "id": 9}, "width": 100, "height": 100},
                "width": 100, "height": 100, "duration": 1
            }
        })
    }

    fn video_content_value() -> Value {
        serde_json::json!({
            "@type": "messageVideo",
            "video": {
                "@type": "video",
                "video": {"@type": "file", "id": 41},
                "thumbnail": {"@type": "thumbnail", "file": {"@type": "file", "id": 10}, "width": 100, "height": 100},
                "width": 100, "height": 100, "duration": 1
            }
        })
    }

    fn ready_file(id: i64, path: Option<&str>, size: i64) -> FileState {
        FileState::new(id, path.map(str::to_string), true, size, size)
    }

    #[test]
    fn photo_identity_extracts_full_and_thumbnail() {
        let id = SponsoredMediaIdentity::from_content_value(&photo_content_value()).unwrap();
        assert_eq!(id.kind, SponsoredMediaKind::Photo);
        assert_eq!(id.full_file_id, 22);
        assert_eq!(id.thumbnail_file_id, Some(23));
        assert!(id.has_separate_thumbnail());
    }

    #[test]
    fn animation_identity_extracts_full_and_thumbnail() {
        let id = SponsoredMediaIdentity::from_content_value(&animation_content_value()).unwrap();
        assert_eq!(id.kind, SponsoredMediaKind::Animation);
        assert_eq!(id.full_file_id, 31);
        assert_eq!(id.thumbnail_file_id, Some(9));
    }

    #[test]
    fn video_identity_extracts_full_and_thumbnail() {
        let id = SponsoredMediaIdentity::from_content_value(&video_content_value()).unwrap();
        assert_eq!(id.kind, SponsoredMediaKind::Video);
        assert_eq!(id.full_file_id, 41);
        assert_eq!(id.thumbnail_file_id, Some(10));
    }

    #[test]
    fn non_media_and_unknown_content_return_none() {
        assert!(
            SponsoredMediaIdentity::from_content_value(
                &serde_json::json!({"@type": "messageText"})
            )
            .is_none()
        );
        assert!(
            SponsoredMediaIdentity::from_content_value(
                &serde_json::json!({"@type": "messagePoll"})
            )
            .is_none()
        );
        // A photo with no file id also fails closed (nothing to display).
        let missing =
            serde_json::json!({"@type": "messagePhoto", "photo": {"@type": "photo", "sizes": [] }});
        assert!(SponsoredMediaIdentity::from_content_value(&missing).is_none());
    }

    #[test]
    fn single_size_photo_has_no_separate_thumbnail() {
        let v = serde_json::json!({
            "@type": "messagePhoto",
            "photo": {"@type": "photo", "sizes": [
                {"@type": "photoSize", "width": 100, "height": 100, "photo": {"@type": "file", "id": 7}}
            ]}
        });
        let id = SponsoredMediaIdentity::from_content_value(&v).unwrap();
        assert_eq!(id.full_file_id, 7);
        assert_eq!(id.thumbnail_file_id, None);
    }

    #[test]
    fn from_content_matches_value_parser() {
        let content = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "cap".to_string(),
        };
        let id = SponsoredMediaIdentity::from_content(&content).unwrap();
        assert_eq!(id.kind, SponsoredMediaKind::Photo);
        assert_eq!(id.full_file_id, 22);
        assert_eq!(id.thumbnail_file_id, Some(23));

        let value_id = SponsoredMediaIdentity::from_content_value(&photo_content_value()).unwrap();
        assert_eq!(id, value_id);
    }

    #[test]
    fn from_message_delegates_to_content() {
        let content = SponsoredContent::Video {
            file_id: Some(41),
            thumbnail_file_id: Some(10),
            caption: "v".to_string(),
        };
        let msg = SponsoredMessage {
            message_id: 5,
            is_recommended: false,
            can_be_reported: false,
            content,
            sponsor: Sponsor {
                url: "https://example.com".to_string(),
                photo_file_id: None,
                info: String::new(),
            },
            title: String::new(),
            button_text: "Open".to_string(),
            accent_color_id: 0,
            background_custom_emoji_id: 0,
            additional_info: String::new(),
            truncated: false,
        };
        let id = SponsoredMediaIdentity::from_message(&msg).unwrap();
        assert_eq!(id.kind, SponsoredMediaKind::Video);
        assert_eq!(id.full_file_id, 41);
        assert_eq!(id.thumbnail_file_id, Some(10));
    }

    #[test]
    fn cached_file_validation_requires_complete_download_and_path() {
        assert!(validate_cached(&ready_file(1, Some("/a.jpg"), 10)));
        // empty path
        assert!(!validate_cached(&FileState::new(
            1,
            Some(String::new()),
            true,
            10,
            10
        )));
        // download not complete
        assert!(!validate_cached(&FileState::new(
            1,
            Some("/a.jpg".to_string()),
            false,
            10,
            10
        )));
        // zero size (nothing written)
        assert!(!validate_cached(&FileState::new(
            1,
            Some("/a.jpg".to_string()),
            true,
            0,
            10
        )));
        // no path at all
        assert!(!validate_cached(&FileState::new(1, None, true, 10, 10)));
    }

    #[test]
    fn tracker_requires_full_media_before_impression() {
        let mut t = SponsoredMediaTracker::default();
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "cap".to_string(),
        };
        t.register(1, 100, &photo).unwrap();

        assert!(!t.is_full_ready(1, 100));
        assert!(!t.is_thumbnail_ready(1, 100));

        // Thumbnail becomes ready; the full media is still not. A placeholder is
        // displayable, but an impression is not yet authorized.
        t.on_file_state(&ready_file(23, Some("/t.jpg"), 100));
        assert!(t.is_thumbnail_ready(1, 100));
        assert!(!t.is_full_ready(1, 100));
        let r = t.readiness(1, 100).unwrap();
        assert!(r.display_ready());
        assert!(!r.impression_ready());

        // Full media completes => the gate may now authorize an impression.
        t.on_file_state(&ready_file(22, Some("/p.jpg"), 1000));
        assert!(t.is_full_ready(1, 100));
        let r = t.readiness(1, 100).unwrap();
        assert!(r.display_ready());
        assert!(r.impression_ready());
    }

    #[test]
    fn tracker_readiness_is_independent_per_file() {
        let mut t = SponsoredMediaTracker::default();
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        // Full ready first (e.g. a cached full file) while thumbnail not ready.
        t.on_file_ready(22);
        assert!(t.is_full_ready(1, 100));
        assert!(!t.is_thumbnail_ready(1, 100));
    }

    #[test]
    fn tracker_foreign_file_id_is_ignored() {
        let mut t = SponsoredMediaTracker::default();
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        t.on_file_ready(99);
        assert!(!t.is_full_ready(1, 100));
        assert!(!t.is_thumbnail_ready(1, 100));
    }

    #[test]
    fn tracker_register_text_is_not_tracked() {
        let mut t = SponsoredMediaTracker::default();
        let text = SponsoredContent::Text {
            plain_text: "hi".to_string(),
        };
        assert!(t.register(1, 100, &text).is_none());
        assert_eq!(t.tracked_count(), 0);
    }

    #[test]
    fn tracker_bounds_evict_oldest() {
        let cfg = Config {
            max_tracked: 2,
            ..Default::default()
        };
        let mut t = SponsoredMediaTracker::new(cfg);
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 1, &photo).unwrap();
        t.register(1, 2, &photo).unwrap();
        t.register(1, 3, &photo).unwrap();
        assert!(t.identity(1, 1).is_none(), "oldest entry must be evicted");
        assert!(t.identity(1, 2).is_some());
        assert!(t.identity(1, 3).is_some());
        assert_eq!(t.tracked_count(), 2);
    }

    #[test]
    fn tracker_deadline_reports_timed_out_once() {
        let cfg = Config {
            download_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let mut t = SponsoredMediaTracker::new(cfg);
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        let later = Instant::now() + Duration::from_secs(6);
        let out = t.tick(later);
        assert!(out.iter().any(|k| k.chat_id == 1 && k.message_id == 100));
        // The deadline is re-armed; a second tick at the same instant does not repeat.
        assert!(t.tick(later).is_empty());
    }

    #[test]
    fn tracker_remembered_ready_file_is_ready_on_register() {
        let mut t = SponsoredMediaTracker::default();
        t.remember_ready(22);
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        assert!(t.is_full_ready(1, 100));
        assert!(!t.is_thumbnail_ready(1, 100));
    }

    #[test]
    fn invalidated_download_is_not_reused_when_card_reopens() {
        let mut t = SponsoredMediaTracker::default();
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        t.on_file_state(&ready_file(22, Some("/cache/photo.jpg"), 123));
        assert!(t.is_full_ready(1, 100));

        t.unregister(1, 100);
        t.on_file_state(&FileState::new(22, None, false, 0, 123));
        t.on_file_state(&ready_file(23, Some("/cache/other.jpg"), 123));
        t.register(1, 100, &photo).unwrap();
        assert!(!t.is_full_ready(1, 100));
        assert!(!t.is_thumbnail_ready(1, 100));
    }

    #[test]
    fn tracker_correlates_by_exact_file_and_forgets_reset() {
        let mut t = SponsoredMediaTracker::default();
        let photo = SponsoredContent::Photo {
            file_id: Some(22),
            thumbnail_file_id: Some(23),
            caption: "c".to_string(),
        };
        t.register(1, 100, &photo).unwrap();
        t.unregister(1, 100);
        assert!(t.identity(1, 100).is_none());
        assert_eq!(t.tracked_count(), 0);

        t.register(1, 100, &photo).unwrap();
        t.clear();
        assert_eq!(t.tracked_count(), 0);
        assert!(!t.file_is_ready(22));
    }

    #[test]
    fn tracker_bounds_ready_files() {
        let cfg = Config {
            max_ready_files: 2,
            ..Default::default()
        };
        let mut t = SponsoredMediaTracker::new(cfg);
        t.remember_ready(1);
        t.remember_ready(2);
        t.remember_ready(3);
        assert!(!t.file_is_ready(1), "oldest ready file must be evicted");
        assert!(t.file_is_ready(2));
        assert!(t.file_is_ready(3));
    }
}
