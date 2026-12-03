//! Desktop OS toasts for new incoming messages, via the freedesktop
//! `org.freedesktop.Notifications` service over D-Bus.
//!
//! This is the *only* place that touches D-Bus. Everything before the toast is
//! built is pure: [`compose_toast`] turns a [`ToastInput`] (already alias- and
//! SFW-agnostic) plus the [`PrivacyPrefs`] into a [`ToastRequest`], applying the
//! notification redaction, streamer-mode override, phone masking, newline
//! collapse and char-safe truncation *before* any text leaves the UI thread.
//! The summary is always plain text; the body is only `&`/`<`/`>`-escaped later,
//! in the worker, and only when the daemon advertises `body-markup`.
//!
//! The actual D-Bus work runs on ONE background worker thread, opened lazily on
//! the first [`ToastSink::show`], and the send from the UI thread is a
//! non-blocking `try_send` into a bounded channel. A missing notification daemon
//! fails quietly: the worker logs a single content-free message and drops
//! further requests, retrying the connection at most once per 60 s. No message
//! text, chat title, sender name or phone number is ever logged.
//!
//! Tests never touch D-Bus: they exercise [`compose_toast`] (pure), the
//! [`CoalesceMap`] id map (pure), and the [`RecordingToasts`] fake.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::telegram::notify_service::{NotifyInput, NotifyTap};
use crate::telegram::privacy_prefs::{NotificationRedaction, PrivacyPrefs};
use crate::telegram::sfw::sfw_title;
use crate::telegram::streamer::mask_phones_in_text;

/// The maximum number of characters in a notification summary before it is shown
/// as-is; longer summaries are truncated by the server, but we never force it.
const MAX_BODY_CHARS: usize = 200;
/// The number of appended characters signalling truncation.
const ELLIPSIS: char = '…';
/// The D-Bus bus name / object path / interface of the freedesktop notification
/// daemon.
const NOTIFY_BUS: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";
/// The app name reported to the daemon.
const APP_NAME: &str = "Fuzzygram";
/// The maximum number of per-chat notification ids retained for coalescing.
const MAX_COALESCE_IDS: usize = 256;
/// The minimum interval between connection retries after a failure.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// The bound on the queued toast requests between the UI thread and the worker.
const QUEUE_CAPACITY: usize = 32;
/// The maximum number of daemon notification ids retained for action routing
/// (id -> ToastTarget), evicting the oldest entry when at the cap.
const MAX_ACTION_IDS: usize = 256;
/// The minimum number of queued D-Bus signals the listener thread buffers.
const SIGNAL_QUEUE: Option<usize> = Some(16);

/// The coalesce key format: `"{slot}:{chat_id}"`. A second notification for the
/// same slot/chat replaces the earlier toast instead of stacking.
#[must_use]
pub fn coalesce_key(slot: &str, chat_id: i64) -> String {
    format!("{slot}:{chat_id}")
}

/// The inputs to toast composition, captured at arrival time by the session.
///
/// All text provided here is display-time data (aliases already resolved, SFW
/// applied only by [`compose_toast`]). `chat_title` is the alias-resolved title
/// for a private chat; for a group it is the raw group title. `sender_name` is
/// the alias-resolved group sender (never `Some` for a private chat or an
/// outgoing message).
#[derive(Debug)]
pub struct ToastInput {
    /// The account slot string (the `"{slot}:{chat_id}"` key prefix).
    pub slot: String,
    /// The chat id (part of the coalescing key).
    pub chat_id: i64,
    /// The chat title, alias-resolved for private chats.
    pub chat_title: String,
    /// The group sender display name, alias-resolved; `None` for non-group sends.
    pub sender_name: Option<String>,
    /// The friendly message text (text body, or a content-kind label for media).
    pub text: String,
    /// Whether the chat is locally hidden (suppressed in streamer mode).
    pub chat_hidden_locally: bool,
    /// Whether this message matched a keyword alert. When set, the summary is
    /// labelled as a keyword alert (see [`compose_toast`]).
    pub keyword_alert: bool,
    /// Whether message content must be displayed in the notification (TDLib's
    /// `show_preview`). `false` redacts the body (stricter of the two wins over
    /// any notification redaction) while leaving the summary intact.
    pub show_preview: bool,
    /// The entity this toast routes to (account slot, chat, message). Used to
    /// attach actions that open the chat, mark the message read or reply to it.
    pub target: ToastTarget,
}

/// The entity a toast routes to, carried on every composed toast so the action
/// worker can open the chat, mark the message read or reply to it from the
/// background. Pure data; never a reference into a [`TgEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToastTarget {
    /// The account slot the toast belongs to.
    pub slot: u32,
    /// The chat id.
    pub chat_id: i64,
    /// The message id the toast represents.
    pub message_id: i64,
    /// Whether the chat is a private (non-group) chat. Drives whether an inline
    /// reply attaches `inputMessageReplyToMessage`.
    pub is_private: bool,
    /// The forum topic id, when the message is inside a forum topic.
    pub topic: Option<i32>,
}

/// The daemon capabilities relevant to toast actions, queried once per
/// connection via `GetCapabilities`. All fields fail closed: an unknown daemon
/// defaults to no actions and no inline reply, while body markup still defaults
/// to escaping (the safe default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonCaps {
    /// The daemon advertises `body-markup`: the worker escapes `&`/`<`/`>` in
    /// the body before sending.
    pub body_markup_escape: bool,
    /// The daemon advertises `actions` (clickable action buttons).
    pub actions: bool,
    /// The daemon advertises `inline-reply` (a text field on the toast).
    pub inline_reply: bool,
}

/// A fully-composed toast ready to hand to a [`ToastSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastRequest {
    /// The coalescing key (see [`coalesce_key`]).
    pub key: String,
    /// The notification summary line.
    pub summary: String,
    /// The notification body line.
    pub body: String,
    /// The entity this toast routes to, when one is known; `None` yields no
    /// actions (nothing to route).
    pub target: Option<ToastTarget>,
}

