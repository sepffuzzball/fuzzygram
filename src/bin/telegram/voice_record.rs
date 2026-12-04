#![allow(dead_code)]
//! Bounded voice-note recording, encoding and send dispatch.
//!
//! This module owns the *voice note* half of the composer: it captures mono PCM from
//! the default microphone (`cpal` via [`super::audio_in`]), encodes it to a mono Ogg/Opus
//! file through a spawned `ffmpeg` child, produces a bounded preview (duration + waveform),
//! and builds the exact pinned `sendMessage` request for an `inputMessageVoiceNote`.
//!
//! It never touches the session; the host owns the dispatch/destination, the outbox
//! correlation, the reply/topic address, and the preview/record UI state.
//!
//! Pinned schema (from `docs/td_api.tl`):
//!
//! ```text
//! inputVoiceNote         voice_note:InputFile duration:int32 waveform:bytes = InputVoiceNote;
//! inputMessageVoiceNote  voice_note:inputVoiceNote caption:formattedText
//!                        self_destruct_type:MessageSelfDestructType = InputMessageContent;
//! sendMessage            chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo
//!                        options:messageSendOptions reply_markup:ReplyMarkup
//!                        input_message_content:InputMessageContent = Message;
//! ```
//!
//! The waveform is a bounded 1..=100 bar envelope where each bar is a 5-bit peak level
//! (0..=31); those bars are bit-packed LSB-first (5 bits per bar) into the wire bytes, and
//! base64-encoded by the host with [`crate::telegram::base64::encode`].
//!
//! # Failing closed
//!
//! * No microphone: start reports an error and nothing is recorded.
//! * Missing `ffmpeg` or a build without `libopus`: encode fails, reported to the host.
//! * A recording shorter than one second is discarded and the temp dir is removed.
//! * The device's sample rate (and any channel count) is left to `ffmpeg` to resample to
//!   the pinned 48 kHz mono `Opus` output; only the rate is needed from the device.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;
use std::thread::JoinHandle;

use serde_json::{Value, json};

use crate::telegram::base64;

/// The trusted FFmpeg path, copied from the playback default (never PATH-searched).
pub const DEFAULT_FFMPEG: &str = "/usr/bin/ffmpeg";

/// Maximum recording duration before the capture is stopped automatically (15 minutes).
pub const MAX_RECORD_SECS: u64 = 900;

/// Maximum waveform bars sent to Telegram (1..=100 is the pinned envelope).
pub const WAVEFORM_MAX_BARS: usize = 100;

/// Maximum bound the recorder waits for `ffmpeg` to finalize before killing it. The UI
/// must never freeze on a hung encoder, so stop/finalize polls `try_wait` for at most this
/// long and then kills + reaps the child; drop/cancel kills + reaps immediately.
const FFMPEG_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Bounded number of PCM chunks the capture channel may buffer before dropping.
const CHANNEL_CHUNKS: usize = 64;

// ---------------------------------------------------------------- PCM input

/// A source of mono PCM samples. The recorder does not care whether the source is a real
/// `cpal` device or a test injector: it only reads the sample rate and drains mono `f32`
/// samples produced by [`PcmSource::start`].
pub trait PcmSource: Send {
    /// The device sample rate (Hz).
    fn sample_rate(&self) -> u32;
    /// The device input channel count (capture is downmixed to mono).
    fn channels(&self) -> u16;
    /// Open the device and push interleaved mono `f32` chunks into `tx`. The returned
    /// handle keeps the capture alive; dropping it stops the capture and disconnects `tx`
    /// so the draining receiver terminates. A device error returns a human message.
    fn start(self: Box<Self>, tx: SyncSender<Vec<f32>>) -> Result<Box<dyn PcmHandle>, String>;
}

/// A live capture handle. Dropping it stops the capture (idempotent with Stop).
pub trait PcmHandle: Send {}

// ---------------------------------------------------------------- errors

/// Why a voice recording did not produce a sendable clip.
#[derive(Debug)]
pub enum RecordError {
    /// No default input device is present.
    NoMic,
    /// The device exists but could not be opened/streamed.
    OpenMic,
    /// `ffmpeg` is missing or lacks `libopus` (the Ogg/Opus encode failed).
    Ffmpeg,
    /// The recording is shorter than one second and was discarded.
    TooShort,
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::NoMic => write!(f, "No microphone found"),
            RecordError::OpenMic => write!(f, "Couldn't access the microphone"),
            RecordError::Ffmpeg => write!(f, "Recording needs ffmpeg with Opus support"),
            RecordError::TooShort => write!(f, "Recording too short"),
        }
    }
}

impl std::error::Error for RecordError {}

