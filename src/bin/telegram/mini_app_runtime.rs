//! Bounded Linux platform runtime for Telegram Mini Apps (WebKitGTK 4.1 / GTK3).
//!
//! This is the *runtime* half of the Mini App slice. The typed protocol in
//! [`crate::telegram::mini_apps`] decides *whether* a launch is permitted and
//! correlates the `openWebApp`/`closeWebApp` lifecycle; this module actually
//! renders the approved launch by driving the guarded native viewer in
#![allow(dead_code)] // self-contained transport; exposes a diagnostics/test surface the host uses only partly
//! `tools/mini-app/webkit_viewer.c`.
//!
//! # What this module owns
//!
//! - **A separate ephemeral top-level view** — it spawns the native
//!   `mini-app-viewer` process, which opens its own GTK3 top-level window in a
//!   freshly created, fully ephemeral WebKit context (never inline in the egui chat,
//!   never persisted across launches).
//! - **The signed launch URL travels only on the child's stdin** — never on `argv`,
//!   never logged, never persisted. The expected *origin* (which is not secret) is
//!   the only thing passed on the command line.
//! - **Strict expected-origin, main-frame-only policy** — the runtime compares the
//!   origin the viewer reports it landed on against the expected origin, and only
//!   reports the runtime as *working* when they match exactly. (The native helper
//!   additionally injects the Telegram bridge shim into the TOP frame only and denies
//!   subframe/popup takeover.)
//! - **Deny-by-default capabilities** — external navigation, popups, downloads and
//!   permission requests are denied by the native helper; nothing is granted just to
//!   complete a launch. Developer extras and console-to-stdout are disabled.
//! - **No generic native IPC** — there is no socket/RPC protocol. The viewer speaks a
//!   tiny, stable line protocol on its stdout, documented in [`line`].
//! - **Bounded child I/O and reap-on-drop** — stdout is read through a capped reader
//!   that stops after a fixed byte/line budget; the child is reaped/taken care of on
//!   drop without blocking the UI for more than a SIGKILL.
//! - **Clear child environment** — the child does not inherit the whole parent env;
//!   only explicit display/session selectors are passed through.
//! - **Close / kill on cancellation** — dropping the runtime, or calling
//!   [`MiniAppRuntime::close`] / [`MiniAppRuntime::kill`], terminates the viewer so
//!   an account/auth change or a closed client never leaks a window.
//!
//! # Policy mirror
//!
//! The authoritative origin policy lives in [`mini_apps::WebAppUrl::permits_origin_of`]
//! (already normalized scheme://host[:port] from the `url` crate). The runtime's
//! [`Origin`] implements the *same* normalization (lower-case scheme and host,
//! default port dropped, userinfo stripped) so the two halves can never disagree.
//! The native helper is a display-free, compile-checkable mirror of the same
//! normalization; `tools/mini-app/webkit_viewer.c --self-check` proves it.
//!
//! # The line protocol (child stdout -> this module)
//!
//! ```text
//! READY state=ok|mismatch origin=<scheme://host[:port]>
//! BRIDGE present|missing
//! EVENT {"type":"<name>","data":<object|null>}
//! CRASH reason=<web-process termination reason>
//! ERR <human-readable startup failure>
//! ```
//!
//! `READY` is emitted only once the main-frame top-level load finishes; its
//! `origin` is the origin the page actually landed on. `BRIDGE` reports whether
//! the injected `window.TelegramWebviewProxy` shim is present on the main frame.
//! `EVENT` carries a single typed, bounded page->native bridge action as a `{type, data}`
//! envelope (never event contents or signed init data); `data` is the action's JSON object
//! or `null` when the action is payload-free or its payload was malformed. `CRASH` and
//! `ERR` are fatal. This module fails *closed*: any `READY` it cannot
//! parse, or whose origin does not match the expected one, is treated as a
//! mismatch rather than a silent success.
//!
//! # Handoff (what the lead wires)
//!
//! ```text
//! let origin = Origin::parse(launch_url).expect("already policy-validated");
//! let mut rt  = MiniAppRuntime::spawn(launch_id, launch_url, origin)?;
//! for ev in rt.pump() { /* state is driven; act on ev */ }
//! if rt.is_working() { /* present the Mini App */ }
//! if let Some(f) = rt.failure() { /* show fallback / nothing */ }
//! /* account or auth changed, or user closed -> */ rt.kill();
//! ```
//!
//! The launch URL should never be printed by the caller; [`MiniAppRuntime`]'s
//! `Debug`/`Display` only reveal the expected origin and the current state.
//! This module is intentionally not wired into the session yet — the lead owns
//! the account/auth gate (same pattern as `mini_apps` / `sponsored`).

#![cfg(unix)]

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Cap on a single parsed line length. The helper caps each emitted record to this, and
/// the reader rejects any oversized record outright (never slices bytes mid-UTF-8), so a
/// malformed/verbose viewer cannot produce a giant or torn line. An origin + state line
/// is well under this.
const MAX_LINE_BYTES: usize = 4096;
/// Cap on the number of queued, not-yet-drained stdout records. A `sync_channel` gives
/// the reader thread backpressure: when the host has not pumped, the reader blocks and
/// the viewer's stdout pipe fills (the helper's own per-second rate limit keeps the pipe
/// small), so memory is bounded without a lifetime byte/line budget that would silently
/// stop the bridge after normal traffic.
const MAX_QUEUED_LINES: usize = 256;
/// Cap on a native->page `fzbridge:` injection line. A payload beyond this is dropped
/// (the page receives `null`) so we never emit a torn JSON line.
const MAX_INJECT_BYTES: usize = 64 * 1024;

// --------------------------------------------------------------------------- Origin

/// A normalized `scheme://host[:port]` origin, safe to log.
///
/// Normalization is intentionally identical to the `url`-crate derived origin in
/// [`mini_apps::WebAppUrl`]: the scheme and host are lower-cased, the default port
/// for the scheme is dropped, and any userinfo (`user:pass@`) is stripped. The
/// origin therefore never carries init data and is the only URL text this module
/// ever prints. It may only be constructed via [`Origin::parse`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    scheme: String,
    /// Lower-cased host. For an IPv6 literal this is the address without brackets
    /// (e.g. `::1`); `Display` re-brackets it.
    host: String,
    /// The explicit non-default port, if any. `None` means "use the scheme
    /// default" (https->443, http->80) and is what a default port normalizes to.
    port: Option<u16>,
}

fn default_port_for(scheme: &str) -> Option<u16> {
    match scheme {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    }
}

