//! Separate-window inline YouTube player via the opt-in WebKitGTK Mini App helper.
//!
//! This is the Rust half of an *inline* YouTube player. It drives the guarded native
//! helper (`tools/mini-app/webkit_viewer.c`) with `--youtube`, which opens its own GTK3
//! top-level window and embeds the video through the official YouTube IFrame API. It is
//! deliberately a separate window, not an inline egui surface: the viewer is a Linux-only
//! WebKitGTK runtime that has no egui dependency of its own.
//!
//! # Opt-in and fail-closed
//!
//! The player only opens when `FUZZGYRAM_MINI_APP_VIEWER` (the same absolute helper path
//! the Mini App runtime uses) is set and absolute; otherwise [`YoutubePlayer::open`]
//! returns [`OpenError::Unavailable`] and the host falls back to the ordinary browser via
//! [`crate::telegram::youtube::VideoId::watch_url`]. It never opens a window for a video
//! the host cannot play inline.
//!
//! # Process handling
//!
//! Spawning and teardown mirror [`crate::telegram::mini_app_runtime`]:
//!
//! - the child's environment is cleared except for explicit display/session selectors,
//! - the video id travels exclusively on the child's stdin (never argv, never a URL),
//! - stdout is drained on a background thread through a *bounded* [`sync_channel`], so a
//!   verbose/malformed viewer cannot grow memory without bound; an oversized record is
//!   dropped whole (never sliced at a byte offset),
//! - dropping the controller kills and reaps the child so an account/auth change never
//!   leaks a window.
//!
//! # Events and privacy
//!
//! The helper speaks only typed JSON envelopes (`{type, data}`) on stdout. The controller
//! maps them to [`Event`] and never logs the video's URL — only the bare [`VideoId`] is
//! ever printed via its `Debug`/`Display`, so a log never leaks a tracking URL or a
//! message-supplied embed HTML string.
//!
//! # Handoff (what the lead wires)
//!
//! ```text
//! let id = super::youtube::parse(url).map(...)  // already validated
//! let mut player = YoutubePlayer::open(&id)?;    // OpenError::Unavailable => browser
//! for ev in player.poll() { /* route Event::Ready/Error/Fallback/OpenExternal/Closed */ }
//! let delay = player.next_repaint_after();        // request_repaint_after(delay)
//! ...
//! player.close();                                 // chat / account change or exit
//! // only one player at a time: replacing the host's Option<YoutubePlayer> drops (and
//! // closes) the previous one.
//! ```
//!
//! The session owns the gate: it holds the [`YoutubePlayer`], polls it each frame while open,
//! and closes it on chat switch / auth loss. The host currently consumes only
//! [`YoutubePlayer::open`], [`YoutubePlayer::poll`] and [`YoutubePlayer::next_repaint_after`];
//! the remaining accessors/control surface is a public contract exercised by this module's own
//! unit tests, so it is allowed as dead code outside tests.
#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

use super::youtube::{self, VideoId};

/// The environment variable naming the absolute path to the Mini App / player helper.
/// Shares the same helper with [`crate::telegram::mini_app_runtime`].
const VIEWER_ENV: &str = "FUZZYGRAM_MINI_APP_VIEWER";

/// Cap on a single parsed line length. The helper caps each emitted record to this, and
/// the reader rejects any oversized record outright (never slices mid-UTF-8).
const MAX_LINE_BYTES: usize = 4096;

/// Cap on the number of queued, not-yet-drained stdout records. A bounded channel gives
/// the reader thread backpressure so a verbose viewer cannot grow memory without bound.
const MAX_QUEUED_LINES: usize = 256;

/// How often the host should repaint while a player is live so the event queue can be
/// drained promptly without spinning the UI.
const POLL_INTERVAL: Duration = Duration::from_millis(80);

/// Display/session selectors the child is allowed to inherit (mirrors the Mini App
/// runtime); everything else in the parent env is cleared.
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

// --------------------------------------------------------------------------- Errors

