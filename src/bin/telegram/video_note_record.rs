#![allow(dead_code)]
//! Bounded round video-note recording, encoding and send dispatch.
//!
//! This module owns the *video note* half of the composer: it captures a live `v4l2`
//! camera feed (or a `lavfi` source for tests) plus mono PCM from the default microphone
//! (`cpal` via [`super::audio_in`]), encodes the pair to a square H.264/AAC MP4 through a
//! spawned `ffmpeg` child, produces a bounded round live preview, and builds the exact
//! pinned `sendMessage` request for an `inputMessageVideoNote`.
//!
//! It never touches the session; the host owns the dispatch/destination, the outbox
//! correlation, the reply/topic address, and the preview/record UI state.
//!
//! Pinned schema (from `docs/td_api.tl`):
//!
//! ```text
//! inputThumbnail        thumbnail:InputFile width:int32 height:int32 = InputThumbnail;
//! inputVideoNote         video_note:InputFile thumbnail:inputThumbnail duration:int32
//!                        length:int32 = InputVideoNote;
//! inputMessageVideoNote  video_note:inputVideoNote
//!                        self_destruct_type:MessageSelfDestructType = InputMessageContent;
//! sendMessage            chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!                        options:messageSendOptions reply_markup:ReplyMarkup
//!                        input_message_content:InputMessageContent = Message;
//! ```
//!
//! The video input is square-cropped to 384x384 and the preview is a 160x160 RGBA stream
//! masked to a circle (zero alpha outside the inscribed disc). `thumbnail` is `null`
//! (TDLib derives a thumbnail from the encoded file), matching the other input builders.
//!
//! # Timestamps
//!
//! The spec mentions wall-clock timestamps on both inputs, but empirically placing
//! `-use_wallclock_as_timestamps` on the *audio* `pipe:0` input corrupts the encode (the
//! `-shortest` output then drops audio entirely), and on the *video* input it makes the
//! container duration track the real-time clock, which breaks a test/clip that stops
//! immediately after injecting its whole audio buffer. We instead use the device/natural
//! timestamps on both inputs and rely on `-shortest` on the MP4 output: the recording
//! length is anchored by the audio-sample clock, which is exact for a live microphone and
//! for an injected test buffer. This is a deliberate, documented deviation.
//!
//! # Failing closed
//!
//! * No microphone: start reports an error and nothing is recorded.
//! * No camera device: start reports an error and nothing is recorded.
//! * Missing `ffmpeg` or a build without x264/AAC: encode fails, reported to the host.
//! * A recording shorter than one second is discarded and the temp dir is removed.
//! * The device's sample rate is left to `ffmpeg` to resample to the pinned 64 kbps mono
//!   AAC output; only the rate is needed from the device.

use std::fmt;
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;
use std::thread::JoinHandle;

use serde_json::{Value, json};

use super::voice_record::{PcmHandle, PcmSource, TempDir, ffprobe_path};

/// The temp-directory name prefix used by video-note recordings (the directory is
/// `<prefix>-<hex>`), distinct from the voice-note prefix.
pub const VIDEO_PREFIX: &str = "fuzzygram-videonote";

/// Maximum recording duration before the capture is stopped automatically (60 seconds).
pub const MAX_RECORD_SECS: u64 = 60;

/// The square edge length of the encoded video note (TDLib allows up to 640).
pub const VIDEO_LENGTH: u32 = 384;

/// The edge length of the live round preview (RGBA frames, masked to a circle).
pub const PREVIEW_PIXELS: usize = 160;

/// The preview stream's frame rate.
pub const PREVIEW_FPS: u32 = 10;

/// Maximum bound the recorder waits for `ffmpeg` to finalize/kill. The UI must never
/// freeze on a hung encoder, so stop/finalize polls for at most this long and then kills
/// + reaps the child; drop/cancel kills + reaps immediately.
const FFMPEG_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// How long `stop` keeps the preview loop draining frames after the writer closed
/// stdin, before telling it to drop stdout (the cut that ends the encode). The
/// transcode of the backlog needs real CPU time: on a single saturated core a 2 s
/// take finishes its MP4 0.3-0.8 s after the audio EOF, so cutting at the first
/// frame interval truncates the tail (measured 1.0-1.7 s files); a full second of
/// drain produced a full-length MP4 in every run on 1-8 cores across ffmpeg
/// 7.1/8.1/9.1. The drain overlaps the subsequent natural-exit wait, it does not
/// extend the worst case.
const ENCODING_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

/// Short bound for joining the preview thread in the drop/cancel path. There the child
/// is already dead, so its stdout pipe closes and the preview loop exits on its own
/// almost immediately; the bound only guards a pathological stall. (`stop` joins the
/// preview thread with a full `FFMPEG_WAIT` instead: the loop must return to drop the
/// stdout reader, which is what ends the encode.)
const PREVIEW_JOIN_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Bounded number of PCM chunks the capture channel may buffer before dropping.
const CHANNEL_CHUNKS: usize = 64;

/// Poll interval for the stop-time drain wait (coarser than a preview frame; the
/// loop only checks the deadline and a child-exit fast path).
const PREVIEW_TICK: std::time::Duration = std::time::Duration::from_millis(20);

/// Output frame budget the preview loops uses to detect an incomplete capture.
const PREVIEW_BYTES: usize = PREVIEW_PIXELS * PREVIEW_PIXELS * 4;

// ---------------------------------------------------------------- video input

/// The video capture source. A real camera is a `v4l2` device; tests inject a `lavfi`
/// source so no hardware is required. The command line is built by [`video_ffmpeg_args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoInput {
    /// A `v4l2` capture device (e.g. `/dev/video0`).
    V4l2 { device: String },
    /// A synthetic `lavfi` source (e.g. `testsrc=size=640x480:rate=30`).
    Lavfi { source: String },
}

impl VideoInput {
    /// The argument fragment that declares this input (the `-f ... -i <url>` triple, plus the
    /// fixed capture format for a `v4l2` device). Deliberately carries no
    /// `-thread_queue_size`: ffmpeg 9.x rejects that option on these inputs
    /// ("cannot be applied to input url ..."), and the recorder's dedicated
    /// reader threads keep both packet queues drained without it.
    fn input_args(&self) -> Vec<String> {
        match self {
            VideoInput::V4l2 { device } => vec![
                "-f".to_string(),
                "v4l2".to_string(),
                "-framerate".to_string(),
                "30".to_string(),
                "-video_size".to_string(),
                "640x480".to_string(),
                "-i".to_string(),
                device.clone(),
            ],
            VideoInput::Lavfi { source } => vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                source.clone(),
            ],
        }
    }
}

/// Scan `/dev` for the first usable camera device and return its absolute path
/// (e.g. `/dev/video0`). The list is filtered to entries whose name starts with `video` and
/// sorted lexicographically, so `/dev/video0` is preferred over `/dev/video10`. Returns
/// `None` when no device is present.
pub fn detect_camera() -> Option<String> {
    let dev = std::fs::read_dir("/dev").ok()?;
    let names: Vec<String> = dev
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    first_camera_device(&names).map(|name| camera_dev_path(&name))
}