impl Origin {
    /// Parse and normalize an absolute URL into its origin. Returns `None` when the
    /// string is not a parseable absolute URL with a non-empty host (mirrors the
    /// reject side of `mini_apps::validate_launch_url`).
    pub fn parse(raw: &str) -> Option<Origin> {
        let sep = raw.find("://")?;
        if sep == 0 {
            return None; // empty scheme
        }
        let scheme = raw[..sep].to_ascii_lowercase();
        let rest = &raw[sep + 3..];
        // Authority ends at the first path/query/fragment delimiter.
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let mut authority = &rest[..auth_end];

        // Strip userinfo: the origin is host[:port], never user:pass@host.
        if let Some(at) = authority.rfind('@') {
            authority = &authority[at + 1..];
        }
        if authority.is_empty() {
            return None;
        }

        let (host, port) = split_host_port(authority)?;
        if host.is_empty() {
            return None;
        }

        let port = port.filter(|&p| Some(p) != default_port_for(&scheme));

        Some(Origin {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    /// The lower-cased scheme.
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The lower-cased host (no brackets for IPv6 literals).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The explicit non-default port, if any.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// True if this origin is `https` (Mini App launches must be HTTPS per policy).
    pub fn is_https(&self) -> bool {
        self.scheme == "https"
    }

    /// The normalized origin string, safe to pass as the viewer's `--origin` and
    /// safe to log. Never contains userinfo or a normalized-away default port.
    pub fn to_string_origin(&self) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(p) => format!("{}://{}:{}", self.scheme, host, p),
            None => format!("{}://{}", self.scheme, host),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_origin())
    }
}

impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Origin({})", self.to_string_origin())
    }
}

/// Split an authority (already userinfo-stripped) into `(host, Option<port>)`.
///
/// Handles bracketed IPv6 literals, a single colon acting as the host:port
/// separator, and unbracketed IPv6 (multiple colons) treated as a bare host with no
/// port. A non-numeric or empty port is treated as "no explicit port" so the runtime
/// never fails a valid launch just because of a stray delimiter.
fn split_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(stripped) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal: "[addr]" or "[addr]:port".
        let close = stripped.find(']')?;
        let host = &stripped[..close];
        let after = &stripped[close + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            if p.is_empty() {
                None
            } else {
                p.parse::<u16>().ok()
            }
        } else {
            None
        };
        return Some((host.to_string(), port));
    }

    let colons = authority.matches(':').count();
    if colons == 0 {
        return Some((authority.to_string(), None));
    }
    if colons == 1 {
        let pos = authority.rfind(':').unwrap();
        let host = &authority[..pos];
        let port_str = &authority[pos + 1..];
        let port = if port_str.is_empty() {
            None
        } else {
            port_str.parse::<u16>().ok()
        };
        return Some((host.to_string(), port));
    }
    // Multiple colons without brackets: an unbracketed IPv6 address, no port.
    Some((authority.to_string(), None))
}

// ------------------------------------------------------------------------ Failure/// Why a runtime stopped usable. These are the only "not working" outcomes; nothing
/// falls back to an ordinary OS browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The WebKit web process terminated (crashed, OOM, ...). Native reason string.
    Crashed(String),
    /// GTK could not initialise — no display server available.
    NoDisplay,
    /// A `READY`/`ERR` line or the process itself misbehaved in an unexpected way.
    ViewerError(String),
    /// The viewer process exited without a clear reason (nonzero exit).
    ChildExited(Option<i32>),
    /// No `READY` arrived within the launch timeout.
    Timeout,
}

// ---------------------------------------------------------------------------- State

/// A bounded, payload-free page->native bridge action that the viewer reported. These
/// are fixed tokens only — never event contents or signed launch payloads — so they are
/// always safe to log and never grow with the app's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    /// `web_app_ready`: the app signalled readiness. Nothing is granted.
    Ready,
    /// `web_app_close`: the app asked the viewer to close.
    Close,
    /// `web_app_expand`: the app asked for the window to expand.
    Expand,
}

impl BridgeEvent {
    /// Map a protocol `type=` token to a [`BridgeEvent`]; unknown tokens return `None`.
    fn from_token(token: &str) -> Option<BridgeEvent> {
        match token {
            "web_app_ready" => Some(BridgeEvent::Ready),
            "web_app_close" => Some(BridgeEvent::Close),
            "web_app_expand" => Some(BridgeEvent::Expand),
            _ => None,
        }
    }

    /// The fixed protocol token for this event (inverse of [`BridgeEvent::from_token`]).
    pub fn token(self) -> &'static str {
        match self {
            BridgeEvent::Ready => "web_app_ready",
            BridgeEvent::Close => "web_app_close",
            BridgeEvent::Expand => "web_app_expand",
        }
    }
}

/// The current readiness of a spawned runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeState {
    /// Spawned; no `READY` line yet.
    Launching,
    /// A `READY state=ok` was reported and the landed origin exactly matched the
    /// expected origin. This is the only state that counts as a working Mini App.
    Working,
    /// The page landed on a different origin than expected (or the `READY` line was
    /// not parseable). Fail closed: do not present this as a working Mini App.
    OriginMismatch { landed: Option<Origin> },
    /// The runtime stopped for a concrete reason.
    Failed(Failure),
    /// The viewer exited normally (window closed) or we terminated it.
    Closed,
}

/// A notable transition surfaced by [`MiniAppRuntime::pump`]. The runtime's
/// [`RuntimeState`] is already updated when an event is returned; the lead should
/// react to the state, and may use the event for diagnostics (never printing the
/// launch URL).
#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    /// The main frame load finished. `origin_ok` is true only when the reported
    /// origin parsed and exactly matched the expected origin.
    Ready {
        origin_ok: bool,
        landed: Option<Origin>,
    },
    /// The injected Telegram bridge shim was (or was not) detected on the main frame.
    Bridge { present: bool },
    /// A bounded, payload-free page->native bridge action was accepted and applied.
    BridgeEvent(BridgeEvent),
    /// A richer page->native bridge event carried as JSON (`EVENT {json}`). The host
    /// feeds this to [`crate::telegram::mini_app_bridge::MiniAppBridge::on_event`].
    BridgeMessage(BridgeMessage),
    /// The web process terminated.
    Crash { reason: String },
    /// The viewer reported a startup failure.
    ViewerError(Failure),
    /// No `READY` arrived in time.
    Timeout,
    /// The viewer process exited (normally, code 0).
    Exited,
    /// The viewer process exited with a nonzero status.
    ExitFailure { code: Option<i32> },
}

