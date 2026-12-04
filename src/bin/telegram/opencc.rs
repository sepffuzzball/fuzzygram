//! Simplified/Traditional Chinese conversion via the system `opencc` binary.
//!
//! This module owns the allowlisted configuration ids, the pure `contains_cjk`
//! detector, a bounded worker service that runs conversions off the UI thread,
//! and the bounded per-session conversion cache. It is wired into the session
//! for message display and composer-draft conversion; nothing here renders.
//!
//! The binary is located exactly like FFmpeg (see [`crate::telegram::voice_record::ffmpeg_path`]):
//! an explicit `FUZZYGRAM_OPENCC` env-var override wins, otherwise `opencc` is
//! resolved through `PATH` by `Command`. It is never invoked through a shell and
//! takes only allowlisted config ids as arguments.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

/// Every allowed `opencc -c <id>.json` configuration, as `(id, short English label)`.
/// Only these ids are ever passed to the binary (never a user-typed value).
pub const OPENCC_CONFIGS: &[(&str, &str)] = &[
    ("s2t", "Simplified to Traditional"),
    ("t2s", "Traditional to Simplified"),
    ("s2tw", "Simplified to Traditional (Taiwan)"),
    ("tw2s", "Traditional (Taiwan) to Simplified"),
    ("s2hk", "Simplified to Traditional (Hong Kong)"),
    ("hk2s", "Traditional (Hong Kong) to Simplified"),
    ("s2twp", "Simplified to Traditional (Taiwan) with phrases"),
    ("tw2sp", "Traditional (Taiwan) to Simplified with phrases"),
    ("t2tw", "Traditional to Traditional (Taiwan)"),
    ("t2hk", "Traditional to Traditional (Hong Kong)"),
];

/// The safe fallback conversion id when no stored/preferred id is valid.
pub const DEFAULT_OPENCC_CONFIG: &str = "s2t";

/// Cap on a single conversion input, in bytes. Longer input is rejected (an error
/// result) rather than truncated, so a transcript is never silently partial.
pub const MAX_INPUT_BYTES: usize = 64 * 1024;

/// Bound on the per-session conversion cache (one entry per message+config).
pub const CONVERT_CACHE_CAP: usize = 256;

/// Hard deadline for a single `opencc` child; on expiry the child is killed.
pub const OPENCC_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on queued, not-yet-started conversion jobs in the worker channel.
const JOB_CAPACITY: usize = 8;

/// Bound on queued, not-yet-drained conversion results in the worker channel.
const RESULT_CAPACITY: usize = 8;

/// Whether `id` is an allowed `opencc` configuration id.
#[must_use]
pub fn is_opencc_config(id: &str) -> bool {
    OPENCC_CONFIGS.iter().any(|(code, _)| *code == id)
}

/// The short English label for an allowlisted config id, or `id` itself when the
/// id is unknown (so a settings combo never shows a blank/`None`).
#[must_use]
pub fn opencc_config_label(id: &str) -> &str {
    OPENCC_CONFIGS
        .iter()
        .find(|(code, _)| *code == id)
        .map(|(_, label)| *label)
        .unwrap_or(id)
}

/// Whether `text` contains any CJK Unified Ideograph (including Extension A and
/// the Compatibility Ideographs block). Pure and ASCII-only.
#[must_use]
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        let c = ch as u32;
        (0x4E00..=0x9FFF).contains(&c)
            || (0x3400..=0x4DBF).contains(&c)
            || (0xF900..=0xFAFF).contains(&c)
    })
}

/// Availability of the `opencc` binary, resolvable from the UI thread without
/// blocking because it is cached as an [`AtomicU8`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// The probe has not completed yet (nothing to show; retry next frame).
    Unknown,
    /// `opencc` probes OK and conversions can run.
    Available,
    /// `opencc` is absent or unusable; conversions are hidden.
    Missing,
}

const AVAIL_UNKNOWN: u8 = 0;
const AVAIL_AVAILABLE: u8 = 1;
const AVAIL_MISSING: u8 = 2;

