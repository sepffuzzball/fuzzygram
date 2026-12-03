//! TDLib client lifecycle: a single worker thread owns the loaded library and
//! client handle, performing ordered send+receive. The UI posts JSON requests
//! and reads typed events without blocking.
//!
//! The client operations the session needs are abstracted behind [`TgClient`] so
//! the session state machine can be driven by a fake client in tests (no FFI, no
//! network, no live credentials).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::base64;
use crate::telegram::model::{AuthState, ReplyTarget, TgEvent};
use crate::telegram::notify_service::{NotifyTap, TdCommandSink, notify_input};
use crate::telegram::parse::parse_update;
use crate::telegram::raw::TdJson;
use crate::telegram::td_hub::TdHub;

/// Runtime configuration gathered from the CLI/env, required before connecting.
/// Deliberately not `Debug`: it carries the secret db key (and the api hash),
/// so printing it must not leak secrets.
#[derive(Clone)]
pub struct TdConfig {
    pub tdlib_path: PathBuf,
    pub session_dir: PathBuf,
    pub api_id: i32,
    pub api_hash: String,
    /// From `FUZZYGRAM_TDLIB_DB_KEY`; required (nonempty). The local DB is always
    /// encrypted; there is no silent unencrypted fallback.
    pub db_key: String,
}

impl TdConfig {
    /// `setTdlibParameters.files_directory` and the starting point for validating
    /// completed preview paths. Some media types use a separate TDLib cache
    /// subtree; see `is_preview_cache_path`.
    pub fn preview_files_root(&self) -> PathBuf {
        self.session_dir.join("files")
    }
}

/// TDLib 1.8.71 stores profile photos, thumbnails, and stickers under the
/// database directory by default, even when files_directory is configured.
/// Accept only these cache subtrees, never the database directory itself.
pub(super) fn is_preview_cache_path(root: &std::path::Path, path: &std::path::Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    if root.file_name().and_then(|name| name.to_str()) != Some("files") {
        return false;
    }
    let Some(session) = root.parent() else {
        return false;
    };
    let database = session.join("tdlib");
    ["profile_photos", "thumbnails", "stickers"]
        .iter()
        .any(|folder| path.starts_with(database.join(folder)))
}

/// The client operations the session relies on. All methods take `&self` and
/// never block, so the UI stays responsive. A fake implementation is used in
/// tests; the real [`TdClient`] is the production implementation.
pub trait TgClient {
    /// Queue a raw JSON request to TDLib.
    fn send(&self, json: String);

    /// A unique correlation token used to fill `@extra`. The session uses it to
    /// match a `sendMessage` reply to its outbox entry.
    fn fresh_extra(&self) -> String;

    /// Non-blocking read of the next typed event.
    fn try_next(&self) -> Option<TgEvent>;

    // ------------------------------------------------------------ auth requests
    // The sign-in flow sends these as raw JSON itself (via its `@extra`-correlated
    // commands); the email-address wrapper is retained for tests only (it checks the
    // field is serialized as `email_address`, not `email`).
    #[cfg(test)]
    fn auth_set_email_address(&self, email: &str) {
        self.send(
            json!({"@type":"setAuthenticationEmailAddress","@extra":"auth-input","email_address":email})
                .to_string(),
        );
    }

    // -------------------------------------------------------------- chat requests
    fn get_chats(&self) {
        self.send(
            json!({
                "@type":"getChats",
                "chat_list": {"@type":"chatListMain"},
                "limit": 100,
            })
            .to_string(),
        );
    }

    /// `getChats` is informational; `loadChats` actually populates the chat list.
    /// We call both: `loadChats` triggers `updateChat` events, then `getChats` to
    /// enumerate the ids we then fetch via `getChat`.
    fn load_chats(&self) {
        self.send(
            json!({
                "@type":"loadChats",
                "chat_list": {"@type":"chatListMain"},
                "limit": 100,
            })
            .to_string(),
        );
    }

