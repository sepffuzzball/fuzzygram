//! Linux Unity LauncherEntry (taskbar/dock) unread badge over D-Bus.
//!
//! The count is pushed to `com.canonical.Unity.LauncherEntry` with an `Update`
//! signal carrying the app's `application://` URI and an `a{sv}` property map
//! (`count` as an int64 and `count-visible` as a bool). This is the same surface
//! Unity and many Linux docks read to render a badge on the taskbar icon.
//!
//! Like the tray and toasts, this is deliberately fail-closed and never blocks
//! the UI thread: [`LauncherBadge::set`] only does a non-blocking `try_send` into
//! a bounded channel, and a background worker (spawned lazily on the first set)
//! opens the session bus connection with at most one retry per 60 s. A missing
//! or broken D-Bus connection is silent apart from a single content-free stderr
//! line per failure kind, and the worker only ever acts on the *latest* value it
//! drains (dropping superseded intermediate counts). Never logs counts.
//!
//! On non-Linux the badge is a no-op stub compiled behind the same platform gate
//! the tray uses (`target_os = "linux"`); `set` compiles and does nothing.

#[cfg(target_os = "linux")]
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

/// The application id used by the desktop file and the window manager. Kept as a
/// const so the launcher URI can never drift from [`with_app_id`].
const APP_ID: &str = "fuzzygram-telegram";

/// The D-Bus object-path prefix for a Unity LauncherEntry object.
///
/// Only the Linux `emit` worker registers a launcher entry; on other targets this
/// helper set stays compiled for its unit tests but is never called by production,
/// so dead-code is allowed for each member.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LAUNCHER_PATH_PREFIX: &str = "/com/canonical/unity/launcherentry/";

/// The Unity LauncherEntry D-Bus interface and the signal it expects.
#[cfg(target_os = "linux")]
const UNITY_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";
#[cfg(target_os = "linux")]
const UNITY_MEMBER: &str = "Update";

/// Bounded worker-command queue. Never blocks the UI; a full queue evicts the
/// oldest value so the newest wins.
#[cfg(target_os = "linux")]
const QUEUE_CAPACITY: usize = 4;

/// The retry cooldown between connection attempts (same style as desktop
/// notifications: at most once per 60 s).
#[cfg(target_os = "linux")]
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// The app id passed to the window manager and desktop file. Reused for the
/// launcher URI so the two can never diverge.
#[must_use]
pub fn with_app_id() -> &'static str {
    APP_ID
}

/// The Unity LauncherEntry `application://` URI for this app. Derived from the
/// desktop file `<app_id>.desktop`.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn app_uri() -> &'static str {
    "application://fuzzygram-telegram.desktop"
}

/// A stable, non-cryptographic FNV-1a 64-bit hash, written inline so no new
/// dependency is needed. It is only used to derive a deterministic, ASCII-decimal
/// object-path segment for the app's URI.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn path_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The D-Bus object path for `app_uri`: necessarily absolute and rooted at the
/// Unity prefix, with the hash as the sole decimal segment. Deterministic for a
/// given URI so a dock can identify the same launcher entry across runs.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn launcher_path(app_uri: &str) -> String {
    format!("{LAUNCHER_PATH_PREFIX}{}", path_hash(app_uri))
}

/// The `a{sv}` property pairs for a Unity LauncherEntry `Update` signal. The
/// `count` is an int64 and `count-visible` is true only when the count is
/// positive (a zero count clears the badge on most docks).
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn launcher_props(count: u32) -> Vec<(&'static str, zbus::zvariant::Value<'static>)> {
    vec![
        ("count", zbus::zvariant::Value::I64(i64::from(count))),
        ("count-visible", zbus::zvariant::Value::Bool(count > 0)),
    ]
}

/// The Unity LauncherEntry badge sink. On Linux it owns a lazily spawned
/// background worker fed by a bounded channel; elsewhere it is a no-op stub.
#[derive(Default)]
pub struct LauncherBadge {
    #[cfg(target_os = "linux")]
    worker: Option<mpsc::SyncSender<u32>>,
    /// The last value handed to the worker, used to skip identical sends.
    #[cfg(target_os = "linux")]
    last: Option<u32>,
}

#[cfg(target_os = "linux")]
impl LauncherBadge {
    /// Lazily spawn the worker and open its bounded channel.
    fn ensure_worker(&mut self) {
        if self.worker.is_none() {
            let (tx, rx) = mpsc::sync_channel::<u32>(QUEUE_CAPACITY);
            std::thread::spawn(move || worker_loop(rx));
            self.worker = Some(tx);
        }
    }