/// A command to the toast worker: show a toast, or close the toast for a key.
#[derive(Debug)]
pub enum ToastCommand {
    Show(ToastRequest),
    Close { key: String },
}

/// Compose a [`ToastRequest`] from a [`ToastInput`] and the current privacy
/// preferences. Pure and side-effect free; returns `None` when no toast should
/// be raised.
///
/// Rules:
/// * `None` when `prefs.desktop_notifications` is off.
/// * `None` when `prefs.streamer_mode` is on and `chat_hidden_locally`.
/// * Effective redaction is `HideBoth` in streamer mode, otherwise
///   `prefs.notification_redaction`.
/// * A hidden sender yields the summary `"Fuzzygram"`; otherwise the summary is
///   the chat title (SFW-shortened when `sfw_mode`), or `"{sender} in {chat}"`
///   for a group with a known sender (both SFW-shortened when `sfw_mode`).
/// * A hidden text yields the body `"New message"`; otherwise the body is the
///   text with phones masked, collapsed to a single line, truncated to 200
///   chars (char-safe, with a trailing `…` when truncated). Empty text also
///   yields `"New message"`.
/// * The summary and the body are returned **raw**: the summary is plain text
///   (never escaped), and the body only gets `&`/`<`/`>` escaped later, in the
///   worker, and only when the daemon advertises `body-markup` (see
///   [`body_for_server`]).
#[must_use]
pub fn compose_toast(input: &ToastInput, prefs: &PrivacyPrefs) -> Option<ToastRequest> {
    if !prefs.desktop_notifications {
        return None;
    }
    if prefs.streamer_mode && input.chat_hidden_locally {
        return None;
    }
    let redaction = if prefs.streamer_mode {
        NotificationRedaction::HideBoth
    } else {
        prefs.notification_redaction
    };
    let key = coalesce_key(&input.slot, input.chat_id);
    let hide_sender = matches!(
        redaction,
        NotificationRedaction::HideSender | NotificationRedaction::HideBoth
    );
    let hide_text = matches!(
        redaction,
        NotificationRedaction::HideText | NotificationRedaction::HideBoth
    ) || !input.show_preview;

    // A keyword-alert toast is labelled as such. When the sender is hidden by the
    // effective redaction the summary is the app name plus the label; otherwise the
    // normal summary is prefixed with the label.
    if input.keyword_alert && hide_sender {
        let summary = format!("{APP_NAME}: keyword alert");
        let body = if hide_text {
            "New message".to_string()
        } else {
            let masked = mask_phones_in_text(&input.text);
            let line = collapse_whitespace(&masked);
            if line.is_empty() {
                "New message".to_string()
            } else {
                truncate_body(&line)
            }
        };
        return Some(ToastRequest {
            key,
            summary,
            body,
            target: Some(input.target),
        });
    }
    let summary = if hide_sender {
        APP_NAME.to_string()
    } else if let Some(sender) = &input.sender_name {
        let sender_display = if prefs.sfw_mode {
            sfw_title(sender)
        } else {
            sender.clone()
        };
        let chat_display = if prefs.sfw_mode {
            sfw_title(&input.chat_title)
        } else {
            input.chat_title.clone()
        };
        format!("{sender_display} in {chat_display}")
    } else if prefs.sfw_mode {
        sfw_title(&input.chat_title)
    } else {
        input.chat_title.clone()
    };
    let summary = if input.keyword_alert {
        format!("Keyword alert: {summary}")
    } else {
        summary
    };

    let body = if hide_text {
        "New message".to_string()
    } else {
        let masked = mask_phones_in_text(&input.text);
        let line = collapse_whitespace(&masked);
        if line.is_empty() {
            "New message".to_string()
        } else {
            truncate_body(&line)
        }
    };

    Some(ToastRequest {
        key,
        summary,
        body,
        target: Some(input.target),
    })
}

/// Escape `&`, `<` and `>` in `s` so a notification daemon that interprets body
/// markup never mis-renders a message. Character-by-character, so an `&` is
/// never double-escaped.
fn escape_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// Return the string to send as the notification body, applying the markup
/// decision. `markup` is true only when the daemon advertised the `body-markup`
/// capability: then `&`, `<` and `>` must be escaped so the daemon does not
/// mis-render a literal message. When `markup` is false the daemon treats the
/// body as plain text, so it is sent raw (escaped entities would show literally).
#[must_use]
fn body_for_server(body: &str, markup: bool) -> String {
    if markup {
        escape_markup(body)
    } else {
        body.to_string()
    }
}

/// Collapse every run of whitespace (including newlines) into a single space and
/// trim the leading/trailing whitespace, turning multi-line text into one line.
fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

/// Truncate `s` to [`MAX_BODY_CHARS`] characters (never splitting a multi-byte
/// char), appending a trailing [`ELLIPSIS`] when the text was longer.
fn truncate_body(s: &str) -> String {
    if s.chars().count() <= MAX_BODY_CHARS {
        return s.to_string();
    }
    let truncated: String = s.chars().take(MAX_BODY_CHARS).collect();
    format!("{truncated}{ELLIPSIS}")
}

/// A resolved toast action, produced either by a ToastSink click (via the
/// daemon `ActionInvoked` / `NotificationReplied` signals) or derived from an
/// action key by the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastAction {
    /// Open the chat (default action).
    Open,
    /// Mark the message as read and close the toast.
    MarkRead,
    /// Open the chat with the composer focused (non-inline reply fallback).
    Reply,
    /// Send an inline reply with the given text (and then mark read + close).
    InlineReply(String),
}

/// A parsed toast signal, as emitted by the notification daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastSignal {
    /// An action button was clicked (`ActionInvoked`).
    Action { id: u32, key: String },
    /// An inline reply was submitted (`NotificationReplied`).
    Replied { id: u32, text: String },
    /// The toast was dismissed (`NotificationClosed`).
    Closed { id: u32 },
}

