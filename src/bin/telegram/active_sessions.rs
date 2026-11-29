//! Bounded, correlated **active-sessions** (device) controller + egui render.
//!
//! This module owns the *state* of the current user's active sessions. It issues the exact
//! correlated TDLib requests (`getActiveSessions`, `terminateSession`,
//! `terminateAllOtherSessions`, `toggleSessionCanAcceptCalls`,
//! `toggleSessionCanAcceptSecretChats`, `setInactiveSessionTtl`), and routes raw replies
//! back into that state. It never touches the session and never draws anything itself
//! except through the [`show`] render helper, which the lead calls each frame with the live
//! controller and a caller-owned [`ActiveSessionsUiState`].
//!
//! # What this module owns
//!
//! - **The session list.** Each row is a [`Session`] with device/app/platform/IP fields and
//!   the current/password-pending/unconfirmed flags. The list is authoritative and only
//!   changes from TDLib replies: a `getActiveSessions` reply replaces it, and every
//!   successful terminate/toggle triggers a fresh `getActiveSessions` so the UI never
//!   guesses server truth (no optimistic mutation).
//! - **The terminate confirmations.** Terminating one session or all *other* sessions is
//!   destructive, so each is **armed** first and only fires on an explicit second
//!   confirmation. The current session can never be terminated.
//! - **The acceptance toggles.** Calls / secret-chat acceptance toggles are correlated and
//!   never mutate a row optimistically: the row changes only after the `ok` reply, then the
//!   list is refreshed.
//! - **The inactive-session TTL.** [`set_inactive_ttl`](ActiveSessions::set_inactive_ttl)
//!   validates the client side against TDLib's 1-366 day range and applies the reply.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation.** Rows change only from TDLib replies.
//! * **Exact correlation + epoch discard.** Every request is stamped with a unique
//!   [`TOKEN_PREFIX`]-prefixed `@extra`. At most one request of each *kind* is in flight at a
//!   time (a newer request of the same kind replaces the older one, whose late reply is
//!   dropped); a reply is applied only for the matching token **and** the current auth epoch.
//! * **Fail closed.** An `error` reply leaves the list as it was; a terminate/toggle that is
//!   not confirmed never fires; the current session is never terminated.
//! * **No optimistic flag flip.** Calling a toggle does not change the row's flag until the
//!   correlated `ok` arrives.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! session id:int64 is_current:Bool is_password_pending:Bool is_unconfirmed:Bool
//!     can_accept_secret_chats:Bool can_accept_calls:Bool device_type:SessionDeviceType
//!     api_id:int32 application_name:string application_version:string
//!     is_official_application:Bool device_model:string platform:string system_version:string
//!     log_in_date:int32 last_active_date:int32 ip_address:string location:string = Session; // :10298
//! sessions sessions:vector<session> inactive_session_ttl_days:int32 = Sessions;          // :10303
//! getActiveSessions = Sessions;                                                          // :16975
//! terminateSession session_id:int64 = Ok;                                                // :16978
//! terminateAllOtherSessions = Ok;                                                        // :16981
//! toggleSessionCanAcceptCalls session_id:int64 can_accept_calls:Bool = Ok;               // :16989
//! toggleSessionCanAcceptSecretChats session_id:int64 can_accept_secret_chats:Bool = Ok; // :16994
//! setInactiveSessionTtl inactive_session_ttl_days:int32 = Ok;                            // :16998
//! ```
//!
//! The `session.id` and all `terminateSession`/`toggle` `session_id`s are `int64`, so they
//! are sent as JSON **strings** (per the project convention), and accepted from replies as
//! either a JSON number or a JSON string.

use std::collections::HashMap;

use eframe::egui;
use serde_json::{Value, json};

use super::mini_apps::Epoch;

/// Prefix for every `@extra` token this module generates. Chosen to be neither a prefix of,
/// nor prefixed by, any other `fz…` tag in the crate.
pub const TOKEN_PREFIX: &str = "fzas";

/// Minimum inactive-session TTL in days, per TDLib's 1-366 day range.
pub const MIN_INACTIVE_TTL_DAYS: i32 = 1;
/// Maximum inactive-session TTL in days, per TDLib's 1-366 day range.
pub const MAX_INACTIVE_TTL_DAYS: i32 = 366;
/// The preset inactive-session TTL choices shown in the UI (all within the allowed 1-366
/// range). The current server-side value may not be one of these; the panel then shows it
/// as a "current" note and offers a custom input.
pub const INACTIVE_TTL_CHOICES: [i32; 5] = [7, 30, 90, 180, 365];
/// TDLib's documented fallback TTL when the server sends an out-of-range value (180 days).
const DEFAULT_INACTIVE_TTL_DAYS: i32 = 180;

/// Whether `extra` is one of this module's own correlation tokens (a `fzas` hex token).
#[must_use]
pub fn is_active_sessions_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

// --------------------------------------------------------------- session types

