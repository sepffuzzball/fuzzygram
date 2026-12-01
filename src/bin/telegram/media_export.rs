//! Original-attachment resolution and the pure export engine for the Shared-media panel.
//!
//! This module is host-independent: it never talks to TDLib, never touches a dialog and never
//! does file I/O itself. Two concerns live here:
//!
//! 1. [`export_target`] resolves a message's *original* attachment (the media file, never a
//!    thumbnail/minithumbnail) from its `content` JSON, producing a `file_id`, byte size and a
//!    sanitized suggested basename. Anything that is not an exportable media kind (links, text,
//!    polls, stickers) yields `None`.
//! 2. [`ExportEngine`] is the bounded state machine that drives a bulk export: it decides what
//!    the host must do next (download, copy, cancel a download) and is fed file/copy events. It
//!    enforces a concurrency cap on downloads, a hard item cap, ownership rules for cancellation,
//!    and reports aggregate counts. The host owns all TDLib correlation and the single copy
//!    worker thread; time is injected so the engine is deterministic and testable.
//!
//! # Ownership
//!
//! The engine only ever emits [`ExportCmd::CancelDownload`] for a file it started itself (one in
//! `owned`) that is still incomplete. A file another consumer (e.g. the Downloads manager) is
//! already downloading is never cancelled by this export, because it did not start it. A file
//! whose state is unknown is treated as owned as soon as this export issues its `downloadFile`,
//! unless the host has told us otherwise ([`ExportItem::already_downloading`]).
//!
//! # Counting
//!
//! `saved`, `failed` and `skipped` are never negative and never overlap. A no-target item (or
//! one the host re-gates as ineligible) is `skipped`; a download that becomes unavailable and a
//! copy that fails are `failed`; a cancelled copy contributes to neither count (the run reports
//! as `Cancelled` instead). Items past [`MAX_EXPORT_ITEMS`] are dropped and only reported as
//! `truncated`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::document::sanitize_basename;
use super::document_export::SaveError;

/// Hard cap on the number of items an export may process at once. Extra items are dropped and
/// reported as `truncated`.
pub const MAX_EXPORT_ITEMS: usize = 2000;

/// How many `downloadFile` requests may be in flight at once.
const MAX_CONCURRENT_DOWNLOADS: usize = 3;

/// How long a `downloadFile` may make no progress before it is treated as stalled/failed.
/// Progress resets the clock: any still-active download, any growth in downloaded bytes, or a
/// successful completion refreshes it. A file that stalls this long is failed (and, if we own
/// the download, cancelled).
const STALL_TIMEOUT: Duration = Duration::from_secs(120);

/// `@extra` prefix dedicated to this export lane. Kept distinct from the `fzhm` shared-media
/// coordinator, `fzdt` document transfer, the `fzme` members roster lane and every other consumer.
pub const EXTRA_PREFIX: &str = "fzmx";

/// Whether an `@extra` was allocated by this media-export lane.
#[must_use]
pub fn is_export_extra(extra: &str) -> bool {
    extra.starts_with(EXTRA_PREFIX)
}

/// The original attachment of a message: the actual media file, never a thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportTarget {
    /// Positive TDLib `file.id` (int32).
    pub file_id: i32,
    /// `file.size` in bytes; `0` when unknown.
    pub size: u64,
    /// A sanitized suggested basename (original `file_name`, or a kind-specific fallback).
    pub name: String,
}

/// The media kind the export targets, used only to derive a fallback basename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Photo,
    Video,
    Animation,
    Document,
    Audio,
    Voice,
    VideoNote,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Photo => "photo",
            Kind::Video => "video",
            Kind::Animation => "animation",
            Kind::Document => "document",
            Kind::Audio => "audio",
            Kind::Voice => "voice",
            Kind::VideoNote => "video_note",
        }
    }

    /// The fixed extension fallback for kinds that carry no original `file_name` and no useful
    /// MIME type (photos, voice notes, video notes). `None` for kinds that fall through to the
    /// MIME-based default.
    fn fixed_extension(self) -> Option<&'static str> {
        match self {
            Kind::Photo => Some("jpg"),
            Kind::Voice => Some("ogg"),
            Kind::VideoNote => Some("mp4"),
            _ => None,
        }
    }
}

/// Resolve the original attachment to export from a message `content` JSON object.
///
/// Returns `Some` only for exportable media kinds (photo, video, animation, document, audio,
/// voice note, video note). Anything else — links, text, polls, stickers — returns `None`, so
/// the caller can count it as a skip.
///
/// `message_id` is used only to build a unique fallback basename (e.g. `photo_42.jpg`) when a
/// kind has neither an original `file_name` nor a meaningful MIME type.
#[must_use]
pub fn export_target(content: &Value, message_id: i64) -> Option<ExportTarget> {
    let kind = match content.get("@type").and_then(Value::as_str)? {
        "messagePhoto" => Kind::Photo,
        "messageVideo" => Kind::Video,
        "messageAnimation" => Kind::Animation,
        "messageDocument" => Kind::Document,
        "messageAudio" => Kind::Audio,
        "messageVoiceNote" => Kind::Voice,
        "messageVideoNote" => Kind::VideoNote,
        _ => return None,
    };
    let (file_id, size) = original_file(content, kind)?;
    let file_name = original_name(content, kind);
    let mime = original_mime(content, kind);
    let name = resolved_name(kind, file_name, mime, message_id);
    Some(ExportTarget {
        file_id,
        size,
        name,
    })
}