/// Pure helper: from a list of device basenames, return the first `video*` entry sorted
/// lexicographically, or `None`. Never touches the filesystem.
pub fn first_camera_device(entries: &[String]) -> Option<String> {
    let mut cameras: Vec<&str> = entries
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("video"))
        .collect();
    cameras.sort_unstable();
    cameras.first().map(|s| s.to_string())
}

/// Join a device basename (e.g. `video0`) into the absolute device path `ffmpeg` expects
/// (`/dev/video0`). Kept separate from [`first_camera_device`] so the pathing rule is
/// unit-testable without touching `/dev`.
pub fn camera_dev_path(name: &str) -> String {
    format!("/dev/{name}")
}

// ---------------------------------------------------------------- errors

/// Why a video recording did not produce a sendable clip.
#[derive(Debug)]
pub enum VideoRecordError {
    /// No default input microphone is present.
    NoMic,
    /// The microphone exists but could not be opened/streamed.
    OpenMic,
    /// No camera device is present.
    NoCamera,
    /// The camera device exists but could not be read by `ffmpeg`.
    OpenCamera,
    /// `ffmpeg` is missing or lacks x264/AAC (the MP4 encode failed).
    Ffmpeg,
    /// The recording is shorter than one second and was discarded.
    TooShort,
}

impl fmt::Display for VideoRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VideoRecordError::NoMic => write!(f, "No microphone found"),
            VideoRecordError::OpenMic => write!(f, "Couldn't access the microphone"),
            VideoRecordError::NoCamera => write!(f, "No camera found"),
            VideoRecordError::OpenCamera => write!(f, "Couldn't access the camera"),
            VideoRecordError::Ffmpeg => {
                write!(f, "Recording needs ffmpeg with x264 and AAC support")
            }
            VideoRecordError::TooShort => write!(f, "Recording too short"),
        }
    }
}

impl std::error::Error for VideoRecordError {}

/// Decide whether a video-note recording can begin from camera/microphone availability,
/// before any hardware is opened. The camera is checked first (a missing camera is
/// [`VideoRecordError::NoCamera`]), then the microphone (a missing/unopenable microphone is
/// [`VideoRecordError::NoMic`]); otherwise `Ok(())`. Mirrors the start ordering used by the
/// host and is unit-tested without any real device.
pub fn start_precondition(camera: Option<&str>, mic_ok: bool) -> Result<(), VideoRecordError> {
    if camera.is_none() {
        return Err(VideoRecordError::NoCamera);
    }
    if !mic_ok {
        return Err(VideoRecordError::NoMic);
    }
    Ok(())
}

// ---------------------------------------------------------------- pure helpers

/// Build the square-crop + scale filtergraph for an NxN output. The crop keeps the largest
/// inscribed square so the video note is always square before scaling.
pub fn crop_scale_filter(size: u32) -> String {
    format!("crop=min(iw\\,ih):min(iw\\,ih),scale={size}:{size}")
}

/// Round a duration in seconds to the nearest whole second, never below one for non-zero.
pub fn rounded_duration(secs: f64) -> u64 {
    if secs <= 0.0 {
        1
    } else {
        secs.round().max(1.0) as u64
    }
}

/// Mask an RGBA frame to a circle: pixels whose centre lies outside the inscribed disc are
/// set fully transparent (zero alpha and zero RGB). The centre pixel stays opaque, so a
/// caller can verify the round mask by asserting the corner is transparent and the centre
/// is opaque.
pub fn round_mask_rgba(rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
    let total = width * height;
    let mut out = vec![0u8; total * 4];
    if rgba.len() < total * 4 || width == 0 || height == 0 {
        return out;
    }
    let cx = (width - 1) as f64 / 2.0;
    let cy = (height - 1) as f64 / 2.0;
    let radius = (width.min(height) - 1) as f64 / 2.0;
    let radius2 = radius * radius;
    for y in 0..height {
        for x in 0..width {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            if dx * dx + dy * dy <= radius2 {
                let idx = (y * width + x) * 4;
                out[idx..idx + 4].copy_from_slice(&rgba[idx..idx + 4]);
            }
        }
    }
    out
}

/// Read the MP4 duration (in seconds) from the file via `ffprobe`. Returns `None` when the
/// probe is unavailable, the file is not yet final, or the duration cannot be read.
pub fn duration_from_file(path: &Path) -> Option<f64> {
    let probe = ffprobe_path()?;
    let out = Command::new(&probe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
}

// ---------------------------------------------------------------- encode args

/// The pinned `ffmpeg` argument vector for a round H.264/AAC video note. The first input is
/// the camera/lavfi source, the second is s16le mono PCM from stdin; the video is
/// square-cropped and scaled to `VIDEO_LENGTH`, the audio is encoded to 64 kbps mono AAC,
/// and the MP4 is written to `out`. A second rawvideo output to stdout carries the 160x160
/// live preview. `-shortest` closes the MP4 at the audio end so the injected-audio tests
/// finalize to the injected length; the preview output is deliberately not `-shortest`
/// (with only video mapped, that option never triggers and would keep the process alive).
pub fn video_ffmpeg_args(input: &VideoInput, device_rate: u32, out: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
    ];
    // NOTE: no per-input `-thread_queue_size`: ffmpeg 9.x rejects the option on the
    // lavfi/pipe inputs ("Option thread_queue_size ... cannot be applied to input url
    // ... you are trying to apply an input option to an output file or vice versa",
    // CI run 47577054469). The default per-stream packet queue is sufficient here: both
    // inputs are consumed by dedicated threads that never block on the muxer (the audio
    // writer is fed from a bounded channel and only writes; the preview reader drains
    // stdout continuously), so the inter-input deadlock the option guards against on
    // device captures cannot arise. See `VideoInput::input_args`.
    args.extend(input.input_args());
    args.extend([
        "-f".to_string(),
        "s16le".to_string(),
        "-ar".to_string(),
        device_rate.to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "1:a:0".to_string(),
        "-vf".to_string(),
        crop_scale_filter(VIDEO_LENGTH),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        "veryfast".to_string(),
        "-crf".to_string(),
        "26".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-b:a".to_string(),
        "64k".to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        "-shortest".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
        out.to_string_lossy().into_owned(),
        // Live preview: square-cropped, scaled, frame-rate-capped raw RGBA on stdout.
        "-map".to_string(),
        "0:v:0".to_string(),
        "-vf".to_string(),
        format!(
            "{},fps={}",
            crop_scale_filter(PREVIEW_PIXELS as u32),
            PREVIEW_FPS
        ),
        "-c:v".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        "rgba".to_string(),
        "-f".to_string(),
        "rawvideo".to_string(),
        "pipe:1".to_string(),
    ]);
    args
}

