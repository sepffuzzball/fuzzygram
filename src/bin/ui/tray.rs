//! Linux system tray (StatusNotifierItem) support for the Fuzzygram desktop
//! prototype.
//!
//! The tray is implemented with `ksni` over D-Bus. On Linux the service runs on
//! its own background thread (no async runtime on the main thread); on every other
//! platform the API compiles and reports "unsupported" so the host never hides the
//! window where there is nothing to restore it from.
//!
//! # Fail-closed contract
//!
//! [`Tray::start`] returns `Err` when there is no
//! `org.kde.StatusNotifierWatcher` on the session bus (or on a non-Linux target).
//! The host must then never minimize/close to tray — i.e. it must treat the tray
//! as unavailable and keep the window.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use serde::{Deserialize, Serialize};

/// Tray-related user preferences.
///
/// Serialized with `#[serde(default)]` and `deny_unknown_fields`, so an unknown
/// key is rejected and missing keys fall back to [`TrayPrefs::default`]. Note
/// that the **unread badge defaults to enabled** (`true`), so a pre-existing
/// stored prefs blob that lacks the field keeps the badge on rather than
/// silently hiding the title/taskbar/tray count. All other fields default to
/// `false`. [`Self::from_json`] fails *closed*: any parse error yields
/// [`Default`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TrayPrefs {
    /// Whether the tray icon is enabled at all.
    pub enabled: bool,
    /// Whether minimizing the window hides it to the tray instead.
    pub minimize_to_tray: bool,
    /// Whether closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Whether the window should start hidden (minimized to tray) on launch.
    pub start_minimized: bool,
    /// Whether to show the unread count in the window title, taskbar/dock badge
    /// and tray icon. Defaults to **enabled** so existing installs keep the badge
    /// when the field is missing from stored JSON. The tray icon itself is still
    /// governed by [`TrayPrefs::enabled`].
    pub unread_badge: bool,
}

impl Default for TrayPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            minimize_to_tray: false,
            close_to_tray: false,
            start_minimized: false,
            unread_badge: true,
        }
    }
}

impl TrayPrefs {
    /// Serialize to JSON. Serialization of a struct of bools cannot fail; on the
    /// off chance it does, this fails closed to `{}`.
    #[must_use]
    pub fn to_json(self) -> String {
        serde_json::to_string(&self).unwrap_or_else(|_| "{}".to_string())
    }

    /// Parse from JSON, folding any error (including unknown fields) back to
    /// [`TrayPrefs::default`] so a corrupted preference never breaks the app.
    #[must_use]
    pub fn from_json(json: &str) -> Self {
        serde_json::from_str(json).unwrap_or_default()
    }
}

/// An event produced by the tray and delivered to the host via [`Tray::try_recv`].
///
/// The Linux (ksni) backend is what constructs these; on other targets the tray never
/// starts, so no event is ever produced (the host still matches all variants), hence
/// dead-code is allowed on non-Linux builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum TrayEvent {
    /// Show the application window.
    Show,
    /// Hide the application window.
    Hide,
    /// Toggle the window's visibility (used for a left-click "activate").
    ToggleWindow,
    /// Quit the application.
    Quit,
    /// The StatusNotifierWatcher went offline. The host must reveal the window
    /// (fail closed) so a hidden window is never left without a tray to restore it.
    Lost,
}

/// What the host should do for a close/minimize action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Quit / minimize normally (never hide to tray).
    Quit,
    /// Hide the window to the tray (only valid while the tray is running).
    HideToTray,
}

/// Whether the running platform can host a tray at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub enum TrayAvailability {
    /// The tray API is available.
    Supported,
    /// No tray support (non-Linux targets).
    Unsupported,
}

/// Whether tray support exists on this platform. This is a compile-time platform
/// gate only; [`Tray::start`] must be called to learn whether a
/// StatusNotifierWatcher is actually present (and it fails closed if not).
#[must_use]
pub fn tray_supported() -> bool {
    cfg!(target_os = "linux")
}

/// Whether the window may hide to the tray. This is the single fail-closed gate:
/// the icon must be explicitly enabled, a tray must be present, and its watcher
/// must currently be available. `present` and `available` are kept separate so this
/// stays pure and testable. Every close/minimize/start-minimized decision must go
/// through this — never hide the window where there is nothing to restore it from.
#[must_use]
pub fn tray_active(prefs: &TrayPrefs, present: bool, available: bool) -> bool {
    prefs.enabled && present && available
}