/// The `(file_id, size)` of the *original* media file, never a thumbnail/minithumbnail.
fn original_file(content: &Value, kind: Kind) -> Option<(i32, u64)> {
    match kind {
        Kind::Photo => largest_photo_file(content),
        Kind::Video => file_at(content, "/video/video"),
        Kind::Animation => file_at(content, "/animation/animation"),
        Kind::Document => file_at(content, "/document/document"),
        Kind::Audio => file_at(content, "/audio/audio"),
        Kind::Voice => file_at(content, "/voice_note/voice"),
        Kind::VideoNote => file_at(content, "/video_note/video"),
    }
}

/// Read a `file` object (must be `@type:"file"`, positive id) from `pointer` and yield its id and
/// size.
fn file_at(content: &Value, pointer: &str) -> Option<(i32, u64)> {
    let file = content.pointer(pointer)?;
    if file.get("@type").and_then(Value::as_str) != Some("file") {
        return None;
    }
    let id = file.get("id").and_then(Value::as_i64)?;
    if id <= 0 || id > i32::MAX as i64 {
        return None;
    }
    let size = file.get("size").and_then(Value::as_u64).unwrap_or(0);
    Some((id as i32, size))
}

/// Pick the largest `photoSize` entry (by width×height) from `photo.sizes[]`, never a
/// minithumbnail and never a non-positive id.
fn largest_photo_file(content: &Value) -> Option<(i32, u64)> {
    let sizes = content.get("photo")?.get("sizes")?.as_array()?;
    let mut best: Option<(u64, u64, i32, u64)> = None;
    for size in sizes {
        let Some(id) = size.pointer("/photo/id").and_then(Value::as_i64) else {
            // A malformed size (no file id) must not invalidate the whole photo; skip it.
            continue;
        };
        if id <= 0 || id > i32::MAX as i64 {
            continue;
        }
        let w = size.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = size.get("height").and_then(Value::as_u64).unwrap_or(0);
        let area = w.saturating_mul(h);
        let file_size = size
            .pointer("/photo/size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(ba, _, _, _)| area > *ba) {
            best = Some((area, w, id as i32, file_size));
        }
    }
    best.map(|(_, _, id, size)| (id, size))
}

/// The original `file_name` of the kind's container object, if any (never sanitized here).
fn original_name(content: &Value, kind: Kind) -> Option<&str> {
    let pointer = match kind {
        Kind::Video => "/video/file_name",
        Kind::Animation => "/animation/file_name",
        Kind::Document => "/document/file_name",
        Kind::Audio => "/audio/file_name",
        Kind::Photo | Kind::Voice | Kind::VideoNote => return None,
    };
    content.pointer(pointer).and_then(Value::as_str)
}

/// The MIME type of the kind's container object, if any.
fn original_mime(content: &Value, kind: Kind) -> Option<&str> {
    let pointer = match kind {
        Kind::Video => "/video/mime_type",
        Kind::Animation => "/animation/mime_type",
        Kind::Document => "/document/mime_type",
        Kind::Audio => "/audio/mime_type",
        Kind::Voice => "/voice_note/mime_type",
        Kind::VideoNote => "/video_note/mime_type",
        Kind::Photo => return None,
    };
    content.pointer(pointer).and_then(Value::as_str)
}

/// Build a sanitized suggested basename.
///
/// Order: an original `file_name` wins; otherwise a kind with a fixed extension falls back to
/// `<kind>_<message_id>.<ext>`; otherwise a MIME-based `document.<ext>` default is used. Every
/// path goes through [`sanitize_basename`].
fn resolved_name(
    kind: Kind,
    file_name: Option<&str>,
    mime: Option<&str>,
    message_id: i64,
) -> String {
    if let Some(name) = file_name
        && !name.trim().is_empty()
    {
        return sanitize_basename(name);
    }
    if let Some(ext) = kind.fixed_extension() {
        return sanitize_basename(&format!("{}_{message_id}.{ext}", kind.label()));
    }
    sanitize_basename(&mime_default_name(mime.unwrap_or("")))
}

/// A `basename`-style default for a MIME type with no original `file_name` (mirrors
/// `document::default_name_for_mime`, kept local so no public surface changes).
fn mime_default_name(mime: &str) -> String {
    let ext = match mime {
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-tar" => "tar",
        "application/gzip" => "gz",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/html" => "html",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        _ => "bin",
    };
    format!("document.{ext}")
}