/// The trusted FFmpeg path: an explicit `FUZZYGRAM_FFMPEG` override wins, otherwise the
/// bundled default `/usr/bin/ffmpeg` is used. Never PATH-searched at encode time.
pub fn ffmpeg_path() -> PathBuf {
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

/// Read an environment variable as a path, trimmed. Returns `None` when the
/// variable is unset, is not UTF-8, or is blank after trimming.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

/// Choose the `ffprobe` binary by precedence; the first hit wins:
/// 1. An explicit `FUZZYGRAM_FFPROBE` override.
/// 2. The sibling `ffprobe` of an env-set `FUZZYGRAM_FFMPEG`, when that sibling is a file.
/// 3. A bundled `ffprobe` next to the executable.
/// 4. The sibling `ffprobe` of the resolved [`ffmpeg_path`], when it is a file.
///
/// Pure: no environment is read, so it can be unit-tested with explicit inputs. A
/// user-chosen `ffmpeg` is never paired with a different `ffprobe`: its sibling is
/// preferred over any bundled `ffprobe`.
pub fn pick_ffprobe(
    ffprobe_env: Option<&Path>,
    ffmpeg_env: Option<&Path>,
    bundled_ffprobe: Option<&Path>,
    resolved_ffmpeg: &Path,
) -> Option<PathBuf> {
    if let Some(p) = ffprobe_env {
        return Some(p.to_path_buf());
    }
    if let Some(ffmpeg) = ffmpeg_env {
        let probe = ffmpeg.with_file_name("ffprobe");
        if probe.is_file() {
            return Some(probe);
        }
    }
    if let Some(bundled) = bundled_ffprobe
        && bundled.is_file()
    {
        return Some(bundled.to_path_buf());
    }
    let probe = resolved_ffmpeg.with_file_name("ffprobe");
    probe.is_file().then_some(probe)
}

/// The trusted `ffprobe` path for verification, by precedence: `FUZZYGRAM_FFPROBE`,
/// else the sibling `ffprobe` of an env-set `FUZZYGRAM_FFMPEG`, else a bundled
/// `ffprobe`, else the sibling of [`ffmpeg_path`]. Returns `None` when none of the
/// candidates is a usable file.
pub fn ffprobe_path() -> Option<PathBuf> {
    let ffprobe = env_path("FUZZYGRAM_FFPROBE");
    let ffmpeg = env_path("FUZZYGRAM_FFMPEG");
    let bundled = crate::telegram::app_paths::bundled_ffprobe();
    let resolved = ffmpeg_path();
    pick_ffprobe(
        ffprobe.as_deref(),
        ffmpeg.as_deref(),
        bundled.as_deref(),
        &resolved,
    )
}

// ---------------------------------------------------------------- temp dir

/// The temp-directory name prefix used by voice-note recordings (the directory is
/// `<prefix>-<hex>`). Distinct from the video-note prefix so the two never collide.
pub const VOICE_PREFIX: &str = "fuzzygram-voice";

/// An RAII guard over a private temp directory holding one recording.
///
/// The directory is created mode `0700` (on Unix) under `temp_dir()` with the name
/// `<prefix>-<hex>`, and is removed on drop when not disarmed. Cloning shares the same
/// path; removal is idempotent, so any clone (including a second drop) is safe.
#[derive(Clone)]
pub struct TempDir(Option<PathBuf>);

impl TempDir {
    /// Create a fresh, private temp directory for one recording, named with `prefix`
    /// (e.g. [`VOICE_PREFIX`] or a video-note prefix).
    pub fn create(prefix: &str) -> std::io::Result<TempDir> {
        let base = std::env::temp_dir();
        let hex = {
            use std::time::{SystemTime, UNIX_EPOCH};
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let pid = std::process::id() as u128;
            let counter = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed) as u128;
            format!("{nanos:x}{pid:x}{counter:x}")
        };
        let dir = base.join(format!("{prefix}-{hex}"));
        create_dir_private(&dir)?;
        Ok(TempDir(Some(dir)))
    }

    /// The directory path. Panics only if the guard has been disarmed.
    pub fn path(&self) -> &Path {
        self.0.as_deref().expect("temp dir disarmed")
    }

    /// Stop deleting the directory on drop (ownership moved elsewhere).
    pub fn disarm(&mut self) {
        self.0 = None;
    }

    /// A disarmed guard that deletes nothing on drop (ownership has moved elsewhere).
    pub fn disarmed() -> TempDir {
        TempDir(None)
    }

    /// Delete the directory now (idempotent; a later drop is a no-op).
    pub fn purge(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }

    /// Restore a disarmed directory from a raw path (used to hand ownership to an outbox
    /// entry, then reclaim it more than once).
    pub fn from_path(path: PathBuf) -> TempDir {
        TempDir(Some(path))
    }
}