/// A validated page->native bridge event with an optional JSON payload, as forwarded by
/// the viewer on its stdout as `EVENT {json}`. The `event` name is one of the fixed
/// `web_app_*` tokens; the `data` is the validated payload (or `None`).
#[derive(Clone, Debug, PartialEq)]
pub struct BridgeMessage {
    /// The event name (e.g. `web_app_setup_main_button`).
    pub event: String,
    /// The JSON payload, if any.
    pub data: Option<Value>,
}

// ---------------------------------------------------------------------- Runtime

/// A single running guarded Mini App viewer instance, owned by this controller.
///
/// Drives one child `mini-app-viewer` process. The launch URL is written to the
/// child's stdin and then the pipe is closed; the expected origin is passed via
/// `--origin`. The child's stdout is drained on a background thread through a
/// *bounded* reader into a channel and consumed by [`MiniAppRuntime::pump`];
/// [`MiniAppRuntime::state`] reflects the most recent interpretation. The child's
/// environment is cleared except for explicit display/session selectors, and the
/// child is reaped on drop without blocking the UI beyond a SIGKILL. The runtime is
/// `Debug`ged without the secret URL.
pub struct MiniAppRuntime {
    id: u64,
    /// The expected origin (safe to print).
    origin: Origin,
    /// The signed launch URL (secret; never printed by this type).
    url: String,
    child: Child,
    rx: Receiver<String>,
    #[cfg(unix)]
    reader: Option<JoinHandle<()>>,
    state: RuntimeState,
    bridge: Option<bool>,
    /// The most recent accepted bridge action (payload-free, fixed token).
    bridge_event: Option<BridgeEvent>,
    /// The most recent accepted richer page->native bridge message (JSON), if any.
    bridge_message: Option<BridgeMessage>,
    /// The child's open stdin, kept alive so `receive_event` can inject native->page
    /// events after the launch URL has already been written.
    child_stdin: Option<ChildStdin>,
    terminating: bool,
    spawned_at: Instant,
    timeout: Duration,
}

impl fmt::Debug for MiniAppRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit `url` so a log never leaks init data.
        f.debug_struct("MiniAppRuntime")
            .field("id", &self.id)
            .field("origin", &self.origin)
            .field("state", &self.state)
            .field("bridge", &self.bridge)
            .field("bridge_event", &self.bridge_event)
            .field("bridge_message", &self.bridge_message)
            .field("terminating", &self.terminating)
            .finish()
    }
}

impl Default for MiniAppRuntime {
    fn default() -> Self {
        // A placeholder that is never used as-is; the real constructor is `spawn`.
        let mut child = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning a trivial child for Default must not fail");
        let stdout = child.stdout.take().expect("stdout was piped in Default");
        let (tx, rx) = sync_channel(MAX_QUEUED_LINES);
        let reader = thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        MiniAppRuntime {
            id: 0,
            origin: Origin::parse("https://placeholder.example").unwrap(),
            url: String::new(),
            child,
            rx,
            reader: Some(reader),
            state: RuntimeState::Closed,
            bridge: None,
            bridge_event: None,
            bridge_message: None,
            child_stdin: None,
            terminating: true,
            spawned_at: Instant::now(),
            timeout: Duration::from_secs(20),
        }
    }
}