/// A TDLib `session` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Session identifier (int64).
    pub id: i64,
    /// Whether this is the current session.
    pub is_current: bool,
    /// Whether a 2-step-verification password is needed to complete authorization.
    pub is_password_pending: bool,
    /// Whether the session is unconfirmed (not yet confirmed from another device).
    pub is_unconfirmed: bool,
    /// Whether incoming secret chats can be accepted by the session.
    pub can_accept_secret_chats: bool,
    /// Whether incoming calls can be accepted by the session.
    pub can_accept_calls: bool,
    /// The `@type` string of the `SessionDeviceType` (e.g. `sessionDeviceTypeAndroid`).
    pub device_type: String,
    /// Telegram API identifier, as provided by the application.
    pub api_id: i32,
    /// Name of the application.
    pub application_name: String,
    /// The version of the application.
    pub application_version: String,
    /// Whether the application is an official Telegram app.
    pub is_official_application: bool,
    /// Model of the device.
    pub device_model: String,
    /// Operating system the application runs on.
    pub platform: String,
    /// Version of the operating system.
    pub system_version: String,
    /// Unix timestamp when the user logged in.
    pub log_in_date: i32,
    /// Unix timestamp when the session was last used.
    pub last_active_date: i32,
    /// IP address from which the session was created, human-readable.
    pub ip_address: String,
    /// A human-readable description of the location.
    pub location: String,
}

impl Session {
    /// A short, human-readable label for the device type.
    #[must_use]
    pub fn device_label(&self) -> &str {
        device_type_label(&self.device_type)
    }
}

/// Map a TDLib `SessionDeviceType` `@type` string to a short display label.
#[must_use]
pub fn device_type_label(ty: &str) -> &str {
    match ty {
        "sessionDeviceTypeAndroid" => "Android",
        "sessionDeviceTypeApple" => "Apple",
        "sessionDeviceTypeBrave" => "Brave",
        "sessionDeviceTypeChrome" => "Chrome",
        "sessionDeviceTypeEdge" => "Edge",
        "sessionDeviceTypeFirefox" => "Firefox",
        "sessionDeviceTypeIpad" => "iPad",
        "sessionDeviceTypeIphone" => "iPhone",
        "sessionDeviceTypeLinux" => "Linux",
        "sessionDeviceTypeMac" => "Mac",
        "sessionDeviceTypeOpera" => "Opera",
        "sessionDeviceTypeSafari" => "Safari",
        "sessionDeviceTypeUbuntu" => "Ubuntu",
        "sessionDeviceTypeVivaldi" => "Vivaldi",
        "sessionDeviceTypeWindows" => "Windows",
        "sessionDeviceTypeXbox" => "Xbox",
        _ => "Device",
    }
}

// ------------------------------------------------------------------ commands

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim.
    Send(String),
}

// ---------------------------------------------------------------- controller

/// Configuration for the controller. All values are permissive safe defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Whether to emit a `getActiveSessions` refresh after a successful mutation. Always
    /// true from the default; kept for symmetry with the other controllers.
    pub refresh_after_mutation: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            refresh_after_mutation: true,
        }
    }
}

/// The kinds of correlated request this controller issues. At most one request of each kind
/// is in flight at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReqKind {
    GetSessions,
    Terminate,
    TerminateAll,
    ToggleCalls,
    ToggleSecretChats,
    SetTtl,
}

/// Context needed to apply a correlated reply for a specific request kind.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingCtx {
    GetSessions,
    Terminate { session_id: i64 },
    TerminateAll,
    ToggleCalls { session_id: i64, value: bool },
    ToggleSecretChats { session_id: i64, value: bool },
    SetTtl { days: i32 },
}

/// A pending, not-yet-correlated request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    epoch: Epoch,
    ctx: PendingCtx,
}

/// The active-sessions controller. The lead owns it, advances auth via
/// [`set_auth_ready`](ActiveSessions::set_auth_ready)/[`set_auth_not_ready`](ActiveSessions::set_auth_not_ready),
/// issues refresh/mutations via the `refresh`/`request_terminate`/… methods, routes raw
/// replies via [`on_reply`](ActiveSessions::on_reply), and reads state through the getters to
/// build a UI snapshot. [`show`] draws the panel directly against this controller.
pub struct ActiveSessions {
    cfg: Config,
    ready: bool,
    epoch: Epoch,
    sessions: Vec<Session>,
    inactive_ttl_days: i32,
    pending: HashMap<ReqKind, Pending>,
    next_token: u64,
    terminate_pending: Option<i64>,
    terminate_all_pending: bool,
    error: Option<String>,
}