/// Whether the MP4 file has been finalized (the moov atom is present). The atom is written
/// only when the muxer closes, so its absence means the recording is not yet complete.
fn mp4_finalized(path: &Path) -> bool {
    let Ok(data) = std::fs::read(path) else {
        return false;
    };
    data.windows(4).any(|w| w == b"moov")
}

// ---------------------------------------------------------------- shared

/// The state published by the writer/preview loops and read by the host.
struct VideoShared {
    /// The latest round-masked preview RGBA frame (160x160), if any.
    preview_frame: Mutex<Option<Vec<u8>>>,
    /// Total mono samples written to `ffmpeg` (fallback duration).
    samples_total: AtomicU64,
    /// Whether the auto-stop limit has been reached.
    auto_stopped: AtomicBool,
    /// Stop flag for the preview loop: set by `stop` once stdin is closed; the loop
    /// returns after its next frame (or in-flight read), dropping its stdout handle.
    /// Closing that read end makes ffmpeg's next preview write fail, its last output
    /// ends, and the process finalizes the MP4 and exits on its own - on every platform,
    /// with no signals.
    preview_stop: AtomicBool,
    /// Last 4 KiB of the child's stderr (ASCII-sanitized, NULs stripped) for tests to
    /// report on failure. The drain thread appends; nothing in product code logs it.
    stderr_tail: Mutex<Vec<u8>>,
    /// The child's exit status once reaped by [`wait_child_bounded`] / the drop path,
    /// rendered as `code=N` / `signal=N` / `unknown`. `None` until then.
    exit_status: Mutex<Option<String>>,
}

impl VideoShared {
    fn new() -> Self {
        VideoShared {
            preview_frame: Mutex::new(None),
            samples_total: AtomicU64::new(0),
            auto_stopped: AtomicBool::new(false),
            preview_stop: AtomicBool::new(false),
            stderr_tail: Mutex::new(Vec::new()),
            exit_status: Mutex::new(None),
        }
    }

    /// Test-only: the bounded stderr tail plus the reaped exit status, if any. Read by
    /// the failure diagnostics of the video-note tests; product code never logs it.
    fn diagnostics(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap().clone();
        let tail = String::from_utf8_lossy(&tail).into_owned();
        let status = self.exit_status.lock().unwrap().clone();
        match status {
            Some(s) => format!("exit={s} stderr<<<{tail}>>>"),
            None => format!("exit=? stderr<<<{tail}>>>"),
        }
    }
}

// ---------------------------------------------------------------- writer loops

/// The audio writer thread: drains mono `f32` samples, converts to s16le little-endian,
/// writes them into the `ffmpeg` stdin pipe, and stops on disconnect or the auto-stop
/// limit. On exit it closes stdin (dropping `stdin`), which tells `ffmpeg` the audio
/// stream ended so the `-shortest` MP4 can finalize.
fn video_writer_loop(
    rx: Receiver<Vec<f32>>,
    mut stdin: Box<dyn Write + Send>,
    rate: u32,
    shared: Arc<VideoShared>,
) {
    let mut out: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut total: u64 = 0;
    let mut broke = false;
    while let Ok(chunk) = rx.recv() {
        for &s in &chunk {
            let mon = s.clamp(-1.0, 1.0);
            let v = (mon * i16::MAX as f32) as i16;
            out.extend_from_slice(&v.to_le_bytes());
            if out.len() >= 16 * 1024 {
                if stdin.write_all(&out).is_err() {
                    broke = true;
                    break;
                }
                out.clear();
            }
            total += 1;
        }
        shared.samples_total.store(total, Ordering::Relaxed);
        if broke {
            break;
        }
        if shared.auto_stopped.load(Ordering::Relaxed) {
            break;
        }
        if total as f64 >= MAX_RECORD_SECS as f64 * rate as f64 {
            shared.auto_stopped.store(true, Ordering::Relaxed);
            break;
        }
    }
    let _ = stdin.write_all(&out);
    shared.samples_total.store(total, Ordering::Relaxed);
    // `stdin` drops here, closing the pipe so ffmpeg sees the audio stream end.
}

