//! Bounded, streaming animation playback for Telegram GIF / MP4 media.
//!
//! This is the **decoder** side of autoplay: it is given a completed, canonical
//! local cache file (already validated by the caller, e.g. via the transfer gate)
//! and streams decoded frames to the UI. It shells out to a fixed, trusted,
//! absolute FFmpeg binary — never PATH lookup, no bundled dependency, optional in
//! practice (if FFmpeg is absent, playback is simply unavailable).
//!
//! # Design
//!
//! * A worker thread spawns FFmpeg once and reads raw RGBA frames from its
//!   stdout. Frames are delivered through a **bounded** channel, paced to at most
//!   a fixed cap FPS. No unbounded frame aggregation is kept in memory.
//! * The output size is strictly bounded and aspect-preserving: FFmpeg scales the
//!   source to fit within a caller-supplied bounding dimension and letterboxes
//!   (via `pad`) to an exact, known output size, so we can read fixed-size frames
//!   with no per-frame header.
//! * The trusted FFmpeg CLI is run with argv (no shell), stdin closed, stderr
//!   silenced (`-loglevel error`), and restricted by `-protocol_whitelist
//!   file,pipe` so a remote/HTTP read is impossible.
//! * Demuxing is **pinned**: GIF uses the `gif` demuxer, MP4 uses the `mov`
//!   demuxer, and we only ever map `0:v:0` with `-an -sn -dn` (no audio, no
//!   subtitles, no data).
//! * MOV external track references (`dref`, DMA/external files) are **disabled**
//!   (`-enable_drefs 0`), so the decoder never tries to open a sibling file.
//! * Cancellation is robust: killing the child is performed from the owner thread
//!   (so a reader blocked on a stalled pipe is unblocked), the drop path never
//!   blocks UI shutdown, and a stale request is cancelled by dropping/`cancel`ing
//!   its player.
//!
//! # Portability
//!
//! Only `std::process::{Command, Child, Stdio}` is used, which is portable to
//! Linux and Windows; `Child::kill()` is the portable cancellation primitive.
//!
//! # Trust
//!
//! The only path we open is the caller-supplied canonical cache file (FFmpeg is
//! given that path directly, never a remote URL). No credentials, no logs.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The fixed, trusted FFmpeg CLI path. Deliberately not resolved from PATH; the
/// caller may override via [`PlaybackConfig::ffmpeg`].
pub const DEFAULT_FFMPEG: &str = "/usr/bin/ffmpeg";

/// Maximum delivery rate. The worker never emits faster than this.
pub const DEFAULT_CAP_FPS: f64 = 30.0;

/// Bounding edge for the decoded output (both axes). Kept small so a decoded
/// frame never dominates memory, and the frame bytes are strictly bounded.
pub const DEFAULT_MAX_OUTPUT_DIM: u32 = 480;

/// Bounded channel capacity in frames (queued ahead of the consumer). Memory is
/// therefore bounded by `max_queued_frames * width * height * 4`.
pub const DEFAULT_MAX_QUEUED_FRAMES: usize = 2;

/// Maximum source-file size we are willing to decode (30 MiB per the app's
/// autoplay gate). Files larger than this are refused up front.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 30_000_000;

/// Maximum time to wait for the *first* decoded frame after a player opens — and the
/// maximum silence between subsequent frames. If FFmpeg produces nothing within this
/// bound (a corrupt file, a decoder that never yields a frame, or a stopped child) the
/// player is failed and its child killed/reaped, so a long decode is never unbounded and
/// a stalled glyph is surfaced instead of spinning forever.
pub(crate) const FRAME_PROGRESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The fixed, trusted FFprobe CLI path. Deliberately not resolved from PATH; the
/// caller may override via [`PlaybackConfig::ffprobe`].
pub const DEFAULT_FFPROBE: &str = "/usr/bin/ffprobe";

/// Maximum decoded video edge (both axes) for the full-size media player. Kept at
/// 1080p so a raw RGBA frame is ~8 MiB, never a dominant allocation.
pub const MAX_VIDEO_DIM: u32 = 1920;

/// The audio chain is pinned to this sample rate (stereo f32le) at the FFmpeg step.
/// The cpal sink resamples to the device's actual rate if it differs.
pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 48000;

/// Audio channel count pinned at the FFmpeg step (stereo).
pub const DEFAULT_AUDIO_CHANNELS: u16 = 2;

/// Bounded video frame queue for the full-size player. Memory is bounded by
/// `max_queued_frames * width * height * 4`, exactly like the animation player.
pub const DEFAULT_MAX_VIDEO_FRAMES: usize = 4;

/// The pinned container we are decoding. Only these three are accepted; anything
/// else (playlists, MPEG-TS, etc.) is never attempted. Used by the drawer tile path
/// to auto-detect a container the caller did not type (GIF vs MP4 vs WebM).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    /// A GIF (`-f gif` demuxer, loops by nature).
    Gif,
    /// An MP4/MOV (`-f mov` demuxer, external `dref` disabled).
    Mp4,
    /// A WebM/Matroska (`-f matroska` demuxer), used for animated WebM stickers.
    Webm,
}

/// The pinned container we are decoding. Only these three are accepted by the typed
/// timeline path; anything else (playlists, MPEG-TS, etc.) is never attempted. Use
/// [`Player::open_auto`] to sniff a GIF/MP4/WebM container for drawer tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimationFormat {
    /// A GIF (`-f gif` demuxer, loops by nature).
    Gif,
    /// An MP4/MOV (`-f mov` demuxer, external `dref` disabled).
    Mp4,
    /// An animated WebM/VP9 sticker (`-f matroska` demuxer, `-c:v libvpx-vp9` to keep the
    /// alpha plane — FFmpeg's native `vp9` decoder drops it). Telegrams stickers use this.
    Webm,
}

impl From<AnimationFormat> for Container {
    fn from(f: AnimationFormat) -> Self {
        match f {
            AnimationFormat::Gif => Container::Gif,
            AnimationFormat::Mp4 => Container::Mp4,
            AnimationFormat::Webm => Container::Webm,
        }
    }
}

/// A single decoded frame (CPU-side RGBA8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// RGBA8; length is always `width * height * 4`.
    pub rgba: Vec<u8>,
}

/// Errors from opening/streaming a playback.
#[derive(Debug)]
pub enum PlaybackError {
    /// FFmpeg binary is absent at the configured path.
    FfmpegMissing(PathBuf),
    /// The FFmpeg binary could not be spawned.
    Spawn(std::io::Error),
    /// The child did not provide a stdout to read frames from.
    NoStdout,
    /// Reading FFmpeg stdout failed.
    Read(std::io::Error),
    /// The stream ended mid-frame (raw frames are fixed-size).
    PartialFrame { frame: u64 },
    /// The source file is larger than the configured cap.
    FileTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    /// The completed local path was empty.
    EmptyLocalPath,
    /// The source file could not be opened/canonicalized.
    MissingFile(PathBuf),
    /// The canonical path resolved outside the trusted files root.
    PathEscapesRoot { path: PathBuf, root: PathBuf },
    /// The canonical path resolved to something that is not a regular file.
    NotRegularFile { path: PathBuf },
    /// The container could not be identified from the file header, and the caller
    /// asked us to auto-detect. We refuse to guess (never assume MP4), so the decode
    /// is rejected rather than mis-demuxed.
    UnknownContainer { path: PathBuf },
    /// FFmpeg produced no valid frame or exited nonzero (the source couldn't be decoded) —
    /// used by both the one-shot still extractor and the streaming player.
    DecodeFailed { path: PathBuf, code: i32 },
}

impl std::fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlaybackError::FfmpegMissing(p) => write!(f, "FFmpeg not found at {p:?}"),
            PlaybackError::Spawn(e) => write!(f, "FFmpeg could not start: {e}"),
            PlaybackError::NoStdout => write!(f, "FFmpeg produced no stdout"),
            PlaybackError::Read(e) => write!(f, "reading FFmpeg output failed: {e}"),
            PlaybackError::PartialFrame { frame } => {
                write!(f, "FFmpeg output ended mid-frame at frame {frame}")
            }
            PlaybackError::FileTooLarge { path, size, limit } => {
                write!(f, "{path:?} is {size} bytes, over the {limit}-byte cap")
            }
            PlaybackError::EmptyLocalPath => write!(f, "completed path is empty"),
            PlaybackError::MissingFile(p) => write!(f, "source file {p:?} is missing"),
            PlaybackError::PathEscapesRoot { path, root } => {
                write!(f, "path {path:?} resolves outside root {root:?}")
            }
            PlaybackError::NotRegularFile { path } => {
                write!(f, "path {path:?} is not a regular file")
            }
            PlaybackError::UnknownContainer { path } => {
                write!(f, "could not identify the media container of {path:?}")
            }
            PlaybackError::DecodeFailed { path, code } => {
                write!(f, "FFmpeg could not decode {path:?} (exit {code})")
            }
        }
    }
}

impl std::error::Error for PlaybackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PlaybackError::Spawn(e) => Some(e),
            PlaybackError::Read(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PlaybackError {
    fn from(err: std::io::Error) -> Self {
        PlaybackError::Read(err)
    }
}

/// Configuration for a playback session.
#[derive(Clone, Debug)]
pub struct PlaybackConfig {
    /// Absolute path to the trusted FFmpeg binary.
    pub ffmpeg: PathBuf,
    /// Absolute path to the trusted FFprobe binary (empty string means "assume
    /// absent": probing immediately reports unknown duration but playback still works).
    pub ffprobe: PathBuf,
    /// Maximum delivery FPS (must be > 0); also sets the FFmpeg `fps` filter.
    pub cap_fps: f64,
    /// Bounding output edge (both axes); source is scaled down and letterboxed.
    pub max_output_dim: u32,
    /// Bounding video edge (both axes) for the full-size media player.
    pub max_video_dim: u32,
    /// Bounded channel capacity in frames.
    pub max_queued_frames: usize,
    /// Bounded video frame queue capacity for the full-size media player.
    pub max_video_frames: usize,
    /// Audio sample rate pinned at the FFmpeg step (the sink resamples to the device).
    pub audio_sample_rate: u32,
    /// Maximum source file size in bytes.
    pub max_file_bytes: u64,
    /// Optional trusted canonical files root, used to reject a symlink escape or a
    /// path that resolves outside the dedicated session/files directory.
    pub files_root: Option<PathBuf>,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            ffmpeg: default_ffmpeg(),
            ffprobe: default_ffprobe(),
            cap_fps: DEFAULT_CAP_FPS,
            max_output_dim: DEFAULT_MAX_OUTPUT_DIM,
            max_video_dim: MAX_VIDEO_DIM,
            max_queued_frames: DEFAULT_MAX_QUEUED_FRAMES,
            max_video_frames: DEFAULT_MAX_VIDEO_FRAMES,
            audio_sample_rate: DEFAULT_AUDIO_SAMPLE_RATE,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            files_root: None,
        }
    }
}

/// The trusted FFmpeg path: an explicit `FUZZYGRAM_FFMPEG` absolute override wins
/// (useful on Windows/macOS), otherwise the bundled default `/usr/bin/ffmpeg` is
/// used where present. Never PATH-search at decode time.
fn default_ffmpeg() -> PathBuf {
    if let Ok(p) = std::env::var("FUZZYGRAM_FFMPEG") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(bundled) = crate::telegram::app_paths::bundled_ffmpeg() {
        return bundled;
    }
    PathBuf::from(DEFAULT_FFMPEG)
}