/// The host decision for a *close* request. Only hides to tray when the tray is
/// actually running **and** the user enabled "close to tray".
#[must_use]
pub fn close_action(prefs: &TrayPrefs, tray_running: bool) -> CloseAction {
    if tray_running && prefs.close_to_tray {
        CloseAction::HideToTray
    } else {
        CloseAction::Quit
    }
}

/// The host decision for a *minimize* request. Only hides to tray when the tray
/// is actually running **and** the user enabled "minimize to tray"; otherwise the
/// window minimizes normally (the `Quit` arm means "no hide to tray" here).
#[must_use]
pub fn minimize_action(prefs: &TrayPrefs, tray_running: bool) -> CloseAction {
    if tray_running && prefs.minimize_to_tray {
        CloseAction::HideToTray
    } else {
        CloseAction::Quit
    }
}

/// The tray tooltip string. Never carries message text or sender names.
///
/// Only the Linux (ksni) backend consumes this; on other targets it stays compiled
/// for its unit test but is never called by production, so dead-code is allowed.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn tooltip_text(unread: u32) -> String {
    if unread == 0 {
        "Fuzzygram".to_string()
    } else {
        format!("Fuzzygram — {unread} unread")
    }
}

/// Pure mutable tray state (unread count) decoupled from D-Bus so its deduplication
/// logic is testable. [`Tray`] owns one and only forwards changes it detects.
#[derive(Debug, Default)]
struct TrayState {
    unread: u32,
}

impl TrayState {
    /// Records a new unread count. Returns `true` only when the value actually
    /// changed, so a caller can skip a redundant update.
    fn set_unread(&mut self, unread: u32) -> bool {
        if self.unread == unread {
            return false;
        }
        self.unread = unread;
        true
    }
}

/// The running system tray.
///
/// Use [`Tray::start`] to begin the service, [`Tray::set_unread`] to update the
/// badge/tooltip, [`Tray::try_recv`] to pull user events, and simply drop it to
/// shut the service down. The handle is `Send` and safe to move between threads.
pub struct Tray {
    #[cfg(target_os = "linux")]
    imp: Option<imp::TrayHandle>,
    /// Shared watcher-availability flag. `true` while the StatusNotifierWatcher is
    /// online. Set by the ksni service thread and read by [`Tray::is_available`].
    available: Arc<AtomicBool>,
    rx: mpsc::Receiver<TrayEvent>,
    state: TrayState,
}

impl Tray {
    /// Start the tray service and spawn its background thread.
    ///
    /// On Linux this registers a StatusNotifierItem with the session bus. It
    /// returns `Err` **fail-closed** when there is no `StatusNotifierWatcher`, or
    /// on a non-Linux target. The host must never hide the window unless this
    /// returns `Ok`.
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let (tx, rx) = mpsc::channel();
            // A successful start means the watcher is currently online.
            let available = Arc::new(AtomicBool::new(true));
            let handle = imp::TrayHandle::start(wake, tx, available.clone())?;
            Ok(Self {
                imp: Some(handle),
                available,
                rx,
                state: TrayState::default(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = wake;
            Err("tray is unsupported on this platform".to_string())
        }
    }

    /// Whether the tray's status notifier watcher is currently available. `false`
    /// when the watcher went offline (or no tray was ever started); the host must
    /// then never hide to the tray.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    /// Update the unread badge and tooltip. No-op when the value is unchanged.
    pub fn set_unread(&mut self, unread: u32) {
        if self.state.set_unread(unread) {
            #[cfg(target_os = "linux")]
            if let Some(handle) = &self.imp {
                handle.set_unread(unread);
            }
        }
    }

    /// Poll for a pending tray event without blocking.
    pub fn try_recv(&self) -> Option<TrayEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(handle) = self.imp.take() {
            handle.shutdown();
        }
    }
}

