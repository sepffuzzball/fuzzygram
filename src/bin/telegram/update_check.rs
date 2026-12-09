//! In-app update check against GitHub Releases via the system `curl`.
//!
//! This module owns the pinned `curl` argument vector, the pure release-parse and
//! version-comparison logic, the day-gate [`check_due`] schedule, and a bounded
//! worker service that runs the `curl` child off the UI thread. Nothing here
//! renders; the host wires the service into Settings and the notice banner.
//!
//! The binary is located exactly like `opencc` (see
//! [`crate::telegram::opencc`]): an explicit `FUZZYGRAM_CURL` env-var override
//! wins only when it names an absolute path, otherwise `curl` is resolved through
//! `PATH` by `Command`. It is never invoked through a shell and takes only the
//! allowlisted flags below. On Windows the child is spawned with
//! `CREATE_NO_WINDOW` so no console flashes.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

/// Hard deadline for a single `curl` child; on expiry the child is killed and
/// reaped so no zombie is left behind.
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(20);

/// Cap on the downloaded release body, in bytes. A larger response is rejected
/// (an error outcome) rather than truncated, so a release is never mis-parsed.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Bound on queued, not-yet-started check jobs in the worker channel. One at a
/// time: the app never submits a second check while one is pending.
const JOB_CAPACITY: usize = 1;

/// Bound on queued, not-yet-drained check results in the worker channel.
const RESULT_CAPACITY: usize = 1;

/// Seconds in one day; the schedule only runs an auto-check once per day.
const DAY_SECS: u64 = 24 * 60 * 60;

/// The repository against which updates are checked (owner/repo, no scheme).
const REPO: &str = "sepffuzzball/fuzzygram";

/// The exact prefix a release `html_url` must start with to be trusted.
const RELEASE_URL_PREFIX: &str = "https://github.com/sepffuzzball/fuzzygram/releases/";

/// The pinned `curl` argument vector for one latest-release request. Everything
/// is passed as separate args (never a shell); body size and scheme are locked
/// down so a slow or oversized reply cannot stall the app.
#[must_use]
pub fn curl_args() -> Vec<String> {
    vec![
        "-fsSL".to_string(),
        "--proto".to_string(),
        "=https".to_string(),
        "--proto-redir".to_string(),
        "=https".to_string(),
        "--max-time".to_string(),
        "15".to_string(),
        "--max-filesize".to_string(),
        MAX_BODY_BYTES.to_string(),
        "-H".to_string(),
        "Accept: application/vnd.github+json".to_string(),
        "-H".to_string(),
        format!("User-Agent: fuzzygram/{}", env!("CARGO_PKG_VERSION")),
        format!("https://api.github.com/repos/{REPO}/releases/latest"),
    ]
}

/// Resolve the trusted `curl` binary. An absolute `FUZZYGRAM_CURL` override wins;
/// otherwise `"curl"` is returned and resolved through `PATH` by `Command`.
fn curl_path() -> String {
    if let Ok(p) = std::env::var("FUZZYGRAM_CURL") {
        let p = p.trim();
        if !p.is_empty() && Path::new(p).is_absolute() {
            return p.to_string();
        }
    }
    "curl".to_string()
}