/// The action buttons to attach to a toast, as `(action key, label)` pairs.
///
/// Only when the daemon advertises the `actions` capability *and* the toast has
/// a routing target are any actions attached. The default action key is `default`
/// (the freedesktop convention); the other keys are private to Fuzzygram. Pure
/// and side-effect free.
#[must_use]
pub fn toast_actions(caps: &DaemonCaps, has_target: bool) -> Vec<(&'static str, &'static str)> {
    if !caps.actions || !has_target {
        return Vec::new();
    }
    // KDE shows the inline reply field only for the "inline-reply" action key;
    // the "reply" key renders as a plain button. When the daemon advertises
    // `inline-reply`, the third action must therefore use "inline-reply" so the
    // text entry appears; otherwise fall back to a plain "reply" button.
    if caps.inline_reply {
        vec![
            ("default", "Open"),
            ("mark-read", "Mark as read"),
            ("inline-reply", "Reply"),
        ]
    } else {
        vec![
            ("default", "Open"),
            ("mark-read", "Mark as read"),
            ("reply", "Reply"),
        ]
    }
}

/// The D-Bus hint pairs attached to a toast. Only the inline-reply hints are
/// ever set, and only when the daemon advertises `inline-reply`. Pure and
/// side-effect free.
#[must_use]
pub fn toast_hints(caps: &DaemonCaps) -> Vec<(&'static str, &'static str)> {
    if !caps.inline_reply {
        return Vec::new();
    }
    vec![
        ("x-kde-reply-placeholder-text", "Type a reply..."),
        ("x-kde-reply-submit-button-text", "Send"),
    ]
}

/// Map a clicked action key to a [`ToastAction`]. The `inline-reply` key carries
/// no action of its own: the daemon emits `NotificationReplied` with the text, and
/// that is routed as an [`ToastAction::InlineReply`]. A plain `reply` button (the
/// daemon lacking `inline-reply`) opens the chat with the composer focused.
fn action_for_key(key: &str) -> Option<ToastAction> {
    match key {
        "default" => Some(ToastAction::Open),
        "mark-read" => Some(ToastAction::MarkRead),
        "reply" => Some(ToastAction::Reply),
        "inline-reply" => None,
        _ => None,
    }
}

/// Parse a daemon toast signal into a [`ToastSignal`], or `None` when the member
/// is not a toast signal or the body does not deserialize. Reads the member from
/// the message header and deserializes the body straight into the typed tuple
/// expected for that member, so a real (non-`v`) body is handled directly. Pure
/// and side-effect free.
#[must_use]
pub fn parse_signal(msg: &zbus::Message) -> Option<ToastSignal> {
    let header = msg.header();
    let member = header.member().map(|m| m.as_str()).unwrap_or("");
    let body = msg.body();
    match member {
        "ActionInvoked" => {
            let (id, key): (u32, String) = body.deserialize().ok()?;
            Some(ToastSignal::Action { id, key })
        }
        "NotificationReplied" => {
            let (id, text): (u32, String) = body.deserialize().ok()?;
            Some(ToastSignal::Replied { id, text })
        }
        "NotificationClosed" => {
            let (id, _reason): (u32, u32) = body.deserialize().ok()?;
            Some(ToastSignal::Closed { id })
        }
        _ => None,
    }
}

/// The channel over which toast commands are handed to the worker.
type ToastChannel = std::sync::mpsc::SyncSender<ToastCommand>;

/// A bounded, FIFO map of the last notification id returned by the daemon per
/// coalescing key. Used so a second notification for the same chat replaces the
/// earlier toast instead of stacking. Pure and testable without D-Bus.
struct CoalesceMap {
    ids: HashMap<String, u32>,
    order: VecDeque<String>,
}

impl CoalesceMap {
    /// An empty map.
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// The id to use as `replaces_id` for `key`, or `0` when none is known.
    fn get(&self, key: &str) -> u32 {
        self.ids.get(key).copied().unwrap_or(0)
    }

    /// Record the id returned for `key`, evicting the oldest entry when the map
    /// would exceed [`MAX_COALESCE_IDS`]. Updating an existing key does not
    /// change its position.
    fn insert(&mut self, key: String, id: u32) {
        // Update an existing key in place (no eviction, no reordering).
        if let Some(existing) = self.ids.get_mut(&key) {
            *existing = id;
            return;
        }
        // A brand-new key: evict the oldest entry when at the cap, then record.
        if self.ids.len() >= MAX_COALESCE_IDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
        self.ids.insert(key.clone(), id);
        self.order.push_back(key);
    }

    /// Forget `key`. A subsequent [`CoalesceMap::get`] returns `0`, so a later
    /// close (or a new show) never refers to a stale daemon id.
    fn remove(&mut self, key: &str) {
        if self.ids.remove(key).is_some()
            && let Some(pos) = self.order.iter().position(|k| k == key)
        {
            self.order.remove(pos);
        }
    }
}

/// A bounded, FIFO map of the last daemon notification id -> [`ToastTarget`].
/// Used so a toast action signal (identified only by daemon id) can be routed to
/// the toast's chat/message. Pure and testable without D-Bus.
#[derive(Debug, Default)]
struct TargetMap {
    targets: HashMap<u32, ToastTarget>,
    order: VecDeque<u32>,
}

impl TargetMap {
    fn new() -> Self {
        Self {
            targets: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// The target for a daemon id, or `None` when unknown.
    fn get(&self, id: u32) -> Option<ToastTarget> {
        self.targets.get(&id).copied()
    }

    /// Record the target for `id`, evicting the oldest entry when the map would
    /// exceed [`MAX_ACTION_IDS`].
    fn insert(&mut self, id: u32, target: ToastTarget) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.targets.entry(id) {
            e.insert(target);
            return;
        }
        if self.targets.len() >= MAX_ACTION_IDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.targets.remove(&oldest);
        }
        self.targets.insert(id, target);
        self.order.push_back(id);
    }