/// The Linux (ksni) implementation. Compiled only on `target_os = "linux"`, so a
/// non-Linux build never references ksni and the tray API degrades to "unsupported".
#[cfg(target_os = "linux")]
mod imp {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use ksni::OfflineReason;
    use ksni::blocking::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};

    use super::{TrayEvent, tooltip_text};
    use crate::ui::app_icon::badged_icon_argb32;

    /// The native pixel size of the tray icon pixmap.
    const TRAY_ICON_SIZE: u32 = 64;

    /// A wrapper around the ksni service handle. The ksni `Handle` is `Clone` and
    /// `Send`; we keep one so [`TrayHandle::set_unread`] can reach into the running
    /// tray from the main thread.
    pub(super) struct TrayHandle {
        handle: ksni::blocking::Handle<TrayImpl>,
    }

    impl TrayHandle {
        /// Spin up the ksni StatusNotifierItem service. Consumes the tray object,
        /// which starts the D-Bus registration on a background thread and reports
        /// `Err` (fail closed) if no watcher is present.
        pub(super) fn start(
            wake: Arc<dyn Fn() + Send + Sync>,
            tx: mpsc::Sender<TrayEvent>,
            available: Arc<AtomicBool>,
        ) -> Result<Self, String> {
            let tray = TrayImpl {
                tx,
                wake,
                unread: 0,
                available,
            };
            let handle = tray
                .spawn()
                .map_err(|e| format!("system tray failed to start: {e}"))?;
            Ok(Self { handle })
        }

        /// Push a new unread value into the running tray. The ksni property
        /// monitor only emits D-Bus signals when the icon/tooltip actually change.
        pub(super) fn set_unread(&self, unread: u32) {
            let _ = self.handle.update(|tray| tray.unread = unread);
        }

        /// Shut the tray service down and wait for it to finish.
        pub(super) fn shutdown(&self) {
            self.handle.shutdown().wait();
        }
    }

    /// The ksni tray implementation. Owned by the ksni service thread; mutated only
    /// through [`TrayHandle`] (from the main thread) or by user interactions.
    struct TrayImpl {
        tx: mpsc::Sender<TrayEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
        unread: u32,
        available: Arc<AtomicBool>,
    }

    impl ksni::Tray for TrayImpl {
        fn id(&self) -> String {
            "fuzzygram".to_string()
        }

        fn title(&self) -> String {
            "Fuzzygram".to_string()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![ksni::Icon {
                width: TRAY_ICON_SIZE as i32,
                height: TRAY_ICON_SIZE as i32,
                data: badged_icon_argb32(TRAY_ICON_SIZE, self.unread),
            }]
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: tooltip_text(self.unread),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.emit(TrayEvent::ToggleWindow);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            vec![
                MenuItem::Standard(StandardItem {
                    label: "Show Fuzzygram".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.emit(TrayEvent::Show)),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "Hide Fuzzygram".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.emit(TrayEvent::Hide)),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "Quit".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.emit(TrayEvent::Quit)),
                    ..Default::default()
                }),
            ]
        }

        /// The watcher came back online: mark the tray available again (the host may
        /// resume hide-to-tray behaviour).
        fn watcher_online(&self) {
            self.available.store(true, Ordering::SeqCst);
        }

        /// The watcher went offline: mark the tray unavailable and notify the host so
        /// it reveals the window (fail closed). Returning `true` keeps the service
        /// alive so it can come back online.
        fn watcher_offline(&self, _reason: OfflineReason) -> bool {
            self.available.store(false, Ordering::SeqCst);
            self.emit(TrayEvent::Lost);
            true
        }
    }

    impl TrayImpl {
        fn emit(&self, event: TrayEvent) {
            let _ = self.tx.send(event);
            (self.wake)();
        }
    }
}