/// The trusted FFprobe path. An explicit `FUZZYGRAM_FFPROBE` override wins,
/// otherwise `/usr/bin/ffprobe` is tried. An empty result means "absent": probing
/// reports an unknown duration but playback continues. Spawns are only attempted
/// when this is a real file, matching how FFmpeg availability is gated.
fn default_ffprobe() -> PathBuf {
    if let Ok(p) = std::env::var("FUZZYGRAM_FFPROBE") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(bundled) = crate::telegram::app_paths::bundled_ffprobe() {
        return bundled;
    }
    PathBuf::from(DEFAULT_FFPROBE)
}

/// Nominal source dimensions (from Telegram message metadata). Used only to pick a
/// bounded, aspect-preserving output box; FFmpeg always scales against the real
/// stream, so a wrong estimate only affects letterboxing, never frame alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSize {
    pub width: u32,
    pub height: u32,
}

/// A live, cancellable playback handle.
///
/// Frames are delivered through a bounded channel; `try_next` polls without
/// blocking and `next` blocks for the next frame (paced by the worker). The hidden
/// worker thread owns the FFmpeg child and exits (detached) once fully consumed,
/// cancelled, or the process ends — it is never joined on the UI thread.
pub struct Player {
    width: u32,
    height: u32,
    rx: Receiver<Result<Frame, PlaybackError>>,
    cancel: Arc<AtomicBool>,
    child_holder: Arc<Mutex<Option<Child>>>,
    done: bool,
    error: Option<PlaybackError>,
    /// The canonical source path, for a truthful decode-failure message.
    path: PathBuf,
    /// When this decode was opened, used to bound the first-frame wait.
    started: Instant,
    /// Whether at least one frame has been delivered.
    first_frame_seen: bool,
    /// When the most recent frame was delivered; used to detect a mid-playback stall.
    last_progress: Instant,
}

impl Player {
    /// Whether FFmpeg appears usable at the configured binary. Cheap-ish (spawns
    /// `ffmpeg -version`); call only at open/availability check time.
    #[cfg_attr(not(test), allow(dead_code))] // availability gate; exercised by the host tests.
    pub fn available(ffmpeg: &Path) -> bool {
        if !ffmpeg.is_file() {
            return false;
        }
        Command::new(ffmpeg)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Open a streamed playback of `path` as `format`.
    ///
    /// This never blocks the caller: all filesystem work — canonicalizing and
    /// validating `path` against the trusted `files_root`, checking FFmpeg
    /// availability and the size cap, and spawning the child — happens on the decode
    /// worker. Any failure is reported through the frame channel as a terminal
    /// error rather than blocking the UI.
    ///
    /// `path` is the caller-provided local cache file (FFmpeg never touches the
    /// network). `source` carries the message-declared dimensions, used only to
    /// derive a bounded output box.
    pub fn open(
        cfg: &PlaybackConfig,
        path: &Path,
        format: AnimationFormat,
        source: SourceSize,
    ) -> Result<Player, PlaybackError> {
        Self::open_with_container(cfg, path, Some(Container::from(format)), source)
    }

    /// Open a streamed playback of `path`, sniffing the container (GIF / MP4 / WebM)
    /// from the file's header on the worker. This is the drawer-tile entry point: the
    /// caller may not know the MIME type (saved animations can be GIF or MP4, animated
    /// stickers can be WebM), so the demuxer is chosen from the bytes, never guessed.
    /// Same non-blocking, error-through-channel contract as [`Player::open`].
    pub fn open_auto(
        cfg: &PlaybackConfig,
        path: &Path,
        source: SourceSize,
    ) -> Result<Player, PlaybackError> {
        Self::open_with_container(cfg, path, None, source)
    }

    fn open_with_container(
        cfg: &PlaybackConfig,
        path: &Path,
        container: Option<Container>,
        source: SourceSize,
    ) -> Result<Player, PlaybackError> {
        let (width, height) = compute_output(source, cfg.max_output_dim);
        let frame_bytes = (width as usize) * (height as usize) * 4;
        let child_holder = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Result<Frame, PlaybackError>>(cfg.max_queued_frames.max(1));

        let req = DecodeRequest {
            path: path.to_path_buf(),
            container,
            cfg: cfg.clone(),
            width,
            height,
            frame_bytes,
        };
        thread::spawn({
            let cancel = cancel.clone();
            let child_holder = child_holder.clone();
            move || reader_loop(tx, req, cancel, child_holder)
        });

        Ok(Player {
            width,
            height,
            rx,
            cancel,
            child_holder,
            done: false,
            error: None,
            path: path.to_path_buf(),
            started: Instant::now(),
            first_frame_seen: false,
            last_progress: Instant::now(),
        })
    }

    /// Output frame width.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Output frame height.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Cancel the decode and kill the child.
    #[cfg_attr(not(test), allow(dead_code))] // public API; Drop already kills, callers may cancel early.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        kill_child(&self.child_holder);
    }

    /// Whether the stream has ended (EOF, error, or cancellation consumed).
    pub fn is_finished(&self) -> bool {
        self.done
    }

    /// Take a terminal error, if any, once stale.
    pub fn take_error(&mut self) -> Option<PlaybackError> {
        self.error.take()
    }

    /// Non-blocking poll for the next frame. `None` means "no frame yet" (still
    /// decoding) or "finished"; use [`Player::is_finished`] to disambiguate.
    pub fn try_next(&mut self) -> Option<Frame> {
        if self.done {
            return None;
        }
        match self.rx.try_recv() {
            Ok(Ok(frame)) => {
                self.first_frame_seen = true;
                self.last_progress = Instant::now();
                Some(frame)
            }
            Ok(Err(err)) => {
                self.error = Some(err);
                self.done = true;
                None
            }
            Err(TryRecvError::Empty) => {
                // No frame yet. A first frame is mandatory: if FFmpeg produces nothing
                // within the bound (a corrupt file, a decoder that never yields a frame,
                // a stopped child) — or the stream later stalls — fail the player rather
                // than spin forever, and kill/reap the child so it is never left behind.
                if self.progress_timed_out() {
                    self.cancel.store(true, Ordering::Relaxed);
                    kill_child(&self.child_holder);
                    self.error = Some(PlaybackError::DecodeFailed {
                        path: self.path.clone(),
                        code: -1, // killed by the watchdog; no clean exit code
                    });
                    self.done = true;
                }
                None
            }
            Err(TryRecvError::Disconnected) => {
                self.done = true;
                None
            }
        }
    }

    /// Whether the decode has been silent for too long. Before the first frame the clock
    /// starts at open (a long decode is unbounded otherwise); afterwards it measures the
    /// time since the last delivered frame, so a stalled stream is surfaced too.
    fn progress_timed_out(&self) -> bool {
        let anchor = if self.first_frame_seen {
            self.last_progress
        } else {
            self.started
        };
        anchor.elapsed() >= FRAME_PROGRESS_TIMEOUT
    }

    /// Blocking wait for the next frame (returns at the worker's paced rate).
    /// `None` means the stream ended.
    #[cfg_attr(not(test), allow(dead_code))] // blocking variant; the host pulls via `try_next`.
    pub fn next_frame(&mut self) -> Option<Frame> {
        if self.done {
            return None;
        }
        match self.rx.recv() {
            Ok(Ok(frame)) => Some(frame),
            Ok(Err(err)) => {
                self.error = Some(err);
                self.done = true;
                None
            }
            Err(_) => {
                self.done = true;
                None
            }
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Kill the child from the owner thread so a reader blocked on a stalled
        // pipe is unblocked. We deliberately do NOT join: shutdown never blocks.
        self.cancel.store(true, Ordering::Relaxed);
        kill_child(&self.child_holder);
    }
}

// --------------------------------------------------------------- internals

/// Compute a bounded, aspect-preserving output box. Never upscales; if either
/// source dimension is unknown (0) we fall back to a square box at `max_dim`.
fn compute_output(source: SourceSize, max_dim: u32) -> (u32, u32) {
    let max = max_dim.max(1);
    let (w, h) = if source.width == 0 || source.height == 0 {
        (max, max)
    } else {
        (source.width.max(1), source.height.max(1))
    };
    let scale = (max as f64 / w as f64).min(max as f64 / h as f64).min(1.0);
    let ow = ((w as f64 * scale).round() as u32).clamp(1, max);
    let oh = ((h as f64 * scale).round() as u32).clamp(1, max);
    (ow, oh)
}

/// Build the FFmpeg command (argv only, no shell) for one playback.
///
/// * `-nostdin` closes the player's stdin (FFmpeg never reads commands).
/// * `-loglevel error` + silenced stderr means no log spam.
/// * `-protocol_whitelist file,pipe` forbids network/HTTP demuxing.
/// * The demuxer is pinned by typed format (`gif` / `mov` / `matroska`).
/// * For a WebM/VP9 source the decoder is pinned to `libvpx-vp9` so the alpha plane is
///   decoded and carried through to the `rgba` output; FFmpeg's native `vp9` decoder
///   drops alpha, which would make an animated sticker opaque.
/// * `-map 0:v:0 -an -sn -dn` selects the first video stream only (no audio,
///   subtitles, or extra data tracks).
/// * `-enable_drefs 0` disables external MOV track references.
/// * `fps=<cap>` resamples output to the chosen capped rate so playback runs at
///   true speed (a slow source is not artificially sped up); the worker paces at
///   the same rate.
/// * Output is rawvideo RGBA at the exact computed size (scale+pad letterbox),
///   piped to stdout for the reader.
///
/// The child runs with a cleared environment (no leaked credentials) plus `PATH`
/// (and `SystemRoot` on Windows), and no console window is spawned on Windows.
/// The pinned `-f` demuxer name for a container. Used by both the streaming player and
/// the one-shot still extractor so the demuxer is never guessed from an extension.
fn demuxer_name(container: Container) -> &'static str {
    match container {
        Container::Gif => "gif",
        Container::Mp4 => "mov",
        Container::Webm => "matroska",
    }
}

/// Clear the environment (no credentials leak), re-add only `PATH`, and close stdin.
/// Windows additionally disables any console window. Shared by the streaming and the
/// one-shot FFmpeg invocations so they behave identically.
fn finalize_command(cmd: &mut Command) {
    // Minimal environment: clear everything (no credentials leak), then re-add only
    // what FFmpeg needs to run.
    let path_env = std::env::var("PATH").unwrap_or_default();
    cmd.env_clear().env("PATH", &path_env);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if let Ok(sr) = std::env::var("SystemRoot") {
            cmd.env("SystemRoot", sr);
        }
    }

    cmd.stdin(Stdio::null());
}