/// Why a player could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The helper path env is unset or not absolute: no native player is available, so
    /// the host should fall back to opening the video in the system browser.
    Unavailable,
    /// The helper was located but could not be spawned or driven.
    Io(std::io::Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Unavailable => {
                write!(f, "no native YouTube player helper configured")
            }
            OpenError::Io(e) => write!(f, "youtube player helper: {e}"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpenError::Unavailable => None,
            OpenError::Io(e) => Some(e),
        }
    }
}

// ---------------------------------------------------------------------------- Events

/// A notable transition surfaced by the native player. The controller never logs a URL
/// beyond the video id itself; a browser fallback URL is carried as data only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The player window loaded the embed page and is ready to show the player.
    Ready,
    /// A generic player error from a code not mapped to a fallback.
    Error { code: u32 },
    /// The video cannot play inline (embedding disabled, or the video is unavailable or
    /// deleted). The host should offer "Open in YouTube" via
    /// [`crate::telegram::youtube::VideoId::watch_url`].
    Fallback { code: u32 },
    /// A navigation or new-window request was denied (outside the embedded allow-list).
    /// The host should offer the system browser at the given URL.
    OpenExternal { url: String },
    /// The player window closed (user closed it, or the web process terminated).
    Closed,
}

// ---------------------------------------------------------------------------- State

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Spawned; no `ready` envelope yet.
    Launching,
    /// The embed page finished loading.
    Ready,
    /// The helper reported an `error` envelope (mapped to a fallback or generic error).
    Failed,
    /// The window is gone / we terminated it.
    Closed,
}

// --------------------------------------------------------------------------- Player

/// A single running inline YouTube player window.
///
/// Owns one child helper process (`--youtube`). The validated video id is written to the
/// child's stdin; stdout is drained on a bounded background reader and consumed by
/// [`YoutubePlayer::poll`]. Opening another player while one is open simply replaces the
/// host's `Option<YoutubePlayer>`: dropping the previous instance kills and reaps it, so
/// only one player window is ever open at a time.
pub struct YoutubePlayer {
    video_id: VideoId,
    helper: PathBuf,
    child: Child,
    rx: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    state: State,
    /// Set once a `closed` envelope was emitted or the child was observed to exit, so
    /// the host is never told "closed" twice for the same window.
    closed_emitted: bool,
}

impl fmt::Debug for YoutubePlayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit every URL: only the validated video id is logged.
        f.debug_struct("YoutubePlayer")
            .field("video_id", &self.video_id.as_id())
            .field("state", &self.state)
            .field("closed_emitted", &self.closed_emitted)
            .finish()
    }
}

impl YoutubePlayer {
    /// Open a separate-window inline player for `video`, if the native helper is
    /// configured. Returns [`OpenError::Unavailable`] when the helper env is unset or not
    /// absolute, so the host can fall back to the browser.
    pub fn open(video: &VideoId) -> Result<YoutubePlayer, OpenError> {
        let helper = helper_binary().ok_or(OpenError::Unavailable)?;
        Self::open_with(video, &helper)
    }