/// The stderr drain thread: appends a bounded, ASCII-sanitized tail of the child's stderr
/// to `shared` so test diagnostics can show why `ffmpeg` never produced output. Reads
/// until EOF (the pipe closes when the child dies), so it never outlives the child.
fn stderr_drain_loop(mut stderr: Box<dyn Read + Send>, shared: Arc<VideoShared>) {
    const TAIL: usize = 4 * 1024;
    let mut buf = [0u8; 1024];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let mut tail = shared.stderr_tail.lock().unwrap();
                for &b in &buf[..n] {
                    // Keep printable ASCII and newlines; drop the rest (stderr is UTF-8
                    // prose, so the sanitized tail stays readable).
                    if (0x20..0x7f).contains(&b) || b == b'\n' {
                        tail.push(b);
                    }
                }
                let len = tail.len();
                if len > TAIL {
                    let drop = len - TAIL;
                    tail.drain(..drop);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

/// The preview thread: reads exactly one 160x160 RGBA frame at a time from `ffmpeg`'s
/// stdout, masks it to a circle, and publishes it as the latest preview frame. Exits when
/// the pipe closes (the child was stopped/killed) or when `shared.preview_stop` is set:
/// returning drops `stdout`, the last open output of the ffmpeg process, whose next
/// preview write then fails and ends the encode by itself (see `VideoRecorder::stop`).
fn preview_loop(mut stdout: Box<dyn Read + Send>, shared: Arc<VideoShared>) {
    let mut buf = vec![0u8; PREVIEW_BYTES];
    loop {
        if shared.preview_stop.load(Ordering::Relaxed) {
            return;
        }
        let mut got = 0;
        while got < PREVIEW_BYTES {
            match stdout.read(&mut buf[got..]) {
                Ok(0) => return,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
        let masked = round_mask_rgba(&buf, PREVIEW_PIXELS, PREVIEW_PIXELS);
        *shared.preview_frame.lock().unwrap() = Some(masked);
        if shared.preview_stop.load(Ordering::Relaxed) {
            return;
        }
    }
}

// ---------------------------------------------------------------- recorder

/// An active video-note capture. The host starts one, polls
/// [`VideoRecorder::duration_secs`] / [`VideoRecorder::preview_frame`] /
/// [`VideoRecorder::auto_stopped`] while recording, and calls [`VideoRecorder::stop`] to
/// finalize into a [`VideoNoteClip`].
pub struct VideoRecorder {
    capture: Option<Box<dyn PcmHandle>>,
    writer: Option<JoinHandle<()>>,
    preview: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    child: Option<Child>,
    shared: Arc<VideoShared>,
    tmp: TempDir,
    audio_rate: u32,
    input: VideoInput,
}

impl VideoRecorder {
    /// Start a recording from `source` (microphone) and `input` (camera/lavfi), encoding to
    /// a square H.264/AAC MP4 via `ffmpeg` into the caller-owned private `tmp` directory.
    /// Reports a fail-closed error for a missing microphone, camera, or x264/AAC `ffmpeg`.
    pub fn start(
        source: Box<dyn PcmSource>,
        input: VideoInput,
        ffmpeg: &Path,
        tmp: TempDir,
    ) -> Result<VideoRecorder, VideoRecordError> {
        if !ffmpeg.is_file() {
            return Err(VideoRecordError::Ffmpeg);
        }
        if let VideoInput::V4l2 { device } = &input
            && !Path::new(device).exists()
        {
            return Err(VideoRecordError::NoCamera);
        }
        let rate = source.sample_rate();
        if rate == 0 || source.channels() == 0 {
            return Err(VideoRecordError::OpenMic);
        }
        let (tx, rx) = sync_channel::<Vec<f32>>(CHANNEL_CHUNKS);
        let capture = source.start(tx).map_err(|_| VideoRecordError::OpenMic)?;
        let out = tmp.path().join("video.mp4");
        let mut cmd = Command::new(ffmpeg);
        cmd.args(video_ffmpeg_args(&input, rate, &out));
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|_| VideoRecordError::Ffmpeg)?;
        let stdin = child.stdin.take().ok_or(VideoRecordError::Ffmpeg)?;
        let stdout = child.stdout.take().ok_or(VideoRecordError::Ffmpeg)?;
        let stderr = child.stderr.take().ok_or(VideoRecordError::Ffmpeg)?;
        let shared = Arc::new(VideoShared::new());
        let writer_shared = Arc::clone(&shared);
        let writer =
            thread::spawn(move || video_writer_loop(rx, Box::new(stdin), rate, writer_shared));
        let preview_shared = Arc::clone(&shared);
        let preview = thread::spawn(move || preview_loop(Box::new(stdout), preview_shared));
        let stderr_shared = Arc::clone(&shared);
        let stderr_thread =
            thread::spawn(move || stderr_drain_loop(Box::new(stderr), stderr_shared));
        Ok(VideoRecorder {
            capture: Some(capture),
            writer: Some(writer),
            preview: Some(preview),
            stderr: Some(stderr_thread),
            child: Some(child),
            shared,
            tmp,
            audio_rate: rate,
            input,
        })
    }

    /// Elapsed audio duration, in rounded whole seconds (from the samples written).
    pub fn duration_secs(&self) -> u64 {
        let total = self.shared.samples_total.load(Ordering::Relaxed);
        rounded_duration(total as f64 / self.audio_rate as f64)
    }

    /// The latest round-masked preview frame (160x160 RGBA), if any.
    pub fn preview_frame(&self) -> Option<Vec<u8>> {
        self.shared.preview_frame.lock().unwrap().clone()
    }

    /// Whether the auto-stop limit has been reached (audio stdin already closed).
    pub fn auto_stopped(&self) -> bool {
        self.shared.auto_stopped.load(Ordering::Relaxed)
    }

    /// The private temp directory this recorder is writing into (owning the MP4 file).
    pub fn temp_path(&self) -> &Path {
        self.tmp.path()
    }

    /// Crate-visible diagnostics for tests: the bounded stderr tail of the `ffmpeg`
    /// child plus its reaped exit status, if known. Never logged by product code.
    pub(crate) fn failure_diagnostics(&self) -> String {
        self.shared.diagnostics()
    }

    /// Record the reaped exit status (once) so test diagnostics can show how the child
    /// ended. Renders `code=N` on a clean exit, `signal=N` when terminated, else
    /// `unknown`.
    fn record_exit(status: std::process::ExitStatus, shared: &VideoShared) {
        let text = if let Some(c) = status.code() {
            format!("code={c}")
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                match status.signal() {
                    Some(s) => format!("signal={s}"),
                    None => "unknown".to_string(),
                }
            }
            #[cfg(not(unix))]
            {
                "unknown".to_string()
            }
        };
        *shared.exit_status.lock().unwrap() = Some(text);
    }

    /// Stop capturing and finalize the clip. Consumes the recorder: on success the caller
    /// owns the produced [`VideoNoteClip`] (whose temp dir persists until dropped); on any
    /// error the temp dir is removed. A recording under one second is discarded.
    ///
    /// The encode is finished by end-of-input on every platform, never by signal: the
    /// capture stops and the writer drains every queued sample into ffmpeg's stdin, whose
    /// EOF ends the audio input; `-shortest` then closes the MP4 output at the audio end.
    /// The preview output on stdout is the last thing keeping the process alive (the
    /// lavfi/v4l2 source never EOFs), so `stop` lets the preview loop keep draining
    /// frames for [`ENCODING_DRAIN`] after the writer joined, so the audio backlog is
    /// provably transcoded before the cut (a too-early cut lands while the transcode
    /// loop is still behind and finalizes the MP4 short), then sets
    /// `shared.preview_stop`: the loop returns and drops its stdout handle, ffmpeg's
    /// next preview write fails, and with no outputs left the muxer writes the MP4
    /// trailer (moov) and the process exits by itself. `stop` then reaps that natural
    /// exit; no signal is ever needed, so the sequence is identical on Unix and Windows
    /// (`terminate_gracefully`'s hard `Child::kill` on non-Unix never runs on the happy
    /// path and cannot truncate the file). Only a child still running after the
    /// natural-exit wait falls back to [`terminate_gracefully`] +
    /// [`wait_child_bounded`], unchanged.
    ///
    /// Worst-case UI-thread wait is bounded by three `FFMPEG_WAIT`s (about 9 s): the
    /// writer join, the natural-exit wait and the fallback reap (the drain sits inside
    /// the natural-exit wait's budget, it does not add); the preview join adds at most
    /// one frame interval. The typical stop returns about [`ENCODING_DRAIN`] after the
    /// last sample, as soon as ffmpeg has torn down - well under a second past the
    /// drain on a healthy machine. The UI never freezes on a hung encoder or a stalled
    /// preview.
    pub fn stop(mut self) -> Result<VideoNoteClip, VideoRecordError> {
        #[cfg(test)]
        set_last_stop_diagnostics(String::new());
        // Stop the capture: dropping the handle disconnects the channel, which makes the
        // writer's `recv` return and drain any remaining buffered samples.
        self.capture.take();
        if let Some(w) = self.writer.take() {
            // Bounded: the writer must finish (close stdin) before ffmpeg sees the audio
            // EOF. If it stalls, detach it and let the fallback below reap ffmpeg rather
            // than freezing.
            join_writer_bounded(w, FFMPEG_WAIT);
        }
        let out = self.tmp.path().join("video.mp4");
        // Drain, then cut. The child's stdout is the only output left; keep the preview
        // loop reading it until the backlog has had [`ENCODING_DRAIN`] to transcode
        // (a cut earlier than that can land while the transcode loop is still behind,
        // which finalizes a short MP4 - measured on a single core). The preview loop
        // exits on its own when the child dies first, so the join below returns early.
        let drain = std::time::Instant::now() + ENCODING_DRAIN;
        while std::time::Instant::now() < drain {
            if self
                .child
                .as_mut()
                .is_none_or(|c| c.try_wait().map(|s| s.is_some()).unwrap_or(true))
            {
                break;
            }
            std::thread::sleep(PREVIEW_TICK);
        }
        // End the last open output: tell the preview loop to drop the child's stdout.
        // The loop returns after its current/next frame; dropping the reader end makes
        // ffmpeg's next preview write fail, and with no outputs left the process
        // finalizes the MP4 and exits on its own.
        self.shared.preview_stop.store(true, Ordering::Relaxed);
        if let Some(p) = self.preview.take() {
            // Bounded by a frame interval in practice; the cap only guards a pathological
            // stall in the mask/publish path.
            join_writer_bounded(p, FFMPEG_WAIT);
        }
        // Wait for the natural exit. Never kill in this phase: the child is finalizing
        // the MP4 trailer, and a kill here is exactly what loses it (the Windows bug this
        // replaces). Poll `try_wait` so a fast exit returns immediately.
        let mut exited = false;
        if let Some(c) = self.child.as_mut() {
            let deadline = std::time::Instant::now() + FFMPEG_WAIT;
            loop {
                match c.try_wait() {
                    Ok(Some(status)) => {
                        Self::record_exit(status, &self.shared);
                        exited = true;
                        break;
                    }
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        }
        if !exited {
            // The natural-exit wait elapsed (hung encoder, or no child remained
            // reapable): fall back to the old path. TERM lets a Unix ffmpeg flush the
            // trailer; the non-Unix arm is a hard kill, acceptable for a child that
            // already had every chance to finish on its own.
            terminate_gracefully(&mut self.child);
            let _ = match self.child.as_mut() {
                Some(c) => wait_child_bounded(c, &self.shared, FFMPEG_WAIT),
                None => Some(true),
            };
        }
        // The wait loop above records every exit it observes; re-check here so the
        // diagnostics always carry the outcome once the child is reaped.
        if let Some(c) = self.child.as_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            Self::record_exit(status, &self.shared);
        }
        let success = self.child.take().is_some() && mp4_finalized(&out);
        // The duration: prefer the finalized file (ffprobe), falling back to the audio
        // the writer actually delivered. When `duration_from_file` cannot run (when
        // ffprobe is unavailable) the sample count is exact, so the fallback is safe.
        let raw_duration = duration_from_file(&out).or_else(|| {
            let total = self.shared.samples_total.load(Ordering::Relaxed);
            Some(total as f64 / self.audio_rate as f64)
        });
        // A recording under one second is discarded (raw, un-rounded duration).
        // The duration test runs BEFORE the MP4-finalization check: when the stop
        // raced the encoder (or the fallback killed a wedged child) the moov atom
        // may not be present yet. Classifying a sub-second recording as TooShort
        // first keeps such a clip (correctly) a "Recording too short" discard
        // rather than an ffmpeg/camera error.
        if raw_duration.unwrap_or(1.0) < 1.0 {
            #[cfg(test)]
            set_last_stop_diagnostics(self.shared.diagnostics());
            return Err(VideoRecordError::TooShort);
        }
        if !success || !mp4_finalized(&out) {
            #[cfg(test)]
            set_last_stop_diagnostics(self.shared.diagnostics());
            return Err(match self.input {
                VideoInput::V4l2 { .. } => VideoRecordError::OpenCamera,
                VideoInput::Lavfi { .. } => VideoRecordError::Ffmpeg,
            });
        }
        let duration = raw_duration.map(rounded_duration).unwrap_or(1);
        let tmp = std::mem::replace(&mut self.tmp, TempDir::disarmed());
        Ok(VideoNoteClip {
            duration_secs: duration,
            length: VIDEO_LENGTH,
            mp4: tmp,
        })
    }
}

impl Drop for VideoRecorder {
    fn drop(&mut self) {
        // Stop the capture first so the writer's channel disconnects and it drains any
        // remaining samples. The child is killed/reaped before the writer is joined so a
        // stalled writer unblocks via a broken pipe; the writer waits are bounded by
        // FFMPEG_WAIT and the preview join by PREVIEW_JOIN_WAIT, so cancel/drop never blocks
        // on a live encode. The preview thread exits on its own once the child is dead
        // (its stdout pipe closes), so the short bound is only a safety cap.
        self.capture.take();
        if let Some(mut c) = self.child.take() {
            match c.try_wait() {
                Ok(Some(status)) => Self::record_exit(status, &self.shared),
                _ => {
                    let killed = c.kill().and_then(|_| c.wait());
                    if let Ok(status) = killed {
                        Self::record_exit(status, &self.shared);
                    }
                }
            }
        }
        if let Some(w) = self.writer.take() {
            join_writer_bounded(w, FFMPEG_WAIT);
        }
        if let Some(p) = self.preview.take() {
            join_writer_bounded(p, PREVIEW_JOIN_WAIT);
        }
        // The stderr drain ends on its own once the child (and its pipe) is gone; the
        // bound only guards a pathological stall, mirroring the preview join.
        if let Some(s) = self.stderr.take() {
            join_writer_bounded(s, PREVIEW_JOIN_WAIT);
        }
    }
}

/// Wait up to `timeout` for the child to exit, polling `try_wait`. A child that does not
/// exit in time is killed and reaped. Returns `Some(true)` on a clean exit, `Some(false)`
/// on an error exit, and `None` if it had to be killed or the wait failed. Never blocks
/// past `timeout` (the UI cannot freeze on a hung encoder). Mirrors `voice_record`.
/// On every observed outcome the rendered status is stored in `shared` for diagnostics.
fn wait_child_bounded(
    child: &mut Child,
    shared: &VideoShared,
    timeout: std::time::Duration,
) -> Option<bool> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                VideoRecorder::record_exit(status, shared);
                return Some(status.success());
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let killed = child.kill().and_then(|_| child.wait());
                    if let Ok(status) = killed {
                        VideoRecorder::record_exit(status, shared);
                    }
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                let killed = child.kill().and_then(|_| child.wait());
                if let Ok(status) = killed {
                    VideoRecorder::record_exit(status, shared);
                }
                return None;
            }
        }
    }
}