/// Build the `curl` command with the pinned args and stdio. On Windows the child
/// is created without a console window.
fn curl_command() -> Command {
    let mut cmd = Command::new(curl_path());
    cmd.args(curl_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Spawn the `curl` child with a hard `UPDATE_TIMEOUT`, read at most
/// `MAX_BODY_BYTES` from stdout (on a helper thread), and return the body as
/// UTF-8. A nonzero exit, timeout, too-large response, or non-UTF-8 output is an
/// error. The child is killed and reaped on timeout so no zombie is left.
fn run_curl() -> Result<String, String> {
    let mut child = curl_command().spawn().map_err(|e| format!("spawn: {e}"))?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(so) = stdout {
            // Read at most one byte over the cap to detect an oversized body.
            let _ = so.take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + UPDATE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err("update check timed out".to_string());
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
        Err(_) => return Err("update stdout read failed".to_string()),
    };
    if !status.success() {
        return Err(format!("curl exited {}", status.code().unwrap_or(-1)));
    }
    if bytes.len() > MAX_BODY_BYTES {
        return Err("update response too large".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "update response is not UTF-8".to_string())
}

/// Parse `tag` into a strict `MAJOR.MINOR.PATCH` tuple of `u64`. A leading `v`
/// is stripped; anything else (a `-suffix`, a missing/extra part, a non-numeric
/// part) yields `None` and is ignored by the caller.
fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let s = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = s.split('.');
    let maj = parts.next()?.parse::<u64>().ok()?;
    let min = parts.next()?.parse::<u64>().ok()?;
    let pat = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((maj, min, pat))
}

/// Whether `url` is a trusted release page: it must start with
/// [`RELEASE_URL_PREFIX`] and contain no whitespace or control characters (so it
/// is safe to hand to `ctx.open_url` unvalidated).
fn valid_release_url(url: &str) -> bool {
    url.starts_with(RELEASE_URL_PREFIX) && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The outcome of an update check. Never logs the response body or URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The latest released version is not newer than the running version.
    UpToDate,
    /// A newer released version exists. `url` is the validated release page.
    Available { version: String, url: String },
    /// The check could not complete (spawn/timeout/nonzero exit/too large/bad
    /// JSON); the caller backs off before retrying.
    Failed,
}

/// Pure parse of a GitHub Releases `latest` body against `current`. Skips
/// drafts/prereleases and any release whose tag or URL is not usable; rejects an
/// oversized or malformed body as [`UpdateOutcome::Failed`]. Numeric comparison
/// only, never a string compare on the tag.
#[must_use]
pub fn parse_release(body: &str, current: &str) -> UpdateOutcome {
    if body.len() > MAX_BODY_BYTES {
        return UpdateOutcome::Failed;
    }
    let value: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return UpdateOutcome::Failed,
    };
    let draft = value
        .get("draft")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let prerelease = value
        .get("prerelease")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if draft || prerelease {
        return UpdateOutcome::UpToDate;
    }
    let Some(tag) = value.get("tag_name").and_then(|v| v.as_str()) else {
        return UpdateOutcome::UpToDate;
    };
    let Some(tag_ver) = parse_version(tag) else {
        return UpdateOutcome::UpToDate;
    };
    let Some(url) = value
        .get("html_url")
        .and_then(|v| v.as_str())
        .filter(|s| valid_release_url(s))
    else {
        return UpdateOutcome::UpToDate;
    };
    let Some(cur_ver) = parse_version(current) else {
        return UpdateOutcome::UpToDate;
    };
    if tag_ver > cur_ver {
        UpdateOutcome::Available {
            version: tag.to_string(),
            url: url.to_string(),
        }
    } else {
        UpdateOutcome::UpToDate
    }
}

/// Resolve a runner result into an outcome. A runner error is always `Failed`;
/// otherwise the body is handed to [`parse_release`].
fn outcome_from_run(run: Result<String, String>, current: &str) -> UpdateOutcome {
    match run {
        Ok(body) => parse_release(&body, current),
        Err(_) => UpdateOutcome::Failed,
    }
}

/// The pure auto-check schedule gate. `enabled` must be true and at least one of
/// the following must hold: never checked (`last_checked_unix == 0`), the daily
/// window has elapsed (`now_unix >= last_checked_unix + 86400`), or the stored
/// timestamp is in the future by more than a day (clock rollback), which must
/// not lock the app out.
#[must_use]
pub fn check_due(enabled: bool, last_checked_unix: u64, now_unix: u64) -> bool {
    enabled
        && (last_checked_unix == 0
            || now_unix >= last_checked_unix.saturating_add(DAY_SECS)
            || last_checked_unix > now_unix.saturating_add(DAY_SECS))
}

/// The persisted update-check preferences, keyed by the host as `telegram_updates`.
/// Fields are `#[serde(default)]` so a document written before a field existed,
/// or missing it, falls back to the historical default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatePrefs {
    /// Whether automatic checks are enabled.
    pub enabled: bool,
    /// Unix seconds of the last successful check (0 = never checked).
    pub last_checked_unix: u64,
    /// A released version the user dismissed; the notice is not shown again for it.
    pub dismissed_version: Option<String>,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            last_checked_unix: 0,
            dismissed_version: None,
        }
    }
}

impl UpdatePrefs {
    /// Serialize to canonical JSON for the host to persist.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Parse from JSON, failing closed. An invalid document returns
    /// [`Self::default`] together with a path-free error message.
    #[must_use]
    pub fn from_json(json: &str) -> (UpdatePrefs, Option<String>) {
        match serde_json::from_str::<UpdatePrefs>(json) {
            Ok(prefs) => (prefs, None),
            Err(err) => (
                UpdatePrefs::default(),
                Some(format!("invalid update settings: {err}")),
            ),
        }
    }
}

/// The running version, used for comparison and for the weak Settings label.
#[must_use]
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Whether a non-empty env-var value disables the in-app update check. Reads the
/// raw value (e.g. from `FUZZYGRAM_DISABLE_UPDATE_CHECK`); an empty/unset value
/// enables the check.
#[must_use]
pub fn env_check_disabled(env_value: Option<&str>) -> bool {
    env_value.map(|v| !v.is_empty()).unwrap_or(false)
}

/// The execution seam: a closure that returns the release body (or an error).
/// The production runner spawns `curl`; tests inject a fake closure.
pub type CheckRunner = Box<dyn Fn() -> Result<String, String> + Send + Sync>;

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