    fn get_chat(&self, chat_id: i64) {
        // chat_id / user_id / message_id are int53 -> JSON numbers, not strings.
        self.send(json!({"@type":"getChat","chat_id": chat_id}).to_string());
    }

    fn get_user(&self, user_id: i64) {
        self.send(json!({"@type":"getUser","user_id": user_id}).to_string());
    }

    /// Request the authorized account (the current Telegram user). Returns the `@extra`
    /// used to correlate the reply, which is the only way the account identity is
    /// established (never from `updateUser` or an ordinary `getUser`).
    fn get_me(&self) -> String {
        let extra = self.fresh_extra();
        self.send(json!({"@type":"getMe","@extra": extra}).to_string());
        extra
    }

    fn open_chat(&self, chat_id: i64) {
        self.send(json!({"@type":"openChat","chat_id": chat_id}).to_string());
    }

    fn close_chat(&self, chat_id: i64) {
        self.send(json!({"@type":"closeChat","chat_id": chat_id}).to_string());
    }

    /// Request chat history and return the `@extra` token. The reply has no chat
    /// id, so the caller must correlate by this token.
    fn get_history(&self, chat_id: i64, limit: i64) -> String {
        let extra = self.fresh_extra();
        self.send(
            json!({
                "@type":"getChatHistory",
                "@extra": extra,
                "chat_id": chat_id,
                "from_message_id": 0,
                "offset": 0,
                "limit": limit,
                "only_local": false,
            })
            .to_string(),
        );
        extra
    }

    /// Fetch an older page of history anchored at `from_message_id` (the oldest
    /// message already loaded). `offset` is 0 so results start at that anchor and go
    /// backward; the caller de-duplicates the anchor. Returns the `@extra` token.
    fn get_history_before(&self, chat_id: i64, from_message_id: i64, limit: i64) -> String {
        let extra = self.fresh_extra();
        self.send(
            json!({
                "@type":"getChatHistory",
                "@extra": extra,
                "chat_id": chat_id,
                "from_message_id": from_message_id,
                "offset": 0,
                "limit": limit,
                "only_local": false,
            })
            .to_string(),
        );
        extra
    }

    /// Fetch a real, contiguous window **around** `message_id` (used to jump to an
    /// unloaded pinned message). Uses a negative `offset` of `-half` so TDLib returns the
    /// anchor plus `half` newer and `half` older messages (a symmetric +/-half window).
    /// `half` is clamped to the pinned schema's 1..=99 range. The `limit` is `2*half+1`
    /// (never less than `-offset`, as the schema requires) but capped at the schema's
    /// hard maximum of 100. Returns the `@extra` token.
    fn get_history_around(&self, chat_id: i64, message_id: i64, half: i64) -> String {
        let extra = self.fresh_extra();
        let half = half.clamp(1, 99);
        let offset = -(half as i32);
        let limit = (half * 2 + 1).min(100);
        self.send(
            json!({
                "@type":"getChatHistory",
                "@extra": extra,
                "chat_id": chat_id,
                "from_message_id": message_id,
                "offset": offset,
                "limit": limit,
                "only_local": false,
            })
            .to_string(),
        );
        extra
    }

    /// Fetch the next newer page of history after `message_id` (used to page forward from a
    /// pin-jump window toward the latest messages). Uses a negative `offset` so TDLib returns
    /// the anchor plus up to `step` newer messages; `limit` is `step+1` so the anchor is kept
    /// (the caller de-duplicates it), and never violates the `limit >= -offset` schema rule.
    /// Returns the `@extra` token.
    fn get_history_after(&self, chat_id: i64, message_id: i64, step: i64) -> String {
        let extra = self.fresh_extra();
        let step = step.clamp(1, 99);
        let offset = -(step as i32);
        let limit = step + 1;
        self.send(
            json!({
                "@type":"getChatHistory",
                "@extra": extra,
                "chat_id": chat_id,
                "from_message_id": message_id,
                "offset": offset,
                "limit": limit,
                "only_local": false,
            })
            .to_string(),
        );
        extra
    }