impl Availability {
    /// Read the cached value from an `AtomicU8` without blocking.
    #[must_use]
    fn from_atomic(status: &AtomicU8) -> Self {
        match status.load(Ordering::Relaxed) {
            AVAIL_AVAILABLE => Self::Available,
            AVAIL_MISSING => Self::Missing,
            _ => Self::Unknown,
        }
    }
}

/// A job submitted to the conversion worker. `seq` is a session-monotonic token
/// the calling session uses to correlate the result back to a specific request
/// (never the text itself, which is not logged).
#[derive(Debug, Clone)]
pub struct ConvertJob {
    /// The allowlisted config id (e.g. `"s2t"`).
    pub config: String,
    /// The input text (never truncated; rejected if over [`MAX_INPUT_BYTES`]).
    pub input: String,
    /// Session-monotonic correlation token.
    pub seq: u64,
}

/// A completed conversion result, tagged only with the request's `seq`.
#[derive(Debug, Clone)]
pub struct ConvertOutcome {
    /// Correlation token echoed back from [`ConvertJob::seq`].
    pub seq: u64,
    /// `Ok(converted)` or `Err` (timeout, non-UTF-8, oversized input, exit code).
    pub result: Result<String, String>,
}

/// The execution seam: a closure `(config, input) -> Result<String, String>`.
/// The production runner spawns `opencc`; tests inject a fake closure.
pub type ConvertRunner = Box<dyn Fn(&str, &str) -> Result<String, String> + Send>;

/// Locate the trusted `opencc` path. An explicit `FUZZYGRAM_OPENCC` override wins;
/// otherwise `"opencc"` is returned and resolved through `PATH` by `Command`.
fn opencc_path() -> String {
    if let Ok(p) = std::env::var("FUZZYGRAM_OPENCC") {
        let p = p.trim();
        if !p.is_empty() {
            return p.to_string();
        }
    }
    "opencc".to_string()
}

/// Build the pinned argument vector for a conversion job: `opencc -c <id>.json`,
/// reading stdin and writing stdout, with stderr discarded.
fn opencc_command(config: &str) -> Command {
    let mut cmd = Command::new(opencc_path());
    cmd.arg("-c")
        .arg(format!("{config}.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

/// Probe whether `opencc` is usable. Primary method is `--version`; if that exits
/// nonzero (an older build without the flag), it falls back to converting `"x"`
/// through `-c s2t.json`. A successful probe reports `Available`.
fn probe_opencc() -> bool {
    let mut version_cmd = Command::new(opencc_path());
    version_cmd
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if version_cmd.status().map(|s| s.success()).unwrap_or(false) {
        return true;
    }
    run_command(opencc_command("s2t"), "x", Duration::from_secs(2)).is_ok()
}

/// Spawn `cmd`, feed `input` to its stdin, and collect its stdout as UTF-8 with a
/// hard `timeout`. Writes input and closes stdin, reads stdout on a helper thread
/// while the caller polls the child exit, and on timeout kills and reaps the child
/// so no zombie is left behind. A nonzero exit, a timeout, or non-UTF-8 output is
/// an error; oversized-input rejection happens before this is ever called.
fn run_command(mut cmd: Command, input: &str, timeout: Duration) -> Result<String, String> {
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
        // stdin drops here, closing the pipe so the child sees EOF.
    }
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut so) = stdout {
            let _ = so.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err("opencc timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("wait: {e}"));
            }
        }
    };
    let bytes = match reader.join() {
        Ok(b) => b,
        Err(_) => return Err("opencc stdout read failed".to_string()),
    };
    if !status.success() {
        return Err(format!("opencc exited {}", status.code().unwrap_or(-1)));
    }
    String::from_utf8(bytes).map_err(|_| "opencc output is not UTF-8".to_string())
}

/// The production runner: run the real `opencc` binary with the pinned timeout.
fn run_opencc(config: &str, input: &str) -> Result<String, String> {
    run_command(opencc_command(config), input, OPENCC_TIMEOUT)
}

/// Execute one job against the (production or fake) runner. Rejects oversized input
/// up front with an error result; otherwise delegates to the runner.
fn run_job(
    runner: &dyn Fn(&str, &str) -> Result<String, String>,
    job: ConvertJob,
) -> ConvertOutcome {
    let result = if job.input.len() > MAX_INPUT_BYTES {
        Err("input too large".to_string())
    } else {
        runner(&job.config, &job.input)
    };
    ConvertOutcome {
        seq: job.seq,
        result,
    }
}