/// A command the host must execute on behalf of the export. No TDLib call or file I/O happens
/// inside the engine; the host routes each command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportCmd {
    /// Issue a `downloadFile` (priority 1, offset 0, limit 0) for `file_id`.
    Download { file_id: i32 },
    /// Issue a `cancelDownloadFile` for `file_id` (only owned, incomplete files).
    CancelDownload { file_id: i32 },
    /// Copy the completed local file `source` into the picked folder under `name`. `size` is
    /// `Some(expected)` when a nonzero expected byte count is known/observed, `None` to copy
    /// without an expected size (an unknown/zero target that never reported a size).
    Copy {
        file_id: i32,
        source: PathBuf,
        size: Option<u64>,
        name: String,
    },
}

/// One selected item handed to the engine at start.
///
/// The resolved `target` is `None` when the selected item has no exportable original attachment
/// (the engine immediately counts it as skipped).
#[derive(Debug, Clone)]
pub struct ExportItem {
    pub target: Option<ExportTarget>,
    /// A known completed local path when the host already has the file on disk. When present the
    /// item goes straight to a copy with no download.
    pub known_local_path: Option<PathBuf>,
    /// Whether another consumer is already downloading this file (so this export does not own it
    /// and must not cancel it).
    pub already_downloading: bool,
}

/// A path-free snapshot of the engine's progress and outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportStatus {
    /// Total accepted items (post-truncation), including no-target items counted as skipped.
    pub total: usize,
    /// Items that reached a terminal state (saved + failed + skipped), used for progress.
    pub done: usize,
    pub saved: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Items dropped because they exceeded [`MAX_EXPORT_ITEMS`].
    pub truncated: usize,
    /// Whether a cancel was requested.
    pub cancelled: bool,
    /// Whether the engine has processed every accepted item (or was cancelled).
    pub finished: bool,
}

/// Internal per-item state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemState {
    /// Waiting for a download slot (not yet started).
    Pending,
    /// Waiting for the file's download to complete (in the host's `issued` set).
    Downloading,
    /// A copy is in flight on the host's worker.
    Copying,
    Saved,
    Failed,
    Skipped,
}

struct EngItem {
    file_id: i32,
    size: u64,
    name: String,
    state: ItemState,
    already_downloading: bool,
}

/// The pure bulk media-export state machine.
///
/// The host owns every side effect. It calls:
/// * [`ExportEngine::start`] with the resolved items, then routes the returned commands;
/// * [`ExportEngine::process`] each frame (to surface download timeouts);
/// * [`ExportEngine::on_file`] for every relevant `updateFile` / `downloadFile` reply;
/// * [`ExportEngine::on_copy_done`] for each copy-worker result;
/// * [`ExportEngine::cancel`] to request cancellation.
///
/// The engine never touches TDLib or the filesystem. Time is injected as an `Instant`, and copy
/// I/O is injected by the host via [`ExportCmd::Copy`]. It is intentionally not `Clone`.
pub struct ExportEngine {
    items: Vec<EngItem>,
    /// Indices of items still waiting for a download slot.
    queue: VecDeque<usize>,
    /// `file_id -> item indices` currently downloading that file.
    waiting: HashMap<i32, Vec<usize>>,
    /// Files for which this engine has an outstanding `downloadFile` (in flight, not yet done).
    issued: HashSet<i32>,
    /// Files this export started downloading (eligible for cancellation when incomplete).
    owned: HashSet<i32>,
    /// Last time each `issued` file showed progress (requested, still active, or downloaded
    /// bytes grew). Used to surface a stall as a failure.
    last_progress: HashMap<i32, Instant>,
    /// Last reported downloaded byte count per `issued` file, to detect progress.
    last_downloaded: HashMap<i32, u64>,
    /// `file_id -> item indices` currently being copied on the host's worker.
    copying: HashMap<i32, Vec<usize>>,
    saved: usize,
    skipped: usize,
    failed: usize,
    total: usize,
    truncated: usize,
    cancelled: bool,
    started: bool,
}

impl Default for ExportEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// A nonzero expected byte count, or `None` when unknown (a zero/unknown size).
fn copy_size(size: u64) -> Option<u64> {
    if size > 0 { Some(size) } else { None }
}

impl ExportEngine {
    #[must_use]
    pub fn new() -> Self {
        ExportEngine {
            items: Vec::new(),
            queue: VecDeque::new(),
            waiting: HashMap::new(),
            issued: HashSet::new(),
            owned: HashSet::new(),
            last_progress: HashMap::new(),
            last_downloaded: HashMap::new(),
            copying: HashMap::new(),
            saved: 0,
            skipped: 0,
            failed: 0,
            total: 0,
            truncated: 0,
            cancelled: false,
            started: false,
        }
    }