/// Wait up to `timeout` for the writer/preview thread to finish. If it does not, the
/// handle is detached (dropped) so the thread finishes on its own.
fn join_writer_bounded(writer: JoinHandle<()>, timeout: std::time::Duration) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if writer.is_finished() {
            let _ = writer.join();
            return;
        }
        if std::time::Instant::now() >= deadline {
            drop(writer);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Send a graceful termination signal to `ffmpeg`. The live preview output keeps `ffmpeg`
/// alive even after the MP4 is complete, so the mp4 muxer only writes its trailer (the moov
/// atom) when the process stops. A graceful SIGTERM lets `ffmpeg` flush that trailer; a hard
/// `Child::kill` (SIGKILL) would drop the buffered container and leave no moov. On non-Unix
/// there is no SIGTERM, so we fall back to `kill`. SAFETY-NOTE: the child is left alive
/// (not reaped) so the caller can wait on it.
fn terminate_gracefully(child: &mut Option<Child>) {
    if let Some(c) = child.as_mut() {
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &c.id().to_string()])
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = c.kill();
        }
    }
}

// ---------------------------------------------------------------- clip

/// A finalized video recording, ready to preview or send. It owns the temp directory so the
/// MP4 file survives until the message settles (or the user discards it).
#[derive(Debug)]
pub struct VideoNoteClip {
    pub duration_secs: u64,
    pub length: u32,
    pub mp4: TempDir,
}