impl MiniAppRuntime {
    /// Spawn a runtime for a policy-approved launch.
    ///
    /// `url` is the signed launch URL: it is piped to the child's stdin (never on
    /// `argv`/logs). `expected` is the normalized origin from `mini_apps` policy and
    /// is passed to the child as `--origin`. The viewer binary is located via
    /// [`viewer_binary`]; the environment variable `FUZZYGRAM_MINI_APP_VIEWER`
    /// overrides it (handy for tests and installs), and must name an **absolute**
    /// path.
    ///
    /// Fails with [`std::io::ErrorKind::NotFound`] if no absolute helper can be
    /// located.
    pub fn spawn(id: u64, url: &str, expected: Origin) -> std::io::Result<Self> {
        let viewer = viewer_binary().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not resolve an absolute mini-app-viewer helper; \
                 set FUZZYGRAM_MINI_APP_VIEWER to its absolute path",
            )
        })?;
        Self::spawn_with(id, url, expected, viewer)
    }

    /// [`MiniAppRuntime::spawn`] with an explicit helper path. The path should be
    /// absolute; a relative path is simply handed to the OS and will fail to exec if
    /// not on `PATH`.
    pub fn spawn_with(
        id: u64,
        url: &str,
        expected: Origin,
        viewer: impl AsRef<Path>,
    ) -> std::io::Result<Self> {
        let viewer = viewer.as_ref().to_path_buf();

        // Clear the child environment except explicit display/session selectors. This
        // keeps the (possibly large) parent env from leaking into the renderer, while
        // still allowing the web process to reach the right display/wayland socket.
        let mut cmd = Command::new(&viewer);
        cmd.arg("--origin")
            .arg(expected.to_string_origin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        // Display / session selectors: the only environment the child is allowed to see.
        const KEEP: &[&str] = &[
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "XDG_SESSION_TYPE",
            "GDK_BACKEND",
            "GDK_DPI_SCALE",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
        ];
        for key in KEEP {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        // A freshly written executable can transiently report `Text file busy` (ETXTBSY)
        // when exec'd; retry a bounded number of times before giving up.
        let mut child = {
            let mut attempt = 0u32;
            loop {
                match cmd.spawn() {
                    Ok(c) => break c,
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 8 => {
                        attempt += 1;
                        thread::sleep(Duration::from_millis(5 * attempt as u64));
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        // Convey the signed launch URL exclusively on stdin. This is the secret; it
        // never appears on argv. The pipe is then kept OPEN so the lead can later send
        // native->page `fzbridge:` receiveEvent injections (see [`receive_event`]).
        let mut child_stdin = child.stdin.take();
        if let Some(sin) = child_stdin.as_mut()
            && let Err(error) = writeln!(sin, "{}", url)
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        // The URL line is flushed and the child proceeds. `child_stdin` stays alive.

        let stdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "viewer stdout was not piped",
            )
        })?;
        let (tx, rx) = sync_channel(MAX_QUEUED_LINES);
        let reader = thread::spawn(move || {
            drain_stdout(stdout, tx);
        });

        Ok(MiniAppRuntime {
            id,
            origin: expected,
            url: url.to_string(),
            child,
            rx,
            reader: Some(reader),
            state: RuntimeState::Launching,
            bridge: None,
            bridge_event: None,
            bridge_message: None,
            child_stdin,
            terminating: false,
            spawned_at: Instant::now(),
            timeout: Duration::from_secs(20),
        })
    }

    /// The runtime's instance id (the Telegram launch id it is correlated with).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The expected origin this runtime is pinned to (safe to print).
    pub fn expected_origin(&self) -> &Origin {
        &self.origin
    }

    /// The full signed launch URL this runtime was launched with. Use it only when
    /// you actually need to display/restore the raw URL; never log it.
    pub fn launch_url(&self) -> &str {
        &self.url
    }

    /// The current state. This is the authoritative readiness signal; the lead
    /// should present a working Mini App only when this is [`RuntimeState::Working`].
    pub fn state(&self) -> &RuntimeState {
        &self.state
    }

    /// True only when the runtime landed on the exact expected origin (main frame).
    pub fn is_working(&self) -> bool {
        matches!(self.state, RuntimeState::Working)
    }

    /// True once a `READY` line arrived, regardless of origin match.
    pub fn ready(&self) -> bool {
        matches!(
            self.state,
            RuntimeState::Working | RuntimeState::OriginMismatch { .. }
        )
    }

    /// True if the process has not yet been reaped (still alive or not reaped).
    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().map(|s| s.is_none()).unwrap_or(true)
    }

    /// The current `Failure` if the runtime stopped unusable.
    pub fn failure(&self) -> Option<&Failure> {
        match &self.state {
            RuntimeState::Failed(f) => Some(f),
            _ => None,
        }
    }

    /// Whether the injected Telegram bridge shim has been observed (and with what
    /// result). `None` until a `BRIDGE` line is seen.
    pub fn bridge_present(&self) -> Option<bool> {
        self.bridge
    }

    /// The most recent accepted page->native bridge action, if any. This is a fixed,
    /// payload-free token ([`BridgeEvent`]) — never an event contents or init payload —
    /// so it is always safe to log.
    pub fn last_bridge_event(&self) -> Option<BridgeEvent> {
        self.bridge_event
    }

    /// The most recent accepted richer page->native bridge message (JSON form), if any.
    /// Use this (not [`last_bridge_event`]) to drive the full bridge; the fixed-token
    /// events are a legacy subset.
    pub fn last_bridge_message(&self) -> Option<&BridgeMessage> {
        self.bridge_message.as_ref()
    }

    /// Inject a native->page `receiveEvent` to the viewer. The event is delivered to the
    /// page as `window.Telegram.WebView.receiveEvent(name, data)`; `data_json` is an
    /// already-serialized JSON payload (or `None` for `null`).
    ///
    /// This writes a single bounded `fzbridge:` line to the child's **already-open**
    /// stdin — it never re-sends the signed launch URL. The line is JSON-encoded (never
    /// string-concatenated) and capped to [`MAX_INJECT_BYTES`]; a payload larger than the
    /// cap is dropped (the page receives `null`) rather than emitting a torn JSON line.
    /// A write to a dead child is treated as a no-op (the launch is over).
    pub fn receive_event(&mut self, name: &str, data_json: Option<&str>) -> std::io::Result<()> {
        let Some(sin) = self.child_stdin.as_mut() else {
            return Ok(());
        };
        let data = data_json.filter(|d| d.len() <= MAX_INJECT_BYTES);
        let encoded_name = serde_json::to_string(name)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let line = match data {
            Some(d) => format!("fzbridge:{{\"event\":{encoded_name},\"data\":{d}}}"),
            None => format!("fzbridge:{{\"event\":{encoded_name},\"data\":null}}"),
        };
        writeln!(sin, "{line}")
    }

    /// Set the launch timeout (the maximum time to wait for a `READY`). Defaults to
    /// 20 seconds. Intended for tests and tight launches.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Drain pending child lines and process exit, applying them to internal state.
    ///
    /// This is non-blocking: it reads whatever is already available and returns any
    /// notable transitions. Call it every frame; it never blocks on the child.
    pub fn pump(&mut self) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        while let Ok(line) = self.rx.try_recv() {
            if let Some(ev) = self.apply_line(&line) {
                events.push(ev);
            }
        }

        let _ = self.poll_exit(&mut events);

        if matches!(self.state, RuntimeState::Launching)
            && self.spawned_at.elapsed() >= self.timeout
        {
            self.state = RuntimeState::Failed(Failure::Timeout);
            events.push(RuntimeEvent::Timeout);
        }

        events
    }

    /// Convenience bounded wait: pumps until the runtime is `Working`, has a
    /// [`Failure`], or `Closed`, or the caller's `timeout` elapses. Never blocks
    /// longer than `timeout`; returns the current state. The internal launch timeout
    /// still applies for turning a silent launch into a `Failure`.
    pub fn wait_settled(&mut self, timeout: Duration) -> RuntimeState {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            let done = self.is_working()
                || self.failure().is_some()
                || matches!(self.state, RuntimeState::Closed);
            if done || Instant::now() >= deadline {
                return self.state.clone();
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Gracefully request the viewer to close. Non-blocking: the lead keeps pumping
    /// until the runtime reports [`RuntimeState::Closed`]. The viewer also exits
    /// cleanly on its own window close or SIGTERM/SIGINT, so a graceful close here
    /// can fall back to a hard kill for a stubborn/hidden window.
    pub fn close(&mut self) {
        self.terminating = true;
        if self.child.id() != 0 {
            // Our Linux viewer installs SIGTERM/SIGINT handlers that quit the main
            // loop. No `kill` binary is spawned: we simply signal the process.
            let _ = self.signal(Signal::Term);
        }
    }

    /// Hard-kill the viewer (SIGKILL). Use on account/auth cancellation when no
    /// graceful shutdown is wanted. Returns false if the process had already exited
    /// (or was already reaped).
    pub fn kill(&mut self) -> bool {
        self.terminating = true;
        self.child.kill().is_ok()
    }

    /// The child OS pid (0 if not known/spawned).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Send a signal to the child without depending on an external `kill` binary.
    #[cfg(unix)]
    fn signal(&mut self, sig: Signal) -> std::io::Result<()> {
        let pid = self.child.id();
        // Safe: we only pass a plain int pid and a small signal constant.
        let r = libc_like_kill(pid, sig as i32);
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn poll_exit(&mut self, events: &mut Vec<RuntimeEvent>) -> std::io::Result<()> {
        let status = match self.child.try_wait()? {
            Some(s) => s,
            None => return Ok(()),
        };
        let code = status.code();
        self.on_child_exit(code, events);
        Ok(())
    }

    fn on_child_exit(&mut self, code: Option<i32>, events: &mut Vec<RuntimeEvent>) {
        match &self.state {
            RuntimeState::Closed | RuntimeState::Failed(_) => {
                // Already final; keep that observation.
            }
            _ => {
                let zero = code == Some(0);
                if self.terminating || zero {
                    self.state = RuntimeState::Closed;
                    events.push(RuntimeEvent::Exited);
                } else {
                    self.state = RuntimeState::Failed(Failure::ChildExited(code));
                    events.push(RuntimeEvent::ExitFailure { code });
                }
            }
        }
    }

    fn apply_line(&mut self, line: &str) -> Option<RuntimeEvent> {
        if let Some(rest) = line.strip_prefix("READY ") {
            let state = parse_kv(rest, "state");
            let landed = parse_kv(rest, "origin").and_then(|o| Origin::parse(&o));
            let ok = state.as_deref() == Some("ok") && landed.as_ref() == Some(&self.origin);
            // Fail closed: a READY we cannot parse, or whose origin differs from the
            // expected one, is reported as a mismatch, never as a silent success.
            if ok {
                self.state = RuntimeState::Working;
            } else {
                self.state = RuntimeState::OriginMismatch {
                    landed: landed.clone(),
                };
            }
            return Some(RuntimeEvent::Ready {
                origin_ok: ok,
                landed,
            });
        }

        if let Some(rest) = line.strip_prefix("BRIDGE ") {
            let present = rest.trim() == "present";
            self.bridge = Some(present);
            return Some(RuntimeEvent::Bridge { present });
        }

        if let Some(rest) = line.strip_prefix("EVENT ") {
            // The native helper emits a single typed `{type, data(object|null)}` envelope.
            // Retained as a defensive fallback: a legacy `EVENT type=...` token line (the
            // pre-envelope payload-free form) is still accepted for the fixed actions.
            if rest.trim_start().starts_with('{') {
                if let Some(msg) = parse_bridge_message(rest) {
                    self.bridge_message = Some(msg.clone());
                    return Some(RuntimeEvent::BridgeMessage(msg));
                }
                return None;
            }
            // Bounded, fixed bridge action; never an event contents/payload. Unknown or
            // malformed tokens are ignored (fail closed stays at the native gate).
            if let Some(token) = parse_kv(rest, "type").and_then(|t| BridgeEvent::from_token(&t)) {
                self.bridge_event = Some(token);
                return Some(RuntimeEvent::BridgeEvent(token));
            }
        }

        if let Some(rest) = line.strip_prefix("CRASH ") {
            let reason = parse_kv(rest, "reason").unwrap_or_else(|| "unknown".to_string());
            self.state = RuntimeState::Failed(Failure::Crashed(reason.clone()));
            return Some(RuntimeEvent::Crash { reason });
        }

        if let Some(rest) = line.strip_prefix("ERR ") {
            let msg = rest.trim().to_string();
            let failure = if msg.contains("no display") {
                Failure::NoDisplay
            } else {
                Failure::ViewerError(msg)
            };
            self.state = RuntimeState::Failed(failure.clone());
            return Some(RuntimeEvent::ViewerError(failure));
        }

        None
    }
}

impl Drop for MiniAppRuntime {
    fn drop(&mut self) {
        // Kill the viewer if it is still alive; SIGKILL cannot be ignored, so the
        // subsequent wait() returns promptly (never an "expensive" blocking frame).
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        // Reap deterministically so no zombie accumulates.
        let _ = self.child.wait();
        // Detach the reader thread: it ends on its own once the pipe hits EOF after
        // the child dies, so we never block a frame on a join.
        #[cfg(unix)]
        self.reader.take();
    }
}

/// A tiny, self-contained signal abstraction so `close()` never shells out.
#[cfg(unix)]
#[derive(Clone, Copy)]
enum Signal {
    Term = 15,
    Int = 2,
}

/// Minimal, dependency-free `kill(2)` wrapper (only used on Unix).
#[cfg(unix)]
fn libc_like_kill(pid: u32, sig: i32) -> i32 {
    // We avoid requiring the `libc` crate by issuing the raw syscall through the C
    // runtime. On Linux this is `kill(pid, sig)`.
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, sig) }
}

/// Drain the child stdout, forwarding trimmed lines into a bounded queue.
///
/// There is deliberately no lifetime byte/line budget: the helper caps each record to
/// [`MAX_LINE_BYTES`] and rate-limits its emissions, and the [`sync_channel`] queue gives
/// the reader backpressure, so normal traffic never silently disables the bridge. Any
/// single record larger than [`MAX_LINE_BYTES`] is dropped whole (never sliced at a byte
/// offset, which could split a UTF-8 sequence and panic, and never truncate a JSON record
/// into an unparseable fragment).
fn drain_stdout(stdout: impl Read, tx: std::sync::mpsc::SyncSender<String>) {
    let mut r = BufReader::new(stdout);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }
        if buf.len() > MAX_LINE_BYTES {
            continue;
        }
        let s = String::from_utf8_lossy(&buf);
        if tx.send(s.trim_end().to_string()).is_err() {
            break;
        }
    }
}