/// A repaint handle the worker can use to wake the UI once a result lands, so it
/// appears without waiting for input. `None` until the host installs a context.
type WakeHandle = Arc<Mutex<Option<egui::Context>>>;

fn request_repaint(wake: &WakeHandle) {
    if let Ok(guard) = wake.lock()
        && let Some(ctx) = guard.as_ref()
    {
        ctx.request_repaint();
    }
}

/// A lazily-handled, single-threaded conversion service. One worker thread is
/// spawned at construction; it runs the availability probe once (unless the
/// status was already resolved) and then serves jobs. `submit` uses `try_send`
/// and never blocks; the session drains results once per frame via `try_recv`.
pub struct OpenccService {
    tx: SyncSender<ConvertJob>,
    rx: Receiver<ConvertOutcome>,
    status: Arc<AtomicU8>,
    wake: WakeHandle,
}

impl OpenccService {
    /// Build the real service. The worker performs the availability probe on its
    /// first action (never on the UI thread), caching the result in an atomic so
    /// the UI thread can read it without blocking.
    #[must_use]
    pub fn new() -> Self {
        Self::build(Box::new(run_opencc))
    }

    /// Build a service backed by a fake runner and pre-resolved `Available`, for
    /// session tests that must not depend on `opencc` being installed.
    #[cfg(test)]
    #[must_use]
    pub fn with_runner(runner: ConvertRunner) -> Self {
        let status = Arc::new(AtomicU8::new(AVAIL_AVAILABLE));
        Self::spawn(runner, status)
    }

    fn build(runner: ConvertRunner) -> Self {
        let status = Arc::new(AtomicU8::new(AVAIL_UNKNOWN));
        Self::spawn(runner, status)
    }

    fn spawn(runner: ConvertRunner, status: Arc<AtomicU8>) -> Self {
        let wake = Arc::new(Mutex::new(None));
        let (tx, rx) = spawn_worker(runner, status.clone(), wake.clone());
        Self {
            tx,
            rx,
            status,
            wake,
        }
    }

    /// Submit a job. Returns `false` when the bounded queue is full (never blocks).
    pub fn submit(&self, job: ConvertJob) -> bool {
        self.tx.try_send(job).is_ok()
    }

    /// Drain at most one result without blocking.
    pub fn try_recv(&self) -> Option<ConvertOutcome> {
        self.rx.try_recv().ok()
    }

    /// Current cached availability, readable without blocking.
    #[must_use]
    pub fn availability(&self) -> Availability {
        Availability::from_atomic(&self.status)
    }

    /// Override the cached availability (used by tests that must not depend on the
    /// binary being installed). Never blocks.
    #[cfg(test)]
    pub fn set_availability(&self, avail: Availability) {
        self.status.store(
            match avail {
                Availability::Unknown => AVAIL_UNKNOWN,
                Availability::Available => AVAIL_AVAILABLE,
                Availability::Missing => AVAIL_MISSING,
            },
            Ordering::Relaxed,
        );
    }

    /// Install the egui context used to wake the UI when a result lands.
    pub fn set_wake(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.wake.lock() {
            *guard = Some(ctx);
        }
    }
}

fn spawn_worker(
    runner: ConvertRunner,
    status: Arc<AtomicU8>,
    wake: WakeHandle,
) -> (SyncSender<ConvertJob>, Receiver<ConvertOutcome>) {
    let (tx, rx) = sync_channel::<ConvertJob>(JOB_CAPACITY);
    let (out_tx, out_rx) = sync_channel::<ConvertOutcome>(RESULT_CAPACITY);
    std::thread::spawn(move || {
        // The probe is the worker's first action (and only once). It never runs
        // on the UI thread; the result is cached atomically and a repaint is
        // requested so the UI can re-evaluate gates.
        if status.load(Ordering::Relaxed) == AVAIL_UNKNOWN {
            let ok = probe_opencc();
            status.store(
                if ok { AVAIL_AVAILABLE } else { AVAIL_MISSING },
                Ordering::Relaxed,
            );
            request_repaint(&wake);
        }
        while let Ok(job) = rx.recv() {
            let outcome = run_job(&*runner, job);
            // Block (bounded) rather than dropping: a result must never be lost, and the
            // UI drains one per frame, so the worker pauses on backpressure instead of
            // silently dropping a conversion the user asked for.
            let _ = out_tx.send(outcome);
            request_repaint(&wake);
        }
    });
    (tx, out_rx)
}