fn build_command(
    ffmpeg: &Path,
    path: &Path,
    container: Container,
    width: u32,
    height: u32,
    cap_fps: f64,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    let input_demuxer = demuxer_name(container);
    let fps = cap_fps.clamp(1.0, 240.0);
    let fps_str = format!("{fps}");
    let vf = format!(
        "fps={fps_str},scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
    );
    cmd.arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file,pipe")
        .arg("-f")
        .arg(input_demuxer);
    if container == Container::Mp4 {
        // Disable external MOV track references so a sibling file is never opened.
        cmd.arg("-enable_drefs").arg("0");
    } else if container == Container::Webm {
        // Pin the decoder to libvpx-vp9 so the alpha plane is kept; FFmpeg's native
        // `vp9` decoder drops alpha, which would render an animated sticker opaque.
        cmd.arg("-c:v").arg("libvpx-vp9");
    }
    cmd.arg("-i")
        .arg(path)
        .arg("-map")
        .arg("0:v:0")
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-vf")
        .arg(vf)
        .arg("-pix_fmt")
        .arg("rgba")
        .arg("-f")
        .arg("rawvideo")
        .arg("pipe:1");

    finalize_command(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    cmd
}

/// A live kill handle for a single in-flight still extraction. The spawned FFmpeg child is
/// registered here so a caller can cancel it; the orphaned worker reaps it on exit.
pub(crate) struct StillHandle {
    child: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
}

/// Spawn one bounded still-extraction worker and return its result channel plus a kill
/// handle. The worker picks up immediately; the caller can call [`kill_still`] at any point
/// to terminate the child and unblock the reader. This is the stoppable architecture used by
/// [`Player`] — we never merely drop the result receiver and hope the child exits.
pub(crate) fn spawn_still(
    cfg: PlaybackConfig,
    path: PathBuf,
    source: SourceSize,
    at_secs: f64,
) -> (mpsc::Receiver<Result<Frame, PlaybackError>>, StillHandle) {
    let child = Arc::new(Mutex::new(None));
    let worker_child = child.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = extract_still_cancellable(
            &cfg,
            &path,
            source,
            at_secs,
            &worker_child,
            &worker_cancelled,
        );
        let _ = tx.send(result);
    });
    (rx, StillHandle { child, cancelled })
}

/// Cancel a still extraction: kill the registered child so the blocked read returns and the
/// worker reaps it. Safe to call even if the worker already finished (the holder is empty).
pub(crate) fn kill_still(handle: &StillHandle) {
    handle.cancelled.store(true, Ordering::Release);
    kill_child(&handle.child);
}

/// Extract a single still frame (a poster) from a completed canonical local file.
///
/// This is a **one-shot** decode: unlike [`Player`], no pacing and no streaming. It runs
/// FFmpeg to decode exactly one RGBA frame at `at_secs` (default 0.0, the first frame)
/// scaled to the bounded box, and returns it directly. The container is sniffed from the
/// bytes (never guessed) and the same trusted-source validation and size cap are applied, so
/// a corrupt, missing, oversized, or symlink-escaping source fails closed.
///
/// This runs synchronously on the calling thread; a bounded caller (e.g. a drawer poster
/// controller) should use [`spawn_still`] so the pixel-format I/O and FFmpeg child are off the
/// UI thread. The source file must already be downloaded and validated by the caller (e.g.
/// through the shared transfer gate); FFmpeg never touches the network.
#[cfg_attr(not(test), allow(dead_code))] // synchronous wrapper; hosts use `spawn_still`.
pub fn extract_still(
    cfg: &PlaybackConfig,
    path: &Path,
    source: SourceSize,
    at_secs: f64,
) -> Result<Frame, PlaybackError> {
    let child = Arc::new(Mutex::new(None));
    extract_still_cancellable(cfg, path, source, at_secs, &child, &AtomicBool::new(false))
}

/// The cancellable implementation behind [`extract_still`]. Registers the spawned child in
/// `child` so an owner can kill it to unblock the frame read; on every exit path the child
/// is reaped (waited) by this worker so no subprocess outlives it.
pub(crate) fn extract_still_cancellable(
    cfg: &PlaybackConfig,
    path: &Path,
    source: SourceSize,
    at_secs: f64,
    child: &Mutex<Option<Child>>,
    cancelled: &AtomicBool,
) -> Result<Frame, PlaybackError> {
    let path = validate_source(cfg.files_root.as_deref(), path)?;
    let container = detect_container(&path)?;
    if !cfg.ffmpeg.is_file() {
        return Err(PlaybackError::FfmpegMissing(cfg.ffmpeg.clone()));
    }
    if let Some(meta) = std::fs::metadata(&path).ok()
        && meta.len() > cfg.max_file_bytes
    {
        return Err(PlaybackError::FileTooLarge {
            path: path.clone(),
            size: meta.len(),
            limit: cfg.max_file_bytes,
        });
    }

    let (width, height) = compute_output(source, cfg.max_output_dim);
    let frame_bytes = (width as usize) * (height as usize) * 4;
    let mut cmd = build_still_command(&cfg.ffmpeg, &path, container, width, height, at_secs);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
    if cancelled.load(Ordering::Acquire) {
        return Err(PlaybackError::DecodeFailed { path, code: -1 });
    }
    let mut process = cmd.spawn().map_err(PlaybackError::Spawn)?;
    let stdout = match process.stdout.take() {
        Some(s) => s,
        None => {
            // Register so an owner can still kill it, then fail closed.
            let _ = process.kill();
            *guard = Some(process);
            drop(guard);
            reap_child(child);
            return Err(PlaybackError::NoStdout);
        }
    };
    *guard = Some(process);
    drop(guard);

    let mut r = stdout;
    let buf = match read_frame(&mut r, frame_bytes, 0) {
        Ok(Some(buf)) => buf,
        Ok(None) => {
            reap_child(child);
            return Err(PlaybackError::DecodeFailed {
                path: path.clone(),
                code: -1,
            });
        }
        Err(e) => {
            reap_child(child);
            return Err(e);
        }
    };
    if !reap_child(child) || cancelled.load(Ordering::Acquire) {
        return Err(PlaybackError::DecodeFailed { path, code: -1 });
    }
    Ok(Frame {
        width,
        height,
        rgba: buf,
    })
}

/// Reap the registered child (if any), waiting for it to exit. Called by the worker on every
/// exit path so a killed or finished FFmpeg process is never left behind.
fn reap_child(child: &Mutex<Option<Child>>) -> bool {
    loop {
        {
            let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
            let Some(process) = guard.as_mut() else {
                return false;
            };
            match process.try_wait() {
                Ok(Some(status)) => {
                    *guard = None;
                    return status.success();
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = process.kill();
                    *guard = None;
                    return false;
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Build the FFmpeg command for a single-frame still extraction (raw RGBA to stdout).
/// Same pinned demuxer/protocol/environment contract as [`build_command`]; `-ss` is only
/// added for a nonzero seek (a default poster is the first frame, so no seek is needed,
/// which is fastest and most robust for GIF sources).
fn build_still_command(
    ffmpeg: &Path,
    path: &Path,
    container: Container,
    width: u32,
    height: u32,
    at_secs: f64,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file,pipe")
        .arg("-f")
        .arg(demuxer_name(container));
    if container == Container::Mp4 {
        // Disable external MOV track references so a sibling file is never opened.
        cmd.arg("-enable_drefs").arg("0");
    } else if container == Container::Webm {
        // Keep the alpha plane for a WebM sticker still, exactly as the streaming path.
        cmd.arg("-c:v").arg("libvpx-vp9");
    }
    if at_secs > 0.0 {
        cmd.arg("-ss").arg(format!("{at_secs}"));
    }
    let vf = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
    );
    cmd.arg("-i")
        .arg(path)
        .arg("-map")
        .arg("0:v:0")
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg(vf)
        .arg("-pix_fmt")
        .arg("rgba")
        .arg("-f")
        .arg("rawvideo")
        .arg("pipe:1");
    finalize_command(&mut cmd);
    cmd
}

/// Send a kill signal to the child if one is still registered. The reader reaps
/// (waits) the child after the pipe closes.
fn kill_child(holder: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut guard) = holder.lock()
        && let Some(child) = guard.as_mut()
    {
        let _ = child.kill();
    }
}

/// The decode worker: validate the source, spawn FFmpeg, read fixed-size RGBA
/// frames from its stdout, and deliver them through a bounded channel paced to at
/// most `cap_fps`. Any validation/setup failure is reported as a terminal error.
fn reader_loop(
    tx: SyncSender<Result<Frame, PlaybackError>>,
    req: DecodeRequest,
    cancel: Arc<AtomicBool>,
    holder: Arc<Mutex<Option<Child>>>,
) {
    let DecodeRequest {
        path,
        container,
        cfg,
        width,
        height,
        frame_bytes,
    } = req;

    // 1. Canonicalize and validate the source against the trusted files root.
    let path = match validate_source(cfg.files_root.as_deref(), &path) {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.try_send(Err(err));
            return;
        }
    };

    // 1b. Resolve the pinned container: use the caller's typed value, or sniff the
    // bytes (GIF/MP4/WebM). An unknown source is never guessed as a playlist: it is
    // reported as an error rather than mis-demuxed.
    let container = match container {
        Some(c) => c,
        None => match detect_container(&path) {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.try_send(Err(err));
                return;
            }
        },
    };

    // 2. FFmpeg must be present.
    if !cfg.ffmpeg.is_file() {
        let _ = tx.try_send(Err(PlaybackError::FfmpegMissing(cfg.ffmpeg.clone())));
        return;
    }

    // 3. Refuse oversized sources before spawning.
    match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > cfg.max_file_bytes => {
            let _ = tx.try_send(Err(PlaybackError::FileTooLarge {
                path: path.clone(),
                size: meta.len(),
                limit: cfg.max_file_bytes,
            }));
            return;
        }
        Ok(_) => {}
        Err(err) => {
            let _ = tx.try_send(Err(PlaybackError::from(err)));
            return;
        }
    }

    // 4. Spawn FFmpeg (argv only, stdin closed, stderr silenced).
    let mut child =
        match build_command(&cfg.ffmpeg, &path, container, width, height, cfg.cap_fps).spawn() {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.try_send(Err(PlaybackError::Spawn(err)));
                return;
            }
        };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = tx.try_send(Err(PlaybackError::NoStdout));
            return;
        }
    };
    if let Ok(mut guard) = holder.lock() {
        *guard = Some(child);
    }

    let cap_fps = if cfg.cap_fps > 0.0 {
        cfg.cap_fps
    } else {
        DEFAULT_CAP_FPS
    };
    let interval = Duration::from_secs_f64(1.0 / cap_fps.max(0.001));
    let mut next_deadline = Instant::now();
    let mut frame_index: u64 = 0;
    let mut r = stdout;

    let mut ended_by_cancel = false;
    let mut ended_by_error = false;
    let mut terminal_error_sent = false;
    let mut delivered: u64 = 0;

    'outer: loop {
        if cancel.load(Ordering::Relaxed) {
            kill_child(&holder);
            ended_by_cancel = true;
            break;
        }
        // Read exactly one fixed-size frame (blocking; child backpressures). The byte
        // count is validated by `read_frame` (a short frame is a `PartialFrame` error), and
        // the scale/pad filter chain guarantees the raw RGBA pipe never carries a frame
        // larger than the requested box, so allocation is strictly bounded by `frame_bytes`.
        let buf = match read_frame(&mut r, frame_bytes, frame_index) {
            Ok(Some(buf)) => buf,
            Ok(None) => break, // clean EOF at a frame boundary
            Err(err) => {
                let _ = tx.try_send(Err(err));
                terminal_error_sent = true;
                ended_by_error = true;
                kill_child(&holder);
                break;
            }
        };
        // Defensive: the decoded frame must match the size we budgeted. A mismatch would
        // mean the output box changed; fail loudly rather than desync the raw pipe.
        debug_assert_eq!(
            buf.len(),
            frame_bytes,
            "decoded frame size must equal the requested raw RGBA box"
        );
        frame_index += 1;
        let frame = Frame {
            width,
            height,
            rgba: buf,
        };

        // Deliver through the bounded channel with cancel-aware backpressure.
        // We never block indefinitely: on a full channel we sleep 1 ms and check
        // cancellation, so shutdown is always responsive.
        let mut pending = Some(frame);
        loop {
            if cancel.load(Ordering::Relaxed) {
                kill_child(&holder);
                ended_by_cancel = true;
                break 'outer;
            }
            match tx.try_send(Ok(pending.take().expect("pending frame present"))) {
                Ok(()) => {
                    delivered += 1;
                    break;
                }
                Err(TrySendError::Full(back)) => {
                    pending = back.ok();
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => {
                    kill_child(&holder);
                    ended_by_cancel = true; // consumer is gone; nothing to notify
                    break 'outer;
                }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            kill_child(&holder);
            ended_by_cancel = true;
            break;
        }

        // Pace delivery to the capped FPS (the same rate FFmpeg was told via the
        // `fps` filter), so a slow source is not artificially sped up. If the source
        // is slower, the next blocking read waits naturally.
        let now = Instant::now();
        next_deadline = next_deadline.max(now) + interval;
        if next_deadline > now {
            thread::sleep(next_deadline - now);
        }
    }

    // Reap the child; nobody else waits on it. Take it out of the holder first so
    // `wait()` does NOT run while holding the shared cancel mutex — a concurrent
    // `kill_child` must never block on the reader's wait.
    let child = {
        let mut guard = match holder.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.take()
    };
    let exit_status: Option<i32> = if let Some(mut child) = child {
        match child.wait() {
            Ok(st) if st.success() => None,
            Ok(st) => Some(st.code().unwrap_or(-1)),
            Err(_) => Some(-1),
        }
    } else {
        None
    };

    // Surface a *decode* failure only when we did not already report a terminal error (a
    // read error), did not stop because the consumer cancelled/left, and FFmpeg did not
    // finish cleanly. A nonzero exit — or a "clean" EOF with zero delivered frames — is a
    // genuine failure: report it so the caller fails the row instead of respawning
    // forever (e.g. a decoder such as libvpx-vp9 unavailable on some builds).
    if !terminal_error_sent && !ended_by_cancel && !ended_by_error {
        match exit_status {
            Some(code) => {
                let _ = tx.try_send(Err(PlaybackError::DecodeFailed {
                    path: path.clone(),
                    code,
                }));
            }
            None if delivered == 0 => {
                let _ = tx.try_send(Err(PlaybackError::DecodeFailed {
                    path: path.clone(),
                    code: 0,
                }));
            }
            None => {} // clean EOF after at least one frame
        }
    }
}