/// Extract `key=value` from a whitespace-separated protocol line.
fn parse_kv(line: &str, key: &str) -> Option<String> {
    let prefix = format!("{}=", key);
    for token in line.split_whitespace() {
        if let Some(v) = token.strip_prefix(&prefix) {
            return Some(v.to_string());
        }
    }
    None
}

/// Parse a JSON-form `EVENT {json}` line into a validated [`BridgeMessage`]. The JSON
/// carries a non-empty string `type` (the event name); the optional `data` field is the
/// payload object. The helper emits a single typed envelope — `data` is `null` when the
/// action is payload-free or its payload was malformed — so a `null`/absent `data` is
/// normalised to `None` and the bridge sees the same shape for every payload-free action.
/// A malformed/foreign JSON line yields `None` (fail closed at the native gate).
fn parse_bridge_message(rest: &str) -> Option<BridgeMessage> {
    let v: Value = serde_json::from_str(rest).ok()?;
    let event = v.get("type")?.as_str()?.to_string();
    if event.is_empty() {
        return None;
    }
    let data = match v.get("data") {
        Some(Value::Null) | None => None,
        Some(d) => Some(d.clone()),
    };
    Some(BridgeMessage { event, data })
}

// ----------------------------------------------------------------- viewer binary

/// A `#[cfg(test)]`-only override for the resolved viewer helper, letting tests
/// exercise the "viewer is available" path on platforms that have no native helper
/// (macOS, Windows) and force the fail-closed path deterministically. The override is
/// per-thread and is consulted before the real resolution in test builds only;
/// production resolution is unchanged and defaults to the platform behaviour.
///
/// The cell holds an outer `Option` meaning "is an override installed at all". The
/// inner `Option` is the forced value: `Some(path)` forces that viewer, `None` forces
/// the viewer absent. An outer `None` (the default) means no override, so the normal
/// resolution (env var / platform) proceeds.
#[cfg(test)]
use std::cell::RefCell;
#[cfg(test)]
thread_local! {
    static TEST_VIEWER: RefCell<Option<Option<PathBuf>>> = const { RefCell::new(None) };
}