    /// [`YoutubePlayer::open`] with an explicit helper path (used by tests).
    fn open_with(video: &VideoId, helper: &std::path::Path) -> Result<YoutubePlayer, OpenError> {
        // Defensive: the id must already have been validated by youtube::parse. Fail
        // closed rather than send an id the helper would reject.
        if !youtube::is_valid_video_id(video.as_id()) {
            return Err(OpenError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid youtube video id: {:?}", video.as_id()),
            )));
        }

        let mut cmd = Command::new(helper);
        cmd.arg("--youtube")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        // Display / session selectors: the only environment the child may see.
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
                    Err(e) => return Err(OpenError::Io(e)),
                }
            }
        };

        // Convey the validated video id exclusively on stdin: never argv, never a URL.
        // The helper reads exactly one line and then proceeds; closing stdin here is a
        // no-op for the player (there are no native->page injections to follow).
        let mut stdin = child.stdin.take().ok_or_else(|| {
            OpenError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "youtube player stdin was not piped",
            ))
        })?;
        if let Err(e) =
            writeln!(stdin, "{{\"video_id\":\"{}\"}}", video.as_id()).and_then(|_| stdin.flush())
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OpenError::Io(e));
        }
        drop(stdin); // the helper needs nothing else on stdin

        let stdout = child.stdout.take().ok_or_else(|| {
            OpenError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "youtube player stdout was not piped",
            ))
        })?;
        let (tx, rx) = sync_channel(MAX_QUEUED_LINES);
        let reader = thread::spawn(move || drain_stdout(stdout, tx));

        Ok(YoutubePlayer {
            video_id: video.clone(),
            helper: helper.to_path_buf(),
            child,
            rx,
            reader: Some(reader),
            state: State::Launching,
            closed_emitted: false,
        })
    }

    /// The video this player is bound to (safe to log).
    pub fn video_id(&self) -> &VideoId {
        &self.video_id
    }

    /// The helper binary path this player was spawned with.
    pub fn helper_path(&self) -> &std::path::Path {
        &self.helper
    }

    /// The child OS pid (0 if unknown/not spawned).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The current readiness state (safe to log; never a URL).
    pub fn state(&self) -> &State {
        &self.state
    }

    /// True once the embed page loaded.
    pub fn is_ready(&self) -> bool {
        self.state == State::Ready
    }

    /// True if the window has not been reported/observed as closed.
    pub fn is_open(&self) -> bool {
        self.state != State::Closed
    }

    /// The privacy-enhanced embed URL for this video (matches the helper's embed).
    pub fn embed_url(&self) -> String {
        self.video_id.embed_url()
    }

    /// Whether the child process has not yet been reaped (still alive or not reaped).
    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().map(|s| s.is_none()).unwrap_or(true)
    }

    /// Gracefully request the player window to close. Non-blocking: the lead keeps
    /// calling [`YoutubePlayer::poll`] until [`Event::Closed`] is observed. Dropping the
    /// player is a hard fallback: it SIGKILLs and reaps the child.
    pub fn close(&mut self) {
        #[cfg(unix)]
        {
            let _ = self.signal(Signal::Term);
        }
        #[cfg(not(unix))]
        let _ = &self;
    }

    /// Hard-kill the player (SIGKILL). Returns false if it had already exited.
    pub fn kill(&mut self) -> bool {
        self.child.kill().is_ok()
    }

    /// Drain pending child records and process exit, applying them to internal state.
    /// Non-blocking: reads only what is already queued. Call every frame.
    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(line) = self.rx.try_recv() {
            if let Some(ev) = self.apply_line(&line) {
                events.push(ev);
            }
        }
        self.poll_exit(&mut events);
        events
    }

    /// The duration before the host should repaint (so it can drain the player again), or
    /// `None` once the window is closed. Call `ctx.request_repaint_after` with it.
    pub fn next_repaint_after(&self) -> Option<Duration> {
        if self.state == State::Closed {
            None
        } else {
            Some(POLL_INTERVAL)
        }
    }

    fn apply_line(&mut self, line: &str) -> Option<Event> {
        let ev = decode_event(line)?;
        match &ev {
            Event::Ready => self.state = State::Ready,
            Event::Closed => {
                if !self.closed_emitted {
                    self.closed_emitted = true;
                    self.state = State::Closed;
                }
            }
            Event::Error { .. } | Event::Fallback { .. } => self.state = State::Failed,
            Event::OpenExternal { .. } => {}
        }
        Some(ev)
    }

    fn poll_exit(&mut self, events: &mut Vec<Event>) {
        // Reaps the child if it has already exited (try_wait returns Some on Unix once the
        // process has been waited; a subsequent call returns None).
        let exited = matches!(self.child.try_wait(), Ok(Some(_)));
        if !exited {
            return;
        }
        // Whether closed normally, crashed, or exited on a denied open, the window is gone
        // and the host must stop. Emit `Closed` exactly once.
        if !self.closed_emitted {
            self.closed_emitted = true;
            self.state = State::Closed;
            events.push(Event::Closed);
        }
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
}

impl Drop for YoutubePlayer {
    fn drop(&mut self) {
        // Kill the viewer if it is still alive; SIGKILL cannot be ignored.
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        // Reap deterministically so no zombie accumulates.
        let _ = self.child.wait();
        // Detach the reader thread: it ends on its own once the pipe hits EOF after the
        // child dies, so we never block a frame on a join.
        self.reader.take();
    }
}