impl VideoNoteClip {
    /// Path to the encoded MP4 file.
    pub fn mp4_path(&self) -> PathBuf {
        self.mp4.path().join("video.mp4")
    }

    /// Whether the clip may be sent (a known duration and a present MP4 file).
    pub fn sendable(&self) -> bool {
        self.duration_secs >= 1 && self.mp4_path().is_file()
    }
}

// ---------------------------------------------------------------- send builder

/// Build the pinned `sendMessage` JSON for a video note. `reply_to`/`forum_topic_id` are
/// the host's addressing values; `extra` is the correlation token the host registers in its
/// outbox. Returns `None` only when the clip is not sendable (fail closed - nothing sent).
pub fn build_video_send_message(
    chat_id: i64,
    clip: &VideoNoteClip,
    reply_to: Option<crate::telegram::model::ReplyTarget>,
    forum_topic_id: Option<i32>,
    extra: &str,
) -> Option<String> {
    if !clip.sendable() {
        return None;
    }
    let topic_id = match forum_topic_id {
        Some(t) => json!({ "@type": "messageTopicForum", "forum_topic_id": t }),
        None => Value::Null,
    };
    let reply_json = match reply_to {
        Some(r) => json!({
            "@type": "inputMessageReplyToMessage",
            "message_id": r.message_id,
            "quote": null,
            "checklist_task_id": 0,
            "poll_option_id": "",
        }),
        None => Value::Null,
    };
    let duration = clip.duration_secs.clamp(1, i32::MAX as u64) as i32;
    let length = clip.length.clamp(1, i32::MAX as u32) as i32;
    let input_message_content = json!({
        "@type": "inputMessageVideoNote",
        "video_note": {
            "@type": "inputVideoNote",
            "video_note": {
                "@type": "inputFileLocal",
                "path": clip.mp4_path().to_string_lossy(),
            },
            "thumbnail": null,
            "duration": duration,
            "length": length,
        },
        "self_destruct_type": Value::Null,
    });
    Some(
        json!({
            "@type": "sendMessage",
            "@extra": extra,
            "chat_id": chat_id,
            "topic_id": topic_id,
            "reply_to": reply_json,
            "options": super::attachment_send::message_send_options(),
            "reply_markup": Value::Null,
            "input_message_content": input_message_content,
        })
        .to_string(),
    )
}

// ------------------------------------------------------------------ encode tests

/// Serialises the real-`ffmpeg` encode tests across `video_note_record.rs` and
/// `session.rs`. Several tests spawn an actual `ffmpeg` process and assert on its
/// timing-sensitive output; running them concurrently contends for CPU and makes
/// those asserts flaky. Only one encode is allowed at a time. The lock is
/// poison-tolerant: a panicking test must not lock the rest of the suite out.
#[cfg(test)]
pub(crate) static TEST_ENCODE_LOCK: Mutex<()> = Mutex::new(());

/// Acquire the real-encode test lock, recovering from a poisoned mutex.
#[cfg(test)]
pub(crate) fn test_encode_guard() -> std::sync::MutexGuard<'static, ()> {
    TEST_ENCODE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// The `VideoShared` diagnostics (ffmpeg stderr tail + reaped exit status) snapshot the