    /// Forget `id` (a toast was closed or dismissed).
    fn remove(&mut self, id: u32) {
        if self.targets.remove(&id).is_some()
            && let Some(pos) = self.order.iter().position(|v| v == &id)
        {
            self.order.remove(pos);
        }
    }
}

/// A sink that raises a desktop toast.
pub trait ToastSink: Send {
    /// Show `req`. Must not block the UI thread.
    fn show(&mut self, req: ToastRequest);

    /// Close the toast previously shown for `key` (if any), and forget `key` so a
    /// later show for the same key starts fresh. Must not block the UI thread.
    fn close(&mut self, key: &str);

    /// Downcast a `&dyn ToastSink` to a concrete type (used only by tests).
    #[allow(dead_code)]
    fn as_any(&self) -> &dyn std::any::Any;
}

/// The real [`ToastSink`], sending toast requests to ONE background worker
/// thread. The worker is spawned lazily on the first [`ToastSink::show`], and it
/// opens the D-Bus session connection lazily. A missing daemon (or a failed
/// call) logs a single content-free message and drops further requests,
/// retrying the connection at most once per 60 s. The `show` on the UI thread
/// only ever does a non-blocking `try_send` into a bounded channel.
pub struct DbusToasts {
    sender: Option<ToastChannel>,
    tap: Option<NotifyTap>,
}

impl DbusToasts {
    /// A sink with no worker thread yet; the worker is spawned on first show.
    pub fn new() -> Self {
        Self {
            sender: None,
            tap: None,
        }
    }

    /// A sink wired to forward resolved toast actions back into the notification
    /// service through `tap`.
    #[must_use]
    pub fn with_tap(tap: NotifyTap) -> Self {
        Self {
            sender: None,
            tap: Some(tap),
        }
    }

    /// Lazily spawn the background worker and open its send channel.
    fn ensure_worker(&mut self) {
        if self.sender.is_none() {
            let (tx, rx) = std::sync::mpsc::sync_channel::<ToastCommand>(QUEUE_CAPACITY);
            self.sender = Some(tx);
            let tap = self.tap.clone();
            std::thread::spawn(move || worker_loop(rx, tap));
        }
    }
}

impl Default for DbusToasts {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastSink for DbusToasts {
    fn show(&mut self, req: ToastRequest) {
        self.ensure_worker();
        if let Some(tx) = self.sender.as_ref() {
            // Never block: a full queue drops the request silently.
            let _ = tx.try_send(ToastCommand::Show(req));
        }
    }