impl Default for ActiveSessions {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl ActiveSessions {
    /// Builds a controller with the given configuration.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        ActiveSessions {
            cfg,
            ready: false,
            epoch: Epoch(0),
            sessions: Vec::new(),
            inactive_ttl_days: DEFAULT_INACTIVE_TTL_DAYS,
            pending: HashMap::new(),
            next_token: 0,
            terminate_pending: None,
            terminate_all_pending: false,
            error: None,
        }
    }

    // --------------------------------------------------------------- lifecycle

    /// Mark auth as not ready: drop the whole session state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.sessions.clear();
        self.inactive_ttl_days = DEFAULT_INACTIVE_TTL_DAYS;
        self.pending.clear();
        self.terminate_pending = None;
        self.terminate_all_pending = false;
        self.error = None;
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior session state is discarded;
    /// a reply from before the reset is dropped.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.sessions.clear();
        self.inactive_ttl_days = DEFAULT_INACTIVE_TTL_DAYS;
        self.pending.clear();
        self.terminate_pending = None;
        self.terminate_all_pending = false;
        self.error = None;
        Vec::new()
    }

    /// Whether auth is ready.
    #[cfg(test)]
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Whether `session_id` is the current session.
    #[must_use]
    pub fn is_current(&self, session_id: i64) -> bool {
        self.sessions
            .iter()
            .any(|s| s.id == session_id && s.is_current)
    }

    // ----------------------------------------------------------------- listing

    /// Request a fresh session list (`getActiveSessions`).
    pub fn refresh(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::GetSessions,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::GetSessions,
            },
        );
        vec![Command::Send(
            json!({"@type": "getActiveSessions", "@extra": token}).to_string(),
        )]
    }

    // -------------------------------------------------------------- terminate

    /// Request termination of one session. Destructive, so it is **armed** first: the first
    /// call records it as pending (returning no command), and a second call for the *same*
    /// id confirms and emits `terminateSession`. The current session is never terminated
    /// (it does not even arm). Arming a different session replaces the pending one.
    pub fn request_terminate(&mut self, session_id: i64) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.is_current(session_id) {
            self.terminate_pending = None;
            return Vec::new();
        }
        if self.terminate_pending == Some(session_id) {
            self.terminate_pending = None;
            self.error = None;
            let token = self.fresh_token();
            self.pending.insert(
                ReqKind::Terminate,
                Pending {
                    token: token.clone(),
                    epoch: self.epoch,
                    ctx: PendingCtx::Terminate { session_id },
                },
            );
            vec![Command::Send(
                json!({
                    "@type": "terminateSession",
                    "@extra": token,
                    "session_id": session_id.to_string(),
                })
                .to_string(),
            )]
        } else {
            self.terminate_pending = Some(session_id);
            Vec::new()
        }
    }

    /// Cancel a pending terminate-one confirmation.
    pub fn cancel_terminate(&mut self) -> Vec<Command> {
        self.terminate_pending = None;
        Vec::new()
    }

    /// Request termination of all *other* sessions. Destructive, so it is **armed** first:
    /// the first call arms and returns nothing; a second call confirms and emits
    /// `terminateAllOtherSessions`.
    pub fn request_terminate_all(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.terminate_all_pending {
            self.terminate_all_pending = false;
            self.error = None;
            let token = self.fresh_token();
            self.pending.insert(
                ReqKind::TerminateAll,
                Pending {
                    token: token.clone(),
                    epoch: self.epoch,
                    ctx: PendingCtx::TerminateAll,
                },
            );
            vec![Command::Send(
                json!({"@type": "terminateAllOtherSessions", "@extra": token}).to_string(),
            )]
        } else {
            self.terminate_all_pending = true;
            self.terminate_pending = None;
            Vec::new()
        }
    }

    /// Cancel a pending terminate-all confirmation.
    pub fn cancel_terminate_all(&mut self) -> Vec<Command> {
        self.terminate_all_pending = false;
        Vec::new()
    }

    // ---------------------------------------------------------------- toggles

    /// Toggle whether the session can accept calls. Correlated; no optimistic mutation — the
    /// row's flag changes only after the `ok` reply and a subsequent refresh.
    pub fn toggle_calls(&mut self, session_id: i64, value: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::ToggleCalls,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::ToggleCalls { session_id, value },
            },
        );
        vec![Command::Send(
            json!({
                "@type": "toggleSessionCanAcceptCalls",
                "@extra": token,
                "session_id": session_id.to_string(),
                "can_accept_calls": value,
            })
            .to_string(),
        )]
    }

    /// Toggle whether the session can accept secret chats. Correlated; no optimistic
    /// mutation — the row's flag changes only after the `ok` reply and a refresh.
    pub fn toggle_secret_chats(&mut self, session_id: i64, value: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::ToggleSecretChats,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::ToggleSecretChats { session_id, value },
            },
        );
        vec![Command::Send(
            json!({
                "@type": "toggleSessionCanAcceptSecretChats",
                "@extra": token,
                "session_id": session_id.to_string(),
                "can_accept_secret_chats": value,
            })
            .to_string(),
        )]
    }

    // --------------------------------------------------------------- inactive ttl

    /// Set the inactivity period (days) after which sessions are automatically terminated.
    /// Enforces TDLib's 1-366 day range client-side; an out-of-range value is never sent
    /// (fail closed) and surfaces a user-visible error.
    pub fn set_inactive_ttl(&mut self, days: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if !(MIN_INACTIVE_TTL_DAYS..=MAX_INACTIVE_TTL_DAYS).contains(&days) {
            self.error = Some(format!(
                "inactive-session TTL must be between {MIN_INACTIVE_TTL_DAYS} and {MAX_INACTIVE_TTL_DAYS} days"
            ));
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::SetTtl,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::SetTtl { days },
            },
        );
        vec![Command::Send(
            json!({
                "@type": "setInactiveSessionTtl",
                "@extra": token,
                "inactive_session_ttl_days": days,
            })
            .to_string(),
        )]
    }

    // ------------------------------------------------------------ reply routing

    /// Route a raw TDLib reply. A correlated reply is applied only for the matching `fzas`
    /// token *and* the current auth epoch; a foreign/stale token or a stale-epoch reply is
    /// dropped.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        self.apply_correlated(&v)
    }

    fn apply_correlated(&mut self, v: &Value) -> Vec<Command> {
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_active_sessions_extra(extra) {
            return Vec::new();
        }
        let pending = self
            .pending
            .iter()
            .find(|(_, p)| p.token == extra && p.epoch == self.epoch)
            .map(|(kind, p)| (*kind, p.ctx.clone()));
        let Some((kind, ctx)) = pending else {
            return Vec::new(); // stale / stale-epoch token: drop
        };
        self.pending.remove(&kind);
        match kind {
            ReqKind::GetSessions => self.apply_get_sessions(v),
            ReqKind::Terminate
            | ReqKind::TerminateAll
            | ReqKind::ToggleCalls
            | ReqKind::ToggleSecretChats => self.apply_mutation_ok(&kind, &ctx, v),
            ReqKind::SetTtl => self.apply_set_ttl(&ctx, v),
        }
    }

    fn apply_get_sessions(&mut self, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("sessions") {
            if let Some((rows, ttl)) = parse_sessions(v) {
                self.sessions = rows;
                self.inactive_ttl_days = ttl;
                self.error = None;
            }
        } else if type_str(v) == Some("error") {
            self.set_error(v); // fail closed: list unchanged
        }
        Vec::new()
    }

    /// A mutation reply: on `ok`, apply the local consequence then refresh. On `error`,
    /// surface the message.
    fn apply_mutation_ok(&mut self, kind: &ReqKind, ctx: &PendingCtx, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("error") {
            self.set_error(v);
            return Vec::new();
        }
        if type_str(v) != Some("ok") {
            return Vec::new();
        }
        self.error = None;
        // Apply the known outcome (no optimistic mutation happened before the ok).
        if matches!(kind, ReqKind::ToggleCalls | ReqKind::ToggleSecretChats)
            && let (Some(id), Some(value)) = (
                match ctx {
                    PendingCtx::ToggleCalls { session_id, .. } => Some(*session_id),
                    PendingCtx::ToggleSecretChats { session_id, .. } => Some(*session_id),
                    _ => None,
                },
                match ctx {
                    PendingCtx::ToggleCalls { value, .. } => Some(*value),
                    PendingCtx::ToggleSecretChats { value, .. } => Some(*value),
                    _ => None,
                },
            )
        {
            for s in self.sessions.iter_mut() {
                if s.id == id {
                    if matches!(kind, ReqKind::ToggleCalls) {
                        s.can_accept_calls = value;
                    } else {
                        s.can_accept_secret_chats = value;
                    }
                }
            }
        }
        // Terminate / terminate-all / toggles all refresh the authoritative list.
        if self.cfg.refresh_after_mutation {
            self.refresh()
        } else {
            Vec::new()
        }
    }

    fn apply_set_ttl(&mut self, ctx: &PendingCtx, v: &Value) -> Vec<Command> {
        match (type_str(v), ctx) {
            (Some("ok"), PendingCtx::SetTtl { days }) => {
                self.inactive_ttl_days = *days;
                self.error = None;
            }
            (Some("error"), _) => self.set_error(v),
            _ => {}
        }
        Vec::new()
    }

    fn set_error(&mut self, v: &Value) {
        self.error = Some(error_message(v));
    }

    // ------------------------------------------------------------------ getters

    /// The current session list (authoritative, from `getActiveSessions`).
    #[must_use]
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// The current inactive-session TTL in days.
    #[must_use]
    pub fn inactive_ttl_days(&self) -> i32 {
        self.inactive_ttl_days
    }

    /// The session id whose termination is awaiting confirmation, if any.
    #[must_use]
    pub fn terminate_pending(&self) -> Option<i64> {
        self.terminate_pending
    }

    /// Whether the terminate-all-others confirmation is armed.
    #[must_use]
    pub fn terminate_all_pending(&self) -> bool {
        self.terminate_all_pending
    }

    /// The last user-visible error.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    // -------------------------------------------------------------- internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