    /// Whether the engine is tracking this file (so the host can filter `updateFile` feeds).
    #[must_use]
    pub fn is_tracking(&self, file_id: i32) -> bool {
        self.issued.contains(&file_id)
            || self.waiting.contains_key(&file_id)
            || self.copying.contains_key(&file_id)
    }

    /// Begin an export run. Resets any previous run, drops items past [`MAX_EXPORT_ITEMS`],
    /// immediately skips no-target items, and emits download/copy commands up to the concurrency cap.
    /// Returns the commands to route.
    pub fn start(&mut self, items: Vec<ExportItem>, now: Instant) -> Vec<ExportCmd> {
        self.items.clear();
        self.queue.clear();
        self.waiting.clear();
        self.issued.clear();
        self.owned.clear();
        self.last_progress.clear();
        self.last_downloaded.clear();
        self.copying.clear();
        self.saved = 0;
        self.skipped = 0;
        self.failed = 0;
        self.total = 0;
        self.truncated = 0;
        self.cancelled = false;
        self.started = true;

        self.truncated = items.len().saturating_sub(MAX_EXPORT_ITEMS);
        let mut cmds = Vec::new();
        for item in items.into_iter().take(MAX_EXPORT_ITEMS) {
            self.total += 1;
            let Some(target) = item.target else {
                self.skipped += 1;
                continue;
            };
            let idx = self.items.len();
            let ExportTarget {
                file_id,
                size,
                name,
            } = target;
            self.items.push(EngItem {
                file_id,
                size,
                name: name.clone(),
                state: ItemState::Pending,
                already_downloading: item.already_downloading,
            });
            if let Some(local_path) = item.known_local_path {
                // Already complete locally: no download, straight to a copy.
                self.items[idx].state = ItemState::Copying;
                self.copying.entry(file_id).or_default().push(idx);
                cmds.push(ExportCmd::Copy {
                    file_id,
                    source: local_path,
                    size: copy_size(size),
                    name,
                });
            } else {
                self.queue.push_back(idx);
            }
        }
        cmds.extend(self.pump_at(now));
        cmds
    }

    /// Begin an export run and override the reported truncation count with a host-known value.
    ///
    /// Identical to [`ExportEngine::start`] except that `extra_truncated` replaces whatever the
    /// engine would compute internally from the item count. Used when the host stopped collecting
    /// before reaching the item cap (e.g. because the server's `total_count` exceeds the collected
    /// count, or collection was cut short by an error), so the status text can report how many
    /// items were known to exist but were never exported.
    pub fn start_with_truncated(
        &mut self,
        items: Vec<ExportItem>,
        extra_truncated: usize,
        now: Instant,
    ) -> Vec<ExportCmd> {
        let cmds = self.start(items, now);
        self.truncated = extra_truncated;
        cmds
    }