impl fmt::Debug for TempDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TempDir({:?})", self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

static NEXT_TEMP_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Create `dir` with mode `0700` (Unix) or the default (Windows).
fn create_dir_private(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b.create(dir)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)?;
        Ok(())
    }
}

// ---------------------------------------------------------------- pure helpers

/// Downmix interleaved multi-channel `f32` samples to mono by averaging channels. Returns
/// mono samples (one per frame). A channel count of 0 is treated as mono.
pub fn downmix_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch <= 1 {
        return samples.to_vec();
    }
    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().copied().sum::<f32>() / ch as f32)
        .collect()
}

/// Compute `buckets` peak (max abs) values from mono `samples`. Always returns exactly
/// `buckets` values (the last bucket absorbs any remainder).
pub fn peaks_from_samples(samples: &[f32], buckets: usize) -> Vec<f32> {
    let buckets = buckets.max(1);
    let mut peaks = vec![0.0f32; buckets];
    if samples.is_empty() {
        return peaks;
    }
    for (i, &s) in samples.iter().enumerate() {
        let b = (i * buckets / samples.len()).min(buckets - 1);
        let a = s.abs();
        if a > peaks[b] {
            peaks[b] = a;
        }
    }
    peaks
}

/// Pack a single 0..=1 level into a 5-bit peak byte (0..=31).
pub fn pack_5bit(level: f32) -> u8 {
    (level.clamp(0.0, 1.0) * 31.0).round() as u8
}

/// Build the bounded 1..=100 byte waveform envelope for Telegram. If `peaks` is empty,
/// peaks are derived from `samples`; otherwise `samples` is ignored. The returned length
/// is always at least 1 and at most `max_bars`.
pub fn waveform(peaks: &[f32], samples: &[f32], max_bars: usize) -> Vec<u8> {
    let source = if peaks.is_empty() {
        peaks_from_samples(samples, max_bars.max(1))
    } else {
        peaks.to_vec()
    };
    let n = source.len().clamp(1, max_bars);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let start = i * source.len() / n;
        let end = (((i + 1) * source.len() / n).max(start + 1)).min(source.len());
        let mut level = 0.0f32;
        for &p in &source[start..end] {
            if p > level {
                level = p;
            }
        }
        out.push(pack_5bit(level));
    }
    out
}

/// Pack 5-bit peak levels (0..=31) into a bitstream for the Telegram `waveform` bytes.
///
/// Each level is written LSB-first within its 5-bit field; consecutive levels continue
/// bit-by-bit across byte boundaries (the first level's least-significant bit lands at the
/// first byte's least-significant bit), and trailing bits are zero-padded. This yields the
/// compact envelope Telegram expects (e.g. `[31]` -> `[0x1F]`, `[1,1]` -> `[0x21,0x00]`,
/// `[31;8]` -> five `0xFF` bytes) rather than one byte per bar.
pub fn pack_waveform(levels: &[u8]) -> Vec<u8> {
    let nbits = levels.len() * 5;
    let mut out = vec![0u8; nbits.div_ceil(8)];
    for (i, &level) in levels.iter().enumerate() {
        let level = level & 0x1F; // Keep only the low 5 bits.
        let bit = i * 5;
        let byte = bit / 8;
        let shift = bit % 8;
        let v = (level as u16) << shift;
        out[byte] |= (v & 0xFF) as u8;
        if shift + 5 > 8 && byte + 1 < out.len() {
            out[byte + 1] |= (v >> 8) as u8;
        }
    }
    out
}

/// Round a sample count to a whole-duration in seconds (nearest, never below 1 when
/// non-zero). `rate` must be non-zero.
pub fn duration_secs(samples: u64, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    ((samples * 2 + rate as u64) / (2 * rate as u64)).max(1)
}

