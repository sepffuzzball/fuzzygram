//! Bounded, credential-free preview decoding for Telegram static WebP stickers.
//!
//! This module never talks to TDLib and never holds credentials. It is a pure
//! state machine plus a small background decoder pool: the session feeds it the
//! current auth epoch, requests to download a positively identified sticker's
//! transient file id, and matching TDLib `downloadFile` replies / `updateFile`
//! updates. In return it emits the `downloadFile` command the session should
//! send, and it decodes completed static WebP files off the UI thread, yielding
//! bounded RGBA8 preview results.
//!
//! # Integration contract
//!
//! * The session calls [`PreviewController::request_file`] for the current
//!   sticker's positive `file.id` (from a `messageSticker` whose format is
//!   static WebP) and sends the returned [`DownloadCommand`] JSON to TDLib.
//! * TDLib `downloadFile` replies carry that command's `@extra`; the session
//!   forwards the reply's `file` object to
//!   [`PreviewController::handle_download_reply`].
//! * TDLib `updateFile` updates carry no request tag; the session forwards the
//!   inner `file` object to [`PreviewController::handle_update_file`].
//! * The session drains decoded results via [`PreviewController::drain_results`]
//!   (bounded) on its own schedule, and calls [`PreviewController::set_epoch`]
//!   whenever authentication changes so stale results are dropped.
//!
//! # Safety posture
//!
//! * **Static only.** Animated WebP is handed off to [`super::webp`], which
//!   rejects it; no other format is touched.
//! * **No trust in remote paths.** The only path used is `local.path`, and it is
//!   accepted only when the local copy is fully downloaded
//!   (`local.is_downloading_completed`), never from `remote.id`.
//! * **Trusted files root.** A completed path must resolve (via
//!   `std::fs::canonicalize`) to a regular file inside a caller-provided
//!   canonical TDLib files directory; a symlink escaping the root, or a
//!   directory, is rejected. The check is point-in-time (see TOCTOU note below).
//! * **Bounded work.** Jobs and results use bounded channels; decoding runs on a
//!   small fixed worker pool; file bytes are read with a hard cap and never
//!   unbounded. If the *job* queue is full the decode is dropped (best-effort
//!   preview, never unboundedly buffered). The *result* buffer applies
//!   backpressure to workers and is drained by the caller; at controller drop
//!   any still-buffered results are discarded.
//!
//! # TOCTOU scope
//!
//! Path validation and the subsequent read are two steps. We canonicalize and
//! stat the path (rejecting escapes/non-regular files), then read the canonical
//! path for decoding. A file that is swapped/moved between that check and the
//! read is not re-verified; the read simply sees whatever is at the canonical
//! path at that moment. We do not retry or re-stat after the read.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::webp;

/// Default download priority (1-32); higher is scheduled earlier.
pub const DEFAULT_PRIORITY: i32 = 32;
/// Download from the start of the file.
pub const DEFAULT_OFFSET: i64 = 0;
/// A finite download limit. We only ever attempt a bounded decode (the WebP
/// decoder rejects inputs over [`webp::MAX_ENCODED_BYTES`]), so we never ask
/// TDLib to download more than one byte past that cap. This stops a huge sticker
/// from being pulled down entirely before being declared un-decodable.
pub const DEFAULT_LIMIT: i64 = (webp::MAX_ENCODED_BYTES as i64) + 1;
/// Return the file state immediately; completion arrives via `updateFile`.
pub const DEFAULT_SYNCHRONOUS: bool = false;

const DEFAULT_WORKERS: usize = 2;
const DEFAULT_MAX_JOBS: usize = 8;
const DEFAULT_MAX_RESULTS: usize = 32;
const DEFAULT_MAX_ACTIVE: usize = 64;
/// How long an active request may wait for its download to complete before it is
/// dropped from the (bounded) active set.
const PENDING_TIMEOUT: Duration = Duration::from_secs(30);