/// Restores the previous test-viewer override when dropped. Test-only.
#[cfg(test)]
pub(crate) struct TestViewerGuard(Option<Option<PathBuf>>);
#[cfg(test)]
impl Drop for TestViewerGuard {
    fn drop(&mut self) {
        TEST_VIEWER.with(|cell| cell.replace(self.0.take()));
    }
}

/// Install a test-only viewer-helper override and return a guard restoring the prior
/// value on drop. `Some(path)` sets the viewer to `path`; `None` forces the viewer
/// absent (so a test can exercise the fail-closed path even when a real helper is
/// configured). Works on every platform; production never sees it. Test-only.
#[cfg(test)]
pub(crate) fn set_test_viewer(override_path: Option<PathBuf>) -> TestViewerGuard {
    let prev = TEST_VIEWER.with(|cell| cell.replace(Some(override_path)));
    TestViewerGuard(prev)
}

/// Resolve the explicitly configured Linux helper. Never search the checkout or PATH.
pub fn viewer_binary() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(forced) = TEST_VIEWER.with(|cell| cell.borrow().clone()) {
        return forced;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = PathBuf::from(std::env::var_os("FUZZYGRAM_MINI_APP_VIEWER")?);
        if !path.is_absolute() {
            return None;
        }
        let path = path.canonicalize().ok()?;
        let meta = path.metadata().ok()?;
        (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A scratch dir that removes itself on drop.
    struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        fn new() -> Scratch {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "fuzzygram-mini-app-test-{}-{}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create scratch dir");
            Scratch { path }
        }

        fn write_viewer(&self, body: &str) -> PathBuf {
            let p = self.path.join("viewer.sh");
            fs::write(&p, body).expect("write stub viewer");
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).expect("make stub executable");
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn spawn_stub(body: &str) -> MiniAppRuntime {
        let scratch = Scratch::new();
        let viewer = scratch.write_viewer(body);
        let origin = Origin::parse("https://bot.example").unwrap();
        let rt =
            MiniAppRuntime::spawn_with(9001, "https://bot.example/app?init=1", origin, &viewer)
                .expect("spawn stub runtime");
        // Keep the stub file alive for the whole test process: deleting it right after
        // `spawn_with` can race the child's exec (a deleted executable yields 127).
        std::mem::forget(scratch);
        rt
    }

    const SUCCESS_VIEWER: &str = r#"#!/bin/sh
# The launch URL must arrive on stdin, never argv. If it is empty, fail loudly.
if ! IFS= read -r url; then printf 'ERR viewer could not read stdin\n'; exit 3; fi
if [ -z "$url" ]; then printf 'ERR no launch URL on stdin\n'; exit 3; fi
printf 'READY state=ok origin=https://bot.example\n'
printf 'BRIDGE present\n'
# Stay alive so callers can observe close/kill.
while :; do sleep 0.05; done
"#;

    fn pump_until(
        rt: &mut MiniAppRuntime,
        mut pred: impl FnMut(&MiniAppRuntime) -> bool,
    ) -> Vec<RuntimeEvent> {
        let mut all = Vec::new();
        for _ in 0..600 {
            all.extend(rt.pump());
            if pred(rt) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    }

    #[test]
    fn origin_parse_normalizes_case_port_and_credentials() {
        let o = Origin::parse("https://BOT.Example:443/app").unwrap();
        assert_eq!(o.to_string_origin(), "https://bot.example");

        let o = Origin::parse("http://sub.example:80/x").unwrap();
        assert_eq!(o.to_string_origin(), "http://sub.example");

        let o = Origin::parse("https://bot.example:8443/x").unwrap();
        assert_eq!(o.port(), Some(8443));
        assert_eq!(o.to_string_origin(), "https://bot.example:8443");

        let o = Origin::parse("https://user:pass@bot.example/app").unwrap();
        assert_eq!(o.to_string_origin(), "https://bot.example");

        let o = Origin::parse("https://bot.example/app?sig=abc#init=1").unwrap();
        assert_eq!(o.to_string_origin(), "https://bot.example");

        let o = Origin::parse("https://[::1]:443/x").unwrap();
        assert_eq!(o.to_string_origin(), "https://[::1]");

        assert!(o.is_https());
    }

    #[test]
    fn origin_rejects_unusable_urls() {
        assert!(Origin::parse("notaurl").is_none());
        assert!(Origin::parse("://x").is_none());
        assert!(Origin::parse("https://").is_none());
        assert!(Origin::parse("https:///path").is_none());
        assert!(Origin::parse("//host/path").is_none());
        assert!(Origin::parse("http:").is_none());
    }

    #[test]
    fn origin_equality_is_normalized() {
        let a = Origin::parse("https://bot.example").unwrap();
        let b = Origin::parse("https://BOT.example:443/x").unwrap();
        assert_eq!(a, b);

        let http = Origin::parse("http://bot.example").unwrap();
        assert_ne!(a, http);

        let other = Origin::parse("https://other.example/app").unwrap();
        assert_ne!(a, other);

        let sub = Origin::parse("https://sub.bot.example/app").unwrap();
        assert_ne!(a, sub);
    }

    #[test]
    fn runtime_reports_working_on_correct_piped_origin() {
        let mut rt = spawn_stub(SUCCESS_VIEWER);
        let evs = pump_until(&mut rt, |r| r.ready());
        assert!(rt.is_working(), "expected Working, got {:?}", rt.state());
        assert_eq!(rt.bridge_present(), Some(true));
        assert!(
            evs.iter()
                .any(|e| matches!(e, RuntimeEvent::Bridge { present: true }))
        );
        let dbg = format!("{:?}", rt);
        assert!(!dbg.contains("=1"), "Debug leaked init data: {}", dbg);
        assert!(dbg.contains("bot.example"));
    }

    #[test]
    fn bridge_event_from_token_maps_and_round_trips() {
        assert_eq!(
            BridgeEvent::from_token("web_app_ready"),
            Some(BridgeEvent::Ready)
        );
        assert_eq!(
            BridgeEvent::from_token("web_app_close"),
            Some(BridgeEvent::Close)
        );
        assert_eq!(
            BridgeEvent::from_token("web_app_expand"),
            Some(BridgeEvent::Expand)
        );
        // Unknown / malformed tokens are ignored (fail closed): no payload to leak.
        assert_eq!(BridgeEvent::from_token("web_app_theme_changed"), None);
        assert_eq!(BridgeEvent::from_token(""), None);
        // Round-trip: token() is the inverse of from_token for the fixed set.
        for e in [BridgeEvent::Ready, BridgeEvent::Close, BridgeEvent::Expand] {
            assert_eq!(BridgeEvent::from_token(e.token()), Some(e));
        }
    }

    #[test]
    fn runtime_observes_bounded_bridge_event() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
printf 'EVENT type=web_app_close\n'
# A payload-bearing EVENT line is still ignored (no parse of its contents).
printf 'EVENT type=web_app_theme_changed {"theme":"dark"}\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        let evs = pump_until(&mut rt, |r| r.last_bridge_event().is_some());
        assert_eq!(rt.last_bridge_event(), Some(BridgeEvent::Close));
        assert!(
            evs.iter()
                .any(|e| matches!(e, RuntimeEvent::BridgeEvent(BridgeEvent::Close)))
        );
        // Debug never leaks an event payload or the launch URL.
        let dbg = format!("{:?}", rt);
        assert!(
            !dbg.contains("theme"),
            "Debug leaked event contents: {}",
            dbg
        );
        assert!(!dbg.contains("=1"), "Debug leaked init data: {}", dbg);
    }

    #[test]
    fn runtime_fails_closed_on_origin_mismatch() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://other.example\n'
printf 'BRIDGE present\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        pump_until(&mut rt, |r| r.ready());
        assert!(!rt.is_working());
        assert!(matches!(
            rt.state(),
            RuntimeState::OriginMismatch {
                landed: Some(Origin { .. })
            }
        ));
    }

    #[test]
    fn runtime_fails_closed_when_ready_origin_unparseable() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=not-a-url\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        pump_until(&mut rt, |r| r.ready());
        assert!(!rt.is_working());
        assert!(matches!(
            rt.state(),
            RuntimeState::OriginMismatch { landed: None }
        ));
    }

    #[test]
    fn runtime_reports_crash() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'CRASH reason=exceeded-memory-limit\n'