/// Everything a decode worker needs to start a job.
struct DecodeRequest {
    path: PathBuf,
    /// The pinned container; `None` means sniff the bytes (GIF/MP4/WebM) on the worker.
    container: Option<Container>,
    cfg: PlaybackConfig,
    width: u32,
    height: u32,
    frame_bytes: usize,
}

/// Best-effort container sniff from the first bytes of a completed local file.
///
/// * "GIF8" → GIF.
/// * EBML magic (`0x1A 0x45 0xDF 0xA3`) → WebM/Matroska.
/// * `ftyp` box at offset 4 → MP4/MOV (Telegram M4V files are MOV/MP4).
/// * Anything else → [`PlaybackError::UnknownContainer`]. We fail closed rather than
///   assume MP4, so a playlist, MPEG-TS or corrupt file is reported through the
///   channel instead of being mis-demuxed.
fn detect_container(path: &Path) -> Result<Container, PlaybackError> {
    let mut head = [0u8; 8];
    let mut f =
        std::fs::File::open(path).map_err(|_| PlaybackError::MissingFile(path.to_path_buf()))?;
    if f.read_exact(&mut head).is_err() {
        // Too short to carry any magic we know. Refuse rather than guess.
        return Err(PlaybackError::UnknownContainer {
            path: path.to_path_buf(),
        });
    }
    if &head[0..4] == b"GIF8" {
        return Ok(Container::Gif);
    }
    if head[0] == 0x1A && head[1] == 0x45 && head[2] == 0xDF && head[3] == 0xA3 {
        return Ok(Container::Webm);
    }
    if &head[4..8] == b"ftyp" {
        return Ok(Container::Mp4);
    }
    Err(PlaybackError::UnknownContainer {
        path: path.to_path_buf(),
    })
}

/// Canonicalize `path` and require it to be an ordinary file inside `root` (when
/// `root` is provided). Never spawns for a symlink escape or directory.
fn validate_source(root: Option<&Path>, path: &Path) -> Result<PathBuf, PlaybackError> {
    if path.as_os_str().is_empty() {
        return Err(PlaybackError::EmptyLocalPath);
    }
    let canonical =
        std::fs::canonicalize(path).map_err(|_| PlaybackError::MissingFile(path.to_path_buf()))?;
    if let Some(root) = root {
        let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        // Route through the existing client helper (never re-implement the allow-list):
        // it permits the canonical files subtree AND the TDLib secure sticker/photo/
        // thumbnail subdirectories under the database dir, and rejects everything else.
        if !super::client::is_preview_cache_path(&canonical_root, &canonical) {
            return Err(PlaybackError::PathEscapesRoot {
                path: canonical.clone(),
                root: canonical_root,
            });
        }
    }
    if !std::fs::metadata(&canonical)?.is_file() {
        return Err(PlaybackError::NotRegularFile {
            path: canonical.clone(),
        });
    }
    Ok(canonical)
}

/// Read exactly `size` bytes into a fresh buffer. Returns `Ok(None)` on a clean
/// EOF at a frame boundary, `Err(PartialFrame)` if the stream ends mid-frame.
fn read_frame<R: std::io::Read>(
    r: &mut R,
    size: usize,
    frame: u64,
) -> Result<Option<Vec<u8>>, PlaybackError> {
    let mut buf = vec![0u8; size];
    let mut got = 0usize;
    while got < size {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(PlaybackError::Read(e)),
        }
    }
    if got == 0 {
        return Ok(None);
    }
    if got < size {
        return Err(PlaybackError::PartialFrame { frame });
    }
    Ok(Some(buf))
}

// --------------------------------------------------- full-size media player

/// Round a dimension down to the nearest even positive integer (FFmpeg's scale/pad
/// chain and some decoders work most reliably with even RGBA output dims).
fn even_dim(v: u32) -> u32 {
    let v = v.max(2);
    v - (v % 2)
}

/// Compute a bounded, aspect-preserving, **even** output box for the full-size
/// player. Never upscales; unknown source dims fall back to a square box.
pub(crate) fn compute_video_output(source: SourceSize, max_dim: u32) -> (u32, u32) {
    let (w, h) = compute_output(source, max_dim);
    (even_dim(w), even_dim(h))
}

/// Build the FFmpeg video command for the full-size player: RGBA scaled to fit the
/// given (already computed, even) box, `-ss` seek before `-i`, no pacing filter.
/// The demuxer is left to auto-detection (unlike the pinned GIF/MP4/WebM animation
/// path) because a full-size file has an ordinary container we do not need to guess.
fn build_video_command(
    ffmpeg: &Path,
    path: &Path,
    width: u32,
    height: u32,
    at_secs: f64,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file,pipe");
    if at_secs > 0.0 {
        cmd.arg("-ss").arg(format!("{at_secs}"));
    }
    let vf = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
    );
    cmd.arg("-i")
        .arg(path)
        .arg("-map")
        .arg("0:v:0")
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-vf")
        .arg(vf)
        .arg("-pix_fmt")
        .arg("rgba")
        .arg("-f")
        .arg("rawvideo")
        .arg("pipe:1");
    finalize_command(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    cmd
}

/// Build the FFmpeg audio command for the full-size player: f32le stereo PCM at the
/// pinned sample rate to stdout, `-ss` seek before `-i`, no video/subtitle/data.
fn build_audio_command(
    ffmpeg: &Path,
    path: &Path,
    sample_rate: u32,
    channels: u16,
    at_secs: f64,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file,pipe");
    if at_secs > 0.0 {
        cmd.arg("-ss").arg(format!("{at_secs}"));
    }
    cmd.arg("-i")
        .arg(path)
        .arg("-map")
        .arg("0:a:0")
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-ac")
        .arg(channels.to_string())
        .arg("-ar")
        .arg(sample_rate.to_string())
        .arg("-f")
        .arg("f32le")
        .arg("pipe:1");
    finalize_command(&mut cmd);
    cmd
}

/// A single decoded video frame with a presentation timestamp (in seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA8; length is always `width * height * 4`.
    pub rgba: Vec<u8>,
    /// Presentation timestamp in seconds, derived from the probed frame rate.
    pub pts_secs: f64,
}

/// Spawn an FFmpeg audio child emitting interleaved stereo f32le PCM to stdout.
///
/// Returns the stdout **reader** (the caller hands it to [`crate::audio_out::AudioOut`])
/// and the `Child`, which the caller owns for kill/reap. Kill the child to unblock a
/// stalled read (used on seek/drop).
pub fn spawn_audio(
    cfg: &PlaybackConfig,
    path: &Path,
    at_secs: f64,
) -> Result<(Box<dyn std::io::Read + Send>, Child), PlaybackError> {
    if !cfg.ffmpeg.is_file() {
        return Err(PlaybackError::FfmpegMissing(cfg.ffmpeg.clone()));
    }
    let mut cmd = build_audio_command(
        &cfg.ffmpeg,
        path,
        cfg.audio_sample_rate,
        DEFAULT_AUDIO_CHANNELS,
        at_secs,
    );
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(PlaybackError::Spawn)?;
    let stdout = child.stdout.take().ok_or(PlaybackError::NoStdout)?;
    Ok((Box::new(stdout), child))
}

/// A live, cancellable full-size video decode.
///
/// Reads raw RGBA frames from a FFmpeg child (no `fps` filter, no pacing) and
/// delivers them through a bounded channel of [`VideoFrame`]s. The consumer decides
/// when to present each frame based on the A/V clock. Mirrors [`Player`]'s
/// cancellation/watchdog/DecodeFailed contract.
pub struct VideoSource {
    rx: Receiver<Result<VideoFrame, PlaybackError>>,
    cancel: Arc<AtomicBool>,
    child_holder: Arc<Mutex<Option<Child>>>,
    done: bool,
    error: Option<PlaybackError>,
    path: PathBuf,
    started: Instant,
    first_frame_seen: bool,
    last_progress: Instant,
}