// ------------------------------------------------------------- event interpretation

/// Decode a single typed JSON envelope line into an [`Event`].
///
/// Only the fixed set of envelope `type`s is accepted; a foreign/malformed line yields
/// `None` (fail closed at the native gate, no state change). Non-fallback `error` codes
/// become [`Event::Error`]; 101/150 (embedding disabled) and 2/5/100 (invalid parameter,
/// HTML5 error, video unavailable) become [`Event::Fallback`], which is the signal for the
/// host to offer "Open in YouTube".
fn decode_event(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line).ok()?;
    let ty = v.get("type")?.as_str()?;
    match ty {
        "ready" => Some(Event::Ready),
        "closed" => Some(Event::Closed),
        "error" => {
            let code = v
                .get("data")
                .and_then(|d| d.get("code"))
                .and_then(|c| c.as_u64())
                .map(|c| c as u32)
                .unwrap_or(0);
            Some(if is_fallback_code(code) {
                Event::Fallback { code }
            } else {
                Event::Error { code }
            })
        }
        "open_external" => {
            let url = v
                .get("data")
                .and_then(|d| d.get("url"))
                .and_then(|u| u.as_str())
                .unwrap_or_default()
                .to_owned();
            Some(Event::OpenExternal { url })
        }
        _ => None,
    }
}

/// The IFrame API onError codes that mean "cannot play inline": the owner disabled
/// embedding (101, 150), the video id is invalid (2), a player error occurred (5), or the
/// video is not found/private/deleted (100). All of them should surface a browser
/// fallback rather than a dead window.
fn is_fallback_code(code: u32) -> bool {
    matches!(code, 101 | 150 | 2 | 5 | 100)
}

// ------------------------------------------------------------- navigation allow-list

/// The set of https hosts the embedded player is ever allowed to navigate to / open, kept
/// in lockstep with the C helper (`tools/mini-app/webkit_viewer.c`). Subdomains of each
/// entry are allowed (www.youtube.com, i.ytimg.com, redirector.googlevideo.com, ...), and
/// the player's own document origin is always permitted.
const YOUTUBE_ALLOWED_HOSTS: &[&str] = &[
    "youtube-nocookie.com",
    "youtube.com",
    "ytimg.com",
    "googlevideo.com",
    "google.com",
    "gstatic.com",
    "fuzzygram.app",
];

/// The pure-Rust mirror of the C navigation allow-list: true only for an https absolute
/// URL whose (lower-cased, userinfo-stripped) host is allowed. Fails closed for any other
/// scheme/host/unparseable URL. Kept as a testable mirror of the C list.
fn youtube_navigation_allows(url: &str) -> bool {
    if url.len() > 2048 || url.is_empty() {
        return false;
    }
    // The blank initial document WebKit uses before a load is always allowed, mirroring
    // the C helper, so the first page is never reported as an external request.
    if url == "about:blank" {
        return true;
    }
    let parsed = match url::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return false,
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false; // fail closed on userinfo, like the C origin mirror
    }
    let host = match parsed.host_str() {
        Some(h) => h.to_ascii_lowercase(),
        None => return false,
    };
    YOUTUBE_ALLOWED_HOSTS.iter().any(|allowed| {
        host == *allowed
            || host
                .strip_suffix(allowed)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

// ----------------------------------------------------------------- viewer resolution

/// Resolve the explicitly configured helper. Never search the checkout or PATH. Returns
/// `None` (=> [`OpenError::Unavailable`]) when the env is unset or not absolute.
fn helper_binary() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(VIEWER_ENV)?);
    if !path.is_absolute() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = path.metadata().ok()?;
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(path)
}

// --------------------------------------------------------------- stdout drainer