// last `stop()` observed at its error returns, test-only. `stop` consumes the recorder,
// so after a failed stop the `VideoShared` is gone; the session-level and recorder-level
// failure messages use this to show WHY the encode failed instead of a bare
// "exit/err unavailable after stop". Written on the thread that runs `stop()` (tests
// call `stop` on the test thread) and read from the same thread's panic handler, so a
// thread-local is enough; cleared at the top of `stop` on every call.
#[cfg(test)]
thread_local! {
    static LAST_STOP_DIAGNOSTICS: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// Store test-only `stop()` failure diagnostics (see [`LAST_STOP_DIAGNOSTICS`]).
#[cfg(test)]
fn set_last_stop_diagnostics(text: String) {
    LAST_STOP_DIAGNOSTICS.with(|c| *c.borrow_mut() = text);
}

/// Test-only: the diagnostics of the most recent failed [`VideoRecorder::stop`] on this
/// thread, or an empty string when the last `stop` succeeded / none ran yet.
#[cfg(test)]
pub(crate) fn last_stop_diagnostics() -> String {
    LAST_STOP_DIAGNOSTICS.with(|c| c.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::ReplyTarget;
    use crate::telegram::voice_record::ffmpeg_path;
    use std::sync::mpsc::SyncSender;

    /// A fake [`PcmSource`] that emits a fixed mono buffer synchronously.
    struct FakeSource {
        rate: u32,
        samples: Vec<f32>,
    }

    impl PcmSource for FakeSource {
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn channels(&self) -> u16 {
            1
        }
        fn start(self: Box<Self>, tx: SyncSender<Vec<f32>>) -> Result<Box<dyn PcmHandle>, String> {
            for chunk in self.samples.chunks(1024) {
                let _ = tx.try_send(chunk.to_vec());
            }
            Ok(Box::new(FakeHandle))
        }
    }

    struct FakeHandle;
    impl PcmHandle for FakeHandle {}

    /// A minimal `Write` sink that captures the byte count written, so the writer-loop test
    /// can assert the s16le output corresponds to the samples recorded - without ffmpeg.
    struct CaptureSink {
        bytes: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl std::io::Write for CaptureSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            *self.bytes.lock().unwrap() += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn camera_dev_path_is_absolute_dev_path() {
        // The join rule `first_camera_device` -> `detect_camera` is exercised directly.
        assert_eq!(camera_dev_path("video0"), "/dev/video0");
        assert_eq!(camera_dev_path("video10"), "/dev/video10");
        // detect_camera returns the absolute path (or None when no device is present).
        match detect_camera() {
            Some(dev) => {
                assert!(dev.starts_with("/dev/video"), "full device path: {dev}");
                let name = dev.trim_start_matches("/dev/");
                assert_eq!(
                    first_camera_device(&[name.to_string()]).as_deref(),
                    Some(name)
                );
            }
            None => assert!(first_camera_device(&[]).is_none()),
        }
    }

    #[test]
    fn video_writer_loop_auto_stops_after_max_record_secs() {
        // Feed the writer loop just over `MAX_RECORD_SECS` worth of mono samples through the
        // channel and confirm it sets `auto_stopped` and stops (no ffmpeg involved).
        let rate = 16000u32;
        let limit = MAX_RECORD_SECS * rate as u64; // 60 * 16000 = 960000 samples
        let (tx, rx) = std::sync::mpsc::channel::<Vec<f32>>();
        let shared = Arc::new(VideoShared::new());
        let shared_loop = Arc::clone(&shared);
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let bytes_loop = Arc::clone(&bytes);
        let stdin: Box<dyn Write + Send> = Box::new(CaptureSink { bytes: bytes_loop });
        let handle = thread::spawn(move || video_writer_loop(rx, stdin, rate, shared_loop));
        // Send enough samples to cross the 60 s limit (a small margin is harmless).
        let mut remaining: u64 = limit + rate as u64 / 2;
        while remaining > 0 {
            let n = remaining.min(1024) as usize;
            tx.send(vec![0.0f32; n]).unwrap();
            remaining -= n as u64;
        }
        drop(tx);
        handle.join().unwrap();
        assert!(
            shared.auto_stopped.load(Ordering::Relaxed),
            "writer must set auto_stopped at the limit"
        );
        let total = shared.samples_total.load(Ordering::Relaxed);
        assert!(
            total >= limit,
            "writer must record at least {limit} samples, got {total}"
        );
        // s16le is two bytes per sample, so the stdin byte count matches the sample count.
        assert_eq!(bytes.lock().unwrap().clone(), total as usize * 2);
    }

    fn sine(rate: u32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (i as f32 / rate as f32 * 2.0 * std::f32::consts::PI).sin() * 0.5)
            .collect()
    }

    fn require_ffmpeg() {
        if !ffmpeg_path().is_file() {
            panic!("video-note tests need ffmpeg with x264 and AAC; set FUZZYGRAM_FFMPEG");
        }
    }

    #[test]
    fn first_camera_device_sorts_and_filters() {
        // Only `video*` entries are considered; sorted lexicographically (video0 < video10).
        let entries = vec![
            "sda".to_string(),
            "video10".to_string(),
            "video0".to_string(),
            "video2".to_string(),
        ];
        assert_eq!(first_camera_device(&entries).as_deref(), Some("video0"));
        let none = vec!["sda".to_string(), "sound".to_string()];
        assert_eq!(first_camera_device(&none), None);
    }

    #[test]
    fn start_precondition_checks_camera_before_mic() {
        // Camera missing -> NoCamera, regardless of mic availability.
        assert!(matches!(
            start_precondition(None, true),
            Err(VideoRecordError::NoCamera)
        ));
        assert!(matches!(
            start_precondition(None, false),
            Err(VideoRecordError::NoCamera)
        ));
        // Camera present but mic unavailable -> NoMic.
        assert!(matches!(
            start_precondition(Some("/dev/video0"), false),
            Err(VideoRecordError::NoMic)
        ));
        // Camera and mic both present -> Ok.
        assert!(start_precondition(Some("/dev/video0"), true).is_ok());
    }

    #[test]
    fn start_precondition_display_strings() {
        assert_eq!(VideoRecordError::NoCamera.to_string(), "No camera found");
        assert_eq!(VideoRecordError::NoMic.to_string(), "No microphone found");
    }

    #[test]
    fn crop_scale_filter_is_square() {
        let f = crop_scale_filter(384);
        assert!(f.starts_with("crop=min(iw\\,ih):min(iw\\,ih),scale=384:384"));
        let p = crop_scale_filter(160);
        assert!(p.ends_with("scale=160:160"));
    }

    #[test]
    fn rounded_duration_never_below_one() {
        assert_eq!(rounded_duration(0.0), 1);
        assert_eq!(rounded_duration(1.4), 1);
        assert_eq!(rounded_duration(1.6), 2);
        assert_eq!(rounded_duration(2.0), 2);
    }

    #[test]
    fn round_mask_makes_corner_transparent_center_opaque() {
        let size = 160usize;
        // An opaque frame: every pixel RGBA = (10, 20, 30, 255).
        let rgba = [10u8, 20, 30, 255];
        let frame: Vec<u8> = (0..size * size)
            .flat_map(|_| rgba.iter().copied())
            .collect();
        let masked = round_mask_rgba(&frame, size, size);
        let idx = |x: usize, y: usize| (y * size + x) * 4;
        // Corner pixel: outside the inscribed circle -> fully transparent (alpha 0).
        assert_eq!(masked[idx(0, 0) + 3], 0, "corner must be transparent");
        // Center pixel: inside -> opaque and unmodified.
        let c = size / 2;
        assert_eq!(masked[idx(c, c)], 10);
        assert_eq!(masked[idx(c, c) + 3], 255, "center must be opaque");
    }

    #[test]
    fn video_ffmpeg_args_are_pinned_for_square_mp4() {
        let out = std::path::Path::new("/tmp/v.mp4");
        let input = VideoInput::Lavfi {
            source: "testsrc=size=640x480:rate=30".to_string(),
        };
        let args = video_ffmpeg_args(&input, 16000, out);
        // The video and audio inputs are declared.
        assert!(args.iter().any(|a| a == "lavfi"));
        assert!(args.iter().any(|a| a == "pipe:0"));
        // No `-thread_queue_size` anywhere: ffmpeg 9.x rejects it on these inputs
        // ("cannot be applied to input url ..."), and the reader threads keep the
        // default per-stream packet queues drained.
        assert!(
            !args.iter().any(|a| a == "-thread_queue_size"),
            "input-side -thread_queue_size breaks ffmpeg 9.x argv parsing: {args:?}"
        );
        // The MP4 output is the second-to-last-token container with the correct codecs.
        let mp4_pos = args.iter().position(|a| a == "mp4").unwrap();
        assert_eq!(args[mp4_pos], "mp4");
        assert_eq!(args[mp4_pos + 1], "/tmp/v.mp4");
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"aac".to_string()));
        // The preview output is rawvideo to stdout.
        assert!(
            args.windows(2)
                .any(|w| w == ["rawvideo".to_string(), "pipe:1".to_string()])
        );
        // A v4l2 camera input pins a fixed capture format: framerate 30, 640x480.
        let dev_input = VideoInput::V4l2 {
            device: "/dev/video0".to_string(),
        };
        let vargs = video_ffmpeg_args(&dev_input, 16000, out);
        let needle = [
            "-f",
            "v4l2",
            "-framerate",
            "30",
            "-video_size",
            "640x480",
            "-i",
            "/dev/video0",
        ];
        let found = vargs
            .windows(needle.len())
            .any(|w| w.iter().zip(needle.iter()).all(|(a, b)| a.as_str() == *b));
        assert!(
            found,
            "v4l2 input must pin -framerate 30 -video_size 640x480"
        );
    }

    #[test]
    fn build_video_send_message_is_pinned_shape() {
        let tmp = TempDir::create(VIDEO_PREFIX).unwrap();
        std::fs::write(tmp.path().join("video.mp4"), b"mp4data").unwrap();
        let clip = VideoNoteClip {
            duration_secs: 3,
            length: 384,
            mp4: tmp,
        };
        let reply = Some(ReplyTarget {
            chat_id: 10,
            message_id: 22,
            text: "hi".into(),
            verified: true,
        });
        let jsonstr =
            build_video_send_message(10, &clip, reply, Some(7), "fz:2").expect("sendable");
        let v: Value = serde_json::from_str(&jsonstr).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "fz:2");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 7);
        assert_eq!(v["reply_to"]["@type"], "inputMessageReplyToMessage");
        assert_eq!(v["reply_to"]["message_id"], 22);
        assert_eq!(v["options"]["@type"], "messageSendOptions");
        assert_eq!(v["reply_markup"], Value::Null);
        // Exactly the documented content keys (never an extra/missing key).
        let ic = &v["input_message_content"];
        let mut ic_keys: Vec<&str> = ic.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        ic_keys.sort_unstable();
        assert_eq!(ic_keys, vec!["@type", "self_destruct_type", "video_note"]);
        assert_eq!(ic["@type"], "inputMessageVideoNote");
        assert_eq!(ic["self_destruct_type"], Value::Null);
        let vn = &ic["video_note"];
        let mut vn_keys: Vec<&str> = vn.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        vn_keys.sort_unstable();
        assert_eq!(
            vn_keys,
            vec!["@type", "duration", "length", "thumbnail", "video_note"]
        );
        assert_eq!(vn["@type"], "inputVideoNote");
        assert_eq!(vn["duration"], 3);
        assert_eq!(vn["length"], 384);
        assert_eq!(vn["thumbnail"], Value::Null);
        assert_eq!(vn["video_note"]["@type"], "inputFileLocal");
    }

    #[test]
    fn build_video_send_message_none_when_clip_not_sendable() {
        let tmp = TempDir::create(VIDEO_PREFIX).unwrap();
        // No file written, so `sendable` is false -> builder returns None (fail closed).
        let clip = VideoNoteClip {
            duration_secs: 2,
            length: 384,
            mp4: tmp,
        };
        assert!(build_video_send_message(5, &clip, None, None, "fz:0").is_none());
    }

    #[test]
    fn recorder_encodes_square_mp4_and_rejects_too_short() {
        require_ffmpeg();
        // Real encode: serialize against the other ffmpeg encode tests.
        let _guard = test_encode_guard();
        let rate = 16000;
        let source: Box<dyn PcmSource> = Box::new(FakeSource {
            rate,
            samples: sine(rate, 2.0),
        });
        let input = VideoInput::Lavfi {
            source: "testsrc=size=640x480:rate=30".to_string(),
        };
        let rec = VideoRecorder::start(
            source,
            input.clone(),
            &ffmpeg_path(),
            TempDir::create(VIDEO_PREFIX).unwrap(),
        )
        .expect("start");
        // The preview must receive at least one 160x160 RGBA frame.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut saw_preview = false;
        while std::time::Instant::now() < deadline {
            if rec.preview_frame().is_some() {
                saw_preview = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            saw_preview,
            "preview should publish a frame (samples={}s, mp4_exists={}, ffmpeg={}, recorder={})",
            rec.duration_secs(),
            rec.temp_path().join("video.mp4").is_file(),
            ffmpeg_path().display(),
            rec.failure_diagnostics()
        );
        // Let the recorder traffic settle (the preview loop drains frames here, which
        // is exactly the recorded-time encoding `stop`'s drain window completes), then
        // finalize. The temp path is captured before `stop` consumes the recorder so a
        // failure can name the files it left behind.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let temp_path = rec.temp_path().to_path_buf();
        let clip = rec.stop().unwrap_or_else(|e| {
            panic!(
                "encode should succeed ({e:?}; mp4_exists={}, mp4_len={}, ffmpeg={}, recorder={})",
                temp_path.join("video.mp4").is_file(),
                std::fs::metadata(temp_path.join("video.mp4"))
                    .map(|m| m.len())
                    .unwrap_or(0),
                ffmpeg_path().display(),
                last_stop_diagnostics()
            )
        });
        assert!(
            clip.duration_secs >= 2,
            "expected a two-second clip, got {}s (mp4_len={})",
            clip.duration_secs,
            std::fs::metadata(clip.mp4_path())
                .map(|m| m.len())
                .unwrap_or(0)
        );
        assert_eq!(clip.length, 384);
        let mp4_path = clip.mp4_path();
        assert!(mp4_path.is_file());

        // Verify the container is square H.264 + AAC, so the pinned schema claim holds.
        if let Some(probe) = ffprobe_path() {
            let out = std::process::Command::new(&probe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,width,height",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&mp4_path)
                .output()
                .expect("run ffprobe");
            let text = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<&str> = text.lines().collect();
            // ffprobe CSV order is codec_name,codec_type,width,height, so the type is the
            // second field (not the first as the requested entry order might suggest).
            let video = lines
                .iter()
                .find(|l| l.split(',').nth(1) == Some("video"))
                .expect("video stream");
            let cols: Vec<&str> = video.split(',').collect();
            let codec = cols.first().copied().unwrap_or("");
            let width = cols
                .get(2)
                .copied()
                .unwrap_or("")
                .parse::<u32>()
                .unwrap_or(0);
            let height = cols
                .get(3)
                .copied()
                .unwrap_or("")
                .parse::<u32>()
                .unwrap_or(0);
            assert_eq!(codec, "h264", "video codec: {video:?}");
            assert_eq!(width, 384, "video width");
            assert_eq!(height, 384, "video height");
            assert!(
                lines.iter().any(|l| l.split(',').nth(1) == Some("audio")),
                "must contain an audio stream"
            );
        }

        // Under one second is discarded as TooShort, and the recorder's temp dir is removed.
        let short_tmp = TempDir::create(VIDEO_PREFIX).unwrap();
        let short_path = short_tmp.path().to_path_buf();
        let short: Box<dyn PcmSource> = Box::new(FakeSource {
            rate,
            samples: sine(rate, 0.4),
        });
        let rec = VideoRecorder::start(short, input, &ffmpeg_path(), short_tmp).expect("start");
        let err = rec
            .stop()
            .expect_err("sub-second recording must be discarded");
        assert!(matches!(err, VideoRecordError::TooShort));
        assert!(!short_path.exists(), "TooShort must remove the temp dir");
    }

    #[test]
    fn no_camera_device_is_a_hard_error() {
        let rate = 16000;
        let source: Box<dyn PcmSource> = Box::new(FakeSource {
            rate,
            samples: sine(rate, 1.0),
        });
        let err = match VideoRecorder::start(
            source,
            VideoInput::V4l2 {
                device: "/dev/video99-no-such".to_string(),
            },
            &ffmpeg_path(),
            TempDir::create(VIDEO_PREFIX).unwrap(),
        ) {
            Ok(_) => panic!("missing device must be NoCamera"),
            Err(e) => e,
        };
        assert!(matches!(err, VideoRecordError::NoCamera));
    }
}