    /// Send read/view acknowledgements for the given message ids, attributed to
    /// the chat-history source. Never called from the chat list; only for a chat
    /// whose messages are actually displayed.
    fn view_messages(&self, chat_id: i64, ids: &[i64]) {
        self.send(
            json!({
                "@type":"viewMessages",
                "chat_id": chat_id,
                "source": {"@type":"messageSourceChatHistory"},
                "message_ids": ids,
                "force_read": false,
            })
            .to_string(),
        );
    }

    fn send_typing(&self, chat_id: i64) {
        self.send(
            json!({
                "@type":"sendChatAction",
                "chat_id": chat_id,
                "action": {"@type":"chatActionTyping"},
            })
            .to_string(),
        );
    }

    /// Send a text message; returns the `@extra` token for acknowledgement. When
    /// `reply_to` is `Some`, the message is sent as a reply to that exact live message
    /// via `inputMessageReplyToMessage` (the quote is deliberately `null`); otherwise
    /// `reply_to` is `null`.
    fn send_message(&self, chat_id: i64, text: &str, reply_to: Option<&ReplyTarget>) -> String {
        self.send_message_with_options(chat_id, text, reply_to, Value::Null)
    }

    fn send_message_with_options(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<&ReplyTarget>,
        options: Value,
    ) -> String {
        let extra = self.fresh_extra();
        let reply_to = match reply_to {
            Some(r) => json!({
                "@type": "inputMessageReplyToMessage",
                "message_id": r.message_id,
                "quote": null,
                "checklist_task_id": 0,
                "poll_option_id": "",
            }),
            None => Value::Null,
        };
        self.send(
            json!({
                "@type":"sendMessage",
                "@extra": extra,
                "chat_id": chat_id,
                "topic_id": null,
                "reply_to": reply_to,
                "options": options,
                "input_message_content": {
                    "@type":"inputMessageText",
                    "text": {"@type":"formattedText","text": text,"entities":[]},
                },
            })
            .to_string(),
        );
        extra
    }
}

enum Cmd {
    Json(String),
    Shutdown,
}

/// A cloneable handle onto a client's command queue, usable from the background
/// notification service to issue TDLib requests (read marks, inline replies) off
/// the UI thread. Implements [`TdCommandSink`].
#[derive(Clone)]
pub struct TdCommandHandle {
    cmd_tx: Sender<Cmd>,
}

impl TdCommandSink for TdCommandHandle {
    fn send_json(&self, json: String) {
        let _ = self.cmd_tx.send(Cmd::Json(json));
    }
}

/// A connected TDLib client. Safe to use from the UI thread; the hub's receive
/// thread (not this client) does the `td_receive` work, and this client's own
/// worker thread does all the per-client FFI sends and event processing. Dropping
/// the client requests a graceful, bounded close and unregisters it from the hub.
pub struct TdClient {
    cmd_tx: Sender<Cmd>,
    event_rx: Receiver<TgEvent>,
    worker: Option<thread::JoinHandle<()>>,
    extra: AtomicU64,
    hub: Arc<TdHub>,
    client_id: i32,
}

impl TdClient {
    /// Convenience wrapper that creates a single-client hub and connects one
    /// account on it, preserving the original single-session entry point. The
    /// app now uses [`crate::telegram::td_hub::TdHub`] directly for multi-account,
    /// so this legacy path is kept for (and only compiled by) the native round-trip test.
    #[cfg(test)]
    pub fn start(
        config: &TdConfig,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let hub = TdHub::start(&config.tdlib_path, wake)?;
        hub.create_client(config, 0, None)
    }