/// Drain the child stdout, forwarding trimmed lines into a bounded queue. Any single
/// record larger than [`MAX_LINE_BYTES`] is dropped whole — never sliced at a byte
/// offset — so a malformed record cannot split a UTF-8 sequence or truncate a JSON line.
fn drain_stdout(stdout: impl Read, tx: SyncSender<String>) {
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

// ----------------------------------------------------------------------- signals

/// A tiny, self-contained signal abstraction so `close()` never shells out.
#[cfg(unix)]
#[derive(Clone, Copy)]
enum Signal {
    Term = 15,
}

/// Minimal, dependency-free `kill(2)` wrapper (only used on Unix).
#[cfg(unix)]
fn libc_like_kill(pid: u32, sig: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, sig) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(not(unix))]
    use std::path::Path;
    #[cfg(unix)]
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Serialize tests that mutate the process environment (the helper path env).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A scratch dir that removes itself on drop.
    #[cfg(unix)]
    struct Scratch {
        path: PathBuf,
    }

    #[cfg(unix)]
    impl Scratch {
        fn new() -> Scratch {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "fuzzygram-youtube-player-test-{}-{}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create scratch dir");
            Scratch { path }
        }

        fn write_helper(&self, body: &str) -> PathBuf {
            let p = self.path.join("viewer.sh");
            fs::write(&p, body).expect("write stub helper");
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).expect("make stub executable");
            p
        }
    }

    #[cfg(unix)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Restore the process env to its prior value on drop.
    struct EnvGuard {
        key: String,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &str, value: Option<std::ffi::OsString>) -> EnvGuard {
            let prev = std::env::var_os(key);
            // SAFETY: test-only; guarded by ENV_LOCK so no other env-mutating test runs.
            unsafe {
                match &value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            EnvGuard {
                key: key.to_string(),
                prev,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: test-only; guarded by ENV_LOCK.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(&self.key, v),
                    None => std::env::remove_var(&self.key),
                }
            }
        }
    }

    fn sample_id() -> VideoId {
        crate::telegram::youtube::parse("https://youtu.be/abcDEF012-_?si=tracking")
            .expect("sample id must parse")
    }

    #[cfg(unix)]
    fn pump_until_running(player: &mut YoutubePlayer) -> Vec<Event> {
        let mut all = Vec::new();
        for _ in 0..600 {
            all.extend(player.poll());
            if player.is_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    }

    /// A helper that stays alive so callers can observe close/kill and replacement.
    #[cfg(unix)]
    const STAY_ALIVE_HELPER: &str = r#"#!/bin/sh
IFS= read -r line || exit 3
[ -n "$line" ] || { printf '{"type":"error","data":{"code":0}}\n'; exit 3; }
printf '{"type":"ready","data":null}\n'
while :; do sleep 0.05; done
"#;

    #[test]
    fn open_is_unavailable_when_env_unset() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _g = EnvGuard::set(VIEWER_ENV, None);
        let err = YoutubePlayer::open(&sample_id()).unwrap_err();
        assert!(matches!(err, OpenError::Unavailable), "got {err:?}");
    }

    #[test]
    fn open_is_unavailable_when_env_is_relative() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _g = EnvGuard::set(VIEWER_ENV, Some("relative/helper".into()));
        let err = YoutubePlayer::open(&sample_id()).unwrap_err();
        assert!(matches!(err, OpenError::Unavailable), "got {err:?}");
    }

    #[test]
    fn is_valid_video_id_matches_c_shapes_exactly() {
        for ok in ["abcDEF012-_", "0123456789a", "ABCDEFGHIJK", "-_-_-_-_-_-"] {
            assert!(youtube::is_valid_video_id(ok), "{ok}");
        }
        for bad in [
            "short",
            "123456789012",
            "abcDEF012!",
            "abcDEF012",
            "",
            "abcDEF012-_-",
        ] {
            assert!(!youtube::is_valid_video_id(bad), "{bad}");
        }
    }

    #[test]
    fn navigation_allow_list_matches_the_expected_https_hosts() {
        for ok in [
            "https://www.youtube-nocookie.com/embed/abcDEF012-_?autoplay=0",
            "https://www.youtube.com/iframe_api",
            "https://youtube.com/embed/x",
            "https://i.ytimg.com/vi/abc/0.jpg",
            "https://redirector.googlevideo.com/videoplayback?x=1",
            "https://www.google.com/",
            "https://www.gstatic.com/x",
            "https://WWW.YOUTUBE.COM/x",
            "https://youtube.com:443/x",
            "https://www.youtube.com:8443/x",
            "https://fuzzygram.app/",
            "about:blank",
        ] {
            assert!(youtube_navigation_allows(ok), "{ok}");
        }
        for bad in [
            "http://www.youtube.com/",
            "https://evil.example/x",
            "https://not-youtube.com/x",
            "https://www.youtube.com.evil.test/x",
            "https://youtube.com@evil.test/x",
            "https://evil.test@youtube.com/x",
            "https://[::1]/x",
            "",
            "not-a-url",
        ] {
            assert!(!youtube_navigation_allows(bad), "{bad}");
        }
    }

    #[test]
    fn decode_event_parses_every_envelope_type() {
        assert_eq!(
            decode_event(r#"{"type":"ready","data":null}"#),
            Some(Event::Ready)
        );
        assert_eq!(
            decode_event(r#"{"type":"closed","data":null}"#),
            Some(Event::Closed)
        );
        // Error codes map to Fallback when they mean "cannot play inline".
        for code in [101u32, 150, 2, 5, 100] {
            assert_eq!(
                decode_event(&format!(r#"{{"type":"error","data":{{"code":{code}}}}}"#)),
                Some(Event::Fallback { code }),
                "code {code}"
            );
        }
        // A non-fallback code stays a generic error.
        assert_eq!(
            decode_event(r#"{"type":"error","data":{"code":0}}"#),
            Some(Event::Error { code: 0 })
        );
        // External opens carry the URL as data.
        assert_eq!(
            decode_event(r#"{"type":"open_external","data":{"url":"https://youtube.com/x"}}"#),
            Some(Event::OpenExternal {
                url: "https://youtube.com/x".to_string()
            })
        );
        // Malformed / foreign lines fail closed.
        assert_eq!(decode_event("{not-json}"), None);
        assert_eq!(decode_event(r#"{"data":1}"#), None);
        assert_eq!(decode_event(r#"{"type":"bogus","data":null}"#), None);
    }

    #[test]
    fn fallback_code_map_is_exact() {
        for code in [101u32, 150, 2, 5, 100] {
            assert!(is_fallback_code(code), "{code}");
        }
        for code in [0u32, 1, 3, 4, 6, 99, 1000] {
            assert!(!is_fallback_code(code), "{code}");
        }
    }

    /// The process test: spawn a real child helper, drain it, then replace it with a
    /// second player and verify the first is closed (no leak).
    #[test]
    #[cfg(unix)]
    fn opening_another_closes_the_first() {
        let scratch = Scratch::new();
        let helper = scratch.write_helper(STAY_ALIVE_HELPER);
        let id = sample_id();
        let mut first = YoutubePlayer::open_with(&id, &helper).expect("open first");
        let evs = pump_until_running(&mut first);
        assert!(matches!(first.state(), State::Ready));
        assert!(evs.iter().any(|e| matches!(e, Event::Ready)));
        let first_pid = first.pid();
        assert!(process_exists(first_pid));

        // Opening another player replaces the first; dropping it closes the window.
        let mut second = YoutubePlayer::open_with(&id, &helper).expect("open second");
        drop(first);

        // Allow the killed child to be reaped.
        let mut gone = false;
        for _ in 0..100 {
            if !process_exists(first_pid) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            gone,
            "first player child {first_pid} still alive after replacement"
        );

        let evs2 = pump_until_running(&mut second);
        assert!(matches!(second.state(), State::Ready));
        assert!(evs2.iter().any(|e| matches!(e, Event::Ready)));
    }

    /// The player must never log a URL: Debug should only surface the bare video id.
    #[test]
    fn debug_never_logs_urls_beyond_the_video_id() {
        let player = YoutubePlayer {
            video_id: sample_id(),
            helper: Path::new("/tmp/helper").to_path_buf(),
            child: spawn_trivial_child(),
            rx: sync_channel(1).1,
            reader: None,
            state: State::Ready,
            closed_emitted: false,
        };
        let dbg = format!("{player:?}");
        assert!(dbg.contains("abcDEF012-_"), "{dbg}");
        assert!(!dbg.contains("youtube-nocookie"), "{dbg}");
        assert!(!dbg.contains("watch?v="), "{dbg}");
    }

    /// Exercise every controller accessor so the whole public surface is callable and no
    /// dead-code lint fires for the test build.
    #[test]
    #[cfg(unix)]
    fn controller_public_surface_is_callable() {
        let scratch = Scratch::new();
        let helper = scratch.write_helper(STAY_ALIVE_HELPER);
        let mut player = YoutubePlayer::open_with(&sample_id(), &helper).expect("open player");
        let evs = pump_until_running(&mut player);

        assert_eq!(player.video_id().as_id(), "abcDEF012-_");
        assert_eq!(player.helper_path(), helper.as_path());
        assert!(player.pid() > 0, "pid must be a real child");
        assert!(player.state() == &State::Ready || player.state() == &State::Launching);
        assert!(player.is_ready());
        assert!(player.is_open());
        assert!(player.embed_url().contains("/embed/abcDEF012-_?autoplay=0"));
        assert!(player.embed_url().contains("origin=https://fuzzygram.app"));
        assert!(player.is_running());
        assert!(player.next_repaint_after().is_some());
        assert!(evs.iter().any(|e| matches!(e, Event::Ready)));
        // Once closed the controller stops asking for repaints.
        player.kill();
        for _ in 0..200 {
            player.poll();
            if !player.is_open() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!player.is_open());
        assert_eq!(player.next_repaint_after(), None);
    }

    /// On non-Unix the shell-script scratch helper is unavailable, so build a player
    /// directly and exercise every controller accessor so no dead-code lint fires for
    /// the test build (the Unix counterpart at [`controller_public_surface_is_callable`]
    /// runs the real child helper instead).
    #[test]
    #[cfg(not(unix))]
    fn controller_public_surface_is_callable_non_unix() {
        let mut player = YoutubePlayer {
            video_id: sample_id(),
            helper: Path::new("viewer").to_path_buf(),
            child: spawn_trivial_child(),
            rx: sync_channel(1).1,
            reader: None,
            state: State::Ready,
            closed_emitted: false,
        };

        assert_eq!(player.video_id().as_id(), "abcDEF012-_");
        assert_eq!(player.helper_path(), Path::new("viewer"));
        assert!(player.pid() > 0, "pid must be a real child");
        assert_eq!(player.state(), &State::Ready);
        assert!(player.is_ready());
        assert!(player.is_open());
        assert!(player.embed_url().contains("/embed/abcDEF012-_?autoplay=0"));
        assert!(player.embed_url().contains("origin=https://fuzzygram.app"));
        player.kill();
        player.close();
        let _ = player.is_running();
        let _ = player.next_repaint_after();
        let _ = player.poll();
    }

    #[test]
    #[cfg(unix)]
    fn close_requests_graceful_termination() {
        let scratch = Scratch::new();
        let helper = scratch.write_helper(STAY_ALIVE_HELPER);
        let mut player = YoutubePlayer::open_with(&sample_id(), &helper).expect("open player");
        pump_until_running(&mut player);
        assert!(player.is_ready());
        player.close();
        let mut closed = false;
        for _ in 0..300 {
            if player.poll().iter().any(|e| matches!(e, Event::Closed)) {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed, "close() must surface Event::Closed");
        assert!(!player.is_open());
    }

    #[test]
    #[cfg(unix)]
    fn kill_terminates_the_player() {
        let scratch = Scratch::new();
        let helper = scratch.write_helper(STAY_ALIVE_HELPER);
        let mut player = YoutubePlayer::open_with(&sample_id(), &helper).expect("open player");
        pump_until_running(&mut player);
        assert!(player.is_ready());
        assert!(player.kill());
        let mut closed = false;
        for _ in 0..300 {
            if player.poll().iter().any(|e| matches!(e, Event::Closed)) {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed, "kill() must surface Event::Closed");
    }

    /// A child that does nothing but stay alive long enough to not be a zombie yet.
    fn spawn_trivial_child() -> Child {
        Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn trivial child")
    }

    /// Process existence via `kill(pid, 0)`; EPERM (1) still means it exists.
    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let r = unsafe { kill(pid as i32, 0) };
        if r == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
    }
}