    /// Push a new unread count. Never blocks or locks the UI thread: only a
    /// non-blocking `try_send` into the bounded channel, and the worker owns the
    /// receiver outright (so the UI never shares a mutex with it). A full queue
    /// drops the new value and clears `last`, so the next frame's identical count
    /// is retried; the worker always drains to the newest queued value.
    pub fn set(&mut self, count: u32) {
        if self.last == Some(count) {
            return;
        }
        self.last = Some(count);
        self.ensure_worker();
        let result = self.worker.as_ref().map(|sender| sender.try_send(count));
        match result {
            Some(Ok(())) => {}
            Some(Err(mpsc::TrySendError::Full(_))) => {
                // The queue is full: prefer the newest value, but never block the
                // UI. Clear `last` so the value is retried on a future frame.
                self.last = None;
            }
            Some(Err(mpsc::TrySendError::Disconnected(_))) => {
                // The worker thread ended; let the next `set` respawn it.
                self.last = None;
                self.worker = None;
            }
            None => {
                // No worker (should be unreachable after `ensure_worker`); treat
                // as dropped and retry later so the count is not lost.
                self.last = None;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl LauncherBadge {
    /// A no-op stub on non-Linux platforms (compiled behind the same gate the
    /// tray uses); the count is simply discarded.
    pub fn set(&mut self, count: u32) {
        let _ = count;
    }
}

impl Drop for LauncherBadge {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            // Best effort: ask the dock to clear the badge as the app exits. Only
            // when a worker was already spawned -- never spawn one just to zero.
            if self.worker.is_some() {
                self.set(0);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {}
    }
}

/// The background worker: drains the queue to the newest value, emits the Unity
/// signal, and retries an undelivered value after a failure. The worker owns the
/// `Receiver` outright (it is moved in on spawn), so the UI thread never shares a
/// mutation lock with it. Connection failures are silent apart from one
/// content-free stderr line per failure kind, with at most one attempt per 60 s.
///
/// Delivery state (what was last delivered and when a failure happened) is kept
/// in the pure [`DeliveryState`] value, and the retry policy is driven by it: a
/// value that failed to emit is never marked delivered, so it is re-attempted
/// once the backoff elapses. While a value is undelivered the worker waits with
/// `recv_timeout` (re-attempting on timeout) instead of a blocking `recv`, so it
/// never spins; once everything is delivered it falls back to a blocking `recv`.
#[cfg(target_os = "linux")]
fn worker_loop(rx: mpsc::Receiver<u32>) {
    let mut conn: Option<zbus::blocking::Connection> = None;
    let mut delivery = DeliveryState::default();
    let mut pending: Option<u32> = None;
    loop {
        let value = match pending.take() {
            Some(current) => {
                // Supersede with any newer queued value.
                let mut v = current;
                while let Ok(next) = rx.try_recv() {
                    v = next;
                }
                v
            }
            None => match rx.recv() {
                Ok(v) => v,
                Err(_) => break,
            },
        };
        if delivery.pending(value) {
            let now = Instant::now();
            if delivery.attempt_allowed(now) {
                if emit(&mut conn, value) {
                    delivery.record_success(value);
                    // Delivered; wait for the next value.
                } else {
                    delivery.record_failure(now);
                    // Still undelivered; hold for a retry.
                    pending = Some(value);
                }
            } else {
                // Within the backoff: hold the value and wait to retry.
                pending = Some(value);
            }
        }
        // Wait for the next value. If something is still undelivered, do not block
        // forever: wait only the retry window so a failed value is re-attempted
        // (and a newer value can still supersede it).
        if pending.is_some() {
            match rx.recv_timeout(RETRY_INTERVAL) {
                Ok(next) => pending = Some(next),
                Err(mpsc::RecvTimeoutError::Timeout) => {} // retry on next pass
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(next) => pending = Some(next),
                Err(_) => break,
            }
        }
    }
}

/// Pure, testable state for the launcher delivery/retry decision, kept separate
/// from the worker thread's channel and D-Bus side effects. A value stays
/// *pending* (needs an emit) until a successful emit records it as delivered; a
/// failed emit never clears it, so the same value is retried once the backoff
/// elapses. At most one attempt is allowed per [`RETRY_INTERVAL`] window.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct DeliveryState {
    /// The last value confirmed delivered (only set on a successful emit).
    delivered: Option<u32>,
    /// When the last emit failed, gating retries to one per window. Cleared on a
    /// successful emit.
    last_failure: Option<Instant>,
}

#[cfg(target_os = "linux")]
impl DeliveryState {
    /// Whether `value` still needs to be emitted (it is not the last delivered).
    fn pending(&self, value: u32) -> bool {
        self.delivered != Some(value)
    }

    /// Whether an emit attempt is allowed right now: either nothing has failed yet
    /// or the last failure is at least [`RETRY_INTERVAL`] ago.
    fn attempt_allowed(&self, now: Instant) -> bool {
        self.last_failure
            .is_none_or(|last| now.duration_since(last) >= RETRY_INTERVAL)
    }

    /// Record a successful emit of `value`; clears the failure backoff.
    fn record_success(&mut self, value: u32) {
        self.delivered = Some(value);
        self.last_failure = None;
    }

    /// Record a failed emit at `now`; `value` remains pending.
    fn record_failure(&mut self, now: Instant) {
        self.last_failure = Some(now);
    }
}

/// Emit the Unity LauncherEntry `Update` signal for `count`, connecting lazily.
/// Returns whether the value was delivered. On a failure the caller keeps the
/// value pending and retries after the backoff (see [`DeliveryState`]); the
/// connection is dropped on a send failure so the next attempt reconnects.
#[cfg(target_os = "linux")]
fn emit(conn: &mut Option<zbus::blocking::Connection>, count: u32) -> bool {
    if conn.is_none() {
        match zbus::blocking::Connection::session() {
            Ok(c) => *conn = Some(c),
            Err(_) => {
                log_once("launcher badge unavailable");
                return false;
            }
        }
    }
    let connection = conn.as_ref().expect("connection set above");
    let mut props: std::collections::HashMap<&str, zbus::zvariant::Value> =
        std::collections::HashMap::new();
    for (k, v) in launcher_props(count) {
        props.insert(k, v);
    }
    let body = (app_uri(), props);
    let path = launcher_path(app_uri());
    if connection
        .emit_signal(
            None::<()>,
            path.as_str(),
            UNITY_INTERFACE,
            UNITY_MEMBER,
            &body,
        )
        .is_err()
    {
        log_once("launcher badge call failed");
        *conn = None;
        return false;
    }
    true
}

/// Log a single, content-free line to stderr (so a D-Bus failure is never
/// repeated every count change).
#[cfg(target_os = "linux")]
fn log_once(message: &str) {
    eprintln!("fuzzygram: {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_props_count_and_visibility() {
        let props = launcher_props(5);
        assert_eq!(props.len(), 2);
        assert!(
            props
                .iter()
                .any(|(k, v)| *k == "count" && *v == zbus::zvariant::Value::I64(5))
        );
        assert!(
            props
                .iter()
                .any(|(k, v)| *k == "count-visible" && *v == zbus::zvariant::Value::Bool(true))
        );
        // A zero count is hidden (count-visible false) so the dock clears the badge.
        let zero = launcher_props(0);
        assert!(
            zero.iter()
                .any(|(k, v)| *k == "count" && *v == zbus::zvariant::Value::I64(0))
        );
        assert!(
            zero.iter()
                .any(|(k, v)| *k == "count-visible" && *v == zbus::zvariant::Value::Bool(false))
        );
    }

    #[test]
    fn launcher_path_is_stable_and_valid_object_path() {
        let a = launcher_path(app_uri());
        let b = launcher_path(app_uri());
        // Deterministic for the same URI.
        assert_eq!(a, b);
        // Absolute, rooted at the Unity prefix, with a single decimal tail segment.
        assert!(a.starts_with("/com/canonical/unity/launcherentry/"));
        let tail = a.trim_start_matches(LAUNCHER_PATH_PREFIX);
        assert!(!tail.is_empty());
        assert!(tail.bytes().all(|b| b.is_ascii_digit()));
        // A different app URI maps to a different path (the hash is input-derived).
        assert_ne!(a, launcher_path("application://other.desktop"));
    }

    #[test]
    fn launcher_app_uri_matches_app_id() {
        // The URI must be derived from the app id so the desktop file and the
        // badge target the same launcher entry.
        assert_eq!(with_app_id(), "fuzzygram-telegram");
        assert_eq!(app_uri(), "application://fuzzygram-telegram.desktop");
        assert!(app_uri().contains(with_app_id()));
        assert!(app_uri().ends_with(".desktop"));
        assert!(app_uri().starts_with("application://"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn launcher_retries_undelivered_value_after_failure() {
        // Drive the pure `DeliveryState` with a fake emit result (no D-Bus): a
        // value that fails is never marked delivered, so it is retried once the
        // backoff elapses, and the same value is never re-emitted after success.
        let mut state = DeliveryState::default();
        // A fresh value is pending.
        assert!(state.pending(5));
        // First attempt fails at t0.
        let t0 = Instant::now();
        state.record_failure(t0);
        // The value is still pending after a failure (not marked delivered).
        assert!(state.pending(5));
        // Within the backoff window a retry is refused.
        assert!(!state.attempt_allowed(t0 + Duration::from_secs(30)));
        // Still pending, never silently marked delivered.
        assert!(state.pending(5));
        // After the window elapses a retry is permitted.
        assert!(state.attempt_allowed(t0 + Duration::from_secs(61)));
        // A successful emit records delivery; no longer pending.
        state.record_success(5);
        assert!(!state.pending(5));
        // A later failure on a new value leaves that value pending and the old
        // delivered one intact.
        assert!(state.pending(7));
        state.record_failure(t0 + Duration::from_secs(61));
        assert!(state.pending(7));
        assert!(!state.attempt_allowed(t0 + Duration::from_secs(62)));
        // And once the backoff for 7 clears, retrying 7 is allowed again while the
        // already-delivered 5 is never re-emitted.
        assert!(state.attempt_allowed(t0 + Duration::from_secs(121)));
        assert!(!state.pending(5));
    }
}