    /// Build a client that shares `hub`'s transport. This is the real construction
    /// path used by [`TdHub::create_client`]; it prepares the per-account database
    /// and files directories, derives the `setTdlibParameters` payload, obtains a
    /// client id, registers its event route, and spawns the per-client worker.
    ///
    /// `slot` is the account slot this client serves; `tap`, when present, is the
    /// notification tap installed **before** any event can arrive (so the worker
    /// never misses an update that should notify, even before the UI runs).
    pub(crate) fn from_hub(
        hub: &Arc<TdHub>,
        config: &TdConfig,
        slot: u32,
        tap: Option<NotifyTap>,
    ) -> Result<Self, String> {
        if config.db_key.is_empty() {
            return Err("A nonempty local TDLib database key is required.".into());
        }
        let db_dir = config.session_dir.join("tdlib");
        prepare_database_dir(&db_dir)
            .map_err(|e| format!("Cannot prepare the TDLib database directory: {e}"))?;
        let db_dir = db_dir
            .to_str()
            .ok_or("The TDLib database path must be valid Unicode.")?;
        // A dedicated media files root (kept separate from the database dir) so the
        // preview pipeline can validate completed local paths against a canonical,
        // caller-provided root and never trust a raw remote path.
        let files_dir = config.preview_files_root();
        prepare_database_dir(&files_dir)
            .map_err(|e| format!("Cannot prepare the TDLib files directory: {e}"))?;
        let files_dir = files_dir
            .to_str()
            .ok_or("The TDLib files path must be valid Unicode.")?;
        let parameters = config.params_json(db_dir, files_dir);
        let json = hub.tdjson();

        let Some(client_id) = json.create() else {
            return Err("TDLib could not create a client.".into());
        };

        let (cmd_tx, cmd_rx) = channel();
        let (raw_tx, raw_rx) = channel();
        // Register the route before any request is sent so the first update (the
        // authorization state) is delivered rather than dropped as an unknown id.
        hub.register(client_id, raw_tx);

        let (ev_tx, ev_rx) = channel();
        let wake = hub.wake();
        let worker_tap = tap.clone();
        let worker = thread::Builder::new()
            .name("tdlib".to_string())
            .spawn(move || {
                worker_loop(
                    json, client_id, cmd_rx, raw_rx, ev_tx, parameters, wake, slot, worker_tap,
                )
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            cmd_tx,
            event_rx: ev_rx,
            worker: Some(worker),
            extra: AtomicU64::new(1),
            hub: hub.clone(),
            client_id,
        })
    }