const FLIGHT_IDLE: u8 = 0;
const FLIGHT_BUSY: u8 = 1;

/// A lazily-handled, single-threaded update-check service. One worker thread is
/// spawned at construction; it serves at most one check at a time. `submit` uses
/// `try_send` and never blocks; the host drains results once per frame via
/// `try_recv`. Non-blocking in-flight state is cached in an [`AtomicU8`].
pub struct UpdateCheckService {
    tx: SyncSender<()>,
    rx: Receiver<UpdateOutcome>,
    flight: Arc<AtomicU8>,
    wake: WakeHandle,
    #[cfg(test)]
    runner: Arc<Mutex<CheckRunner>>,
}

impl UpdateCheckService {
    /// Build the real service backed by the system `curl`.
    #[must_use]
    pub fn new() -> Self {
        Self::build(Box::new(run_curl))
    }

    /// Build a service backed by a fake runner, for tests that must not depend on
    /// `curl` being installed or on the network.
    #[cfg(test)]
    #[must_use]
    pub fn with_runner(runner: CheckRunner) -> Self {
        Self::build(runner)
    }

    fn build(runner: CheckRunner) -> Self {
        let flight = Arc::new(AtomicU8::new(FLIGHT_IDLE));
        let wake = Arc::new(Mutex::new(None));
        let runner = Arc::new(Mutex::new(runner));
        let (tx, rx) = spawn_worker(runner.clone(), wake.clone(), flight.clone());
        Self {
            tx,
            rx,
            flight,
            wake,
            #[cfg(test)]
            runner,
        }
    }

    /// Swap the runner (used by tests only; nothing is in flight at construction).
    #[cfg(test)]
    pub fn set_runner(&self, runner: CheckRunner) {
        if let Ok(mut guard) = self.runner.lock() {
            *guard = runner;
        }
    }

    /// Submit a check. Returns `false` (never blocks) when one is already in
    /// flight or the bounded queue is full. The daily schedule gate is the
    /// caller's concern; this only respects the in-flight guard.
    pub fn submit(&self) -> bool {
        if self
            .flight
            .compare_exchange(FLIGHT_IDLE, FLIGHT_BUSY, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        if self.tx.try_send(()).is_ok() {
            true
        } else {
            self.flight.store(FLIGHT_IDLE, Ordering::SeqCst);
            false
        }
    }

    /// Whether a check is in flight (or its result is pending). Read without
    /// blocking; used to disable the "Check now" button.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.flight.load(Ordering::SeqCst) == FLIGHT_BUSY
    }

    /// Drain at most one result without blocking.
    pub fn try_recv(&self) -> Option<UpdateOutcome> {
        self.rx.try_recv().ok()
    }

    /// Install the egui context used to wake the UI when a result lands.
    pub fn set_wake(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.wake.lock() {
            *guard = Some(ctx);
        }
    }
}