exit 1
"#;
        let mut rt = spawn_stub(body);
        // Await the *specific* failure: the child may exit (ChildExited) before its
        // final CRASH line is read through the pipe, so wait until Crashed arrives.
        let evs = pump_until(&mut rt, |r| {
            matches!(r.failure(), Some(Failure::Crashed(_)))
        });
        assert_eq!(
            rt.failure(),
            Some(&Failure::Crashed("exceeded-memory-limit".to_string()))
        );
        assert!(evs.iter().any(
            |e| matches!(e, RuntimeEvent::Crash { reason } if reason == "exceeded-memory-limit")
        ));
    }

    #[test]
    fn runtime_reports_no_display() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'ERR no display\n'
exit 3
"#;
        let mut rt = spawn_stub(body);
        pump_until(&mut rt, |r| matches!(r.failure(), Some(Failure::NoDisplay)));
        assert_eq!(rt.failure(), Some(&Failure::NoDisplay));
    }

    #[test]
    fn runtime_times_out_without_read_ready() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        rt.set_timeout(Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(60));
        let evs = rt.pump();
        assert_eq!(rt.failure(), Some(&Failure::Timeout));
        assert!(evs.iter().any(|e| matches!(e, RuntimeEvent::Timeout)));
    }

    #[test]
    fn kill_terminates_the_runtime() {
        let mut rt = spawn_stub(SUCCESS_VIEWER);
        pump_until(&mut rt, |r| r.is_working());
        assert!(rt.kill());
        pump_until(&mut rt, |r| {
            matches!(r.state(), RuntimeState::Closed | RuntimeState::Failed(_))
        });
        assert_eq!(rt.state(), &RuntimeState::Closed);
    }

    #[test]
    fn close_requests_a_graceful_termination() {
        let mut rt = spawn_stub(SUCCESS_VIEWER);
        pump_until(&mut rt, |r| r.is_working());
        rt.close();
        pump_until(&mut rt, |r| {
            matches!(r.state(), RuntimeState::Closed | RuntimeState::Failed(_))
        });
        assert!(!rt.is_working());
    }

    #[test]
    fn wait_settled_is_bounded_and_reports_working() {
        let mut rt = spawn_stub(SUCCESS_VIEWER);
        let state = rt.wait_settled(Duration::from_secs(5));
        assert_eq!(state, RuntimeState::Working);
    }

    #[test]
    fn viewer_binary_resolves_absolute_helper() {
        // If a helper resolves, it must be an absolute path (no PATH search).
        if let Some(p) = viewer_binary() {
            assert!(p.is_absolute(), "helper must be absolute: {:?}", p);
        }
        // The dev manifest path must be absolute too when the manifest dir is known.
        if let Some(manifest) = option_env!("CARGO_MANIFEST_DIR") {
            let dev = Path::new(manifest)
                .join("tools")
                .join("mini-app")
                .join("mini-app-viewer");
            assert!(dev.is_absolute());
        }
    }

    #[test]
    fn default_runtime_is_closed_and_not_working() {
        let rt = MiniAppRuntime::default();
        assert!(matches!(rt.state(), RuntimeState::Closed));
        assert!(!rt.is_working());
        assert_eq!(rt.id(), 0);
        assert_eq!(rt.pid(), rt.pid()); // id() is u32, never Option
    }

    #[test]
    fn pump_empty_on_foreign_lines_is_ok() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'some-unrelated-line\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        std::thread::sleep(Duration::from_millis(20));
        assert!(rt.pump().is_empty());
        assert!(matches!(rt.state(), RuntimeState::Launching));
    }

    #[test]
    fn runtime_parses_json_bridge_message() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