/// A scoped key for a conversion of one message into one config.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConvertKey {
    pub chat_id: i64,
    pub message_id: i64,
    pub config: String,
}

impl ConvertKey {
    /// Build a key from an owned or borrowed config id.
    #[must_use]
    pub fn new(chat_id: i64, message_id: i64, config: impl Into<String>) -> Self {
        Self {
            chat_id,
            message_id,
            config: config.into(),
        }
    }
}

/// The in-flight or resolved conversion state for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertState {
    /// A request is outstanding; do not re-request until it resolves.
    Pending(u64),
    /// A successful conversion with the converted text and the accepted seq.
    Done(String, u64),
    /// The conversion failed (timeout, binary error, too large) and may be retried.
    Failed,
}

/// A single cache entry for one message+config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertEntry {
    pub state: ConvertState,
    pub show_original: bool,
}

impl ConvertEntry {
    #[must_use]
    pub fn pending(seq: u64) -> Self {
        Self {
            state: ConvertState::Pending(seq),
            show_original: false,
        }
    }
}

/// A bounded FIFO cache of conversion state, one entry per message+config.
/// Oldest-inserted entries are evicted first (never the newest).
#[derive(Debug)]
pub struct ConvertCache {
    map: HashMap<ConvertKey, ConvertEntry>,
    order: VecDeque<ConvertKey>,
    cap: usize,
}