// ------------------------------------------------------------------- helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `int64`/`int53` field that TDLib may serialize as a JSON number or a JSON string.
fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64().and_then(|x| i32::try_from(x).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Extract a safe, user-visible message from a TDLib `error` object.
fn error_message(v: &Value) -> String {
    let message = str_at(v, "message").unwrap_or("").to_string();
    if message.is_empty() {
        let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
        format!("error {code}")
    } else {
        message
    }
}

fn parse_sessions(v: &Value) -> Option<(Vec<Session>, i32)> {
    if type_str(v) != Some("sessions") {
        return None;
    }
    let ttl = i32_at(v, "inactive_session_ttl_days").unwrap_or(DEFAULT_INACTIVE_TTL_DAYS);
    let rows = v
        .get("sessions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_session).collect())
        .unwrap_or_default();
    Some((rows, ttl))
}

fn parse_session(v: &Value) -> Option<Session> {
    if type_str(v) != Some("session") {
        return None;
    }
    let id = i64_at(v, "id")?;
    Some(Session {
        id,
        is_current: bool_at(v, "is_current"),
        is_password_pending: bool_at(v, "is_password_pending"),
        is_unconfirmed: bool_at(v, "is_unconfirmed"),
        can_accept_secret_chats: bool_at(v, "can_accept_secret_chats"),
        can_accept_calls: bool_at(v, "can_accept_calls"),
        device_type: v
            .get("device_type")
            .and_then(|d| d.get("@type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        api_id: i32_at(v, "api_id").unwrap_or(0),
        application_name: str_at(v, "application_name").unwrap_or("").to_string(),
        application_version: str_at(v, "application_version").unwrap_or("").to_string(),
        is_official_application: bool_at(v, "is_official_application"),
        device_model: str_at(v, "device_model").unwrap_or("").to_string(),
        platform: str_at(v, "platform").unwrap_or("").to_string(),
        system_version: str_at(v, "system_version").unwrap_or("").to_string(),
        log_in_date: i32_at(v, "log_in_date").unwrap_or(0),
        last_active_date: i32_at(v, "last_active_date").unwrap_or(0),
        ip_address: str_at(v, "ip_address").unwrap_or("").to_string(),
        location: str_at(v, "location").unwrap_or("").to_string(),
    })
}

// ---------------------------------------------------------------- egui render

/// Host-owned ephemeral UI state for the sessions panel. Reset alongside the controller on
/// auth loss / account switch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ActiveSessionsUiState {
    /// A custom inactive-session TTL the user is editing (overrides a preset).
    pub ttl_custom: String,
}

impl ActiveSessionsUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Render the active-sessions panel. Returns the TDLib requests the lead must send.
///
/// * `ctl`   — the live controller (mutated by UI input and emits requests).
/// * `state` — host-owned ephemeral UI state.
pub fn show(
    ui: &mut egui::Ui,
    ctl: &mut ActiveSessions,
    state: &mut ActiveSessionsUiState,
    streamer: bool,
) -> Vec<Command> {
    let mut cmds: Vec<Command> = Vec::new();

    ui.heading("Active sessions");

    if let Some(err) = ctl.error()
        && !err.is_empty()
    {
        ui.colored_label(
            egui::Color32::from_rgb(0xff, 0x66, 0x66),
            format!("⚠ {err}"),
        );
    }

    ui.separator();

    // Inactive-session TTL.
    ui.horizontal(|ui| {
        ui.label("Terminate inactive sessions after:");
        let current = ctl.inactive_ttl_days();
        // Initialize `selected` from the actual (possibly non-preset) value so that
        // just rendering never implies a change: only an explicit user pick of a
        // *different* preset entry emits `setInactiveSessionTtl`.
        let mut selected = current;
        egui::ComboBox::from_id_salt("fzas-ttl")
            .selected_text(format!("{current} days"))
            .show_ui(ui, |ui| {
                for choice in INACTIVE_TTL_CHOICES {
                    ui.selectable_value(&mut selected, choice, format!("{choice} days"));
                }
            });
        if selected != current && INACTIVE_TTL_CHOICES.contains(&selected) {
            cmds.extend(ctl.set_inactive_ttl(selected));
        }
    });
    if !INACTIVE_TTL_CHOICES.contains(&ctl.inactive_ttl_days()) {
        ui.label(
            egui::RichText::new(format!(
                "Current value {} days is not a preset; use the custom field below.",
                ctl.inactive_ttl_days()
            ))
            .weak(),
        );
    }
    ui.horizontal(|ui| {
        ui.label("Custom TTL (days):");
        ui.add(egui::TextEdit::singleline(&mut state.ttl_custom).desired_width(60.0));
        if ui.button("Set").clicked()
            && let Ok(days) = state.ttl_custom.trim().parse::<i32>()
        {
            cmds.extend(ctl.set_inactive_ttl(days));
        }
    });

    ui.separator();

    // Terminate all other sessions (armed).
    if ctl.terminate_all_pending() {
        ui.horizontal(|ui| {
            ui.label("Terminate all other sessions?");
            if ui.button("Confirm").clicked() {
                cmds.extend(ctl.request_terminate_all());
            }
            if ui.button("Cancel").clicked() {
                cmds.extend(ctl.cancel_terminate_all());
            }
        });
    } else if ui.button("Terminate all other sessions").clicked() {
        cmds.extend(ctl.request_terminate_all()); // arms
    }

    ui.separator();

    // Session rows.
    let sessions = ctl.sessions().to_vec();
    for (idx, session) in sessions.iter().enumerate() {
        let current = session.is_current;
        ui.group(|ui| {
            ui.horizontal(|ui| {
                // In streamer mode, device/IP/location details are blurred and each
                // session is labeled generically (Session 1, Session 2, ...).
                let title = if streamer {
                    format!("Session {}", idx + 1)
                } else {
                    let mut title = session.device_model.clone();
                    if title.is_empty() {
                        title = session.device_label().to_string();
                    }
                    title
                };
                let text = if current {
                    egui::RichText::new(format!("{title}  (this device)")).strong()
                } else {
                    egui::RichText::new(title)
                };
                ui.label(text);
                if !streamer {
                    let mut app = session.application_name.clone();
                    if !app.is_empty() {
                        app.push(' ');
                        app.push_str(&session.application_version);
                        ui.label(egui::RichText::new(app).weak());
                    }
                }
                if session.is_password_pending {
                    ui.label(egui::RichText::new("password pending").weak());
                }
                if session.is_unconfirmed {
                    ui.label(egui::RichText::new("unconfirmed").weak());
                }
            });
            if streamer {
                ui.label(egui::RichText::new(crate::telegram::streamer::mask_secret("")).weak());
            } else {
                ui.label(
                    egui::RichText::new(format!(
                        "{} · {} · {}",
                        session.device_label(),
                        session.platform,
                        session.system_version
                    ))
                    .weak(),
                );
            }
            let mut loc = String::new();
            if !session.ip_address.is_empty() {
                loc.push_str(&session.ip_address);
            }
            if !session.location.is_empty() {
                if !loc.is_empty() {
                    loc.push_str(" — ");
                }
                loc.push_str(&session.location);
            }
            if !loc.is_empty() {
                let loc = if streamer {
                    crate::telegram::streamer::mask_secret(&loc)
                } else {
                    loc
                };
                ui.label(egui::RichText::new(loc).weak());
            }
            if session.last_active_date > 0 {
                ui.label(
                    egui::RichText::new(format!(
                        "Inactive since {}",
                        unix_date(session.last_active_date)
                    ))
                    .weak(),
                );
            }
            ui.horizontal(|ui| {
                let mut calls = session.can_accept_calls;
                if ui.checkbox(&mut calls, "Accept calls").changed() {
                    cmds.extend(ctl.toggle_calls(session.id, calls));
                }
                let mut secret = session.can_accept_secret_chats;
                if ui.checkbox(&mut secret, "Accept secret chats").changed() {
                    cmds.extend(ctl.toggle_secret_chats(session.id, secret));
                }
                // Terminate (armed). Never offered for the current session.
                if current {
                    ui.label(egui::RichText::new("current").weak());
                } else if ctl.terminate_pending() == Some(session.id) {
                    if ui.button("Confirm terminate").clicked() {
                        cmds.extend(ctl.request_terminate(session.id));
                    }
                    if ui.button("Cancel").clicked() {
                        cmds.extend(ctl.cancel_terminate());
                    }
                } else if ui.button("Terminate").clicked() {
                    cmds.extend(ctl.request_terminate(session.id)); // arms
                }
            });
        });
    }

    if ctl.sessions().is_empty() {
        ui.label("No active sessions.");
    }

    cmds
}

/// Format a Unix timestamp as a human-readable date (YYYY-MM-DD). Best-effort; falls back to
/// the raw epoch if the conversion is unavailable.
#[must_use]
fn unix_date(ts: i32) -> String {
    if ts <= 0 {
        return "unknown".to_string();
    }
    format_ymd(ts as i64)
}

fn format_ymd(ts: i64) -> String {
    // Chrono is not a dependency; do a minimal civil-date conversion (proleptic Gregorian).
    let days = ts.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Convert days-since-epoch to a (year, month, day) civil date (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> ActiveSessions {
        ActiveSessions::new(Config::default())
    }

    fn ready(c: &mut ActiveSessions) {
        c.set_auth_ready();
    }

    fn extra_of(cmds: &[Command]) -> String {
        cmds.iter()
            .find_map(|c| match c {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .expect("request must be correlated with an @extra")
    }

    fn raw_first(cmds: &[Command]) -> &str {
        match &cmds[0] {
            Command::Send(s) => s,
        }
    }

    fn session_value(id: i64, current: bool) -> Value {
        json!({
            "@type": "session",
            "id": id,
            "is_current": current,
            "is_password_pending": false,
            "is_unconfirmed": false,
            "can_accept_secret_chats": true,
            "can_accept_calls": true,
            "device_type": {"@type": "sessionDeviceTypeAndroid"},
            "api_id": 1,
            "application_name": "Telegram",
            "application_version": "1.0",
            "is_official_application": true,
            "device_model": "Pixel 9",
            "platform": "android",
            "system_version": "14",
            "log_in_date": 100,
            "last_active_date": 200,
            "ip_address": "1.2.3.4",
            "location": "Berlin",
        })
    }

    fn sessions_reply(extra: &str, rows: Vec<Value>, ttl: i32) -> String {
        json!({
            "@type": "sessions",
            "@extra": extra,
            "sessions": rows,
            "inactive_session_ttl_days": ttl,
        })
        .to_string()
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type": "ok", "@extra": extra}).to_string()
    }

    // -------------------------------------------------------------- exact JSON

    #[test]
    fn refresh_requests_get_active_sessions() {
        let mut c = controller();
        ready(&mut c);
        let v: Value = serde_json::from_str(raw_first(&c.refresh())).unwrap();
        assert_eq!(v["@type"], "getActiveSessions");
        assert!(is_active_sessions_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn terminate_session_sends_int64_as_string() {
        let mut c = controller();
        ready(&mut c);
        // Termination is armed first, then confirmed on a second call.
        assert!(c.request_terminate(42).is_empty(), "armed first");
        let cmds = c.request_terminate(42);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "terminateSession");
        assert_eq!(v["session_id"], "42");
        assert!(
            v["session_id"].is_string(),
            "int64 ids must go out as strings"
        );
    }

    #[test]
    fn terminate_all_and_toggle_and_set_ttl_exact_json() {
        let mut c = controller();
        ready(&mut c);
        // Terminate-all is armed first, then confirmed on a second call.
        assert!(c.request_terminate_all().is_empty(), "armed first");
        let v: Value = serde_json::from_str(raw_first(&c.request_terminate_all())).unwrap();
        assert_eq!(v["@type"], "terminateAllOtherSessions");

        let v: Value = serde_json::from_str(raw_first(&c.toggle_calls(7, true))).unwrap();
        assert_eq!(v["@type"], "toggleSessionCanAcceptCalls");
        assert_eq!(v["session_id"], "7");
        assert_eq!(v["can_accept_calls"], true);

        let v: Value = serde_json::from_str(raw_first(&c.toggle_secret_chats(8, false))).unwrap();
        assert_eq!(v["@type"], "toggleSessionCanAcceptSecretChats");
        assert_eq!(v["session_id"], "8");
        assert_eq!(v["can_accept_secret_chats"], false);

        let v: Value = serde_json::from_str(raw_first(&c.set_inactive_ttl(90))).unwrap();
        assert_eq!(v["@type"], "setInactiveSessionTtl");
        assert_eq!(v["inactive_session_ttl_days"], 90);
    }

    // ------------------------------------------------------ list + correlation

    #[test]
    fn get_sessions_reply_populates_list_and_ttl() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(42, true)], 180);
        assert_eq!(c.sessions().len(), 1);
        let s = &c.sessions()[0];
        assert_eq!(s.id, 42);
        assert!(s.is_current);
        assert!(s.can_accept_calls);
        assert_eq!(s.device_label(), "Android");
        assert_eq!(s.device_model, "Pixel 9");
        assert_eq!(s.ip_address, "1.2.3.4");
        assert_eq!(c.inactive_ttl_days(), 180);
        assert!(c.is_current(42));
    }

    fn cmds_refresh_into(c: &mut ActiveSessions, rows: Vec<Value>, ttl: i32) {
        let extra = extra_of(&c.refresh());
        c.on_reply(&sessions_reply(&extra, rows, ttl));
    }

    #[test]
    fn stale_token_and_stale_epoch_replies_are_dropped() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        let extra2 = extra_of(&c.refresh());
        c.on_reply(&sessions_reply(&extra, vec![session_value(1, false)], 30));
        assert!(c.sessions().is_empty(), "stale token must be dropped");
        c.on_reply(&sessions_reply(&extra2, vec![session_value(2, true)], 90));
        assert_eq!(c.sessions().len(), 1);
        assert_eq!(c.sessions()[0].id, 2);

        c.set_auth_ready();
        c.on_reply(&sessions_reply(&extra2, vec![session_value(3, false)], 180));
        assert!(c.sessions().is_empty(), "stale-epoch reply must be dropped");
    }

    #[test]
    fn error_get_sessions_reply_leaves_list_unchanged() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(1, false)], 180);
        assert_eq!(c.sessions().len(), 1);
        let extra = extra_of(&c.refresh());
        let err = json!({"@type":"error","@extra":extra,"code":400,"message":"boom"}).to_string();
        c.on_reply(&err);
        assert_eq!(c.sessions().len(), 1);
        assert_eq!(c.error(), Some("boom"));
    }

    #[test]
    fn foreign_extra_and_garbage_are_ignored() {
        let mut c = controller();
        ready(&mut c);
        let _ = extra_of(&c.refresh());
        c.on_reply(&json!({"@type":"sessions","@extra":"fzpx0","sessions":[]}).to_string());
        c.on_reply(&json!({"@type":"sessions","@extra":"fzasx","sessions":[]}).to_string());
        assert!(c.sessions().is_empty());
        assert!(c.on_reply("not json").is_empty());
    }

    // ---------------------------------------------------------- terminate gates

    #[test]
    fn current_session_cannot_be_terminated() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(1, true)], 180);
        // Current session: never arms, never sends.
        assert!(c.request_terminate(1).is_empty());
        assert_eq!(c.terminate_pending(), None);
        assert!(c.is_current(1));

        // A non-current session arms then confirms.
        cmds_refresh_into(
            &mut c,
            vec![session_value(1, true), session_value(2, false)],
            180,
        );
        assert!(c.request_terminate(2).is_empty());
        assert_eq!(c.terminate_pending(), Some(2));
        let cmds = c.request_terminate(2);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "terminateSession");
        assert_eq!(v["session_id"], "2");
        assert_eq!(c.terminate_pending(), None);
        // Arming a different id replaces the pending one.
        assert!(c.request_terminate(2).is_empty());
        c.request_terminate(3);
        assert_eq!(c.terminate_pending(), Some(3));
        assert_eq!(c.cancel_terminate(), vec![]);
        assert_eq!(c.terminate_pending(), None);
    }

    #[test]
    fn terminate_all_armed_then_confirmed() {
        let mut c = controller();
        ready(&mut c);
        assert!(
            c.request_terminate_all().is_empty(),
            "terminate-all must be armed first"
        );
        assert!(c.terminate_all_pending());
        let cmds = c.request_terminate_all();
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "terminateAllOtherSessions");
        assert!(!c.terminate_all_pending());
        assert_eq!(c.cancel_terminate_all(), vec![]);
        assert!(!c.terminate_all_pending());
    }

    // ----------------------------------------------------------- toggle rules

    #[test]
    fn toggle_does_not_mutate_row_until_ok() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(2, false)], 180);
        assert!(c.sessions()[0].can_accept_calls, "starts true");
        assert!(c.sessions()[0].can_accept_secret_chats);

        // A toggle click emits a request but must not flip the row optimistically.
        let cmds = c.toggle_calls(2, false);
        assert_eq!(cmds.len(), 1);
        assert!(c.sessions()[0].can_accept_calls, "no optimistic mutation");
        assert!(c.sessions()[0].can_accept_secret_chats);

        // The correlated ok applies the flag and triggers a refresh.
        let extra = extra_of(&cmds);
        let refresh = c.on_reply(&ok_reply(&extra));
        assert_eq!(
            refresh.len(),
            1,
            "ok must trigger a getActiveSessions refresh"
        );
        assert!(!c.sessions()[0].can_accept_calls, "row updated after ok");
    }

    #[test]
    fn toggle_secret_chats_no_optimistic_mutation() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(3, false)], 180);
        let cmds = c.toggle_secret_chats(3, false);
        assert!(
            c.sessions()[0].can_accept_secret_chats,
            "no optimistic mutation"
        );
        let extra = extra_of(&cmds);
        c.on_reply(&ok_reply(&extra));
        assert!(!c.sessions()[0].can_accept_secret_chats);
    }

    #[test]
    fn mutation_error_surfaces_message_without_toggle() {
        let mut c = controller();
        ready(&mut c);
        cmds_refresh_into(&mut c, vec![session_value(2, false)], 180);
        let cmds = c.toggle_calls(2, false);
        let extra = extra_of(&cmds);
        let err = json!({"@type":"error","@extra":extra,"code":400,"message":"nope"}).to_string();
        let refresh = c.on_reply(&err);
        assert!(refresh.is_empty(), "error must not refresh");
        assert!(c.sessions()[0].can_accept_calls, "row unchanged on error");
        assert_eq!(c.error(), Some("nope"));
    }

    // --------------------------------------------------------------- ttl rules

    #[test]
    fn set_ttl_rejects_out_of_range() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.set_inactive_ttl(0).is_empty(), "0 is not sent");
        assert_eq!(
            c.error(),
            Some("inactive-session TTL must be between 1 and 366 days")
        );
        assert!(c.set_inactive_ttl(367).is_empty());
        let cmds = c.set_inactive_ttl(30);
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["inactive_session_ttl_days"], 30);
    }

    #[test]
    fn set_ttl_ok_applies_value() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.set_inactive_ttl(90);
        assert!(c.on_reply(&ok_reply(&extra_of(&cmds))).is_empty());
        assert_eq!(c.inactive_ttl_days(), 90);
    }

    // ------------------------------------------------------------- validation

    #[test]
    fn not_ready_issues_nothing() {
        let mut c = controller();
        assert!(c.refresh().is_empty());
        assert!(c.request_terminate(1).is_empty());
        assert!(c.request_terminate_all().is_empty());
        assert!(c.toggle_calls(1, true).is_empty());
        assert!(c.toggle_secret_chats(1, true).is_empty());
        assert!(c.set_inactive_ttl(30).is_empty());
    }

    #[test]
    fn epoch_advances_on_auth_ready() {
        let mut c = controller();
        let e0 = c.epoch;
        c.set_auth_ready();
        assert_eq!(c.epoch.0, e0.0 + 1);
        c.set_auth_not_ready();
        assert!(!c.ready());
        assert!(c.sessions().is_empty());
    }

    #[test]
    fn tag_prefix_is_hex_only_and_unique() {
        assert!(is_active_sessions_extra("fzas0"));
        assert!(is_active_sessions_extra("fzasa"));
        assert!(!is_active_sessions_extra("fzas"));
        assert!(!is_active_sessions_extra("fzdl0"));
        assert!(!is_active_sessions_extra("fzasx"));
    }

    #[test]
    fn device_type_label_is_narrow() {
        assert_eq!(device_type_label("sessionDeviceTypeLinux"), "Linux");
        assert_eq!(device_type_label("sessionDeviceTypeIpad"), "iPad");
        assert_eq!(device_type_label("bogus"), "Device");
    }

    // -------------------------------------------------------------- egui render

    const SCREEN: egui::Vec2 = egui::vec2(460.0, 520.0);

    fn run(ctx: &egui::Context, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    #[test]
    fn render_with_non_preset_ttl_emits_no_command_without_input() {
        let ctx = egui::Context::default();
        let mut c = controller();
        ready(&mut c);
        // An authoritative session list whose TTL (60) is not one of the presets.
        let extra = extra_of(&c.refresh());
        c.on_reply(&sessions_reply(&extra, vec![], 60));
        assert_eq!(c.inactive_ttl_days(), 60);
        let mut state = ActiveSessionsUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state, false);
        };
        run(&ctx, f);
        assert!(
            cmds.is_empty(),
            "rendering a non-preset TTL must not silently send setInactiveSessionTtl: {cmds:?}"
        );
    }
}