    /// A cloneable handle onto this client's command queue for the background
    /// notification service.
    #[must_use]
    pub fn command_handle(&self) -> TdCommandHandle {
        TdCommandHandle {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// Graceful, bounded shutdown: ask TDLib to close, then join the worker.
    /// The worker waits up to two seconds for the Closed state.
    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn prepare_database_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::fs::DirBuilder;

    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

impl Drop for TdClient {
    fn drop(&mut self) {
        self.shutdown();
        self.hub.unregister(self.client_id);
    }
}

impl TgClient for TdClient {
    fn send(&self, json: String) {
        let _ = self.cmd_tx.send(Cmd::Json(json));
    }

    fn fresh_extra(&self) -> String {
        format!("fz:{:x}", self.extra.fetch_add(1, Ordering::Relaxed))
    }

    fn try_next(&self) -> Option<TgEvent> {
        self.event_rx.try_recv().ok()
    }
}

/// The single send operation the telecom worker needs from the raw TDLib ABI.
/// Abstracted so the startup `setOption` requests can be captured by a test
/// without loading the native library.
trait JsonSender {
    fn send(&self, client: i32, request: &str);
}

impl JsonSender for TdJson {
    fn send(&self, client: i32, request: &str) {
        self.send(client, request);
    }
}

/// The two `setOption` requests that enable TDLib's notification API, in the exact
/// wire format. The notification API is OFF by default: `notification_group_count_max`
/// starts at 0, so TDLib never groups notifications. Raising that limit (to 25) and
/// the group-size limit (to 10) turns on `updateNotificationGroup` and
/// `updateActiveNotifications` as the authoritative notification source.
fn notification_api_option_requests() -> [&'static str; 2] {
    [
        r#"{"@type":"setOption","name":"notification_group_count_max","value":{"@type":"optionValueInteger","value":25}}"#,
        r#"{"@type":"setOption","name":"notification_group_size_max","value":{"@type":"optionValueInteger","value":10}}"#,
    ]
}

/// Send the notification-API `setOption` requests. No `@extra`, so any bare
/// `ok`/`error` reply is dropped by the generic parse fallback (harmless).
fn enable_notification_api_options(json: &dyn JsonSender, client: i32) {
    for request in notification_api_option_requests() {
        json.send(client, request);
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    json: &TdJson,
    client: i32,
    rx: Receiver<Cmd>,
    raw_rx: Receiver<String>,
    tx: Sender<TgEvent>,
    parameters: String,
    wake: Arc<dyn Fn() + Send + Sync>,
    slot: u32,
    tap: Option<NotifyTap>,
) {
    // Updates only start after the first request.
    json.send(client, r#"{"@type":"getAuthorizationState"}"#);
    enable_notification_api_options(json, client);
    let mut parameters = Some(parameters);
    loop {
        match rx.try_recv() {
            Ok(Cmd::Json(request)) => json.send(client, &request),
            Err(TryRecvError::Empty) => {}
            Ok(Cmd::Shutdown) | Err(TryRecvError::Disconnected) => {
                graceful_close(json, client, &raw_rx, &tx, slot, tap.as_ref());
                break;
            }
        }

        // The hub's receive thread is the only td_receive caller; this worker reads
        // only the raw events already routed to it by @client_id.
        let raw = match raw_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(raw) => raw,
            Err(RecvTimeoutError::Timeout) => continue,
            // The hub dropped the route (this was the last client and the hub is
            // going away); nothing more will ever arrive for this worker.
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let Ok(event) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if event.get("@extra").and_then(Value::as_str) == Some("startup-parameters")
            && event["@type"].as_str() != Some("ok")
        {
            let _ = tx.send(TgEvent::auth(AuthState::Failed(
                "TDLib rejected initialization. Check the API credentials, session directory, and existing database key.".into(),
            )));
            wake();
        } else {
            let wire = event.to_string();
            if matches!(
                event["@type"].as_str(),
                Some(
                    "updateNewChat"
                        | "chat"
                        | "updateChatPosition"
                        | "updateChatAddedToList"
                        | "updateChatRemovedFromList"
                        | "updateChatTitle"
                        | "updateChatLastMessage"
                        | "updateChatDraftMessage"
                        | "updateChatReadInbox"
                        | "updateChatPermissions"
                        | "basicGroup"
                        | "supergroup"
                        | "updateBasicGroup"
                        | "updateSupergroup"
                )
            ) {
                let _ = tx.send(TgEvent::ArchiveUpdate(wire.clone()));
                wake();
            }
            let Some(ev) = parse_update(&raw) else {
                continue;
            };
            if matches!(ev, TgEvent::Auth(AuthState::WaitTdlibParameters, _))
                && let Some(parameters) = parameters.take()
            {
                json.send(client, &parameters);
            }
            let closed = matches!(ev, TgEvent::Auth(AuthState::Closed, _));
            // Feed the notification service from the worker thread, after parse and
            // before the event leaves for the UI. A dead service never blocks or
            // panics the worker: the send is non-blocking and the result is dropped.
            if let Some(tap) = tap.as_ref()
                && let Some(input) = notify_input(&ev)
            {
                let _ = tap.send((slot, input));
            }
            let _ = tx.send(ev);
            wake();
            if closed {
                break;
            }
        }
    }
}

fn graceful_close(
    json: &TdJson,
    client: i32,
    raw_rx: &Receiver<String>,
    tx: &Sender<TgEvent>,
    slot: u32,
    tap: Option<&NotifyTap>,
) {
    json.send(client, r#"{"@type":"close"}"#);
    let deadline = Instant::now() + Duration::from_millis(2000);
    while Instant::now() < deadline {
        match raw_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(raw) => {
                if let Some(ev) = parse_update(&raw) {
                    let closed = matches!(ev, TgEvent::Auth(AuthState::Closed, _));
                    if let Some(tap) = tap
                        && let Some(input) = notify_input(&ev)
                    {
                        let _ = tap.send((slot, input));
                    }
                    let _ = tx.send(ev);
                    if closed {
                        break;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

impl TdConfig {
    fn params_json(&self, db_dir: &str, files_dir: &str) -> String {
        // Nonempty key is required, so encryption always applies. The key is
        // base64-encoded, as TDLib expects for `database_encryption_key`.
        let encryption_key = base64::encode(self.db_key.as_bytes());
        json!({
            "@type":"setTdlibParameters",
            "@extra":"startup-parameters",
            "database_directory": db_dir,
            "files_directory": files_dir,
            "use_file_database": true,
            "use_chat_info_database": true,
            "use_message_database": true,
            "use_secret_chats": true,
            "api_id": self.api_id,
            "api_hash": self.api_hash,
            "system_language_code": "en",
            "device_model": "Fuzzygram",
            "application_version": env!("CARGO_PKG_VERSION"),
            "database_encryption_key": encryption_key,
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `JsonSender` that records every request as `"{client}:{request}"`.
    #[derive(Default)]
    struct FakeJson {
        requests: std::sync::Mutex<Vec<String>>,
    }

    impl JsonSender for FakeJson {
        fn send(&self, client: i32, request: &str) {
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("{client}:{request}"));
        }
    }

    #[test]
    fn client_enables_notification_api_options() {
        let fake = FakeJson::default();
        enable_notification_api_options(&fake, 7);
        let requests = fake.requests.lock().unwrap_or_else(|e| e.into_inner());
        let [first, second] = notification_api_option_requests();
        assert_eq!(
            requests.as_slice(),
            &[format!("7:{first}"), format!("7:{second}")]
        );
    }

    #[test]
    fn preview_paths_allow_only_tdlib_media_cache_subtrees() {
        let session = std::path::Path::new("private-session");
        let root = session.join("files");
        for allowed in [
            "files/photos/a.jpg",
            "tdlib/profile_photos/a.jpg",
            "tdlib/thumbnails/a.jpg",
            "tdlib/stickers/a.webp",
        ] {
            assert!(is_preview_cache_path(&root, &session.join(allowed)));
        }
        for denied in [
            "tdlib/db.sqlite",
            "tdlib/secret/a.jpg",
            "tdlib/stickers-backup/a.webp",
            "local-media/a.jpg",
            "files-backup/photos/a.jpg",
        ] {
            assert!(!is_preview_cache_path(&root, &session.join(denied)));
        }
    }

    #[test]
    #[ignore = "requires the pinned native library at FUZZYGRAM_TDLIB; no credentials or network"]
    fn tdlib_native_round_trip() {
        let path = PathBuf::from(std::env::var_os("FUZZYGRAM_TDLIB").expect("set FUZZYGRAM_TDLIB"));
        assert!(path.is_absolute());
        let session_dir = std::env::temp_dir().join(format!("fz-native-rt-{}", std::process::id()));
        let config = TdConfig {
            tdlib_path: path,
            session_dir,
            api_id: 2040,
            api_hash: "0123456789abcdef0123456789abcdef".to_string(),
            db_key: "fuzzygram".to_string(),
        };
        let mut client = TdClient::start(&config, || {}).expect("start TDLib client");
        let deadline = Instant::now() + Duration::from_secs(3);
        let state = loop {
            match client.try_next() {
                Some(TgEvent::Auth(state, _)) => break state,
                _ if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => panic!("no authorization state received"),
            }
        };
        assert_eq!(state, AuthState::WaitTdlibParameters);
        // Exercised the graceful-close path; the worker reads the Closed state from
        // its routed channel, so this also validates the hub transport end to end.
        client.shutdown();
    }
}