/// Opaque authentication epoch. When the session re-authenticates it bumps the
/// epoch; requests and results from older epochs are stale and dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuthEpoch(pub u64);

/// Opaque identity of a single preview request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreviewRequestId(pub u64);

/// Errors produced by the preview controller and its decode pipeline.
#[derive(Debug)]
pub enum PreviewError {
    /// `file_id` was not a positive `i32`.
    NonPositiveFileId(i32),
    /// The bounded active-request set was full.
    TooManyActive { limit: usize },
    /// The completed local path was empty.
    EmptyLocalPath,
    /// The completed path resolved outside the trusted files root.
    PathEscapesRoot { path: PathBuf, root: PathBuf },
    /// The completed path resolved to something that is not a regular file.
    NotRegularFile { path: PathBuf },
    /// File system / IO failure (open, canonicalize, read).
    Io(std::io::Error),
    /// The bytes were not a decodable bounded static WebP.
    Webp(webp::WebpError),
}

impl std::fmt::Display for PreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreviewError::NonPositiveFileId(id) => {
                write!(f, "file id {id} is not a positive i32")
            }
            PreviewError::TooManyActive { limit } => {
                write!(f, "too many active preview requests (limit {limit})")
            }
            PreviewError::EmptyLocalPath => write!(f, "completed file has an empty local path"),
            PreviewError::PathEscapesRoot { path, root } => write!(
                f,
                "completed path {path:?} resolves outside the trusted root {root:?}"
            ),
            PreviewError::NotRegularFile { path } => {
                write!(f, "completed path {path:?} is not a regular file")
            }
            PreviewError::Io(err) => write!(f, "preview IO error: {err}"),
            PreviewError::Webp(err) => write!(f, "preview decode error: {err}"),
        }
    }
}