    /// Advance the engine clock: fail any `issued` download that has made no progress for longer
    /// than [`STALL_TIMEOUT`] (cancelling it first when we own it) and start any newly-possible
    /// downloads. Returns commands to route.
    pub fn process(&mut self, now: Instant) -> Vec<ExportCmd> {
        let mut cmds = Vec::new();
        if self.started {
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
                // A download we started is cancelled before the waiting items fail; one we did
                // not start (another consumer owns it) is only failed, never cancelled.
                if self.owned.contains(&file_id) {
                    cmds.push(ExportCmd::CancelDownload { file_id });
                }
                cmds.extend(self.fail_file(file_id));
            }
        }
        cmds.extend(self.pump_at(now));
        cmds
    }

    /// Feed a file state update. `completed` + a local path moves every waiting item to a copy;
    /// a file that is neither complete nor active (and has no local path) is treated as
    /// unavailable and its waiting items fail. `size` is the file's current reported total size
    /// and `downloaded` its current downloaded byte count (both 0 when unknown); any still-active
    /// download or growth in downloaded bytes refreshes the stall clock. Returns commands.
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
    ) -> Vec<ExportCmd> {
        if self.cancelled {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        // Progress: a still-active download or any growth in downloaded bytes resets the stall
        // clock. `downloaded` is 0 when unknown; growth over a prior report counts as progress.
        if downloading_active
            || downloaded > self.last_downloaded.get(&file_id).copied().unwrap_or(0)
        {
            self.last_progress.insert(file_id, now);
        }
        self.last_downloaded.insert(file_id, downloaded);
        if completed {
            if let Some(source) = local_path {
                if let Some(indices) = self.waiting.remove(&file_id) {
                    for idx in indices {
                        self.items[idx].state = ItemState::Copying;
                        let item = &self.items[idx];
                        self.copying.entry(file_id).or_default().push(idx);
                        // Prefer the known target size; fall back to the size reported by the
                        // completing file; else copy with no expected size (unknown).
                        let expected = if item.size > 0 {
                            Some(item.size)
                        } else if size > 0 {
                            Some(size)
                        } else {
                            None
                        };
                        cmds.push(ExportCmd::Copy {
                            file_id,
                            source: source.clone(),
                            size: expected,
                            name: item.name.clone(),
                        });
                    }
                }
            } else {
                // Completed but no path is not copyable: treat as a failure.
                cmds.extend(self.fail_file(file_id));
                return cmds;
            }
            self.issued.remove(&file_id);
            self.last_progress.remove(&file_id);
            self.last_downloaded.remove(&file_id);
        } else if !downloading_active && local_path.is_none() {
            // Unavailable / removed / failed download.
            cmds.extend(self.fail_file(file_id));
        }
        cmds.extend(self.pump_at(now));
        cmds
    }

    /// Feed a copy-worker outcome. A successful copy increments `saved`; a non-cancel error
    /// increments `failed`; a cancelled copy only terminates the item (the run is already
    /// cancelled). Returns commands to route.
    pub fn on_copy_done(
        &mut self,
        file_id: i32,
        result: Result<PathBuf, SaveError>,
    ) -> Vec<ExportCmd> {
        let Some(indices) = self.copying.remove(&file_id) else {
            return Vec::new();
        };
        for idx in indices {
            match &result {
                Ok(_) => {
                    self.saved += 1;
                    self.items[idx].state = ItemState::Saved;
                }
                Err(SaveError::Cancelled) => {
                    self.cancelled = true;
                }
                Err(_) => {
                    self.failed += 1;
                    self.items[idx].state = ItemState::Failed;
                }
            }
        }
        Vec::new()
    }

    /// Mark every non-terminal item for `file_id` as skipped (used when the host re-gates an
    /// item as ineligible right before a download or copy). Frees any download slot it held.
    /// Returns commands to route.
    pub fn on_skip(&mut self, file_id: i32) -> Vec<ExportCmd> {
        for item in &mut self.items {
            if item.file_id == file_id {
                match item.state {
                    ItemState::Pending | ItemState::Downloading | ItemState::Copying => {
                        item.state = ItemState::Skipped;
                        self.skipped += 1;
                    }
                    _ => {}
                }
            }
        }
        let mut cmds = Vec::new();
        if self.waiting.remove(&file_id).is_some() {
            self.issued.remove(&file_id);
            self.last_progress.remove(&file_id);
            self.last_downloaded.remove(&file_id);
            cmds.extend(self.pump());
        }
        if self.copying.remove(&file_id).is_some() {
            // A queued copy for a now-skipped item is never sent; nothing to abort.
        }
        cmds
    }

    /// Request cancellation. Emits [`ExportCmd::CancelDownload`] only for owned, still-incomplete
    /// files this export started — never for files another consumer is downloading. Copies in
    /// flight are aborted by the host via the shared cancel flag, not here. Returns commands to
    /// route.
    pub fn cancel(&mut self) -> Vec<ExportCmd> {
        self.cancelled = true;
        if !self.has_owned_incomplete() {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        let mut owned_incomplete: Vec<i32> = self
            .owned
            .iter()
            .copied()
            .filter(|f| self.issued.contains(f))
            .collect();
        owned_incomplete.sort_unstable();
        for file_id in owned_incomplete {
            cmds.push(ExportCmd::CancelDownload { file_id });
        }
        cmds
    }

    /// Whether any owned, incomplete download is still outstanding (used by the host to know it
    /// should not be cancelled by this export).
    #[must_use]
    pub fn has_owned_incomplete(&self) -> bool {
        self.owned.iter().any(|f| self.issued.contains(f))
    }

    /// A path-free snapshot of progress and outcome.
    #[must_use]
    pub fn status(&self) -> ExportStatus {
        let done = self.saved + self.failed + self.skipped;
        ExportStatus {
            total: self.total,
            done,
            saved: self.saved,
            skipped: self.skipped,
            failed: self.failed,
            truncated: self.truncated,
            cancelled: self.cancelled,
            finished: self.cancelled || (self.started && done == self.total),
        }
    }

    /// Start as many downloads as the concurrency cap allows. An item whose file is already being
    /// downloaded (by this export or another consumer we issued for) is parked in `waiting`
    /// without a new request.
    fn pump(&mut self) -> Vec<ExportCmd> {
        let now = Instant::now();
        self.pump_at(now)
    }

    fn pump_at(&mut self, now: Instant) -> Vec<ExportCmd> {
        if self.cancelled {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        while let Some(idx) = self.queue.pop_front() {
            let file_id = self.items[idx].file_id;
            if self.issued.contains(&file_id) {
                // Already being downloaded: wait on it, no new request.
                self.items[idx].state = ItemState::Downloading;
                self.waiting.entry(file_id).or_default().push(idx);
                continue;
            }
            if self.issued.len() >= MAX_CONCURRENT_DOWNLOADS {
                // No download slot free: put it back and stop for now.
                self.queue.push_front(idx);
                break;
            }
            if !self.items[idx].already_downloading {
                self.owned.insert(file_id);
            }
            self.issued.insert(file_id);
            self.last_progress.insert(file_id, now);
            self.last_downloaded.insert(file_id, 0);
            self.items[idx].state = ItemState::Downloading;
            self.waiting.entry(file_id).or_default().push(idx);
            cmds.push(ExportCmd::Download { file_id });
        }
        cmds
    }

    /// Fail every item waiting on `file_id` and free its download slot.
    fn fail_file(&mut self, file_id: i32) -> Vec<ExportCmd> {
        if let Some(indices) = self.waiting.remove(&file_id) {
            for idx in indices {
                if matches!(self.items[idx].state, ItemState::Downloading) {
                    self.items[idx].state = ItemState::Failed;
                    self.failed += 1;
                }
            }
        }
        self.issued.remove(&file_id);
        self.last_progress.remove(&file_id);
        self.last_downloaded.remove(&file_id);
        self.pump()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(file_id: i32, name: &str) -> Option<ExportTarget> {
        Some(ExportTarget {
            file_id,
            size: 100,
            name: name.to_string(),
        })
    }

    fn item(target: Option<ExportTarget>) -> ExportItem {
        ExportItem {
            target,
            known_local_path: None,
            already_downloading: false,
        }
    }

    fn local_item(file_id: i32, path: &str) -> ExportItem {
        ExportItem {
            target: target(file_id, "n.bin"),
            known_local_path: Some(PathBuf::from(path)),
            already_downloading: false,
        }
    }

    #[test]
    fn export_target_resolves_largest_photo_file() {
        let content = json!({
            "@type": "messagePhoto",
            "photo": {
                "sizes": [
                    {"@type": "photoSize", "width": 100, "height": 50,
                     "photo": {"@type": "file", "id": 10, "size": 500}},
                    {"@type": "photoSize", "width": 200, "height": 100,
                     "photo": {"@type": "file", "id": 20, "size": 1000}},
                ]
            }
        });
        let got = export_target(&content, 42).unwrap();
        assert_eq!(got.file_id, 20);
        assert_eq!(got.size, 1000);
        assert_eq!(got.name, "photo_42.jpg");
    }

    #[test]
    fn export_target_video_uses_original_name() {
        let content = json!({
            "@type": "messageVideo",
            "video": {
                "@type": "video",
                "id": 7,
                "file_name": "clip.mp4",
                "mime_type": "video/mp4",
                "video": {"@type": "file", "id": 7, "size": 99},
            }
        });
        let got = export_target(&content, 1).unwrap();
        assert_eq!(got.file_id, 7);
        assert_eq!(got.name, "clip.mp4");
    }

    #[test]
    fn export_target_video_without_name_uses_mime_default() {
        let content = json!({
            "@type": "messageVideo",
            "video": {
                "@type": "video",
                "mime_type": "video/mp4",
                "video": {"@type": "file", "id": 8},
            }
        });
        let got = export_target(&content, 1).unwrap();
        assert_eq!(got.file_id, 8);
        assert_eq!(got.name, "document.mp4");
    }

    #[test]
    fn export_target_voice_note_uses_fixed_fallback() {
        let content = json!({
            "@type": "messageVoiceNote",
            "voice_note": {
                "@type": "voiceNote",
                "voice": {"@type": "file", "id": 33, "size": 5},
            }
        });
        let got = export_target(&content, 5).unwrap();
        assert_eq!(got.file_id, 33);
        assert_eq!(got.name, "voice_5.ogg");
    }

    #[test]
    fn export_target_video_note_uses_fixed_fallback() {
        let content = json!({
            "@type": "messageVideoNote",
            "video_note": {
                "@type": "videoNote",
                "video": {"@type": "file", "id": 44, "size": 9},
            }
        });
        let got = export_target(&content, 7).unwrap();
        assert_eq!(got.file_id, 44);
        assert_eq!(got.name, "video_note_7.mp4");
    }

    #[test]
    fn export_target_sticker_and_text_are_none() {
        let sticker = json!({
            "@type": "messageSticker",
            "sticker": {"@type": "sticker", "sticker": {"@type": "file", "id": 11}}
        });
        assert!(export_target(&sticker, 1).is_none());
        let text = json!({"@type": "messageText"});
        assert!(export_target(&text, 1).is_none());
    }

    #[test]
    fn export_target_sanitizes_original_name() {
        let content = json!({
            "@type": "messageDocument",
            "document": {
                "@type": "document",
                "file_name": "a:b<c>.txt",
                "document": {"@type": "file", "id": 4},
            }
        });
        let got = export_target(&content, 1).unwrap();
        assert_eq!(got.name, "a_b_c_.txt");
    }

    #[test]
    fn known_local_path_goes_straight_to_copy() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let items = vec![local_item(50, "/cache/50")];
        let cmds = engine.start(items, now);
        assert_eq!(
            cmds,
            vec![ExportCmd::Copy {
                file_id: 50,
                source: PathBuf::from("/cache/50"),
                size: Some(100),
                name: "n.bin".to_string(),
            }]
        );
        assert_eq!(engine.status().total, 1);
        let res = engine.on_copy_done(50, Ok(PathBuf::from("/cwd/n.bin")));
        assert!(res.is_empty());
        let st = engine.status();
        assert_eq!(st.saved, 1);
        assert!(st.finished);
    }

    #[test]
    fn download_concurrency_capped_at_three() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let items = vec![
            item(target(1, "a")),
            item(target(2, "b")),
            item(target(3, "c")),
            item(target(4, "d")),
        ];
        let cmds = engine.start(items, now);
        let downloads: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                ExportCmd::Download { file_id } => Some(*file_id),
                _ => None,
            })
            .collect();
        assert_eq!(downloads, vec![1, 2, 3]);
        assert_eq!(engine.status().total, 4);

        // Completing one download frees a slot and starts the fourth.
        let cmds = engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 0, 0, now);
        let downloads2: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                ExportCmd::Download { file_id } => Some(*file_id),
                _ => None,
            })
            .collect();
        assert_eq!(downloads2, vec![4]);
        // The completed file copies.
        assert!(
            cmds.iter()
                .any(|c| matches!(c, ExportCmd::Copy { file_id: 1, .. }))
        );
    }

    #[test]
    fn download_timeout_marks_item_failed() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let items = vec![item(target(9, "a"))];
        engine.start(items, now);
        let st = engine.status();
        assert_eq!(st.total, 1);
        assert_eq!(st.failed, 0);
        let late = now + STALL_TIMEOUT + Duration::from_millis(1);
        let cmds = engine.process(late);
        // An owned stalled file fails AND is cancelled (we started the download).
        assert_eq!(cmds, vec![ExportCmd::CancelDownload { file_id: 9 }]);
        let st = engine.status();
        assert_eq!(st.failed, 1);
        assert!(st.finished);
    }

    #[test]
    fn file_completing_without_path_fails() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(vec![item(target(3, "a"))], now);
        let st = engine.status();
        assert_eq!(st.failed, 0);
        engine.on_file(3, None, true, false, 0, 0, now);
        let st = engine.status();
        assert_eq!(st.failed, 1);
        assert!(st.finished);
    }

    #[test]
    fn no_target_item_is_skipped() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(
            vec![item(target(1, "a")), item(None), item(target(3, "c"))],
            now,
        );
        let st = engine.status();
        assert_eq!(st.skipped, 1);
        assert_eq!(st.total, 3);
    }

    #[test]
    fn cancel_emits_cancel_only_for_owned_incomplete() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        // file 1 is owned (started by us), file 2 is already downloading by another consumer.
        let mut it2 = item(target(2, "b"));
        it2.already_downloading = true;
        engine.start(vec![item(target(1, "a")), it2], now);
        let cmds = engine.cancel();
        assert_eq!(cmds, vec![ExportCmd::CancelDownload { file_id: 1 }]);
        assert!(engine.has_owned_incomplete());
    }

    #[test]
    fn incomplete_copy_on_cancel_counts_nothing() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(vec![item(target(1, "a"))], now);
        engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 0, 0, now);
        let cmds = engine.cancel();
        // The file completed, so no owned incomplete download to cancel.
        assert!(cmds.is_empty());
        let res = engine.on_copy_done(1, Err(SaveError::Cancelled));
        assert!(res.is_empty());
        let st = engine.status();
        assert_eq!(st.saved, 0);
        assert_eq!(st.failed, 0);
        assert!(st.cancelled);
    }

    #[test]
    fn truncated_items_are_reported() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let mut items = Vec::new();
        for i in 0..(MAX_EXPORT_ITEMS + 5) {
            items.push(item(target(i as i32, "x")));
        }
        engine.start(items, now);
        let st = engine.status();
        assert_eq!(st.truncated, 5);
        assert_eq!(st.total, MAX_EXPORT_ITEMS);
    }

    #[test]
    fn start_with_truncated_overrides_engine_count() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        // A stream that reached the cap exactly: no internal truncation, but the host knows the
        // server listed more items than were collected.
        let items: Vec<ExportItem> = (0..MAX_EXPORT_ITEMS)
            .map(|i| item(target(i as i32, "x")))
            .collect();
        let _cmds = engine.start_with_truncated(items, 500, now);
        let st = engine.status();
        assert_eq!(st.total, MAX_EXPORT_ITEMS);
        assert_eq!(st.truncated, 500);
        // A partial collection must also honor the host-known count over the item-based one.
        let mut engine = ExportEngine::new();
        let partial: Vec<ExportItem> = (0..300).map(|i| item(target(i, "x"))).collect();
        let _cmds = engine.start_with_truncated(partial, 200, now);
        let st = engine.status();
        assert_eq!(st.total, 300);
        assert_eq!(st.truncated, 200);
    }

    #[test]
    fn down_file_error_counted_but_skip_frees_slot() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let items = vec![
            item(target(1, "a")),
            item(target(2, "b")),
            item(target(3, "c")),
            item(target(4, "d")),
        ];
        let cmds = engine.start(items, now);
        // Slots 1,2,3 in flight; d queued.
        assert_eq!(cmds.len(), 3);
        // Re-gate file 3 as ineligible: it must not consume a download and a slot opens for d.
        let cmds = engine.on_skip(3);
        assert!(
            cmds.iter()
                .any(|c| matches!(c, ExportCmd::Download { file_id: 4 }))
        );
        let st = engine.status();
        assert_eq!(st.skipped, 1);
    }

    #[test]
    fn is_tracking_reflects_active_files() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(vec![item(target(1, "a"))], now);
        assert!(engine.is_tracking(1));
        // Completing the file moves it to a copy, so it remains tracked until the copy finishes.
        engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 0, 0, now);
        assert!(engine.is_tracking(1));
        engine.on_copy_done(1, Ok(PathBuf::from("/dest/a")));
        assert!(!engine.is_tracking(1));
    }

    #[test]
    fn cancel_stops_new_downloads_and_copies() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let items = vec![
            item(target(1, "a")),
            item(target(2, "b")),
            item(target(3, "c")),
            item(target(4, "d")),
            item(target(5, "e")),
        ];
        let cmds = engine.start(items, now);
        // 5 non-local items: 3 downloads in flight, 2 queued.
        let issued = cmds
            .iter()
            .filter(|c| matches!(c, ExportCmd::Download { .. }))
            .count();
        assert_eq!(issued, 3);
        engine.cancel();
        // After cancel, process must not start the queued downloads...
        let cmds = engine.process(now + Duration::from_secs(1));
        assert!(
            cmds.iter()
                .all(|c| matches!(c, ExportCmd::CancelDownload { .. })),
            "cancel must stop new downloads: {cmds:?}"
        );
        // ...and a completing file must not emit a Copy.
        let cmds = engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 0, 0, now);
        assert!(cmds.is_empty(), "cancel must stop new copies: {cmds:?}");
    }

    #[test]
    fn progressing_download_never_stalls() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(vec![item(target(9, "a"))], now);
        // The download stays active; each frame refreshes the stall clock, so it never fails
        // even though total elapsed time far exceeds STALL_TIMEOUT.
        let mut t = now;
        for _ in 0..6 {
            engine.on_file(9, None, false, true, 0, 0, t);
            let cmds = engine.process(t + Duration::from_secs(1));
            assert!(
                cmds.is_empty(),
                "an active download must not stall: {cmds:?}"
            );
            t += Duration::from_secs(25);
        }
        assert_eq!(engine.status().failed, 0);
    }

    #[test]
    fn growing_downloaded_bytes_never_stalls_even_when_inactive() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        engine.start(vec![item(target(9, "a"))], now);
        let mut t = now;
        let mut bytes = 0;
        for _ in 0..6 {
            bytes += 1000;
            // Inactive but reporting a growing byte count (and a local path): the growth resets
            // the stall clock, so it never fails even though total elapsed time exceeds the stall
            // window.
            engine.on_file(
                9,
                Some(PathBuf::from("/cache/9")),
                false,
                false,
                0,
                bytes,
                t,
            );
            let cmds = engine.process(t + Duration::from_secs(1));
            assert!(
                cmds.is_empty(),
                "growth in downloaded bytes resets the stall clock"
            );
            t += Duration::from_secs(25);
        }
        assert_eq!(engine.status().failed, 0);
    }

    #[test]
    fn stalled_non_owned_download_fails_without_cancel() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let mut it = item(target(9, "a"));
        it.already_downloading = true;
        engine.start(vec![it], now);
        let late = now + STALL_TIMEOUT + Duration::from_millis(1);
        let cmds = engine.process(late);
        assert!(
            cmds.is_empty(),
            "a non-owned stalled file must be failed, not cancelled: {cmds:?}"
        );
        let st = engine.status();
        assert_eq!(st.failed, 1);
        assert!(st.finished);
    }

    #[test]
    fn unknown_target_size_uses_reported_completion_size() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let mut t = target(1, "a").expect("target");
        t.size = 0;
        engine.start(vec![item(Some(t))], now);
        let cmds = engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 555, 0, now);
        let sizes: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                ExportCmd::Copy { size, .. } => Some(*size),
                _ => None,
            })
            .collect();
        assert_eq!(sizes, vec![Some(555)]);
    }

    #[test]
    fn unknown_target_and_reported_size_copies_without_expected_size() {
        let mut engine = ExportEngine::new();
        let now = Instant::now();
        let mut t = target(1, "a").expect("target");
        t.size = 0;
        engine.start(vec![item(Some(t))], now);
        let cmds = engine.on_file(1, Some(PathBuf::from("/cache/1")), true, false, 0, 0, now);
        let sizes: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                ExportCmd::Copy { size, .. } => Some(*size),
                _ => None,
            })
            .collect();
        assert_eq!(sizes, vec![None]);
    }
}