impl ConvertCache {
    #[must_use]
    pub fn with_cap(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    #[must_use]
    pub fn get(&self, key: &ConvertKey) -> Option<&ConvertEntry> {
        self.map.get(key)
    }

    pub fn get_mut(&mut self, key: &ConvertKey) -> Option<&mut ConvertEntry> {
        self.map.get_mut(key)
    }

    /// Insert or update `entry` at `key`, refreshing recency and evicting the
    /// oldest entry beyond the cap.
    pub fn insert(&mut self, key: ConvertKey, entry: ConvertEntry) {
        self.order.retain(|k| k != &key);
        self.map.insert(key.clone(), entry);
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    /// Drop every entry for `message_id` (in any config). Hooked into the same
    /// sites that evict translations on message edit/delete.
    pub fn evict_message(&mut self, chat_id: i64, message_id: i64) {
        self.map
            .retain(|k, _| k.chat_id != chat_id || k.message_id != message_id);
        self.order
            .retain(|k| k.chat_id != chat_id || k.message_id != message_id);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_cjk_detects_han_and_rejects_latin() {
        assert!(contains_cjk("hello \u{4e2d}\u{6587}"));
        assert!(contains_cjk("\u{7b80}\u{4f53}\u{5b57}"));
        assert!(contains_cjk("\u{5eb7}\u{7199}"));
        // Extension A and Compatibility Ideographs blocks.
        assert!(contains_cjk("\u{3400}"));
        assert!(contains_cjk("\u{F900}"));
        assert!(!contains_cjk("plain latin"));
        assert!(!contains_cjk("12345"));
        assert!(!contains_cjk(""));
        assert!(!contains_cjk("cafe\u{0301}"));
    }

    #[test]
    fn opencc_configs_allowlist_only() {
        assert_eq!(OPENCC_CONFIGS.len(), 10);
        for (id, label) in OPENCC_CONFIGS {
            assert!(!id.is_empty());
            assert!(!label.is_empty());
            assert!(is_opencc_config(id));
        }
        assert!(!is_opencc_config("bogus"));
        assert!(!is_opencc_config(""));
        assert!(is_opencc_config(DEFAULT_OPENCC_CONFIG));
        // Every id must be a bare filename stem (no `.json`) for `-c <id>.json`.
        for (id, _) in OPENCC_CONFIGS {
            assert!(!id.contains('.'));
        }
    }

    #[test]
    fn opencc_rejects_oversized_input() {
        let big = "x".repeat(MAX_INPUT_BYTES + 1);
        let job = ConvertJob {
            config: "s2t".to_string(),
            input: big,
            seq: 1,
        };
        let outcome = run_job(&|_, _| Ok("y".to_string()), job);
        assert!(outcome.result.is_err());
        // At exactly the cap it is accepted.
        let ok = "x".repeat(MAX_INPUT_BYTES);
        let job = ConvertJob {
            config: "s2t".to_string(),
            input: ok,
            seq: 2,
        };
        let outcome = run_job(&|_, _| Ok("y".to_string()), job);
        assert_eq!(outcome.result.unwrap(), "y".to_string());
    }

    #[test]
    fn opencc_timeout_kills_child() {
        // A fake slow command (`sleep`) must be killed once the deadline passes.
        let mut cmd = Command::new("sleep");
        cmd.arg("5")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let start = Instant::now();
        let res = run_command(cmd, "", Duration::from_millis(100));
        assert!(res.is_err(), "sleep must be killed on timeout");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "the timeout must not wait for sleep to finish"
        );
    }

    #[test]
    fn opencc_submit_never_blocks_when_full() {
        // A runner that blocks keeps the worker busy so the job queue fills.
        let runner: ConvertRunner = Box::new(|_, _| {
            std::thread::sleep(Duration::from_millis(200));
            Ok("y".to_string())
        });
        let svc = OpenccService::with_runner(runner);
        let mut submitted = 0usize;
        // Never blocks: every call returns. Some must fail once the queue is full.
        for seq in 0..(JOB_CAPACITY + 10) {
            let job = ConvertJob {
                config: "s2t".to_string(),
                input: "x".to_string(),
                seq: seq as u64,
            };
            if svc.submit(job) {
                submitted += 1;
            }
        }
        assert!(
            submitted < JOB_CAPACITY + 10,
            "submitting past the queue cap must eventually return false"
        );
        // Availability came back pre-resolved without a probe.
        assert_eq!(svc.availability(), Availability::Available);
    }

    #[test]
    fn opencc_real_binary_converts_when_installed() {
        // This conversion test is skipped (returns early) when opencc is absent and no
        // FUZZYGRAM_OPENCC override is set.
        let has_env = std::env::var("FUZZYGRAM_OPENCC").is_ok();
        let on_path = Command::new("opencc")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_env && !on_path {
            return;
        }
        let out = run_opencc("s2t", "\u{4e2d}\u{6587}").expect("opencc must convert");
        // Convert a clearly-different pair: U+540E (simplified) becomes U+5F8C (traditional).
        assert_eq!(
            run_opencc("s2t", "\u{540e}").unwrap(),
            "\u{5f8c}".to_string()
        );
        assert!(!out.is_empty());
    }

    #[test]
    fn convert_cache_is_bounded_fifo_and_evicts_by_message() {
        let mut cache = ConvertCache::with_cap(3);
        cache.insert(ConvertKey::new(1, 10, "s2t"), ConvertEntry::pending(1));
        cache.insert(ConvertKey::new(1, 11, "s2t"), ConvertEntry::pending(2));
        cache.insert(ConvertKey::new(1, 12, "s2t"), ConvertEntry::pending(3));
        assert_eq!(cache.len(), 3);
        // Over the cap evicts the oldest.
        cache.insert(ConvertKey::new(1, 13, "s2t"), ConvertEntry::pending(4));
        assert_eq!(cache.len(), 3);
        assert!(cache.get(&ConvertKey::new(1, 10, "s2t")).is_none());
        assert!(cache.get(&ConvertKey::new(1, 13, "s2t")).is_some());
        // evict_message removes every config for that message.
        cache.insert(ConvertKey::new(1, 13, "t2s"), ConvertEntry::pending(5));
        cache.evict_message(1, 13);
        assert!(cache.get(&ConvertKey::new(1, 13, "s2t")).is_none());
        assert!(cache.get(&ConvertKey::new(1, 13, "t2s")).is_none());
        assert!(cache.get(&ConvertKey::new(1, 12, "s2t")).is_some());
    }
}