/// Format a duration as `m:ss` (zero-padded seconds, hours shown only when >= 60 min).
pub fn format_duration(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    if m >= 60 {
        let h = m / 60;
        let mm = m % 60;
        format!("{h}:{mm:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ---------------------------------------------------------------- encode

/// The pinned `ffmpeg` argument vector for mono Ogg/Opus voice-note encoding. Reads
/// s16le mono PCM at `device_rate` from stdin, resamples to the pinned 48 kHz mono
/// `Opus` (voip application profile) and writes an Ogg container to `out`.
pub fn ffmpeg_args(device_rate: u32, out: &Path) -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "s16le".to_string(),
        "-ar".to_string(),
        device_rate.to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
        "-c:a".to_string(),
        "libopus".to_string(),
        "-b:a".to_string(),
        "32k".to_string(),
        "-ar".to_string(),
        "48000".to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-application".to_string(),
        "voip".to_string(),
        "-f".to_string(),
        "ogg".to_string(),
        out.to_string_lossy().into_owned(),
    ]
}

// ---------------------------------------------------------------- shared

/// Wait up to `timeout` for `child` to exit, polling `try_wait`. A child that does not
/// exit in time is killed and reaped. Returns `Some(true)` on a clean exit, `Some(false)`
/// on an error exit, and `None` if it had to be killed or the wait failed. Never blocks
/// past `timeout` (the UI cannot freeze on a hung encoder).
fn wait_child_bounded(child: &mut Child, timeout: std::time::Duration) -> Option<bool> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                // Wait failed: kill and reap rather than leak a zombie.
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Wait up to `timeout` for the writer thread to finish. If it does not, the handle is
/// detached (dropped) so the thread finishes on its own; dropping it closes `ffmpeg`'s
/// stdin pipe when the thread eventually exits. The host never blocks indefinitely on a
/// stalled capture thread.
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

/// The state published by the writer thread and read by the host.
struct RecorderShared {
    rate: u32,
    peaks: Mutex<Vec<f32>>,
    samples_total: AtomicU64,
    level: AtomicU32,
    auto_stopped: AtomicBool,
    limit_secs: u64,
}

impl RecorderShared {
    fn new(rate: u32, limit_secs: u64) -> Self {
        RecorderShared {
            rate,
            peaks: Mutex::new(Vec::new()),
            samples_total: AtomicU64::new(0),
            level: AtomicU32::new(0.0f32.to_bits()),
            auto_stopped: AtomicBool::new(false),
            limit_secs,
        }
    }
    fn duration_secs(&self) -> u64 {
        duration_secs(self.samples_total.load(Ordering::Relaxed), self.rate)
    }
    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
    fn auto_stopped(&self) -> bool {
        self.auto_stopped.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------- writer

/// The writer thread: drains mono `f32` samples, converts to s16le little-endian, writes
/// them into the `ffmpeg` stdin pipe, and accumulates a bounded peak envelope. On
/// disconnect (capture stopped) or the auto-stop limit it drops the pipe (closing stdin)
/// and exits, publishing the collected peaks and level.
fn writer_loop(
    rx: Receiver<Vec<f32>>,
    mut stdin: Box<dyn Write + Send>,
    shared: Arc<RecorderShared>,
) {
    let rate = shared.rate as usize;
    let bucket = ((rate as f64 / 50.0).ceil() as usize).max(1); // 50 peak buckets/sec
    let mut peaks: Vec<f32> = Vec::new();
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
            let idx = total as usize / bucket;
            let abs = mon.abs();
            if idx >= peaks.len() {
                peaks.push(abs);
            } else if abs > peaks[idx] {
                peaks[idx] = abs;
            }
            shared.level.store(abs.to_bits(), Ordering::Relaxed);
            total += 1;
            shared.samples_total.store(total, Ordering::Relaxed);
        }
        if broke {
            break;
        }
        if shared.auto_stopped.load(Ordering::Relaxed) {
            break;
        }
        if total as f64 >= shared.limit_secs as f64 * rate as f64 {
            shared.auto_stopped.store(true, Ordering::Relaxed);
            break;
        }
    }
    let _ = stdin.write_all(&out);
    *shared.peaks.lock().unwrap() = peaks;
    // `stdin` drops here, closing the pipe so ffmpeg finalizes the Ogg container.
}

// ---------------------------------------------------------------- recorder

/// An active voice-note capture. The host starts one, polls [`VoiceRecorder::duration_secs`]
/// / [`VoiceRecorder::level`] / [`VoiceRecorder::auto_stopped`] while recording, and calls
/// [`VoiceRecorder::stop`] to finalize into a [`VoiceClip`].
pub struct VoiceRecorder {
    capture: Option<Box<dyn PcmHandle>>,
    writer: Option<JoinHandle<()>>,
    child: Option<Child>,
    shared: Arc<RecorderShared>,
    tmp: TempDir,
    rate: u32,
}

impl VoiceRecorder {
    /// Start a recording from `source`, encoding to Ogg/Opus at `ffmpeg` (the trusted path,
    /// see [`ffmpeg_path`]) into the caller-owned private `tmp` directory. Reports a
    /// fail-closed error for a missing device or a missing/no-Opus `ffmpeg`.
    pub fn start(
        source: Box<dyn PcmSource>,
        ffmpeg: &Path,
        tmp: TempDir,
    ) -> Result<VoiceRecorder, RecordError> {
        if !ffmpeg.is_file() {
            return Err(RecordError::Ffmpeg);
        }
        let rate = source.sample_rate();
        if rate == 0 || source.channels() == 0 {
            return Err(RecordError::OpenMic);
        }
        let (tx, rx) = sync_channel::<Vec<f32>>(CHANNEL_CHUNKS);
        let capture = source.start(tx).map_err(|_| RecordError::OpenMic)?;
        let out = tmp.path().join("voice.ogg");
        let mut cmd = Command::new(ffmpeg);
        cmd.args(ffmpeg_args(rate, &out));
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|_| RecordError::Ffmpeg)?;
        let stdin = child.stdin.take().ok_or(RecordError::Ffmpeg)?;
        let shared = Arc::new(RecorderShared::new(rate, MAX_RECORD_SECS));
        let writer_shared = Arc::clone(&shared);
        let writer = thread::spawn(move || writer_loop(rx, Box::new(stdin), writer_shared));
        Ok(VoiceRecorder {
            capture: Some(capture),
            writer: Some(writer),
            child: Some(child),
            shared,
            tmp,
            rate,
        })
    }

    /// Elapsed recording duration, in rounded whole seconds.
    pub fn duration_secs(&self) -> u64 {
        self.shared.duration_secs()
    }

    /// The current capture level (peak of the most recent sample), 0..=1.
    pub fn level(&self) -> f32 {
        self.shared.level()
    }

    /// Whether the auto-stop limit has been reached (ffmpeg stdin already closed).
    pub fn auto_stopped(&self) -> bool {
        self.shared.auto_stopped()
    }

    /// The private temp directory this recorder is writing into (owning the Ogg file).
    /// Used by tests to assert a too-short recording's directory is removed on stop.
    pub fn temp_path(&self) -> &Path {
        self.tmp.path()
    }

    /// Stop capturing and finalize the clip. Consumes the recorder: on success the caller
    /// owns the produced [`VoiceClip`] (whose temp dir persists until dropped); on any
    /// error the temp dir is removed. A recording under one second is discarded.
    pub fn stop(mut self) -> Result<VoiceClip, RecordError> {
        // Stop the capture: dropping the handle disconnects the channel, which makes the
        // writer's `recv` return and drain any remaining buffered samples.
        self.capture.take();
        if let Some(w) = self.writer.take() {
            // Bounded: the writer must finish (close stdin) before ffmpeg finalizes. If it
            // stalls, detach it and let ffmpeg be killed below rather than freezing here.
            join_writer_bounded(w, FFMPEG_WAIT);
        }
        let success = match self.child.take() {
            Some(mut c) => wait_child_bounded(&mut c, FFMPEG_WAIT).unwrap_or(false),
            None => false,
        };
        if !success {
            return Err(RecordError::Ffmpeg);
        }
        let rate = self.rate;
        let total = self.shared.samples_total.load(Ordering::Relaxed);
        if total < rate as u64 {
            return Err(RecordError::TooShort);
        }
        let peaks = self.shared.peaks.lock().unwrap().clone();
        let duration = duration_secs(total, rate).max(1);
        let tmp = std::mem::replace(&mut self.tmp, TempDir::disarmed());
        Ok(VoiceClip {
            duration_secs: duration,
            peaks,
            ogg: tmp,
        })
    }
}