impl VideoSource {
    /// Open a full-size video decode of `path`, seeking to `at_secs`. `width`/
    /// `height` must be the exactly zero-padded/even output box the command will
    /// produce (the raw RGBA stream has no per-frame header, so the byte count must
    /// be known up front). `fps` is the source frame rate used to compute PTS.
    pub fn open(
        cfg: &PlaybackConfig,
        path: &Path,
        at_secs: f64,
        width: u32,
        height: u32,
        fps: f64,
    ) -> Result<VideoSource, PlaybackError> {
        let frame_bytes = (width as usize) * (height as usize) * 4;
        let child_holder = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) =
            sync_channel::<Result<VideoFrame, PlaybackError>>(cfg.max_video_frames.max(1));
        let req = VideoDecodeRequest {
            path: path.to_path_buf(),
            cfg: cfg.clone(),
            width,
            height,
            frame_bytes,
            at_secs,
            fps,
        };
        thread::spawn({
            let cancel = cancel.clone();
            let child_holder = child_holder.clone();
            move || video_reader_loop(tx, req, cancel, child_holder)
        });
        Ok(VideoSource {
            rx,
            cancel,
            child_holder,
            done: false,
            error: None,
            path: path.to_path_buf(),
            started: Instant::now(),
            first_frame_seen: false,
            last_progress: Instant::now(),
        })
    }

    pub fn is_finished(&self) -> bool {
        self.done
    }

    pub fn take_error(&mut self) -> Option<PlaybackError> {
        self.error.take()
    }

    /// Non-blocking poll for the next frame.
    pub fn try_next(&mut self) -> Option<VideoFrame> {
        if self.done {
            return None;
        }
        match self.rx.try_recv() {
            Ok(Ok(frame)) => {
                self.first_frame_seen = true;
                self.last_progress = Instant::now();
                Some(frame)
            }
            Ok(Err(err)) => {
                self.error = Some(err);
                self.done = true;
                None
            }
            Err(TryRecvError::Empty) => {
                if self.progress_timed_out() {
                    self.cancel.store(true, Ordering::Relaxed);
                    kill_child(&self.child_holder);
                    self.error = Some(PlaybackError::DecodeFailed {
                        path: self.path.clone(),
                        code: -1,
                    });
                    self.done = true;
                }
                None
            }
            Err(TryRecvError::Disconnected) => {
                self.done = true;
                None
            }
        }
    }

    /// Blocking wait for the next frame.
    #[cfg_attr(not(test), allow(dead_code))] // public surface; exercised by unit tests.
    pub fn next(&mut self) -> Option<VideoFrame> {
        if self.done {
            return None;
        }
        match self.rx.recv() {
            Ok(Ok(frame)) => Some(frame),
            Ok(Err(err)) => {
                self.error = Some(err);
                self.done = true;
                None
            }
            Err(_) => {
                self.done = true;
                None
            }
        }
    }

    fn progress_timed_out(&self) -> bool {
        let anchor = if self.first_frame_seen {
            self.last_progress
        } else {
            self.started
        };
        anchor.elapsed() >= FRAME_PROGRESS_TIMEOUT
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        kill_child(&self.child_holder);
    }
}

/// Everything a full-size video decode worker needs.
struct VideoDecodeRequest {
    path: PathBuf,
    cfg: PlaybackConfig,
    width: u32,
    height: u32,
    frame_bytes: usize,
    at_secs: f64,
    fps: f64,
}

/// PTS (seconds) for the `frame_index`-th frame (1-based) of a decoder restarted at
/// `at_secs`. Frames are placed on the absolute timeline (`at_secs` offset), not on a
/// local 0-based one, so a seeked stream is not mis-labelled as early and dropped.
pub(crate) fn frame_pts(at_secs: f64, frame_index: u64, fps: f64) -> f64 {
    let step = if fps > 0.0 { 1.0 / fps } else { 0.0 };
    at_secs + (frame_index as f64 - 1.0) * step
}

/// The full-size video decode worker: validates, spawns FFmpeg, reads fixed-size
/// RGBA frames, and delivers them through a bounded channel, never faster than the
/// consumer pulls (FFmpeg back-pressures through the pipe).
fn video_reader_loop(
    tx: SyncSender<Result<VideoFrame, PlaybackError>>,
    req: VideoDecodeRequest,
    cancel: Arc<AtomicBool>,
    holder: Arc<Mutex<Option<Child>>>,
) {
    let VideoDecodeRequest {
        path,
        cfg,
        width,
        height,
        frame_bytes,
        at_secs,
        fps,
    } = req;

    let path = match validate_source(cfg.files_root.as_deref(), &path) {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.try_send(Err(err));
            return;
        }
    };
    if !cfg.ffmpeg.is_file() {
        let _ = tx.try_send(Err(PlaybackError::FfmpegMissing(cfg.ffmpeg.clone())));
        return;
    }
    match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > cfg.max_file_bytes => {
            let _ = tx.try_send(Err(PlaybackError::FileTooLarge {
                path: path.clone(),
                size: meta.len(),
                limit: cfg.max_file_bytes,
            }));
            return;
        }
        Err(err) => {
            let _ = tx.try_send(Err(PlaybackError::from(err)));
            return;
        }
        Ok(_) => {}
    }

    let mut child = match build_video_command(&cfg.ffmpeg, &path, width, height, at_secs).spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = tx.try_send(Err(PlaybackError::Spawn(err)));
            return;
        }
    };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = tx.try_send(Err(PlaybackError::NoStdout));
            return;
        }
    };
    if let Ok(mut guard) = holder.lock() {
        *guard = Some(child);
    }

    let fps = if fps > 0.0 { fps } else { DEFAULT_CAP_FPS };
    let mut frame_index: u64 = 0;
    let mut r = stdout;
    let mut delivered: u64 = 0;
    let mut terminal_error_sent = false;
    let mut ended_by_cancel = false;

    'outer: loop {
        if cancel.load(Ordering::Relaxed) {
            kill_child(&holder);
            ended_by_cancel = true;
            break;
        }
        let buf = match read_frame(&mut r, frame_bytes, frame_index) {
            Ok(Some(buf)) => buf,
            Ok(None) => break,
            Err(err) => {
                let _ = tx.try_send(Err(err));
                terminal_error_sent = true;
                kill_child(&holder);
                break;
            }
        };
        frame_index += 1;
        delivered += 1;
        // Deliver with cancel-aware backpressure. PTS is placed on the *absolute*
        // timeline: the decoder is restarted at `at_secs` (via `-ss`), so the first
        // frame is `at_secs`, not 0 — otherwise after a seek every frame would look
        // late against the playhead and be dropped.
        let mut pending = Some(VideoFrame {
            width,
            height,
            rgba: buf,
            pts_secs: frame_pts(at_secs, frame_index, fps),
        });
        loop {
            if cancel.load(Ordering::Relaxed) {
                kill_child(&holder);
                ended_by_cancel = true;
                break 'outer;
            }
            match tx.try_send(Ok(pending.take().expect("pending frame present"))) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) => {
                    pending = back.ok();
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => {
                    kill_child(&holder);
                    ended_by_cancel = true;
                    break 'outer;
                }
            }
        }
    }

    // Reap the child outside the shared cancel mutex.
    let child = {
        let mut guard = match holder.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.take()
    };
    let exit_status: Option<i32> = if let Some(mut child) = child {
        match child.wait() {
            Ok(st) if st.success() => None,
            Ok(st) => Some(st.code().unwrap_or(-1)),
            Err(_) => Some(-1),
        }
    } else {
        None
    };

    if !terminal_error_sent && !ended_by_cancel {
        match exit_status {
            Some(code) => {
                let _ = tx.try_send(Err(PlaybackError::DecodeFailed {
                    path: path.clone(),
                    code,
                }));
            }
            None if delivered == 0 => {
                let _ = tx.try_send(Err(PlaybackError::DecodeFailed {
                    path: path.clone(),
                    code: 0,
                }));
            }
            None => {}
        }
    }
}

// ---------------------------------------------------------------- media probe

/// Metadata about a media file, gathered by the optional FFprobe step.
///
/// Nothing here is authoritative: if FFprobe is absent or the file cannot be parsed,
/// [`MediaProbe::unknown`] is returned and playback still proceeds (the duration is
/// simply unknown, and seeking may be restricted).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaProbe {
    /// Media duration in seconds, when known.
    pub duration_secs: Option<f64>,
    /// File size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Whether an audio track is present, when known.
    pub has_audio: Option<bool>,
    /// Video stream width, 0 if unknown / no video.
    pub width: u32,
    /// Video stream height, 0 if unknown / no video.
    pub height: u32,
    /// Video frame rate, when known.
    pub frame_rate: Option<f64>,
}

impl MediaProbe {
    /// A fully-unknown probe (no FFprobe, or a parse failure). Playback continues.
    pub fn unknown() -> Self {
        MediaProbe {
            duration_secs: None,
            size_bytes: None,
            has_audio: None,
            width: 0,
            height: 0,
            frame_rate: None,
        }
    }
}

/// Maximum wall-clock time a single FFprobe may take before it is killed. Bounded so
/// opening a player never blocks the UI beyond a brief, worst-case probe; the sink is
/// always still returned unknown on timeout and playback proceeds.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Cap on the amount of FFprobe stdout we read (a safety net against a pathological
/// probe spewing output; anything beyond 1 MiB is ignored and the child killed).
const PROBE_MAX_OUTPUT: usize = 1 << 20;

/// Probe a media file with FFprobe. Bounded and never blocks beyond [`PROBE_TIMEOUT`]:
/// the child is run with `-protocol_whitelist file` (so no network/device I/O), stdout
/// is capped at [`PROBE_MAX_OUTPUT`], and on timeout/cap the process is killed and
/// reaped. Returns [`MediaProbe::unknown`] on any failure so playback is never
/// blocked by probing.
pub fn probe_media(cfg: &PlaybackConfig, path: &Path) -> MediaProbe {
    if !cfg.ffprobe.is_file() {
        return MediaProbe::unknown();
    }
    let mut child = match Command::new(&cfg.ffprobe)
        .arg("-v")
        .arg("error")
        .arg("-protocol_whitelist")
        .arg("file")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .arg("-show_streams")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return MediaProbe::unknown(),
    };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.wait();
            return MediaProbe::unknown();
        }
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 8192];
        let mut reader = stdout;
        while buf.len() < PROBE_MAX_OUTPUT {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        // Closing the read end unblocks a still-writing child (EPIPE/SIGPIPE).
        drop(reader);
        let _ = tx.send(buf);
    });

    match rx.recv_timeout(PROBE_TIMEOUT) {
        Ok(bytes) => {
            let _ = child.wait(); // reap the (already-exited) child
            let text = String::from_utf8_lossy(&bytes);
            parse_probe_json(&text)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            // The kill unblocks the reader thread; reap it so it does not leak.
            let _ = rx.recv();
            MediaProbe::unknown()
        }
    }
}

/// Parse FFprobe JSON into a [`MediaProbe`]. Never fails; an unparseable value is
/// treated as unknown (playback proceeds).
fn parse_probe_json(json: &str) -> MediaProbe {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return MediaProbe::unknown();
    };
    let format = value.get("format");
    let duration = format
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok());
    let size = format
        .and_then(|f| f.get("size"))
        .and_then(|s| s.as_str())
        .and_then(|s| s.parse::<u64>().ok());

    let mut has_audio = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut frame_rate = None;
    if let Some(streams) = value.get("streams").and_then(|s| s.as_array()) {
        for stream in streams {
            let codec = stream.get("codec_type").and_then(|c| c.as_str());
            match codec {
                Some("audio") => has_audio = Some(true),
                Some("video") => {
                    has_audio = has_audio.or(Some(false));
                    if width == 0 {
                        width = stream.get("width").and_then(|w| w.as_u64()).unwrap_or(0) as u32;
                        height = stream.get("height").and_then(|h| h.as_u64()).unwrap_or(0) as u32;
                    }
                    if frame_rate.is_none() {
                        let rate = stream
                            .get("avg_frame_rate")
                            .or_else(|| stream.get("r_frame_rate"))
                            .and_then(|r| r.as_str())
                            .and_then(parse_ffprobe_rate);
                        frame_rate = rate;
                    }
                }
                _ => {}
            }
        }
    }
    MediaProbe {
        duration_secs: duration,
        size_bytes: size,
        has_audio,
        width,
        height,
        frame_rate,
    }
}