    fn close(&mut self, key: &str) {
        self.ensure_worker();
        if let Some(tx) = self.sender.as_ref() {
            let _ = tx.try_send(ToastCommand::Close {
                key: key.to_string(),
            });
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The worker thread: drains commands, keeps one lazy connection, coalesces by
/// key, attaches actions/hints, and routes action signals back to the service.
/// Never logs message content.
fn worker_loop(rx: std::sync::mpsc::Receiver<ToastCommand>, tap: Option<NotifyTap>) {
    let mut conn: Option<zbus::blocking::Connection> = None;
    // Cached `GetCapabilities` result for the live connection. Reset on a drop,
    // and re-fetched once on the next connect.
    let mut caps = DaemonCaps {
        body_markup_escape: false,
        actions: false,
        inline_reply: false,
    };
    let mut ids = CoalesceMap::new();
    // The daemon-id -> target map is shared with the (single) signal-listener
    // thread so a toast action can be routed back from a background signal.
    let targets: Arc<Mutex<TargetMap>> = Arc::new(Mutex::new(TargetMap::new()));
    let listener_running: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let mut last_failure: Option<Instant> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            ToastCommand::Show(req) => {
                if conn.is_none() {
                    let now = Instant::now();
                    let can_retry =
                        last_failure.is_none_or(|last| now.duration_since(last) >= RETRY_INTERVAL);
                    if !can_retry {
                        // Still within the 60 s cooldown: drop this request silently.
                        continue;
                    }
                    match zbus::blocking::Connection::session() {
                        Ok(c) => {
                            caps = fetch_caps(&c);
                            conn = Some(c);
                            last_failure = None;
                            // Start the action-listener thread as soon as the daemon
                            // advertises actions (it will not run otherwise).
                            ensure_listener(&targets, &listener_running, tap.clone(), &caps);
                        }
                        Err(_) => {
                            log_once("desktop notifications unavailable");
                            last_failure = Some(now);
                            continue;
                        }
                    }
                }
                let connection = conn.as_ref().expect("connection set above");
                let replaces_id = ids.get(&req.key);
                let has_target = req.target.is_some();
                let actions = toast_actions(&caps, has_target);
                let hints = toast_hints(&caps);
                // The summary is plain text and never escaped; the body is escaped only
                // when the daemon advertises `body-markup` (fail-closed default is to
                // escape, so a literal `&`/`<`/`>` is never mis-rendered).
                let body = body_for_server(&req.body, caps.body_markup_escape);
                match notify_dbus(
                    connection,
                    replaces_id,
                    &req.summary,
                    &body,
                    &actions,
                    &hints,
                ) {
                    Ok(id) => {
                        // A replace drops the previous toast's routing entry.
                        if replaces_id != 0 {
                            lock(&targets).remove(replaces_id);
                        }
                        ids.insert(req.key, id);
                        if let Some(target) = req.target {
                            lock(&targets).insert(id, target);
                        }
                    }
                    Err(_) => {
                        log_once("desktop notification call failed");
                        last_failure = Some(Instant::now());
                        conn = None;
                        caps = DaemonCaps {
                            body_markup_escape: false,
                            actions: false,
                            inline_reply: false,
                        };
                    }
                }
            }
            ToastCommand::Close { key } => {
                // Close only works when a live connection and a known daemon id
                // exist; otherwise the key is simply forgotten (nothing was shown).
                if let Some(connection) = conn.as_ref() {
                    let id = ids.get(&key);
                    if id != 0 {
                        let _ = close_notification_dbus(connection, id);
                        lock(&targets).remove(id);
                    }
                }
                ids.remove(&key);
            }
        }
    }
}

/// A poison-safe lock helper for the worker's shared target map.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start the single toast-action listener thread, unless it is already running,
/// the daemon lacks the `actions` capability, or there is no tap to route to.
/// The `AtomicBool` flag is cleared by the listener thread when its iterator
/// ends or errors, so a later call can restart it.
fn ensure_listener(
    targets: &Arc<Mutex<TargetMap>>,
    listener_running: &Arc<AtomicBool>,
    tap: Option<NotifyTap>,
    caps: &DaemonCaps,
) {
    if !caps.actions {
        return;
    }
    let Some(tap) = tap else {
        return;
    };
    if listener_running.load(Ordering::SeqCst) {
        return;
    }
    listener_running.store(true, Ordering::SeqCst);
    let targets = targets.clone();
    let listener_running = listener_running.clone();
    std::thread::spawn(move || signal_listener(targets, tap, listener_running));
}

/// The action-listener thread: opens its own session connection, matches toast
/// signals, and routes resolved actions back into the notification service. The
/// `running` flag is cleared when the iterator ends or errors so the worker can
/// restart it.
fn signal_listener(targets: Arc<Mutex<TargetMap>>, tap: NotifyTap, running: Arc<AtomicBool>) {
    let conn = match zbus::blocking::Connection::session() {
        Ok(c) => c,
        Err(_) => {
            running.store(false, Ordering::SeqCst);
            return;
        }
    };
    // Match only the notification daemon's signals: the well-known sender name
    // resolves to the daemon's unique owner, so any other process emitting a
    // guessable `ActionInvoked`/`NotificationReplied` cannot spoof an action.
    // A failed rule is handled (never panics): clear the running flag and return.
    let built = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(NOTIFY_BUS)
        .and_then(|b| b.path(NOTIFY_PATH))
        .and_then(|b| b.interface(NOTIFY_IFACE));
    let rule = match built {
        Ok(b) => b.build(),
        Err(_) => {
            running.store(false, Ordering::SeqCst);
            return;
        }
    };
    let iter = match zbus::blocking::MessageIterator::for_match_rule(rule, &conn, SIGNAL_QUEUE) {
        Ok(iter) => iter,
        Err(_) => {
            running.store(false, Ordering::SeqCst);
            return;
        }
    };
    for res in iter {
        let Ok(msg) = res else {
            continue;
        };
        let Some(signal) = parse_signal(&msg) else {
            continue;
        };
        match signal {
            ToastSignal::Action { id, key } => {
                let Some(target) = lock(&targets).get(id) else {
                    continue;
                };
                let Some(action) = action_for_key(&key) else {
                    continue;
                };
                let _ = tap.send((target.slot, NotifyInput::ToastAction { target, action }));
            }
            ToastSignal::Replied { id, text } => {
                let Some(target) = lock(&targets).get(id) else {
                    continue;
                };
                let _ = tap.send((
                    target.slot,
                    NotifyInput::ToastAction {
                        target,
                        action: ToastAction::InlineReply(text),
                    },
                ));
            }
            ToastSignal::Closed { id } => {
                lock(&targets).remove(id);
            }
        }
    }
    running.store(false, Ordering::SeqCst);
}

/// Issue the freedesktop `CloseNotification` call for a daemon notification id.
fn close_notification_dbus(conn: &zbus::blocking::Connection, id: u32) -> zbus::Result<()> {
    conn.call_method(
        Some(NOTIFY_BUS),
        NOTIFY_PATH,
        Some(NOTIFY_IFACE),
        "CloseNotification",
        &(id,),
    )?;
    Ok(())
}

/// Query the daemon's `GetCapabilities` once and report the capabilities relevant
/// to toast actions. Fails closed: a failed call or body yields
/// `body_markup_escape` true (escaping is the safe default so a literal
/// `&`/`<`/`>` is never mis-rendered) and `actions`/`inline_reply` false (no
/// clickable actions).
fn fetch_caps(conn: &zbus::blocking::Connection) -> DaemonCaps {
    let Ok(reply) = conn.call_method(
        Some(NOTIFY_BUS),
        NOTIFY_PATH,
        Some(NOTIFY_IFACE),
        "GetCapabilities",
        &(),
    ) else {
        return DaemonCaps {
            body_markup_escape: true,
            actions: false,
            inline_reply: false,
        };
    };
    let Ok(caps) = reply.body().deserialize::<Vec<String>>() else {
        return DaemonCaps {
            body_markup_escape: true,
            actions: false,
            inline_reply: false,
        };
    };
    DaemonCaps {
        body_markup_escape: caps.iter().any(|c| c == "body-markup"),
        actions: caps.iter().any(|c| c == "actions"),
        inline_reply: caps.iter().any(|c| c == "inline-reply"),
    }
}

/// Log a single, content-free line to stderr.
fn log_once(message: &str) {
    eprintln!("fuzzygram: {message}");
}

/// Issue the freedesktop `Notify` call and return the daemon-issued notification
/// id (used to replace an earlier toast for the same key).
fn notify_dbus(
    conn: &zbus::blocking::Connection,
    replaces_id: u32,
    summary: &str,
    body: &str,
    actions: &[(&'static str, &'static str)],
    hints: &[(&str, &str)],
) -> zbus::Result<u32> {
    // The freedesktop `actions` argument is a flat `as`: [key1, label1, ...].
    let mut action_values: Vec<&str> = Vec::new();
    for (key, label) in actions {
        action_values.push(key);
        action_values.push(label);
    }
    // Hints are `a{sv}`; the inline-reply hints carry a string value.
    let mut hint_values: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
    for (key, value) in hints {
        hint_values.insert(key, zbus::zvariant::Value::from(*value));
    }
    let args = (
        APP_NAME,
        replaces_id,
        "", // app_icon
        summary,
        body,
        &action_values,
        &hint_values,
        -1i32, // expire_timeout: -1 means "server default", not "never expire"
    );
    let reply = conn.call_method(
        Some(NOTIFY_BUS),
        NOTIFY_PATH,
        Some(NOTIFY_IFACE),
        "Notify",
        &args,
    )?;
    reply.body().deserialize()
}

/// A test fake [`ToastSink`] that records every request it was asked to show or
/// close. D-Bus-free; only compiled for tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct RecordingToasts(pub Vec<ToastRequest>, pub Vec<String>);

#[cfg(test)]
impl ToastSink for RecordingToasts {
    fn show(&mut self, req: ToastRequest) {
        self.0.push(req);
    }