#[cfg(test)]
impl TrayAvailability {
    /// Whether this availability means a tray can be shown.
    #[must_use]
    pub fn tray_supported(self) -> bool {
        matches!(self, TrayAvailability::Supported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_json_round_trips() {
        let prefs = TrayPrefs {
            enabled: true,
            minimize_to_tray: true,
            close_to_tray: false,
            start_minimized: true,
            unread_badge: true,
        };
        let json = prefs.to_json();
        assert_eq!(TrayPrefs::from_json(&json), prefs);
    }

    #[test]
    fn prefs_json_defaults_when_fields_missing() {
        assert_eq!(TrayPrefs::from_json("{}"), TrayPrefs::default());
        // Empty/whitespace input also fails closed to the default.
        assert_eq!(TrayPrefs::from_json(""), TrayPrefs::default());
    }

    #[test]
    fn prefs_json_rejects_unknown_fields() {
        // An unknown key must fail deserialization, and from_json must fail
        // closed to the default rather than memset/panic.
        let prefs = TrayPrefs::from_json(r#"{"bogus": true}"#);
        assert_eq!(prefs, TrayPrefs::default());
    }

    #[test]
    fn prefs_json_round_trips_all_fields_on() {
        let prefs = TrayPrefs {
            enabled: true,
            minimize_to_tray: true,
            close_to_tray: true,
            start_minimized: true,
            unread_badge: true,
        };
        assert_eq!(TrayPrefs::from_json(&prefs.to_json()), prefs);
    }

    #[test]
    fn prefs_unread_badge_defaults_true_when_missing() {
        // The unread badge is opt-OUT: a stored prefs blob that predates the field
        // (or omits it) must keep the badge enabled, not silently hide it.
        assert!(TrayPrefs::default().unread_badge);
        let parsed = TrayPrefs::from_json(r#"{"enabled":true}"#);
        assert!(parsed.unread_badge);
        assert!(parsed.enabled);
        // An explicit false is honored.
        let off = TrayPrefs::from_json(r#"{"unread_badge":false}"#);
        assert!(!off.unread_badge);
        assert!(!off.enabled, "other fields still default to false");
    }

    #[test]
    fn close_action_truth_table() {
        let off = TrayPrefs::default();
        // Never hide when the tray is not running.
        assert_eq!(close_action(&off, false), CloseAction::Quit);
        assert_eq!(close_action(&off, true), CloseAction::Quit);
        let on = TrayPrefs {
            close_to_tray: true,
            ..Default::default()
        };
        // Hide only when both the pref and the running tray line up.
        assert_eq!(close_action(&on, false), CloseAction::Quit);
        assert_eq!(close_action(&on, true), CloseAction::HideToTray);
    }

    #[test]
    fn minimize_action_truth_table() {
        let off = TrayPrefs::default();
        assert_eq!(minimize_action(&off, false), CloseAction::Quit);
        assert_eq!(minimize_action(&off, true), CloseAction::Quit);
        let on = TrayPrefs {
            minimize_to_tray: true,
            ..Default::default()
        };
        assert_eq!(minimize_action(&on, false), CloseAction::Quit);
        assert_eq!(minimize_action(&on, true), CloseAction::HideToTray);
    }

    #[test]
    fn unread_state_dedupes() {
        let mut state = TrayState::default();
        assert!(state.set_unread(3), "first set must report a change");
        assert!(!state.set_unread(3), "same value must be skipped");
        assert!(state.set_unread(4), "a new value must report a change");
        assert!(!state.set_unread(4));
        // The stored value must have advanced as expected.
        assert_eq!(state.unread, 4);
    }

    #[test]
    fn tooltip_text_reflects_unread() {
        assert_eq!(tooltip_text(0), "Fuzzygram");
        assert_eq!(tooltip_text(1), "Fuzzygram — 1 unread");
        assert_eq!(tooltip_text(42), "Fuzzygram — 42 unread");
    }

    #[test]
    fn tray_supported_is_platform_gate() {
        assert_eq!(tray_supported(), cfg!(target_os = "linux"));
        // The availability enum exists for the host to record; both rows are stable.
        assert!(TrayAvailability::Supported.tray_supported());
        assert!(!TrayAvailability::Unsupported.tray_supported());
    }

    #[test]
    fn tray_event_variants_are_distinct_and_cloneable() {
        // Show/Hide are part of the host-facing event API; ensure they compile and
        // never collide with the toggle/quit/lost arms.
        let events = [
            TrayEvent::Show,
            TrayEvent::Hide,
            TrayEvent::ToggleWindow,
            TrayEvent::Quit,
            TrayEvent::Lost,
        ];
        assert_eq!(events.len(), 5);
        assert_ne!(TrayEvent::Show, TrayEvent::Hide);
        assert_ne!(TrayEvent::Show, TrayEvent::ToggleWindow);
        assert_ne!(TrayEvent::Hide, TrayEvent::Quit);
        assert_ne!(TrayEvent::Quit, TrayEvent::Lost);
    }

    #[test]
    fn tray_active_requires_enabled_present_and_available() {
        let on = TrayPrefs {
            enabled: true,
            ..Default::default()
        };
        let off = TrayPrefs::default();
        // Never active when the icon is disabled (even if a tray is present/online).
        assert!(!tray_active(&off, true, true));
        // Never active when no tray is present (even if enabled/online).
        assert!(!tray_active(&on, false, true));
        // Never active when the watcher is offline (available = false) — the host
        // must not hide to a tray it cannot rely on.
        assert!(!tray_active(&on, true, false));
        // Active only when enabled, present and available all line up.
        assert!(tray_active(&on, true, true));
    }

    #[test]
    #[ignore] // requires a StatusNotifierWatcher on the session bus
    fn linux_tray_lifecycle() {
        #[cfg(target_os = "linux")]
        {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let mut tray = Tray::start(wake).expect("tray needs a SNI watcher to start");
            assert!(
                tray.is_available(),
                "a freshly started tray reports its watcher online"
            );
            tray.set_unread(5);
            tray.set_unread(5); // dedupe: no second D-Bus update
            tray.set_unread(0);
            let _ = tray.try_recv();
        }
    }
}