impl Drop for VoiceRecorder {
    fn drop(&mut self) {
        // Stop the capture first so the writer's channel disconnects and it drains any
        // remaining samples. This makes the normal stop() path a no-op (those fields were
        // taken) and makes an abandoned/cancelled recording (e.g. a chat switch or auth
        // reset) reap the child instead of leaking a zombie. The child is killed/reaped
        // *before* the writer is joined so a stalled writer unblocks via a broken pipe; both
        // waits are bounded, so cancel/drop never blocks on a live encode.
        self.capture.take();
        if let Some(mut c) = self.child.take() {
            // Already reaped / reaped-to-exit: nothing to do. Otherwise kill + reap
            // immediately (idempotent, portable).
            match c.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        if let Some(w) = self.writer.take() {
            join_writer_bounded(w, FFMPEG_WAIT);
        }
    }
}

// ---------------------------------------------------------------- clip

/// A finalized voice recording, ready to preview or send. It owns the temp directory so
/// the Ogg file survives until the message settles (or the user discards it).
#[derive(Debug)]
pub struct VoiceClip {
    pub duration_secs: u64,
    pub peaks: Vec<f32>,
    pub ogg: TempDir,
}

impl VoiceClip {
    /// Path to the encoded Ogg/Opus file.
    pub fn ogg_path(&self) -> PathBuf {
        self.ogg.path().join("voice.ogg")
    }

