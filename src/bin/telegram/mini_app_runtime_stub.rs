//! Non-Unix placeholder for the desktop Mini App runtime.
//!
//! The native viewer used to render Mini Apps (WebKitGTK / GTK3) is Unix-only. On
//! other platforms there is no viewer, so the runtime is never spawned and every
//! accessor degrades to "unavailable": this module exists purely so that
//! [`crate::telegram::session`] can keep a single, uniform API surface. The real
//! implementation lives in [`crate::telegram::mini_app_runtime`] (compiled only on
//! Unix via the `#![cfg(unix)]` inner attribute at its top).
//!
//! The session never stores a value here (`spawn_with` always errors), so the only
//! reachable behaviour is the "viewer helper not found" fail-closed note.
#![allow(dead_code)] // self-contained stand-in; mirrors the real module's public surface

use std::io;
use std::path::Path;

use serde_json::Value;

/// A normalized `scheme://host[:port]` origin. On this platform no viewer can
/// resolve an origin, so [`Origin::parse`] never yields a value and the caller
/// falls back to the "unknown" text. Kept as a real type so the session code
/// type-checks identically to the Unix build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin;

impl Origin {
    /// No viewer: never resolve an origin (the caller falls back to "unknown").
    pub fn parse(_raw: &str) -> Option<Origin> {
        None
    }

    /// Only reached if [`Origin::parse`] returned `Some`; never on this platform.
    pub fn to_string_origin(&self) -> String {
        "unknown".to_string()
    }
}

/// A reason a viewer stopped, carried by [`RuntimeState::Failed`].
#[derive(Clone, Debug)]
pub struct Failure;

/// The current readiness of a spawned runtime. Never spawned here, so it is always
/// [`RuntimeState::Closed`] (which the session treats as a terminal, no-op state).
#[derive(Clone, Debug)]
pub enum RuntimeState {
    /// The viewer exited normally or was already terminated; never drives a launch.
    Closed,
    /// The viewer stopped for a concrete reason (never populated on this platform).
    Failed(Failure),
}

/// A notable transition surfaced by [`MiniAppRuntime::pump`]. The session matches
/// only [`RuntimeEvent::BridgeMessage`] and [`RuntimeEvent::BridgeEvent`]; the
/// extra variants mirror the Unix protocol so a catch-all arm stays reachable.
#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    /// The main frame load finished (mirrors the Unix `READY` line).
    Ready {
        origin_ok: bool,
        landed: Option<Origin>,
    },
    /// Whether the injected bridge shim was detected on the main frame.
    Bridge { present: bool },
    /// A payload-free page->native bridge action was accepted and applied.
    BridgeEvent(BridgeEvent),
    /// A richer page->native bridge event carried as JSON.
    BridgeMessage(BridgeMessage),
    /// The web process terminated.
    Crash { reason: String },
    /// The viewer reported a startup failure.
    ViewerError(Failure),
    /// No `READY` arrived in time.
    Timeout,
    /// The viewer process exited (normally, code 0).
    Closed,
}

/// A bounded, payload-free page->native bridge action token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    /// The app signalled readiness; nothing is granted.
    Ready,
}

impl BridgeEvent {
    /// The fixed protocol token for this event (inverse of a Unix `type=` token).
    pub fn token(self) -> &'static str {
        "web_app_ready"
    }
}

/// A bounded page->native bridge event carried as a JSON envelope.
#[derive(Clone, Debug)]
pub struct BridgeMessage {
    /// The event name.
    pub event: String,
    /// The event's JSON payload, or `None` when payload-free or malformed.
    pub data: Option<Value>,
}

/// Result of spawning a viewer. On this platform there is never a viewer, so this
/// holds only an empty stand-in so the session can store `Option<MiniAppRuntime>`.
pub struct MiniAppRuntime;

impl MiniAppRuntime {
    /// A no-op spawn: no viewer exists, so report an error (the session treats
    /// `Err` as "no runtime", never opening a web app without a renderer).
    pub fn spawn_with(
        _id: u64,
        _url: &str,
        _expected: Origin,
        _viewer: impl AsRef<Path>,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Mini App viewer is not available on this platform",
        ))
    }

    /// Never running, so the state is always terminal.
    pub fn state(&self) -> &RuntimeState {
        &RuntimeState::Closed
    }

    /// No viewer: never report a working launch.
    pub fn is_working(&self) -> bool {
        false
    }

    /// No viewer: no failure to surface.
    pub fn failure(&self) -> Option<&Failure> {
        None
    }

    /// A no-op page->native event injection.
    pub fn receive_event(&mut self, _name: &str, _data_json: Option<&str>) -> io::Result<()> {
        Ok(())
    }

    /// Nothing is ever pumped on this platform.
    pub fn pump(&mut self) -> Vec<RuntimeEvent> {
        Vec::new()
    }

    /// Nothing to close.
    pub fn close(&mut self) {}

    /// Nothing to kill; report that no signal was needed.
    pub fn kill(&mut self) -> bool {
        false
    }
}

/// Resolve the configured viewer helper. On this platform there is no helper, so
/// the session's `viewer_binary().is_none()` fail-closed gate always fires. A
/// `#[cfg(test)]`-only override may temporarily supply a path so tests can exercise
/// the "viewer is available" path; production always resolves to `None`.
pub fn viewer_binary() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(forced) = TEST_VIEWER.with(|cell| cell.borrow().clone()) {
        return forced;
    }
    None
}

/// A `#[cfg(test)]`-only override for the resolved viewer helper (see
/// [`viewer_binary`]). Per-thread, consulted before the platform behaviour in test
/// builds only; production resolution is unchanged.
///
/// The cell holds an outer `Option` meaning "is an override installed at all". The
/// inner `Option` is the forced value: `Some(path)` forces that viewer, `None` forces
/// the viewer absent. An outer `None` (the default) means no override, so the normal
/// resolution (env var / platform) proceeds.
#[cfg(test)]
use std::cell::RefCell;
#[cfg(test)]
thread_local! {
    static TEST_VIEWER: RefCell<Option<Option<std::path::PathBuf>>> = const { RefCell::new(None) };
}

/// Restores the previous test-viewer override when dropped. Test-only.
#[cfg(test)]
pub(crate) struct TestViewerGuard(Option<Option<std::path::PathBuf>>);
#[cfg(test)]
impl Drop for TestViewerGuard {
    fn drop(&mut self) {
        TEST_VIEWER.with(|cell| cell.replace(self.0.take()));
    }
}

/// Install a test-only viewer-helper override and return a guard restoring the prior
/// value on drop. `Some(path)` sets the viewer to `path`; `None` forces the viewer
/// absent (so a test can exercise the fail-closed path even when a real helper is
/// configured). Mirrors [`crate::telegram::mini_app_runtime::set_test_viewer`] so the
/// host code can use the same seam on every platform. Test-only.
#[cfg(test)]
pub(crate) fn set_test_viewer(override_path: Option<std::path::PathBuf>) -> TestViewerGuard {
    let prev = TEST_VIEWER.with(|cell| cell.replace(Some(override_path)));
    TestViewerGuard(prev)
}