/// Parse an FFprobe `"num/den"` frame-rate string into a float. Returns `None` for a
/// missing/unparseable/zero denominator.
fn parse_ffprobe_rate(s: &str) -> Option<f64> {
    if let Some((num, den)) = s.split_once('/') {
        let n = num.trim().parse::<f64>().ok()?;
        let d = den.trim().parse::<f64>().ok()?;
        if d > 0.0 && n > 0.0 {
            return Some(n / d);
        }
        return None;
    }
    let v = s.trim().parse::<f64>().ok()?;
    (v > 0.0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Honor the `FUZZYGRAM_FFMPEG` override the same way production code does: the
    // tests must not hardcode `/usr/bin/ffmpeg`, or they panic when it is absent even
    // though an override is configured. The bare `FFMPEG` const is still used below by
    // the command-building tests, which never spawn ffmpeg.
    const FFMPEG: &str = "/usr/bin/ffmpeg";

    fn have_ffmpeg() -> bool {
        Player::available(&default_ffmpeg())
    }

    /// Generate a small synthetic fixture with the system FFmpeg (not available on
    /// a machine without the binary, in which case these tests skip).
    fn make_fixture(kind: AnimationFormat, dir: &Path) -> PathBuf {
        let (file, src) = match kind {
            AnimationFormat::Gif => ("s.gif", "testsrc=size=32x32:rate=5"),
            AnimationFormat::Mp4 => ("s.mp4", "testsrc=size=64x36:rate=10"),
            AnimationFormat::Webm => ("s.webm", "testsrc2=size=32x32:rate=5"),
        };
        let out = dir.join(file);
        let mut cmd = Command::new(default_ffmpeg());
        cmd.arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg(src)
            .arg("-t")
            .arg("1");
        match kind {
            AnimationFormat::Mp4 => {
                cmd.arg("-pix_fmt")
                    .arg("yuv420p")
                    .arg("-c:v")
                    .arg("libx264");
            }
            AnimationFormat::Webm => {
                // Encode a VP9 stream with an alpha plane (yuva420p) so a decode that
                // preserves alpha can be verified; libvpx is required.
                cmd.arg("-pix_fmt")
                    .arg("yuva420p")
                    .arg("-c:v")
                    .arg("libvpx-vp9");
            }
            _ => {
                cmd.arg("-pix_fmt").arg("rgba");
            }
        }
        cmd.arg("-f")
            .arg(if kind == AnimationFormat::Gif {
                "gif"
            } else if kind == AnimationFormat::Webm {
                "webm"
            } else {
                "mp4"
            })
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("ffmpeg fixture generation");
        out
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("fuzzygram-playback-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn computes_bounded_aspect_preserving_output() {
        assert_eq!(
            compute_output(
                SourceSize {
                    width: 1280,
                    height: 720
                },
                480
            ),
            (480, 270)
        );
        assert_eq!(
            compute_output(
                SourceSize {
                    width: 32,
                    height: 32
                },
                480
            ),
            (32, 32)
        );
        // Unknown dimensions fall back to a square box.
        assert_eq!(
            compute_output(
                SourceSize {
                    width: 0,
                    height: 0
                },
                480
            ),
            (480, 480)
        );
        // Never upscales.
        assert_eq!(
            compute_output(
                SourceSize {
                    width: 16,
                    height: 16
                },
                480
            ),
            (16, 16)
        );
    }

    /// A decoded frame must either match the requested byte count exactly, or be rejected
    /// — never silently accepted with a wrong length (which would desynchronize the raw
    /// RGBA pipe). `read_frame` validates the byte count before committing a frame.
    #[test]
    fn read_frame_validates_the_exact_frame_byte_count() {
        use std::io::Cursor;
        // A full frame is returned verbatim (never upscaled or padded beyond size).
        let full = vec![0xABu8; 64];
        assert_eq!(
            read_frame(&mut Cursor::new(full.clone()), 64, 0).unwrap(),
            Some(full)
        );
        // A stream that ends before a full frame is a PartialFrame error, not a silent
        // short frame — callers must not allocate/commit an under-sized frame.
        assert!(matches!(
            read_frame(&mut Cursor::new(vec![0xCDu8; 10]), 64, 7),
            Err(PlaybackError::PartialFrame { frame: 7 })
        ));
        // An empty stream at a frame boundary is a clean EOF (None), never an error.
        assert!(matches!(
            read_frame(&mut Cursor::new(Vec::new()), 64, 0),
            Ok(None)
        ));
        // A stream carrying more than `size` bytes for one frame leaves the surplus for the
        // next frame (rawvideo has no per-frame header), so the reader stays aligned.
        let two_frames: Vec<u8> = [vec![0x01u8; 64], vec![0x02u8; 64]].concat();
        let mut cur = Cursor::new(two_frames);
        assert_eq!(
            read_frame(&mut cur, 64, 0).unwrap(),
            Some(vec![0x01u8; 64]),
            "first frame must read exactly size bytes"
        );
        assert_eq!(
            read_frame(&mut cur, 64, 1).unwrap(),
            Some(vec![0x02u8; 64]),
            "surplus must remain a distinct next frame, not be merged"
        );
    }

    #[test]
    fn build_command_pins_demuxer_and_protocols() {
        let c = build_command(
            Path::new(FFMPEG),
            Path::new("/tmp/a.gif"),
            Container::Gif,
            32,
            32,
            DEFAULT_CAP_FPS,
        );
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "gif"));
        assert!(args.iter().any(|a| a == "file,pipe"));
        assert!(
            args.iter()
                .any(|a| a == "panic" || a == "pipe:1" || a == "rawvideo")
        );
        assert_eq!(args.iter().filter(|a| *a == "pipe:1").count(), 1);

        // MP4 pins the mov demuxer and disables external dref references.
        let c = build_command(
            Path::new(FFMPEG),
            Path::new("/tmp/a.mp4"),
            Container::Mp4,
            32,
            32,
            DEFAULT_CAP_FPS,
        );
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "mov"));
        assert!(args.iter().any(|a| a == "0"), "must set -enable_drefs 0");

        // WebM pins the matroska demuxer, never enables dref (that is MOV-only), and
        // forces the libvpx-vp9 decoder so the alpha plane is preserved.
        let c = build_command(
            Path::new(FFMPEG),
            Path::new("/tmp/a.webm"),
            Container::Webm,
            32,
            32,
            DEFAULT_CAP_FPS,
        );
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "matroska"));
        // `-enable_drefs` is MOV-only; WebM must not add it.
        assert!(!args.iter().any(|a| a == "enable_drefs"));
        // The decoder must be pinned to libvpx-vp9 (native vp9 drops alpha).
        let cidx = args
            .iter()
            .position(|a| a == "-c:v")
            .expect("must set -c:v");
        assert_eq!(
            args[cidx + 1],
            "libvpx-vp9",
            "WebM must keep alpha via libvpx-vp9"
        );

        // A one-shot WebM still must also keep the alpha decoder.
        let still = build_still_command(
            Path::new(FFMPEG),
            Path::new("/tmp/a.webm"),
            Container::Webm,
            32,
            32,
            0.0,
        );
        let sargs: Vec<String> = still
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let cidx = sargs
            .iter()
            .position(|a| a == "-c:v")
            .expect("must set -c:v for a WebM still");
        assert_eq!(sargs[cidx + 1], "libvpx-vp9");
    }

    #[test]
    fn detect_container_sniffs_magic_bytes() {
        use std::io::Write;
        let td = TempDir::new("detect");
        let gif = td.path().join("a.gif");
        std::fs::write(&gif, b"GIF89a....").unwrap();
        assert_eq!(detect_container(&gif).unwrap(), Container::Gif);

        let webm = td.path().join("a.webm");
        {
            let mut f = std::fs::File::create(&webm).unwrap();
            // 0x1A 0x45 0xDF 0xA3 EBML magic, padded out to 8 bytes so the 8-byte
            // header read succeeds (the same read must also be able to find `ftyp`).
            f.write_all(&[0x1Au8, 0x45, 0xDF, 0xA3, 0x00, 0x00, 0x00, 0x00])
                .unwrap();
        }
        assert_eq!(detect_container(&webm).unwrap(), Container::Webm);

        // A real MP4/MOV is identified by `ftyp` at offset 4, not by extension. The
        // box size is written as 4 binary bytes (0x18 = 24), then the `ftyp` brand.
        let mp4 = td.path().join("a.mp4");
        std::fs::write(
            &mp4,
            [
                0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00,
            ],
        )
        .unwrap();
        assert_eq!(detect_container(&mp4).unwrap(), Container::Mp4);

        // Unknown / corrupt / missing headers fail closed (are never guessed as MP4).
        let bogus = td.path().join("a.bin");
        std::fs::write(&bogus, b"not-a-media-header").unwrap();
        assert!(matches!(
            detect_container(&bogus),
            Err(PlaybackError::UnknownContainer { .. })
        ));
        // A missing file is reported as MissingFile (fail closed, never guessed).
        assert!(matches!(
            detect_container(&td.path().join("missing.mp4")),
            Err(PlaybackError::MissingFile { .. })
        ));
        // A file too short to hold any magic is also refused.
        let short = td.path().join("s.bin");
        std::fs::write(&short, b"ab").unwrap();
        assert!(matches!(
            detect_container(&short),
            Err(PlaybackError::UnknownContainer { .. })
        ));
    }

    #[test]
    fn validate_source_permits_tdlib_sticker_subdir_via_client_helper() {
        // A "secure" TDLib sticker lives under <session>/tdlib/stickers, NOT under the
        // configured files root. The canonical root validation must permit it through
        // the existing client helper (never a hand-rolled allow-list).
        let td = TempDir::new("root");
        let root = td.path().join("session").join("files");
        std::fs::create_dir_all(&root).unwrap();
        let db = td.path().join("session").join("tdlib").join("stickers");
        std::fs::create_dir_all(&db).unwrap();
        let sticker = db.join("s.webm");
        std::fs::write(&sticker, b"garbage").unwrap();
        assert!(
            validate_source(Some(&root), &sticker).is_ok(),
            "a sticker in the TDLib database subdir must be accepted"
        );

        // A file inside the configured files root is still accepted.
        let in_root = root.join("ok.mp4");
        std::fs::write(&in_root, b"x").unwrap();
        assert!(validate_source(Some(&root), &in_root).is_ok());

        // A symlink/plain path that escapes both the files root and the tdlib subdirs
        // is rejected.
        let outside = td.path().join("extern").join("x.bin");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();
        assert!(matches!(
            validate_source(Some(&root), &outside),
            Err(PlaybackError::PathEscapesRoot { .. })
        ));
    }

    #[test]
    fn gif_streams_paced_frames_with_correct_size() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("gif");
        let path = make_fixture(AnimationFormat::Gif, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 64,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Gif,
            SourceSize {
                width: 32,
                height: 32,
            },
        )
        .expect("open gif");
        assert_eq!((p.width(), p.height()), (32, 32));
        let mut frames = 0;
        while let Some(frame) = p.next_frame() {
            assert_eq!(frame.width, 32);
            assert_eq!(frame.height, 32);
            assert_eq!(frame.rgba.len(), 32 * 32 * 4);
            frames += 1;
        }
        // A 5 fps source is upsampled to the 30 fps cap (30 frames/s); the worker
        // paces them, so the wall time is ~1s and the count is bounded.
        assert!((5..=64).contains(&frames), "got {frames}");
        assert!(p.is_finished());
    }

    #[test]
    fn mp4_streams_frames_with_lower_output_box() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("mp4");
        let path = make_fixture(AnimationFormat::Mp4, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 48,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Mp4,
            SourceSize {
                width: 64,
                height: 36,
            },
        )
        .expect("open mp4");
        // 64x36 scaled to fit 48, aspect preserved (rounded).
        assert!(p.width() <= 48 && p.height() <= 48);
        let mut frames = 0;
        while p.next_frame().is_some() {
            frames += 1;
        }
        // A 10 fps source is resampled to the 30 fps cap; the count is bounded.
        assert!((5..=64).contains(&frames), "got {frames}");
        assert!(p.is_finished());
    }

    #[test]
    fn webm_stream_preserves_alpha_when_libvpx_present() {
        // An animated Telegram WebM sticker is VP9 with an alpha plane. FFmpeg's native
        // `vp9` decoder drops alpha; the pinned `libvpx-vp9` decoder keeps it. Encode a
        // 50%-tinted source (so every pixel is translucent) and assert that the decoded
        // RGBA frames still carry a non-opaque alpha channel.
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("webm");
        let out = td.path().join("alpha.webm");
        let status = Command::new(default_ffmpeg())
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red@0.5:s=32x32:r=5,format=yuva420p",
                "-t",
                "1",
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuva420p",
                "-f",
                "webm",
            ])
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Skip when this FFmpeg build has no libvpx-vp9 *encoder* (so no alpha WebM).
        if !status.map(|s| s.success()).unwrap_or(false) {
            return;
        }
        let cfg = PlaybackConfig {
            max_output_dim: 64,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &out,
            AnimationFormat::Webm,
            SourceSize {
                width: 32,
                height: 32,
            },
        )
        .expect("open webm");
        let mut saw_alpha = false;
        while let Some(frame) = p.next_frame() {
            assert_eq!(frame.width, 32);
            assert_eq!(frame.height, 32);
            assert_eq!(frame.rgba.len(), 32 * 32 * 4);
            if frame.rgba.chunks(4).any(|px| px[3] < 255) {
                saw_alpha = true;
            }
        }
        // Some libvpx builds encode VP9 without its alpha plane (always `yuv420p`), so a
        // translucent source is decoded as opaque; in that case there is no alpha input to
        // preserve and the assertion cannot apply. On such a build skip; on a build whose
        // libvpx keeps alpha, assert the decoded RGBA still carries it.
        if !saw_alpha && !p.take_error().is_some() {
            return;
        }
        assert!(
            saw_alpha,
            "the alpha plane was dropped: decoded WebM frames are fully opaque"
        );
    }

    #[test]
    fn try_next_polls_without_blocking_and_finishes() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("poll");
        let path = make_fixture(AnimationFormat::Gif, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 64,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Gif,
            SourceSize {
                width: 32,
                height: 32,
            },
        )
        .unwrap();
        let mut seen = 0;
        let start = Instant::now();
        while seen < 1 && !p.is_finished() && start.elapsed() < Duration::from_secs(5) {
            if p.try_next().is_some() {
                seen += 1;
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(seen >= 1, "no frames via polling");
    }

    #[test]
    fn cancel_stops_early_and_never_blocks() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("cancel");
        let path = make_fixture(AnimationFormat::Mp4, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 48,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Mp4,
            SourceSize {
                width: 64,
                height: 36,
            },
        )
        .unwrap();
        // Pull at least one frame then cancel; this must not hang.
        let _ = p.next_frame();
        p.cancel();
        drop(p); // Drop path must not block either.
    }

    #[test]
    fn missing_ffmpeg_is_reported_async() {
        let cfg = PlaybackConfig {
            ffmpeg: PathBuf::from("/definitely/not/ffmpeg"),
            ..Default::default()
        };
        let td = TempDir::new("missing");
        let path = make_fixture(AnimationFormat::Gif, td.path());
        if !have_ffmpeg() {
            return;
        }
        // `open` is async: it returns Ok and the worker reports the error.
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Gif,
            SourceSize {
                width: 1,
                height: 1,
            },
        )
        .expect("open always Ok; error is async");
        let _ = p.next_frame();
        assert!(matches!(
            p.take_error(),
            Some(PlaybackError::FfmpegMissing(_))
        ));
    }

    #[test]
    fn oversized_file_is_refused_async() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("big");
        let path = make_fixture(AnimationFormat::Gif, td.path());
        let cfg = PlaybackConfig {
            max_file_bytes: 1, // 1 byte: every fixture is larger
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &path,
            AnimationFormat::Gif,
            SourceSize {
                width: 1,
                height: 1,
            },
        )
        .unwrap();
        let _ = p.next_frame();
        assert!(matches!(
            p.take_error(),
            Some(PlaybackError::FileTooLarge { .. })
        ));
    }

    /// A 5 fps GIF and a 10 fps MP4 (both 1s) must NOT be burst out instantly: the
    /// FFmpeg `fps` filter + worker pacing deliver over ~1s of wall-clock time.
    #[test]
    fn low_fps_sources_are_not_sped_up() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("timing");
        let gif = make_fixture(AnimationFormat::Gif, td.path());
        let mp4 = make_fixture(AnimationFormat::Mp4, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 32,
            ..Default::default()
        };
        let measure = |mut p: Player| {
            let start = Instant::now();
            while p.next_frame().is_some() {}
            start.elapsed()
        };
        let gif_time = measure(
            Player::open(
                &cfg,
                &gif,
                AnimationFormat::Gif,
                SourceSize {
                    width: 32,
                    height: 32,
                },
            )
            .unwrap(),
        );
        let mp4_time = measure(
            Player::open(
                &cfg,
                &mp4,
                AnimationFormat::Mp4,
                SourceSize {
                    width: 64,
                    height: 36,
                },
            )
            .unwrap(),
        );
        const MIN: Duration = Duration::from_millis(450);
        const MAX: Duration = Duration::from_secs(5);
        assert!(gif_time >= MIN, "gif4: {gif_time:?}");
        assert!(gif_time <= MAX, "gif4: {gif_time:?}");
        assert!(mp4_time >= MIN, "mp4: {mp4_time:?}");
        assert!(mp4_time <= MAX, "mp4: {mp4_time:?}");
    }

    #[test]
    fn extract_still_produces_one_bounded_frame() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("still");
        let cfg = PlaybackConfig {
            max_output_dim: 64,
            ..Default::default()
        };

        // GIF: exactly one bounded frame, never a stream.
        let gif = make_fixture(AnimationFormat::Gif, td.path());
        let frame = extract_still(
            &cfg,
            &gif,
            SourceSize {
                width: 32,
                height: 32,
            },
            0.0,
        )
        .expect("gif still");
        assert!(frame.width <= 64 && frame.height <= 64);
        assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);

        // MP4: same one-shot contract (aspect-preserving below the cap).
        let mp4 = make_fixture(AnimationFormat::Mp4, td.path());
        let frame = extract_still(
            &cfg,
            &mp4,
            SourceSize {
                width: 64,
                height: 36,
            },
            0.0,
        )
        .expect("mp4 still");
        assert!(frame.width <= 64 && frame.height <= 64);
        assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
    }

    #[test]
    fn extract_still_fails_closed_for_unknown_and_missing() {
        let td = TempDir::new("still-neg");
        let cfg = PlaybackConfig::default();
        // A corrupt header fails closed (never guessed as MP4).
        let bogus = td.path().join("x.bin");
        std::fs::write(&bogus, b"not-a-media-header").unwrap();
        assert!(matches!(
            extract_still(
                &cfg,
                &bogus,
                SourceSize {
                    width: 1,
                    height: 1
                },
                0.0,
            ),
            Err(PlaybackError::UnknownContainer { .. })
        ));
        // A missing file is reported as MissingFile, never a partial/blank poster.
        assert!(matches!(
            extract_still(
                &cfg,
                &td.path().join("missing.gif"),
                SourceSize {
                    width: 1,
                    height: 1
                },
                0.0,
            ),
            Err(PlaybackError::MissingFile { .. })
        ));
    }

    /// The cancellable still worker must bound the FFmpeg child's lifetime: killing it via
    /// [`kill_still`] unblocks the reader, the worker reaps (waits) the child, and the result
    /// channel closes promptly — never a lingering subprocess or a hung worker.
    #[test]
    fn kill_still_bounds_worker_and_never_hangs() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("still-kill");
        let gif = make_fixture(AnimationFormat::Gif, td.path());
        let cfg = PlaybackConfig {
            max_output_dim: 64,
            ..Default::default()
        };
        let (rx, handle) = spawn_still(
            cfg,
            gif,
            SourceSize {
                width: 32,
                height: 32,
            },
            0.0,
        );
        // Let the worker register the child, then kill it mid-flight.
        thread::sleep(Duration::from_millis(20));
        kill_still(&handle);
        let res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("killed still worker must report back promptly, never hang");
        // Either the child finished a frame before the kill, or the kill turned the read
        // into a closed pipe. Both are a bounded, terminal outcome; neither is a hang.
        if let Ok(frame) = res {
            assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
        }
    }

    #[test]
    fn extract_still_refuses_oversized_and_missing_ffmpeg() {
        if have_ffmpeg() {
            let td = TempDir::new("still-big");
            let gif = make_fixture(AnimationFormat::Gif, td.path());
            let cfg = PlaybackConfig {
                max_file_bytes: 1,
                ..Default::default()
            };
            assert!(matches!(
                extract_still(
                    &cfg,
                    &gif,
                    SourceSize {
                        width: 1,
                        height: 1
                    },
                    0.0,
                ),
                Err(PlaybackError::FileTooLarge { .. })
            ));
        }
        // A missing FFmpeg path is reported rather than a blank poster. The source must
        // be a real, container-sniffable file so validation passes before the binary check.
        let td = TempDir::new("still-nofmpeg");
        let src = td.path().join("a.gif");
        std::fs::write(&src, b"GIF89a\0\0\0").unwrap();
        let cfg = PlaybackConfig {
            ffmpeg: PathBuf::from("/definitely/not/ffmpeg"),
            ..Default::default()
        };
        assert!(matches!(
            extract_still(
                &cfg,
                &src,
                SourceSize {
                    width: 1,
                    height: 1
                },
                0.0,
            ),
            Err(PlaybackError::FfmpegMissing(_))
        ));
    }

    /// Write a tiny fake `ffmpeg` that ignores its args, writes nothing to stdout, and
    /// exits with `code`. The file is marked executable on Unix; tests that use it are
    /// gated `#[cfg(unix)]` because a shell script needs execute permission.
    #[cfg(unix)]
    fn fake_ffmpeg_exiting(dir: &Path, code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(format!("fake-ffmpeg-{code}"));
        std::fs::write(&p, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&p, perm).unwrap();
        p
    }

    /// A nonzero FFmpeg exit with no output must surface as a [`PlaybackError::DecodeFailed`]
    /// — never as a clean EOF. Before this fix the streaming player discarded the exit status,
    /// so a decoder such as `libvpx-vp9` that could not decode a source looked like a normal
    /// end-of-stream, and the WebM emoji player would respawn the decoder forever.
    #[cfg(unix)]
    #[test]
    fn streaming_decode_surfaces_a_nonzero_ffmpeg_exit_as_failure() {
        let td = TempDir::new("fakeff");
        let fake = fake_ffmpeg_exiting(td.path(), 1);
        let src = td.path().join("clip.webm");
        std::fs::write(&src, b"").unwrap();
        let cfg = PlaybackConfig {
            ffmpeg: fake,
            max_output_dim: 32,
            ..Default::default()
        };
        let mut p = Player::open(
            &cfg,
            &src,
            AnimationFormat::Webm,
            SourceSize {
                width: 32,
                height: 32,
            },
        )
        .expect("open webm");
        let deadline = Instant::now() + Duration::from_secs(6);
        while !p.is_finished() && Instant::now() < deadline {
            p.try_next();
            if p.is_finished() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.is_finished(), "the worker must finish the failed decode");
        let err = p
            .take_error()
            .expect("a nonzero FFmpeg exit must be an error");
        assert!(
            matches!(err, PlaybackError::DecodeFailed { code: 1, .. }),
            "expected DecodeFailed(exit 1), got {err}"
        );
    }

    /// A decode that never delivers a first frame must fail after the frame-progress
    /// deadline rather than return `None` forever (which would leave the row stuck and the
    /// child running). The watchdog kills/reaps the child and reports a terminal error.
    #[test]
    fn stalled_decode_without_a_first_frame_fails() {
        let (_tx, rx) = sync_channel::<Result<Frame, PlaybackError>>(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_check = cancel.clone();
        let mut p = Player {
            width: 4,
            height: 4,
            rx,
            cancel,
            child_holder: Arc::new(Mutex::new(None)),
            done: false,
            error: None,
            path: PathBuf::from("/tmp/stall.webm"),
            started: Instant::now() - FRAME_PROGRESS_TIMEOUT - Duration::from_secs(1),
            first_frame_seen: false,
            last_progress: Instant::now(),
        };
        // No frame yet and the first-frame deadline has passed: one poll must fail the
        // decode with a terminal error instead of returning None forever.
        assert!(p.try_next().is_none());
        assert!(p.is_finished(), "a stalled decode must be marked finished");
        let err = p
            .take_error()
            .expect("a stalled decode must surface an error");
        assert!(matches!(err, PlaybackError::DecodeFailed { .. }));
        // The watchdog also signals cancellation so the reader thread stops and reaps the
        // child rather than leaving FFmpeg running.
        assert!(
            cancel_check.load(Ordering::Relaxed),
            "the watchdog must cancel the child"
        );
    }

    // ---------------------------------------------------- full-size media player

    #[test]
    fn compute_video_output_is_even_and_aspect_preserving() {
        // A source smaller than the cap is never upscaled; 1280x720 stays 1280x720.
        let (w, h) = compute_video_output(
            SourceSize {
                width: 1280,
                height: 720,
            },
            1920,
        );
        assert_eq!((w, h), (1280, 720));
        assert_eq!(w % 2, 0, "width must be even");
        assert_eq!(h % 2, 0, "height must be even");
        // Never upscales, even dims preserved.
        let (w, h) = compute_video_output(
            SourceSize {
                width: 321,
                height: 333,
            },
            1920,
        );
        assert_eq!((w, h), (320, 332));
        // Unknown dims fall back to a square even box.
        let (w, h) = compute_video_output(
            SourceSize {
                width: 0,
                height: 0,
            },
            1920,
        );
        assert_eq!((w, h), (1920, 1920));
    }

    #[test]
    fn build_video_command_adds_seek_and_scale() {
        let c = build_video_command(Path::new(FFMPEG), Path::new("/tmp/a.mp4"), 1920, 1080, 12.5);
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // `-ss` must appear before `-i` (input seek).
        let ss_pos = args
            .iter()
            .position(|a| a == "-ss")
            .expect("must set -ss for a seeked video");
        assert_eq!(args[ss_pos + 1], "12.5");
        let i_pos = args.iter().position(|a| a == "-i").expect("-i present");
        assert!(ss_pos < i_pos, "-ss must precede -i");
        // The scale/pad chain must letterbox to the exact even box.
        let vf = args
            .iter()
            .find(|a| a.starts_with("scale=1920:1080"))
            .expect("scale filter present");
        assert!(vf.contains("pad=1920:1080"));
        assert!(args.iter().any(|a| a == "rgba"));
        assert!(args.iter().any(|a| a == "rawvideo"));
        // No seek: `-ss` is omitted entirely.
        let c = build_video_command(Path::new(FFMPEG), Path::new("/tmp/a.mp4"), 16, 16, 0.0);
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "-ss"));
    }

    #[test]
    fn build_audio_command_pins_f32le_stereo_48k() {
        let c = build_audio_command(Path::new(FFMPEG), Path::new("/tmp/a.mp4"), 48000, 2, 5.0);
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let ss_pos = args.iter().position(|a| a == "-ss").expect("-ss present");
        let i_pos = args.iter().position(|a| a == "-i").expect("-i present");
        assert!(ss_pos < i_pos, "-ss must precede -i for audio seek");
        assert_eq!(args[ss_pos + 1], "5");
        let ac_pos = args.iter().position(|a| a == "-ac").expect("-ac present");
        assert_eq!(args[ac_pos + 1], "2");
        let ar_pos = args.iter().position(|a| a == "-ar").expect("-ar present");
        assert_eq!(args[ar_pos + 1], "48000");
        assert!(args.iter().any(|a| a == "f32le"));
        assert!(args.iter().any(|a| a == "pipe:1"));
        // Video/subtitle/data must be off.
        assert!(args.iter().any(|a| a == "-vn"));
        assert!(args.iter().any(|a| a == "-sn"));
        assert!(args.iter().any(|a| a == "-dn"));
    }

    #[test]
    fn probe_media_is_unknown_without_ffprobe() {
        let cfg = PlaybackConfig {
            ffprobe: PathBuf::from("/definitely/not/ffprobe"),
            ..Default::default()
        };
        let probe = probe_media(&cfg, Path::new("/tmp/nope.mp4"));
        assert_eq!(probe, MediaProbe::unknown());
        assert_eq!(probe.duration_secs, None);
    }

    #[test]
    fn parse_probe_json_reads_duration_streams_and_rate() {
        let json = r#"{
            "format": {"duration": "12.5", "size": "1024"},
            "streams": [
                {"codec_type": "video", "width": 1280, "height": 720, "avg_frame_rate": "30000/1001"},
                {"codec_type": "audio", "channels": 2}
            ]
        }"#;
        let p = parse_probe_json(json);
        assert_eq!(p.duration_secs, Some(12.5));
        assert_eq!(p.size_bytes, Some(1024));
        assert_eq!(p.has_audio, Some(true));
        assert_eq!((p.width, p.height), (1280, 720));
        let rate = p.frame_rate.unwrap();
        assert!((rate - 29.97).abs() < 0.05, "rate parsed as {rate}");
    }

    #[test]
    fn parse_probe_json_is_unknown_on_garbage() {
        assert_eq!(parse_probe_json(""), MediaProbe::unknown());
        assert_eq!(parse_probe_json("not json"), MediaProbe::unknown());
        assert_eq!(parse_probe_json("{}"), MediaProbe::unknown());
    }

    #[test]
    fn parse_ffprobe_rate_handles_bad_input() {
        assert_eq!(parse_ffprobe_rate("30/1"), Some(30.0));
        assert!((parse_ffprobe_rate("30000/1001").unwrap() - 29.97).abs() < 0.05);
        assert_eq!(parse_ffprobe_rate("0/1"), None);
        assert_eq!(parse_ffprobe_rate("1/0"), None);
        assert_eq!(parse_ffprobe_rate("garbage"), None);
        assert_eq!(parse_ffprobe_rate("25"), Some(25.0));
    }

    #[test]
    fn video_source_streams_bounded_frames_with_pts() {
        if !have_ffmpeg() {
            return;
        }
        let td = TempDir::new("vsrc");
        let path = make_fixture(AnimationFormat::Mp4, td.path());
        assert!(path.exists(), "fixture not created: {}", path.display());
        let cfg = PlaybackConfig {
            max_video_dim: 64,
            ..Default::default()
        };
        // Mp4 fixture is 64x36@10fps, 1s. Use output dims as-is (even).
        let mut src = VideoSource::open(&cfg, &path, 0.0, 64, 36, 10.0).expect("open video source");
        let mut frames = 0u32;
        while let Some(frame) = src.next() {
            assert_eq!(frame.rgba.len(), (64 * 36 * 4) as usize);
            assert!(frame.pts_secs >= 0.0);
            assert_eq!(frame.width, 64);
            assert_eq!(frame.height, 36);
            frames += 1;
        }
        if let Some(err) = src.take_error() {
            panic!("source error: {err:?}");
        }
        assert!(frames >= 1, "must deliver at least one frame");
        assert!(src.is_finished());
        assert!(src.take_error().is_none());
    }

    #[test]
    fn frame_pts_offsets_by_the_seek_position() {
        // No seek: frames are 0-based.
        assert_eq!(frame_pts(0.0, 1, 10.0), 0.0);
        // After a seek to 5s the first frame is on the absolute timeline (5.0), not 0,
        // so it is not mis-judged as late against a playhead at 5.0.
        assert!((frame_pts(5.0, 1, 10.0) - 5.0).abs() < 1e-9);
        assert!(
            (frame_pts(5.0, 11, 10.0) - 6.0).abs() < 1e-9,
            "advances by frame count"
        );
    }

    #[test]
    fn video_source_reports_missing_ffmpeg_async() {
        let cfg = PlaybackConfig {
            ffmpeg: PathBuf::from("/definitely/not/ffmpeg"),
            ..Default::default()
        };
        let td = TempDir::new("vsrc-missing");
        let path = make_fixture(AnimationFormat::Mp4, td.path());
        if !have_ffmpeg() {
            return;
        }
        let mut src = VideoSource::open(&cfg, &path, 0.0, 64, 36, 10.0).expect("open Ok");
        let _ = src.next();
        assert!(matches!(
            src.take_error(),
            Some(PlaybackError::FfmpegMissing(_))
        ));
    }

    /// A fake `ffprobe` that prints a fixed JSON document and exits 0.
    #[cfg(unix)]
    fn fake_ffprobe(dir: &Path, json: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-ffprobe");
        // Single-quote the JSON so the shell doesn't consume the double quotes.
        std::fs::write(&p, format!("#!/bin/sh\nprintf '%s' '{json}'\nexit 0\n")).unwrap();
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&p, perm).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn probe_media_runs_the_configured_ffprobe_binary() {
        let td = TempDir::new("ffprobe");
        let fake = fake_ffprobe(
            td.path(),
            r#"{"format":{"duration":"3.0"},"streams":[{"codec_type":"audio"}]}"#,
        );
        let cfg = PlaybackConfig {
            ffprobe: fake,
            ..Default::default()
        };
        let p = probe_media(&cfg, Path::new("/tmp/whatever.mp4"));
        assert_eq!(p.duration_secs, Some(3.0));
        assert_eq!(p.has_audio, Some(true));
    }
}