fn spawn_worker(
    runner: Arc<Mutex<CheckRunner>>,
    wake: WakeHandle,
    flight: Arc<AtomicU8>,
) -> (SyncSender<()>, Receiver<UpdateOutcome>) {
    let (tx, rx) = sync_channel::<()>(JOB_CAPACITY);
    let (out_tx, out_rx) = sync_channel::<UpdateOutcome>(RESULT_CAPACITY);
    std::thread::spawn(move || {
        while let Ok(()) = rx.recv() {
            let run = match runner.lock() {
                Ok(guard) => guard(),
                Err(_) => Err("update runner poisoned".to_string()),
            };
            let outcome = outcome_from_run(run, env!("CARGO_PKG_VERSION"));
            // The result must never be lost, so block (bounded) rather than drop;
            // the host drains one per frame, so the worker pauses on backpressure.
            let _ = out_tx.send(outcome);
            flight.store(FLIGHT_IDLE, Ordering::SeqCst);
            request_repaint(&wake);
        }
    });
    (tx, out_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURRENT: &str = "0.1.3";

    fn release_json(tag: &str, url: &str, draft: bool, prerelease: bool) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"{url}","draft":{draft},"prerelease":{prerelease}}}"#
        )
    }

    #[test]
    fn curl_args_exact() {
        let args = curl_args();
        assert_eq!(
            args,
            vec![
                "-fsSL",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-time",
                "15",
                "--max-filesize",
                "1048576",
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                "User-Agent: fuzzygram/0.1.3",
                "https://api.github.com/repos/sepffuzzball/fuzzygram/releases/latest",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn oversized_body_reports_failed() {
        let big = "x".repeat(MAX_BODY_BYTES + 1);
        assert_eq!(parse_release(&big, CURRENT), UpdateOutcome::Failed);
    }

    #[test]
    fn runner_failure_reports_failed() {
        assert_eq!(
            outcome_from_run(Err("boom".to_string()), CURRENT),
            UpdateOutcome::Failed
        );
    }

    #[test]
    fn parse_release_newer_is_available() {
        let body = release_json(
            "v0.2.0",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0",
            false,
            false,
        );
        assert_eq!(
            parse_release(&body, CURRENT),
            UpdateOutcome::Available {
                version: "v0.2.0".to_string(),
                url: "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0".to_string(),
            }
        );
    }

    #[test]
    fn parse_release_same_or_older_is_up_to_date() {
        let body = release_json(
            "v0.1.3",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.1.3",
            false,
            false,
        );
        assert_eq!(parse_release(&body, CURRENT), UpdateOutcome::UpToDate);
        let older = release_json(
            "v0.0.9",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.0.9",
            false,
            false,
        );
        assert_eq!(parse_release(&older, CURRENT), UpdateOutcome::UpToDate);
    }

    #[test]
    fn parse_release_skips_draft_and_prerelease() {
        let draft = release_json(
            "v9.9.9",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v9.9.9",
            true,
            false,
        );
        assert_eq!(parse_release(&draft, CURRENT), UpdateOutcome::UpToDate);
        let pre = release_json(
            "v9.9.9",
            "https://github.com/sepffuzzball/fuzzygram/releases/tag/v9.9.9",
            false,
            true,
        );
        assert_eq!(parse_release(&pre, CURRENT), UpdateOutcome::UpToDate);
    }

    #[test]
    fn parse_release_rejects_bad_tag() {
        // Suffix version must be ignored.
        let suffix = r#"{"tag_name":"v1.0.0-beta","html_url":"https://github.com/sepffuzzball/fuzzygram/releases/tag/v1.0.0-beta","draft":false,"prerelease":false}"#;
        assert_eq!(parse_release(suffix, CURRENT), UpdateOutcome::UpToDate);
        // Two-part tag must be ignored.
        let two = r#"{"tag_name":"v1.0","html_url":"https://github.com/sepffuzzball/fuzzygram/releases/tag/v1.0","draft":false,"prerelease":false}"#;
        assert_eq!(parse_release(two, CURRENT), UpdateOutcome::UpToDate);
        // Non-numeric patch must be ignored.
        let nonnum = r#"{"tag_name":"v1.0.x","html_url":"https://github.com/sepffuzzball/fuzzygram/releases/tag/v1.0.x","draft":false,"prerelease":false}"#;
        assert_eq!(parse_release(nonnum, CURRENT), UpdateOutcome::UpToDate);
    }

    #[test]
    fn parse_release_rejects_foreign_url() {
        let body = release_json(
            "v0.2.0",
            "https://example.com/releases/tag/v0.2.0",
            false,
            false,
        );
        assert_eq!(parse_release(&body, CURRENT), UpdateOutcome::UpToDate);
        // A URL with a space is rejected too.
        let spaced = r#"{"tag_name":"v0.2.0","html_url":"https://github.com/sepffuzzball/fuzzygram/releases/tag/v0.2.0 extra","draft":false,"prerelease":false}"#;
        assert_eq!(parse_release(spaced, CURRENT), UpdateOutcome::UpToDate);
    }

    #[test]
    fn check_due_schedule() {
        // Disabled never checks.
        assert!(!check_due(false, 0, 1));
        // Never checked is due.
        assert!(check_due(true, 0, 1));
        // Within the day window is not due.
        let start = 1_000u64;
        assert!(!check_due(true, start, start + DAY_SECS - 1));
        assert!(check_due(true, start, start + DAY_SECS));
        // Clock rollback by more than a day is due (must not lock out). Avoid
        // u64 underflow by moving the stored timestamp far into the future.
        let far_future = 2 * DAY_SECS;
        assert!(check_due(true, far_future, 0));
        assert!(!check_due(true, far_future, DAY_SECS));
    }

    #[test]
    fn check_due_saturates_on_huge_timestamp() {
        // A corrupted `last_checked_unix` near u64::MAX must not panic on the
        // `+ DAY_SECS` added in the schedule (the debug build would overflow).
        // Saturated add means the stored timestamp is still considered far in the
        // future relative to now, so the clock-rollback branch fires -> due.
        assert!(check_due(true, u64::MAX, 1_700_000_000));
        // And the mirrored direction: a near-MAX `now` compared against a real
        // past check is still a legal, non-panicking comparison -> due (the rollback
        // branch never arms something impossible).
        assert!(check_due(true, 1_700_000_000, u64::MAX));
        // The saturated arithmetic must not change the normal (non-close-to-max)
        // outcomes either.
        assert!(!check_due(true, 1_700_000_000, 1_700_000_000));
        assert!(!check_due(false, u64::MAX, 1_700_000_000));
    }
}