    /// The compact, base64-ready waveform envelope: a bounded 5-bit peak list (see
    /// [`waveform`]) bit-packed with [`pack_waveform`] into Telegram's wire bytes.
    pub fn waveform_bytes(&self) -> Vec<u8> {
        let levels = waveform(&self.peaks, &[], WAVEFORM_MAX_BARS);
        pack_waveform(&levels)
    }

    /// Whether the clip may be sent (a known duration and a present Ogg file).
    pub fn sendable(&self) -> bool {
        self.duration_secs >= 1 && self.ogg_path().is_file()
    }
}

// ---------------------------------------------------------------- send builder

/// Build the pinned `sendMessage` JSON for a voice note. `replay`/`forum_topic_id` are the
/// host's addressing values; `extra` is the correlation token the host registers in its
/// outbox. Returns `None` only when the clip is not sendable (fail closed - nothing sent).
pub fn build_voice_send_message(
    chat_id: i64,
    clip: &VoiceClip,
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
    let waveform = clip.waveform_bytes();
    let waveform_b64 = base64::encode(&waveform);
    let input_message_content = json!({
        "@type": "inputMessageVoiceNote",
        "voice_note": {
            "@type": "inputVoiceNote",
            "voice_note": {
                "@type": "inputFileLocal",
                "path": clip.ogg_path().to_string_lossy(),
            },
            "duration": duration,
            "waveform": waveform_b64,
        },
        "caption": {
            "@type": "formattedText",
            "text": "",
            "entities": [],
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::model::ReplyTarget;
    use std::sync::mpsc::SyncSender;

    /// A fake [`PcmSource`] that emits a fixed mono buffer synchronously. Used to drive the
    /// recorder in unit tests without any audio device.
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

    /// A mono sine wave at `rate` Hz for `secs` seconds.
    fn sine(rate: u32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (i as f32 / rate as f32 * 2.0 * std::f32::consts::PI).sin() * 0.5)
            .collect()
    }

    /// A mono 440 Hz sine wave at `rate` for `secs` seconds (used by the real encode test).
    fn sine_440(rate: u32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (i as f32 / rate as f32 * 2.0 * std::f32::consts::PI * 440.0).sin() * 0.5)
            .collect()
    }

    #[test]
    fn downmix_mono_averages_channels() {
        // 2 frames x 2ch: (0,1) -> 0.5 and (0,-1) -> -0.5.
        let samples = vec![0.0f32, 1.0, 0.0, -1.0];
        let mono = downmix_to_mono(&samples, 2);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.5).abs() < 1e-6);
        assert!((mono[1] + 0.5).abs() < 1e-6);
        // Mono passthrough.
        assert_eq!(downmix_to_mono(&samples, 1), samples);
    }

    #[test]
    fn waveform_is_bounded_and_5bit() {
        let samples = sine(48000, 1.0);
        let w = waveform(&[], &samples, 100);
        assert_eq!(w.len(), 100);
        for &b in &w {
            assert!(b <= 31);
        }
        let short = waveform(&[], &samples, 5);
        assert_eq!(short.len(), 5);
        // Empty input still yields at least one zero bar (bounded envelope).
        let empty = waveform(&[], &[], 100);
        assert_eq!(empty.len(), 100);
    }

    #[test]
    fn pack_5bit_clamps_and_rounds() {
        assert_eq!(pack_5bit(0.0), 0);
        assert_eq!(pack_5bit(1.0), 31);
        assert_eq!(pack_5bit(0.5), 16);
        // Out-of-range levels clamp (never exceed 31, never go below 0).
        assert_eq!(pack_5bit(-0.5), 0);
        assert_eq!(pack_5bit(2.0), 31);
    }

    #[test]
    fn pack_waveform_packs_5bit_lsb_stream() {
        // The pinned 5-bit LSB-first bitstream: values 0..=31 packed 5 bits each.
        assert_eq!(pack_waveform(&[31]), vec![0x1F]);
        assert_eq!(pack_waveform(&[1, 1]), vec![0x21, 0x00]);
        assert_eq!(pack_waveform(&[31; 8]), vec![0xFF; 5]);
        // Boundary carry: a value placed past a byte boundary spills into the next byte.
        assert_eq!(pack_waveform(&[0, 1]), vec![0x20, 0x00]);
        // Empty input yields no bytes.
        assert!(pack_waveform(&[]).is_empty());
    }