    fn close(&mut self, key: &str) {
        self.1.push(key.to_string());
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs_with(
        desktop_notifications: bool,
        sfw_mode: bool,
        streamer_mode: bool,
        redaction: NotificationRedaction,
    ) -> PrivacyPrefs {
        PrivacyPrefs {
            sfw_mode,
            streamer_mode,
            desktop_notifications,
            notification_redaction: redaction,
            ..PrivacyPrefs::default()
        }
    }

    fn input() -> ToastInput {
        ToastInput {
            slot: "0".to_string(),
            chat_id: 42,
            chat_title: "Rust Lovers Club".to_string(),
            sender_name: None,
            text: "hello world".to_string(),
            chat_hidden_locally: false,
            keyword_alert: false,
            show_preview: true,
            target: ToastTarget {
                slot: 0,
                chat_id: 42,
                message_id: 1048576,
                is_private: true,
                topic: None,
            },
        }
    }

    fn input_with_keyword_alert() -> ToastInput {
        let mut input = input();
        input.keyword_alert = true;
        input
    }

    #[test]
    fn disabled_gives_none() {
        let prefs = prefs_with(false, false, false, NotificationRedaction::Off);
        assert!(compose_toast(&input(), &prefs).is_none());
    }

    #[test]
    fn every_redaction_mode_is_honoured() {
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "Rust Lovers Club");
        assert_eq!(req.body, "hello world");

        let prefs = prefs_with(true, false, false, NotificationRedaction::HideText);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "Rust Lovers Club");
        assert_eq!(req.body, "New message");

        let prefs = prefs_with(true, false, false, NotificationRedaction::HideSender);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram");
        assert_eq!(req.body, "hello world");

        let prefs = prefs_with(true, false, false, NotificationRedaction::HideBoth);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn streamer_forces_hide_both() {
        let prefs = prefs_with(true, false, true, NotificationRedaction::Off);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn streamer_plus_hidden_chat_gives_none() {
        let mut inp = input();
        inp.chat_hidden_locally = true;
        let prefs = prefs_with(true, false, true, NotificationRedaction::Off);
        assert!(compose_toast(&inp, &prefs).is_none());
        // Not hidden in streamer mode still shows (redacted).
        let mut visible = input();
        visible.chat_hidden_locally = false;
        assert!(compose_toast(&visible, &prefs).is_some());
    }

    #[test]
    fn sfw_title_initials_are_used_in_summary() {
        let prefs = prefs_with(true, true, false, NotificationRedaction::Off);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.summary, "RLC");
    }

    #[test]
    fn group_with_sender_shows_sender_in_chat() {
        let mut inp = input();
        inp.chat_title = "Work Group".to_string();
        inp.sender_name = Some("Alice".to_string());
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.summary, "Alice in Work Group");
    }

    #[test]
    fn group_with_sender_sfw_shortens_both() {
        let mut inp = input();
        inp.chat_title = "Work Group".to_string();
        inp.sender_name = Some("Alice".to_string());
        let prefs = prefs_with(true, true, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.summary, "A in WG");
    }

    #[test]
    fn sender_hidden_never_discloses_chat() {
        let mut inp = input();
        inp.chat_title = "Secret Chat".to_string();
        let prefs = prefs_with(true, false, false, NotificationRedaction::HideBoth);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn phones_are_masked_in_body() {
        let mut inp = input();
        inp.text = "call +44 20 7946 0958 now".to_string();
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.body, "call +•• •• •••• ••58 now");
    }

    #[test]
    fn newlines_collapse_to_a_single_line() {
        let mut inp = input();
        inp.text = "line1\nline2\r\nline3".to_string();
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.body, "line1 line2 line3");
    }