impl std::error::Error for PreviewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PreviewError::Io(err) => Some(err),
            PreviewError::Webp(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PreviewError {
    fn from(err: std::io::Error) -> Self {
        PreviewError::Io(err)
    }
}

/// A `downloadFile` command for the session to serialize and send to TDLib. This
/// module never issues network calls itself.
#[derive(Debug, Clone)]
pub struct DownloadCommand {
    pub file_id: i32,
    pub priority: i32,
    pub offset: i64,
    pub limit: i64,
    pub synchronous: bool,
    /// Value to place in the TDLib `@extra`; the matching reply echoes it.
    pub extra: String,
    /// Local identity used to correlate the reply/update to the request.
    pub request_id: PreviewRequestId,
}

impl DownloadCommand {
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

/// The minimal TDLib `file` fields this module consumes (see the pinned
/// `td_api.tl`; `file id:int32 size:int53 local:localFile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdFile {
    pub id: i32,
    pub size: i64,
    /// `local.path`, or `None` if absent/not yet available.
    pub local_path: Option<String>,
    /// `local.is_downloading_completed`.
    pub download_completed: bool,
    /// `local.downloaded_prefix_size` (bytes ready from `download_offset`), 0 if
    /// unknown. Used to accept a **partial** finite-limit download as complete.
    pub downloaded_prefix_size: i64,
    pub download_offset: i64,
}

impl TdFile {
    /// Parse a TDLib `file` object (must have `@type == "file"`).
    pub fn from_value(v: &Value) -> Option<TdFile> {
        if v.get("@type").and_then(Value::as_str) != Some("file") {
            return None;
        }
        let id = i32::try_from(v.get("id")?.as_i64()?).ok()?;
        let size = v.get("size").and_then(Value::as_i64).unwrap_or(0);
        let local = v.get("local")?;
        let local_path = local
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string);
        let download_completed = local
            .get("is_downloading_completed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let downloaded_prefix_size = local
            .get("downloaded_prefix_size")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let download_offset = local
            .get("download_offset")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        Some(TdFile {
            id,
            size,
            local_path,
            download_completed,
            downloaded_prefix_size,
            download_offset,
        })
    }

    /// Parse the `file` member of an `updateFile` update.
    pub fn from_update_value(v: &Value) -> Option<TdFile> {
        if v.get("@type").and_then(Value::as_str) != Some("updateFile") {
            return None;
        }
        TdFile::from_value(v.get("file")?)
    }
}

/// The identity fields carried on every result, so the caller can ignore stale
/// or cancelled items the controller has already filtered.
///
/// `outcome` is not `Clone`/`PartialEq` because it may carry a `PreviewError`
/// (which may wrap an `std::io::Error`); compare via the fields or `matches!`.
#[derive(Debug)]
pub struct PreviewResult {
    pub request_id: PreviewRequestId,
    pub epoch: AuthEpoch,
    /// The file this decode was for; useful for callers that need to correlate.
    #[allow(dead_code)] // public API; the connected UI correlates via request_id.
    pub file_id: i32,
    pub outcome: Result<webp::Sticker, PreviewError>,
}

#[derive(Debug)]
struct DecodeJob {
    request_id: PreviewRequestId,
    epoch: AuthEpoch,
    file_id: i32,
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestStatus {
    /// The `downloadFile` was requested but completion has not been seen.
    AwaitingDownload,
    /// Completion seen and a decode job was enqueued; a result is expected.
    Decoding,
    /// The decode job could not be enqueued (queue full) — best effort dropped.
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

/// A bounded, credential-free static-WebP preview controller.
///
/// The controller owns all state and a small fixed worker pool. It is `Send` and
/// is intended to be driven from the session/GUI thread while the workers decode
/// off the UI thread.
pub struct PreviewController {
    epoch: AuthEpoch,
    next_request_id: u64,
    active: HashMap<PreviewRequestId, ActiveRequest>,
    job_tx: Option<SyncSender<DecodeJob>>,
    // Kept (in addition to the workers' clones) so the result channel is kept
    // open from the controller side, and so tests can inject results directly.
    #[allow(dead_code)]
    #[cfg(test)]
    result_tx: SyncSender<PreviewResult>,
    result_rx: Receiver<PreviewResult>,
    max_active: usize,
}

impl PreviewController {
    /// Build a controller with default worker/capacity settings.
    ///
    /// `files_root` is the caller-provided trusted TDLib files directory.
    /// Workers canonicalize it before validating a completed file.
    pub fn new(files_root: impl Into<PathBuf>) -> Self {
        Self::with_capacity(
            files_root,
            DEFAULT_WORKERS,
            DEFAULT_MAX_JOBS,
            DEFAULT_MAX_RESULTS,
            DEFAULT_MAX_ACTIVE,
        )
    }

    /// Build a controller with explicit worker count and queue capacities.
    ///
    /// `workers` (>=1) is the background decoder pool size; `max_jobs` bounds the
    /// queued decode jobs; `max_results` bounds the buffered results; `max_active`
    /// bounds the number of simultaneously tracked download requests.
    pub fn with_capacity(
        files_root: impl Into<PathBuf>,
        workers: usize,
        max_jobs: usize,
        max_results: usize,
        max_active: usize,
    ) -> Self {
        let files_root = files_root.into();
        let workers = workers.max(1);
        let max_jobs = max_jobs.max(1);
        let max_results = max_results.max(1);

        let (job_tx, job_rx) = sync_channel::<DecodeJob>(max_jobs);
        let (result_tx, result_rx) = sync_channel::<PreviewResult>(max_results);
        let job_rx = Arc::new(Mutex::new(job_rx));

        for _ in 0..workers {
            let rx = Arc::clone(&job_rx);
            let tx = result_tx.clone();
            let root = files_root.clone();
            thread::spawn(move || worker(rx, tx, root));
        }

        PreviewController {
            epoch: AuthEpoch(0),
            next_request_id: 1,
            active: HashMap::new(),
            job_tx: Some(job_tx),
            #[cfg(test)]
            result_tx,
            result_rx,
            max_active,
        }
    }

    /// The current auth epoch.
    #[allow(dead_code)] // public API; binary crate won't always call it.
    pub fn epoch(&self) -> AuthEpoch {
        self.epoch
    }

    /// Whether any preview request is still pending (awaiting a download or being
    /// decoded). Used to schedule bounded repaints while previews are in flight, and
    /// to stop repainting once the active set drains (idle state).
    pub fn has_pending_work(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn is_pending(&self, id: PreviewRequestId) -> bool {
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

    /// Bump the auth epoch by one (a re-authentication happened).
    #[allow(dead_code)] // public API; binary crate won't always call it.
    pub fn bump_epoch(&mut self) {
        self.set_epoch(AuthEpoch(self.epoch.0.wrapping_add(1)));
    }

    /// Cancel a single request; any later result for it is ignored.
    pub fn cancel(&mut self, request_id: PreviewRequestId) {
        self.active.remove(&request_id);
    }

    /// Cancel every active request.
    pub fn cancel_all(&mut self) {
        self.active.clear();
    }

    /// Request a preview for `file_id`.
    ///
    /// `file_id` must be a positive `i32` (TDLib `file.id`). Returns the
    /// `downloadFile` command to send; the command's `extra` is what the matching
    /// reply will echo.
    pub fn request_file(
        &mut self,
        file_id: i32,
        priority: i32,
    ) -> Result<DownloadCommand, PreviewError> {
        if file_id <= 0 {
            return Err(PreviewError::NonPositiveFileId(file_id));
        }
        self.prune();
        if self.active.len() >= self.max_active {
            return Err(PreviewError::TooManyActive {
                limit: self.max_active,
            });
        }

        let request_id = PreviewRequestId(self.next_request_id);
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let extra = format!("fzpreview:{}:{}", self.epoch.0, request_id.0);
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

        Ok(DownloadCommand {
            file_id,
            priority,
            offset: DEFAULT_OFFSET,
            limit: DEFAULT_LIMIT,
            synchronous: DEFAULT_SYNCHRONOUS,
            extra,
            request_id,
        })
    }

    /// Handle a tagged `downloadFile` reply.
    ///
    /// Accepts only if `extra` matches an active request AND `file.id` matches
    /// that request's `file_id` (and is a positive `i32`).
    pub fn handle_download_reply(&mut self, extra: &str, file: &TdFile) {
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

    /// Handle an `updateFile` update.
    ///
    /// Accepts only if there is an active request whose `file_id` equals
    /// `file.id` (a positive `i32`). Only a fully downloaded copy is decoded;
    /// updates reaching the oversize sentinel fail without decoding.
    pub fn handle_update_file(&mut self, file: &TdFile) {
        if file.id <= 0 {
            return;
        }
        let ids: Vec<PreviewRequestId> = self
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

    fn handle_file(&mut self, id: PreviewRequestId, file: &TdFile) {
        if file.size >= DEFAULT_LIMIT
            || (file.download_offset == DEFAULT_OFFSET
                && file.downloaded_prefix_size >= DEFAULT_LIMIT)
        {
            // Reaching the sentinel limit confirms oversize, not a complete
            // file. Never pass partially downloaded data to the decoder.
            self.active.remove(&id);
        } else if file.download_completed {
            self.complete(id, file);
        }
    }

    /// Drain any completed, current results (bounded, non-blocking).
    ///
    /// Results whose epoch is stale, or whose request was cancelled/removed, are
    /// silently dropped.
    pub fn drain_results(&mut self) -> Vec<PreviewResult> {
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
    fn complete(&mut self, id: PreviewRequestId, file: &TdFile) {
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
            path: PathBuf::from(file.local_path.clone().unwrap_or_default()),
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
    fn feed_result(&self, result: PreviewResult) {
        let _ = self.result_tx.send(result);
    }
}

/// One worker-loop iteration: pull a job, validate/read/decode, and push a
/// result. Results are sent blocking so a bounded result buffer applies
/// backpressure. Dropping the controller disconnects both channels, so the
/// workers exit without making shutdown wait for I/O or decoding.
fn worker(rx: Arc<Mutex<Receiver<DecodeJob>>>, tx: SyncSender<PreviewResult>, root: PathBuf) {
    loop {
        let job = {
            let guard = rx.lock().expect("job receiver mutex");
            match guard.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };
        let result = PreviewResult {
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

/// Validate the completed path and decode the statically-bounded WebP bytes.
///
/// This is the synchronous core of a worker iteration; it is also directly
/// callable in tests without spawning threads.
fn process_job(root: &Path, job: &DecodeJob) -> Result<webp::Sticker, PreviewError> {
    let root = std::fs::canonicalize(root)?;
    let path = validate_completed_path(&root, &job.path)?;
    let bytes = read_bounded(&path, webp::MAX_ENCODED_BYTES)?;
    webp::decode_static_webp(&bytes).map_err(PreviewError::Webp)
}

/// Require the completed `path` to be an ordinary file inside `root`.
///
/// Returns the canonical path to read. The path is canonicalized (following
/// symlinks) and must resolve to a regular file whose canonical path is within
/// the canonical root; a symlink that escapes the root, or a directory, is
/// rejected. This is a point-in-time check (see the module TOCTOU note).
fn validate_completed_path(root: &Path, path: &Path) -> Result<PathBuf, PreviewError> {
    if path.as_os_str().is_empty() {
        return Err(PreviewError::EmptyLocalPath);
    }
    let canonical = std::fs::canonicalize(path)?;
    if !super::client::is_preview_cache_path(root, &canonical) {
        return Err(PreviewError::PathEscapesRoot {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }
    if !std::fs::metadata(&canonical)?.is_file() {
        return Err(PreviewError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok(canonical)
}

/// Read at most `cap + 1` bytes from `path`.
///
/// If the file is larger than `cap` we deliberately read only `cap + 1` bytes so
/// the downstream `webp::decode_static_webp` rejects it as over-size without us
/// ever buffering the whole file. This is the "no unbounded file read" bound.
fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>, PreviewError> {
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    file.by_ref().take(cap as u64 + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    /// A real WebP (authentic 4x4 lossless with transparency) used where a real
    /// decode must succeed.
    const WEBP_FIXTURE: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x28, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x1b, 0x00, 0x00, 0x00, 0x2f, 0x03, 0xc0, 0x00, 0x10, 0x17, 0x10, 0xf3, 0x2f, 0x20,
        0x28, 0xf2, 0x7f, 0xb4, 0xf9, 0x0f, 0xf8, 0x40, 0x20, 0x9b, 0xe2, 0x2f, 0xb2, 0x22, 0xfa,
        0x1f, 0x31, 0x00,
    ];

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("fuzzygram-preview-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp root");
            TempRoot(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fixture(root: &Path) -> PathBuf {
        let p = root.join("sticker.webp");
        fs::write(&p, WEBP_FIXTURE).expect("write fixture");
        p
    }

    fn file_done(_root: &Path, file_id: i32, path: &Path) -> TdFile {
        TdFile {
            id: file_id,
            size: WEBP_FIXTURE.len() as i64,
            local_path: Some(path.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 0,
            download_offset: 0,
        }
    }

    fn wait_for_results(c: &mut PreviewController, attempts: usize) -> Vec<PreviewResult> {
        for _ in 0..attempts {
            let out = c.drain_results();
            if !out.is_empty() {
                return out;
            }
            thread::sleep(Duration::from_millis(10));
        }
        c.drain_results()
    }

    #[test]
    fn request_rejects_non_positive_file_id() {
        let root = TempRoot::new("badid");
        let mut c = PreviewController::new(root.path());
        assert!(matches!(
            c.request_file(0, DEFAULT_PRIORITY),
            Err(PreviewError::NonPositiveFileId(0))
        ));
        assert!(matches!(
            c.request_file(-7, DEFAULT_PRIORITY),
            Err(PreviewError::NonPositiveFileId(-7))
        ));
        // No request was registered.
        assert!(c.active.is_empty());
    }

    #[test]
    fn request_command_roundtrips_identity() {
        let root = TempRoot::new("cmd");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(42, DEFAULT_PRIORITY).unwrap();
        assert_eq!(cmd.file_id, 42);
        assert_eq!(cmd.priority, DEFAULT_PRIORITY);
        assert_eq!(cmd.offset, DEFAULT_OFFSET);
        assert_eq!(cmd.limit, DEFAULT_LIMIT);
        assert!(!cmd.synchronous);
        assert!(!cmd.extra.is_empty());
        assert!(cmd.request_id.0 >= 1);
        let json = cmd.to_json();
        assert!(json.contains("\"@type\":\"downloadFile\""));
        assert!(json.contains(&format!("\"@extra\":\"{}\"", cmd.extra)));
        assert!(c.active.contains_key(&cmd.request_id));
    }

    #[test]
    fn update_file_ignores_unknown_and_incomplete() {
        let root = TempRoot::new("unknown");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(7, DEFAULT_PRIORITY).unwrap();

        // Unknown id -> ignored.
        c.handle_update_file(&file_done(root.path(), 8, &root.path().join("x.webp")));
        assert_eq!(
            c.active[&cmd.request_id].status,
            RequestStatus::AwaitingDownload
        );

        // Incomplete update (even for the right id) -> stays awaiting.
        let mut inc = file_done(root.path(), 7, root.path());
        inc.download_completed = false;
        c.handle_update_file(&inc);
        assert_eq!(
            c.active[&cmd.request_id].status,
            RequestStatus::AwaitingDownload
        );

        // Non-positive id -> ignored.
        c.handle_update_file(&file_done(root.path(), 0, root.path()));
        assert_eq!(
            c.active[&cmd.request_id].status,
            RequestStatus::AwaitingDownload
        );
    }

    #[test]
    fn capped_download_is_rejected_without_decoding() {
        let root = TempRoot::new("prefix-limit");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(7, DEFAULT_PRIORITY).unwrap();
        let mut file = file_done(root.path(), 7, root.path());
        file.download_completed = false;
        file.size = 0;
        file.downloaded_prefix_size = cmd.limit;
        file.download_offset = 1;
        c.handle_update_file(&file);
        assert!(c.is_pending(cmd.request_id));
        file.download_offset = 0;
        c.handle_download_reply(&cmd.extra, &file);
        assert!(!c.is_pending(cmd.request_id));
        assert!(c.drain_results().is_empty());
    }

    #[test]
    fn download_reply_requires_matching_extra_and_id() {
        let root = TempRoot::new("reply");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(7, DEFAULT_PRIORITY).unwrap();

        // Wrong extra -> ignored.
        c.handle_download_reply("not-our-extra", &file_done(root.path(), 7, root.path()));
        assert_eq!(
            c.active[&cmd.request_id].status,
            RequestStatus::AwaitingDownload
        );

        // Right extra but mismatched id -> ignored.
        c.handle_download_reply(
            &cmd.extra,
            &TdFile {
                id: 8,
                size: 1,
                local_path: Some(root.path().to_string_lossy().into_owned()),
                download_completed: true,
                downloaded_prefix_size: 0,
                download_offset: 0,
            },
        );
        assert_eq!(
            c.active[&cmd.request_id].status,
            RequestStatus::AwaitingDownload
        );

        // Right extra and id -> completed.
        c.handle_download_reply(&cmd.extra, &file_done(root.path(), 7, root.path()));
        assert_eq!(c.active[&cmd.request_id].status, RequestStatus::Decoding);
    }

    #[test]
    fn completing_same_file_id_advances_each_request() {
        let root = TempRoot::new("two");
        let mut c = PreviewController::new(root.path());
        let a = c.request_file(7, DEFAULT_PRIORITY).unwrap();
        let b = c.request_file(7, DEFAULT_PRIORITY).unwrap();
        c.handle_update_file(&file_done(root.path(), 7, root.path()));
        assert_eq!(c.active[&a.request_id].status, RequestStatus::Decoding);
        assert_eq!(c.active[&b.request_id].status, RequestStatus::Decoding);
    }

    #[test]
    fn request_bounded_by_max_active() {
        let root = TempRoot::new("active");
        let mut c = PreviewController::with_capacity(root.path(), 1, 8, 32, 1);
        assert!(c.request_file(1, DEFAULT_PRIORITY).is_ok());
        assert!(matches!(
            c.request_file(2, DEFAULT_PRIORITY),
            Err(PreviewError::TooManyActive { limit: 1 })
        ));
    }

    #[test]
    fn stale_epoch_result_is_dropped() {
        let root = TempRoot::new("stale");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(7, DEFAULT_PRIORITY).unwrap();
        // Simulate that a decode job was enqueued (the worker would only emit a
        // result for a request in the Decoding state).
        c.active.get_mut(&cmd.request_id).unwrap().status = RequestStatus::Decoding;

        // A result from the same epoch is accepted.
        c.feed_result(PreviewResult {
            request_id: cmd.request_id,
            epoch: AuthEpoch(0),
            file_id: 7,
            outcome: Ok(webp::Sticker {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
        });
        let drained = c.drain_results();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].epoch, AuthEpoch(0));

        // Now a result from an old epoch is dropped after an epoch bump.
        let cmd = c.request_file(8, DEFAULT_PRIORITY).unwrap();
        c.active.get_mut(&cmd.request_id).unwrap().status = RequestStatus::Decoding;
        c.bump_epoch(); // -> epoch 1, request 8 was epoch 0 -> cleared
        c.feed_result(PreviewResult {
            request_id: cmd.request_id,
            epoch: AuthEpoch(0),
            file_id: 8,
            outcome: Ok(webp::Sticker {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
        });
        assert!(c.drain_results().is_empty(), "stale result must be dropped");
    }

    #[test]
    fn cancelled_request_result_is_dropped() {
        let root = TempRoot::new("cancel");
        let mut c = PreviewController::new(root.path());
        let cmd = c.request_file(9, DEFAULT_PRIORITY).unwrap();
        c.cancel(cmd.request_id);
        c.feed_result(PreviewResult {
            request_id: cmd.request_id,
            epoch: AuthEpoch(0),
            file_id: 9,
            outcome: Ok(webp::Sticker {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
        });
        assert!(
            c.drain_results().is_empty(),
            "cancelled result must be dropped"
        );
    }

    #[test]
    fn path_validation_rejects_escape_and_non_regular() {
        let root = TempRoot::new("validate");
        // Create a sibling dir outside the root with a real file.
        let outside =
            std::env::temp_dir().join(format!("fuzzygram-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("out.webp");
        fs::write(&outside_file, WEBP_FIXTURE).unwrap();

        let out_path = outside_file.clone();
        let root_path = root.path().to_path_buf();
        let escape = DecodeJob {
            request_id: PreviewRequestId(1),
            epoch: AuthEpoch(0),
            file_id: 1,
            path: out_path.clone(),
        };
        assert!(matches!(
            process_job(&root_path, &escape),
            Err(PreviewError::PathEscapesRoot { .. })
        ));

        // A directory is not a regular file.
        let dir = root.path().join("subdir");
        fs::create_dir_all(&dir).unwrap();
        let dir_job = DecodeJob {
            request_id: PreviewRequestId(2),
            epoch: AuthEpoch(0),
            file_id: 2,
            path: dir,
        };
        assert!(matches!(
            process_job(&root_path, &dir_job),
            Err(PreviewError::NotRegularFile { .. })
        ));

        // Empty path.
        let empty = DecodeJob {
            request_id: PreviewRequestId(3),
            epoch: AuthEpoch(0),
            file_id: 3,
            path: PathBuf::new(),
        };
        assert!(matches!(
            process_job(&root_path, &empty),
            Err(PreviewError::EmptyLocalPath)
        ));

        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn process_job_decodes_real_webp() {
        let root = TempRoot::new("decode");
        let fixture = write_fixture(root.path());
        let job = DecodeJob {
            request_id: PreviewRequestId(1),
            epoch: AuthEpoch(0),
            file_id: 1,
            path: fixture,
        };
        let sticker = process_job(root.path(), &job).expect("real fixture decodes");
        assert_eq!(sticker.width, 4);
        assert_eq!(sticker.height, 4);
        assert_eq!(sticker.rgba.len(), 4 * 4 * 4);
        assert_eq!(&sticker.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&sticker.rgba[sticker.rgba.len() - 4..], &[0, 0, 255, 255]);
    }

    #[test]
    fn read_bounded_rejects_oversize_file() {
        let root = TempRoot::new("oversize");
        // A >cap file: valid WebP magic prefix plus padding to exceed the cap.
        let mut big = WEBP_FIXTURE.to_vec();
        big.resize(webp::MAX_ENCODED_BYTES + 1, 0);
        let p = root.path().join("big.webp");
        fs::write(&p, &big).unwrap();
        let job = DecodeJob {
            request_id: PreviewRequestId(1),
            epoch: AuthEpoch(0),
            file_id: 1,
            path: p,
        };
        assert!(matches!(
            process_job(root.path(), &job),
            Err(PreviewError::Webp(webp::WebpError::OverEncodedSize { .. }))
        ));
    }

    #[test]
    fn end_to_end_decodes_on_worker() {
        let root = TempRoot::new("e2e");
        let fixture = write_fixture(root.path());
        let mut c = PreviewController::new(root.path());
        c.request_file(5, DEFAULT_PRIORITY).unwrap();
        c.handle_update_file(&TdFile {
            id: 5,
            size: WEBP_FIXTURE.len() as i64,
            local_path: Some(fixture.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 0,
            download_offset: 0,
        });
        let results = wait_for_results(&mut c, 200);
        assert_eq!(results.len(), 1);
        let sticker = results[0].outcome.as_ref().expect("worker decoded");
        assert_eq!((sticker.width, sticker.height), (4, 4));
        assert_eq!(sticker.rgba.len(), 64);
    }

    #[test]
    fn td_file_from_value_parses_and_validates() {
        let v: Value = serde_json::json!({ "@type": "file", "id": 42, "size": 100, "local": { "path": "/root/a.webp", "is_downloading_completed": true } });
        let f = TdFile::from_value(&v).expect("file parses");
        assert_eq!(f.id, 42);
        assert_eq!(f.local_path.as_deref(), Some("/root/a.webp"));
        assert!(f.download_completed);

        // Wrong @type -> None.
        assert!(TdFile::from_value(&serde_json::json!({ "@type": "other", "id": 1 })).is_none());

        // id outside i32 -> None.
        assert!(
            TdFile::from_value(
                &serde_json::json!({ "@type": "file", "id": 3_000_000_000i64, "local": {} })
            )
            .is_none()
        );

        let up: Value = serde_json::json!({ "@type": "updateFile", "file": { "@type": "file", "id": 1, "local": { "path": "/x", "is_downloading_completed": true } } });
        assert_eq!(TdFile::from_update_value(&up).map(|f| f.id), Some(1));
    }
}