    #[test]
    fn waveform_resamples_and_covers_silence() {
        // A long source is downsampled to at most `max_bars` (never more).
        let long: Vec<f32> = (0..4000).map(|i| (i % 7) as f32 / 7.0).collect();
        let down = waveform(&long, &[], 100);
        assert_eq!(down.len(), 100);
        // A short source (fewer bars than requested) is never padded beyond its length,
        // and never fewer than one bar.
        let short = waveform(&[1.0], &[], 100);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0], 31);
        // Silence yields all-zero bars.
        let silent = waveform(&[0.0f32], &[], 100);
        assert_eq!(silent.len(), 1);
        assert_eq!(silent[0], 0);
        let zeros: Vec<f32> = vec![0.0; 1000];
        let silent_many = waveform(&zeros, &[], 100);
        assert_eq!(silent_many.len(), 100);
        assert!(silent_many.iter().all(|&b| b == 0));
    }

    #[test]
    fn duration_rounds_nearest_and_rejects_sub_second() {
        // Rounding is nearest-whole-second (round half up), never below 1 for non-zero.
        assert_eq!(duration_secs(47999, 48000), 1); // just under 1s still rounds to 1.
        assert_eq!(duration_secs(48001, 48000), 1); // just over 1s rounds to 1.
        assert_eq!(duration_secs(71999, 48000), 1); // 1.49998s -> 1 (nearest whole second).
        assert_eq!(duration_secs(72000, 48000), 2); // 1.5s -> 2.
        assert_eq!(duration_secs(96000, 48000), 2);
        // Zero samples -> 1 (a non-empty clip is at least one second; a zero rate is 0).
        assert_eq!(duration_secs(0, 48000), 1);
        assert_eq!(duration_secs(100, 0), 0);
    }

    #[test]
    fn duration_rule_never_below_one_when_nonzero() {
        assert_eq!(duration_secs(0, 48000), 1);
        assert_eq!(duration_secs(48000, 48000), 1);
        assert_eq!(duration_secs(96000, 48000), 2);
        assert_eq!(duration_secs(1200, 0), 0);
    }

    #[test]
    fn duration_formats_mmss_and_h_mm_ss() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(61), "1:01");
        assert_eq!(format_duration(3661), "1:01:01");
    }

    #[test]
    fn ffmpeg_args_are_pinned_for_ogg_opus() {
        let out = std::path::Path::new("/tmp/v.ogg");
        let args = ffmpeg_args(44100, out);
        assert!(args.contains(&"-c:a".to_string()));
        assert!(args.contains(&"libopus".to_string()));
        assert!(args.contains(&"-f".to_string()));
        // The container is always ogg and the output path is the final argument.
        assert_eq!(args[args.len() - 2], "ogg");
        assert_eq!(args.last().unwrap(), "/tmp/v.ogg");
    }

    #[test]
    fn temp_dir_is_private_and_purgeable() {
        let mut tmp = TempDir::create(VOICE_PREFIX).expect("create");
        let p = tmp.path().to_path_buf();
        assert!(p.is_dir());
        std::fs::write(p.join("voice.ogg"), b"x").unwrap();
        tmp.purge();
        assert!(!p.exists());
    }

    #[test]
    fn build_send_message_is_pinned_shape() {
        let tmp = TempDir::create(VOICE_PREFIX).unwrap();
        std::fs::write(tmp.path().join("voice.ogg"), b"oggdata").unwrap();
        let clip = VoiceClip {
            duration_secs: 3,
            peaks: vec![0.1, 0.5, 1.0, 0.2],
            ogg: tmp,
        };
        let reply = Some(ReplyTarget {
            chat_id: 10,
            message_id: 22,
            text: "hi".into(),
            verified: true,
        });
        let jsonstr =
            build_voice_send_message(10, &clip, reply, Some(7), "fz:1").expect("sendable");
        let v: Value = serde_json::from_str(&jsonstr).unwrap();
        // Top-level sendMessage envelope, exactly per the pinned schema.
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["@extra"], "fz:1");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 7);
        assert_eq!(v["reply_to"]["@type"], "inputMessageReplyToMessage");
        assert_eq!(v["reply_to"]["message_id"], 22);
        assert_eq!(v["reply_to"]["quote"], Value::Null);
        assert_eq!(v["options"]["@type"], "messageSendOptions");
        assert_eq!(v["reply_markup"], Value::Null);
        // Exactly the documented content keys (never an extra/missing key).
        let ic = &v["input_message_content"];
        let mut ic_keys: Vec<&str> = ic.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        ic_keys.sort_unstable();
        assert_eq!(
            ic_keys,
            vec!["@type", "caption", "self_destruct_type", "voice_note"]
        );
        assert_eq!(ic["@type"], "inputMessageVoiceNote");
        assert_eq!(ic["self_destruct_type"], Value::Null);
        let caption = &ic["caption"];
        assert_eq!(caption["@type"], "formattedText");
        assert_eq!(caption["text"], "");
        assert!(caption["entities"].as_array().unwrap().is_empty());
        let vn = &ic["voice_note"];
        let mut vn_keys: Vec<&str> = vn.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        vn_keys.sort_unstable();
        assert_eq!(vn_keys, vec!["@type", "duration", "voice_note", "waveform"]);
        assert_eq!(vn["@type"], "inputVoiceNote");
        assert_eq!(vn["duration"], 3);
        let inner = &vn["voice_note"];
        assert_eq!(inner["@type"], "inputFileLocal");
        // The waveform base64 must decode back to the packed 5-bit LSB stream.
        let expected = clip.waveform_bytes();
        let expected_b64 = base64::encode(&expected);
        assert_eq!(vn["waveform"].as_str(), Some(expected_b64.as_str()));
    }

    #[test]
    fn build_send_message_none_when_clip_not_sendable() {
        let tmp = TempDir::create(VOICE_PREFIX).unwrap();
        // No file written, so `sendable` is false -> builder returns None (fail closed).
        let clip = VoiceClip {
            duration_secs: 2,
            peaks: vec![0.1],
            ogg: tmp,
        };
        assert!(build_voice_send_message(5, &clip, None, None, "fz:0").is_none());
    }

    #[test]
    fn recorder_encodes_ogg_opus_and_rejects_too_short() {
        let ffmpeg = ffmpeg_path();
        if !ffmpeg.is_file() {
            // Shipped with the app unless overridden via `FUZZYGRAM_FFMPEG`; never skip.
            panic!(
                "voice-encode test needs ffmpeg; set FUZZYGRAM_FFMPEG to an ffmpeg with libopus"
            );
        }
        let rate = 16000;
        // 2 seconds of mono 440 Hz sine -> a sendable clip.
        let source: Box<dyn PcmSource> = Box::new(FakeSource {
            rate,
            samples: sine_440(rate, 2.0),
        });
        let rec = VoiceRecorder::start(source, &ffmpeg, TempDir::create(VOICE_PREFIX).unwrap())
            .expect("start");
        let clip = rec.stop().expect("encode should succeed");
        assert!(clip.duration_secs >= 2);
        let ogg_path = clip.ogg_path();
        assert!(ogg_path.is_file());
        assert!(std::fs::metadata(&ogg_path).unwrap().len() > 0);

        // Verify the container is a mono Opus stream, so the pinned schema claim holds.
        if let Some(probe) = ffprobe_path() {
            let out = std::process::Command::new(&probe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "stream=codec_name,channels",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&ogg_path)
                .output()
                .expect("run ffprobe");
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.trim();
            let mut codec = "";
            let mut channels = "";
            if let Some((c, ch)) = line.split_once(',') {
                codec = c.trim();
                channels = ch.trim();
            }
            assert_eq!(codec, "opus", "encoded stream codec: {line:?}");
            assert_eq!(channels, "1", "encoded stream channels: {line:?}");
        }

        // Under one second is discarded as TooShort, and the recorder's temp dir is removed.
        let short_tmp = TempDir::create(VOICE_PREFIX).unwrap();
        let short_path = short_tmp.path().to_path_buf();
        let short: Box<dyn PcmSource> = Box::new(FakeSource {
            rate,
            samples: sine_440(rate, 0.5),
        });
        let rec = VoiceRecorder::start(short, &ffmpeg, short_tmp).expect("start");
        let err = rec
            .stop()
            .expect_err("sub-second recording must be discarded");
        assert!(matches!(err, RecordError::TooShort));
        assert!(!short_path.exists(), "TooShort must remove the temp dir");
    }

    #[test]
    fn ffprobe_prefers_env_ffmpeg_sibling_over_bundled() {
        // A user-chosen `FUZZYGRAM_FFMPEG` must be paired with its own sibling
        // `ffprobe`, never with a bundled one.
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = dir.path().join("ffmpeg");
        std::fs::write(&ffmpeg, b"#! /bin/sh").unwrap();
        let probe = dir.path().join("ffprobe");
        std::fs::write(&probe, b"#! /bin/sh").unwrap();
        let picked = pick_ffprobe(
            None,
            Some(ffmpeg.as_path()),
            Some(std::path::Path::new("/no/such/bundled/ffprobe")),
            std::path::Path::new("/usr/bin/ffmpeg"),
        );
        assert_eq!(picked, Some(probe));
    }

    #[test]
    fn ffprobe_env_wins() {
        // An explicit `FUZZYGRAM_FFPROBE` beats every other candidate.
        let picked = pick_ffprobe(
            Some(std::path::Path::new("/env/ffprobe")),
            Some(std::path::Path::new("/env/ffmpeg")),
            Some(std::path::Path::new("/no/such/bundled/ffprobe")),
            std::path::Path::new("/usr/bin/ffmpeg"),
        );
        assert_eq!(picked, Some(std::path::PathBuf::from("/env/ffprobe")));
    }
}