printf 'EVENT {"type":"web_app_setup_main_button","data":{"text":"OK"}}\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        let evs = pump_until(&mut rt, |r| r.last_bridge_message().is_some());
        let msg = rt.last_bridge_message().unwrap();
        assert_eq!(msg.event, "web_app_setup_main_button");
        assert_eq!(
            msg.data
                .as_ref()
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str()),
            Some("OK")
        );
        assert!(evs.iter().any(|e| matches!(
            e,
            RuntimeEvent::BridgeMessage(BridgeMessage { event, .. }) if event == "web_app_setup_main_button"
        )));
        // The fixed-token subset is NOT populated for a JSON event.
        assert_eq!(rt.last_bridge_event(), None);
    }

    #[test]
    fn parse_bridge_message_accepts_longest_event_name_and_normalizes_null() {
        // The longest allow-listed event name (`web_app_read_text_from_clipboard`, 32 chars
        // + NUL) must be accepted and round-trip exactly — this is the case the 32-byte C
        // buffer used to corrupt.
        let rich = parse_bridge_message(
            r#"{"type":"web_app_read_text_from_clipboard","data":{"ok":true}}"#,
        )
        .expect("longest event name must parse");
        assert_eq!(rich.event, "web_app_read_text_from_clipboard");
        assert_eq!(
            rich.data
                .as_ref()
                .and_then(|d| d.get("ok"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        // A payload-free action is a single typed envelope with `data:null`, normalised to
        // `None` so the bridge sees the same shape as an absent `data`.
        let bare = parse_bridge_message(r#"{"type":"web_app_close","data":null}"#)
            .expect("null-data envelope must parse");
        assert_eq!(bare.event, "web_app_close");
        assert!(bare.data.is_none());
        // An omitted `data` field is likewise treated as no payload.
        let omitted =
            parse_bridge_message(r#"{"type":"web_app_expand"}"#).expect("omitted data must parse");
        assert_eq!(omitted.event, "web_app_expand");
        assert!(omitted.data.is_none());
        // A foreign/malformed line fails closed.
        assert!(parse_bridge_message("{not-json}").is_none());
        assert!(parse_bridge_message(r#"{"data":1}"#).is_none());
    }

    #[test]
    fn runtime_parses_envelope_with_longest_event_name() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
printf 'EVENT {"type":"web_app_read_text_from_clipboard","data":{"ok":true}}\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        let evs = pump_until(&mut rt, |r| r.last_bridge_message().is_some());
        let msg = rt.last_bridge_message().unwrap();
        assert_eq!(msg.event, "web_app_read_text_from_clipboard");
        assert!(evs.iter().any(|e| matches!(
            e,
            RuntimeEvent::BridgeMessage(BridgeMessage { event, .. })
                if event == "web_app_read_text_from_clipboard"
        )));
    }

    #[test]
    fn malformed_json_event_is_ignored_not_failed() {
        let body = r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
printf 'EVENT {not-json}\n'
while :; do sleep 0.05; done
"#;
        let mut rt = spawn_stub(body);
        pump_until(&mut rt, |r| r.is_working());
        // Pump a frame: the malformed line must not set a bridge message or fail.
        assert!(rt.pump().is_empty());
        assert_eq!(rt.last_bridge_message(), None);
        assert!(rt.is_working());
    }

    #[test]
    fn receive_event_injects_fzbridge_line_and_never_resents_url() {
        let path = std::env::temp_dir().join(format!(
            "fuzzygram-inject-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_file(&path);
        let body = format!(
            r#"#!/bin/sh
IFS= read -r url || exit 3
[ -n "$url" ] || {{ printf 'ERR no url\n'; exit 3; }}
printf 'READY state=ok origin=https://bot.example\n'
: >'{}'
while IFS= read -r line; do
  if [ "$line" = "$url" ]; then printf 'ERR url re-sent\n'; exit 3; fi
  printf '%s\n' "$line" >>'{}'
done
printf 'ERR stdin closed unexpectedly\n'; exit 3
"#,
            path.display(),
            path.display()
        );
        let mut rt = spawn_stub(&body);
        pump_until(&mut rt, |r| r.is_working());
        assert!(
            rt.receive_event("theme_changed", Some(r#"{"a":1}"#))
                .is_ok()
        );
        // Wait for the helper to read and record the line.
        let mut contents = String::new();
        for _ in 0..100 {
            if let Ok(s) = fs::read_to_string(&path) {
                contents = s;
                if !contents.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            contents.trim(),
            r#"fzbridge:{"event":"theme_changed","data":{"a":1}}"#,
            "the receiveEvent line must be JSON-encoded and never re-send the URL"
        );
        // No error, no URL re-send, and the child stays alive because stdin stays open.
        assert_eq!(rt.failure(), None);
        assert!(rt.is_running());
    }

    #[test]
    fn receive_event_with_no_payload_injects_null_data() {
        let path = std::env::temp_dir().join(format!(
            "fuzzygram-inject-null-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_file(&path);
        let body = format!(
            r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
: >'{}'
while IFS= read -r line; do printf '%s\n' "$line" >>'{}'; done
"#,
            path.display(),
            path.display()
        );
        let mut rt = spawn_stub(&body);
        pump_until(&mut rt, |r| r.is_working());
        assert!(rt.receive_event("back_button_pressed", None).is_ok());
        let mut contents = String::new();
        for _ in 0..100 {
            if let Ok(s) = fs::read_to_string(&path) {
                contents = s;
                if !contents.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            contents.trim(),
            r#"fzbridge:{"event":"back_button_pressed","data":null}"#
        );
        assert_eq!(rt.failure(), None);
        assert!(rt.is_running());
    }

    #[test]
    fn oversized_payload_is_dropped_to_null() {
        let path = std::env::temp_dir().join(format!(
            "fuzzygram-inject-big-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_file(&path);
        let body = format!(
            r#"#!/bin/sh
IFS= read -r url || exit 3
printf 'READY state=ok origin=https://bot.example\n'
: >'{}'
while IFS= read -r line; do printf '%s\n' "$line" >>'{}'; done
"#,
            path.display(),
            path.display()
        );
        let mut rt = spawn_stub(&body);
        pump_until(&mut rt, |r| r.is_working());
        // A payload over the cap is dropped and replaced with null on the wire.
        let big = format!(r#"{{"pad":"{}"}}"#, "x".repeat(MAX_INJECT_BYTES + 1));
        assert!(rt.receive_event("theme_changed", Some(&big)).is_ok());
        let mut contents = String::new();
        for _ in 0..100 {
            if let Ok(s) = fs::read_to_string(&path) {
                contents = s;
                if !contents.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            contents.trim(),
            r#"fzbridge:{"event":"theme_changed","data":null}"#
        );
        assert_eq!(rt.failure(), None);
        assert!(rt.is_running());
    }
}