    #[test]
    fn body_truncates_at_200_chars_with_ellipsis() {
        let mut inp = input();
        inp.text = "x".repeat(300);
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.body.chars().count(), MAX_BODY_CHARS + 1);
        assert!(req.body.ends_with(ELLIPSIS));
        assert!(req.body.chars().take(MAX_BODY_CHARS).all(|c| c == 'x'));
    }

    #[test]
    fn truncation_is_multi_byte_safe() {
        // 250 'é' characters (2 bytes each); truncation must land on a char
        // boundary and never panic or split a scalar.
        let mut inp = input();
        inp.text = "é".repeat(250);
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.body.chars().count(), MAX_BODY_CHARS + 1);
        assert_eq!(
            req.body.chars().take(MAX_BODY_CHARS).count(),
            MAX_BODY_CHARS
        );
    }

    #[test]
    fn markup_passes_through_raw() {
        // The summary is plain text and the body only gets escaped later (in the
        // worker, gated on body-markup), so compose_toast returns them raw.
        let mut inp = input();
        inp.chat_title = "A < B & C > D".to_string();
        inp.text = "x < y & z > w".to_string();
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.summary, "A < B & C > D");
        assert_eq!(req.body, "x < y & z > w");
    }

    #[test]
    fn escape_markup_escapes_special_chars() {
        assert_eq!(escape_markup("a & b"), "a &amp; b");
        assert_eq!(escape_markup("x < y"), "x &lt; y");
        assert_eq!(escape_markup("z > w"), "z &gt; w");
        assert_eq!(escape_markup("no specials"), "no specials");
    }

    #[test]
    fn body_for_server_escapes_only_with_markup() {
        assert_eq!(
            body_for_server("a & b < c > d", true),
            "a &amp; b &lt; c &gt; d"
        );
        assert_eq!(body_for_server("a & b < c > d", false), "a & b < c > d");
    }

    #[test]
    fn empty_text_yields_new_message() {
        let mut inp = input();
        inp.text = String::new();
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn coalesce_key_uses_slot_and_chat() {
        assert_eq!(coalesce_key("0", 42), "0:42");
        assert_eq!(coalesce_key("7", -1), "7:-1");
    }

    #[test]
    fn coalesce_key_is_used_in_the_request() {
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(req.key, "0:42");
    }

    #[test]
    fn coalesce_map_stays_bounded_at_256() {
        let mut map = CoalesceMap::new();
        let mut inserted: Vec<String> = Vec::new();
        for i in 0..(MAX_COALESCE_IDS + 10) {
            let key = format!("k{i}");
            map.insert(key.clone(), i as u32);
            inserted.push(key);
        }
        assert_eq!(map.ids.len(), MAX_COALESCE_IDS);
        // The oldest 10 keys were evicted; the newest 256 remain.
        for i in 0..10 {
            let key = format!("k{i}");
            assert!(!map.ids.contains_key(&key), "{key} should be evicted");
        }
        for i in 10..(MAX_COALESCE_IDS + 10) {
            let key = format!("k{i}");
            assert_eq!(map.get(&key), i as u32, "{key} should be retained");
        }
    }

    #[test]
    fn coalesce_map_updates_existing_key_without_evicting() {
        let mut map = CoalesceMap::new();
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        map.insert("a".to_string(), 3);
        assert_eq!(map.ids.len(), 2);
        assert_eq!(map.get("a"), 3);
        assert_eq!(map.get("b"), 2);
    }

    #[test]
    fn coalesce_map_unknown_key_returns_zero() {
        let map = CoalesceMap::new();
        assert_eq!(map.get("missing"), 0);
    }

    #[test]
    fn dbus_close_forgets_coalesced_key() {
        let mut map = CoalesceMap::new();
        map.insert("0:42".to_string(), 7);
        assert_eq!(map.get("0:42"), 7);
        // Closing a toast forgets the daemon id for the key, so a later close or
        // show never refers to a stale id.
        map.remove("0:42");
        assert_eq!(map.get("0:42"), 0);
        assert!(!map.order.iter().any(|k| k == "0:42"));
    }

    #[test]
    fn show_preview_false_redacts_body_but_keeps_summary() {
        let mut inp = input();
        inp.show_preview = false;
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&inp, &prefs).expect("toast");
        assert_eq!(req.summary, "Rust Lovers Club");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn keyword_alert_prefixed_when_sender_visible() {
        // When the sender is not hidden by redaction, the summary is the normal one
        // prefixed with "Keyword alert: ".
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&input_with_keyword_alert(), &prefs).expect("toast");
        assert_eq!(req.summary, "Keyword alert: Rust Lovers Club");
        assert_eq!(req.body, "hello world");

        let prefs = prefs_with(true, false, false, NotificationRedaction::HideText);
        let req = compose_toast(&input_with_keyword_alert(), &prefs).expect("toast");
        assert_eq!(req.summary, "Keyword alert: Rust Lovers Club");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn keyword_alert_hidden_sender_uses_app_label() {
        // When the sender is hidden, the summary is the app name plus the label and
        // never discloses the chat or sender.
        let prefs = prefs_with(true, false, false, NotificationRedaction::HideSender);
        let req = compose_toast(&input_with_keyword_alert(), &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram: keyword alert");
        assert_eq!(req.body, "hello world");

        let prefs = prefs_with(true, false, false, NotificationRedaction::HideBoth);
        let req = compose_toast(&input_with_keyword_alert(), &prefs).expect("toast");
        assert_eq!(req.summary, "Fuzzygram: keyword alert");
        assert_eq!(req.body, "New message");
    }

    #[test]
    fn keyword_alert_sfw_still_shortens_visible_summary() {
        let prefs = prefs_with(true, true, false, NotificationRedaction::Off);
        let req = compose_toast(&input_with_keyword_alert(), &prefs).expect("toast");
        assert_eq!(req.summary, "Keyword alert: RLC");
    }

    #[test]
    fn toast_request_carries_routing_target() {
        let prefs = prefs_with(true, false, false, NotificationRedaction::Off);
        let req = compose_toast(&input(), &prefs).expect("toast");
        assert_eq!(
            req.target,
            Some(ToastTarget {
                slot: 0,
                chat_id: 42,
                message_id: 1_048_576,
                is_private: true,
                topic: None,
            })
        );
    }

    #[test]
    fn toast_actions_empty_without_actions_capability() {
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: false,
            inline_reply: false,
        };
        assert!(toast_actions(&caps, true).is_empty());
    }

    #[test]
    fn toast_actions_empty_without_target() {
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: true,
            inline_reply: false,
        };
        assert!(toast_actions(&caps, false).is_empty());
    }

    #[test]
    fn toast_actions_plain_reply_fallback() {
        // Without `inline-reply`, the third action is a plain "reply" button.
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: true,
            inline_reply: false,
        };
        assert_eq!(
            toast_actions(&caps, true),
            vec![
                ("default", "Open"),
                ("mark-read", "Mark as read"),
                ("reply", "Reply")
            ]
        );
    }

    #[test]
    fn toast_actions_inline_reply_when_supported() {
        // With `inline-reply`, the third action uses the "inline-reply" key so
        // KDE presents the inline text field instead of a plain button.
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: true,
            inline_reply: true,
        };
        assert_eq!(
            toast_actions(&caps, true),
            vec![
                ("default", "Open"),
                ("mark-read", "Mark as read"),
                ("inline-reply", "Reply")
            ]
        );
    }

    #[test]
    fn toast_hints_empty_without_inline_reply() {
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: true,
            inline_reply: false,
        };
        assert!(toast_hints(&caps).is_empty());
    }

    #[test]
    fn toast_hints_inline_reply_placeholder_and_submit() {
        let caps = DaemonCaps {
            body_markup_escape: true,
            actions: true,
            inline_reply: true,
        };
        assert_eq!(
            toast_hints(&caps),
            vec![
                ("x-kde-reply-placeholder-text", "Type a reply..."),
                ("x-kde-reply-submit-button-text", "Send"),
            ]
        );
    }

    /// Build a real `ActionInvoked`-style signal against the notification daemon's
    /// path/interface, so the body's real signature (not a hand-built `Value`) is
    /// exercised. `member` selects the signal; `body` is the typed payload.
    fn signal<B>(member: &str, body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        zbus::Message::signal(
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            member,
        )
        .expect("valid signal args")
        .build(body)
        .expect("valid signal body")
    }

    #[test]
    fn parse_signal_action_invoked() {
        let msg = signal("ActionInvoked", &(41u32, "mark-read".to_string()));
        assert_eq!(
            parse_signal(&msg),
            Some(ToastSignal::Action {
                id: 41,
                key: "mark-read".to_string(),
            })
        );
    }

    #[test]
    fn parse_signal_notification_replied() {
        let msg = signal("NotificationReplied", &(41u32, "hello there".to_string()));
        assert_eq!(
            parse_signal(&msg),
            Some(ToastSignal::Replied {
                id: 41,
                text: "hello there".to_string(),
            })
        );
    }

    #[test]
    fn parse_signal_closed() {
        let msg = signal("NotificationClosed", &(42u32, 1u32));
        assert_eq!(parse_signal(&msg), Some(ToastSignal::Closed { id: 42 }));
    }

    #[test]
    fn parse_signal_unknown_member_none() {
        let msg = signal("NameOwnerChanged", &(41u32, "mark-read".to_string()));
        assert_eq!(parse_signal(&msg), None);
    }

    #[test]
    fn parse_signal_wrong_signature_none() {
        // A real body with the wrong signature for the member is rejected, not
        // misinterpreted: `ActionInvoked` expects (u32, String) but carries
        // (u32, u32), so the signal is skipped.
        let msg = signal("ActionInvoked", &(41u32, 0u32));
        assert_eq!(parse_signal(&msg), None);
    }

    #[test]
    fn action_map_ignores_unknown_daemon_id() {
        let mut map = TargetMap::new();
        let target = ToastTarget {
            slot: 0,
            chat_id: -1001234567890,
            message_id: 1_048_576,
            is_private: false,
            topic: None,
        };
        map.insert(41, target);
        // A spoofed or stale id that was never registered yields nothing.
        assert!(map.get(99).is_none());
        assert!(map.get(41).is_some());
    }

    #[test]
    fn action_map_coalesced_replace_keeps_newest_target() {
        let mut map = TargetMap::new();
        let first = ToastTarget {
            slot: 0,
            chat_id: -1001234567890,
            message_id: 1_048_576,
            is_private: false,
            topic: None,
        };
        let newest = ToastTarget {
            slot: 0,
            chat_id: -1001234567890,
            message_id: 2_097_152,
            is_private: false,
            topic: Some(9),
        };
        // A toast replaced (coalesced) under the same daemon id keeps only the
        // newest target; the old one is never routed.
        map.insert(41, first);
        map.insert(41, newest);
        assert_eq!(map.get(41), Some(newest));
        assert_eq!(map.targets.len(), 1);
    }

    #[test]
    fn target_map_stays_bounded_at_256() {
        let mut map = TargetMap::new();
        for id in 0..(MAX_ACTION_IDS as u32 + 10) {
            map.insert(
                id,
                ToastTarget {
                    slot: 0,
                    chat_id: -1001234567890,
                    message_id: 1_048_576,
                    is_private: false,
                    topic: None,
                },
            );
        }
        assert_eq!(map.targets.len(), MAX_ACTION_IDS);
        // The oldest 10 ids were evicted; the newest 256 remain.
        for id in 0..10 {
            assert!(map.get(id).is_none(), "id {id} should be evicted");
        }
        for id in 10..(MAX_ACTION_IDS as u32 + 10) {
            assert!(map.get(id).is_some(), "id {id} should be retained");
        }
    }

    #[test]
    fn target_map_remove_forgets_id() {
        let mut map = TargetMap::new();
        let target = ToastTarget {
            slot: 0,
            chat_id: -1001234567890,
            message_id: 1_048_576,
            is_private: false,
            topic: None,
        };
        map.insert(41, target);
        assert_eq!(map.get(41), Some(target));
        map.remove(41);
        assert!(map.get(41).is_none());
    }

    #[test]
    fn action_for_key_ignores_inline_reply_click() {
        // `inline-reply` is a field: clicking it carries no action of its own (the
        // text arrives via `NotificationReplied`). A plain `reply` button (no
        // inline-reply support) opens the chat with the composer focused.
        assert_eq!(action_for_key("inline-reply"), None);
        assert_eq!(action_for_key("reply"), Some(ToastAction::Reply));
        assert_eq!(action_for_key("default"), Some(ToastAction::Open));
        assert_eq!(action_for_key("mark-read"), Some(ToastAction::MarkRead));
        assert_eq!(action_for_key("unknown"), None);
    }
}
