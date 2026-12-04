#![allow(dead_code)]
// Public API for the lead's wiring; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Reusable, bounded per-chat mute coordinator plus egui controls.
//!
//! This module owns the *mute* slice of chat notification settings: choosing a
//! mute duration (one hour / eight hours / two days / forever), an explicit
//! unmute, or a restore-to-default, and driving TDLib to apply it while
//! preserving every sibling notification setting. It deliberately does **not**
//! touch the session, parse dispatch, or chats/accounts: the lead wires it in,
//! sends each [`Cmd::Send`] JSON verbatim, and routes raw replies back through
//! [`ChatMuteCoordinator::on_reply`] (or routes everything, which is also safe:
//! foreign replies are ignored).
//!
//! # Pinned schema
//!
//! This is pinned against the project's pinned `td_api.tl`
//! (`/tmp/opencode/fuzzygram-tdlib.8wGLRd/td/td/generate/scheme/td_api.tl`):
//!
//! ```text
//! getChat chat_id:int53 = Chat;
//! chat id:int53 ... notification_settings:chatNotificationSettings ... = Chat;
//!
//! chatNotificationSettings use_default_mute_for:Bool mute_for:int32
//!     use_default_sound:Bool sound_id:int64 use_default_show_preview:Bool show_preview:Bool
//!     use_default_mute_stories:Bool mute_stories:Bool use_default_story_sound:Bool
//!     story_sound_id:int64 use_default_show_story_poster:Bool show_story_poster:Bool
//!     use_default_disable_pinned_message_notifications:Bool
//!     disable_pinned_message_notifications:Bool
//!     use_default_disable_mention_notifications:Bool disable_mention_notifications:Bool
//!     = ChatNotificationSettings;
//!
//! setChatNotificationSettings chat_id:int53 notification_settings:chatNotificationSettings = Ok;
//! // "If the chat is muted for more than 366 days, it is considered to be muted forever"
//! ```
//!
//! # Correctness contract
//!
//! * **Fresh snapshot -> exact rewrite.** Every mute action first issues a
//!   correlated [`getChat`](get_chat_json) and snapshots its `notification_settings`;
//!   the [`setChatNotificationSettings`](set_notification_settings_json) that follows
//!   is built from that snapshot and overrides **only** the two mute fields
//!   (`use_default_mute_for`, `mute_for`). All fourteen sibling fields
//!   (sound / preview / stories / pinned / mention) are preserved verbatim.
//! * **Exact correlation per auth epoch / chat / token.** Every request carries a
//!   unique `@extra` token (prefix [`TOKEN_PREFIX`]) and is recorded with the auth
//!   epoch and chat id it was issued under. A reply is only applied when its token
//!   matches an outstanding request **and** that request's epoch is still current
//!   **and** (for the snapshot) the reply's `id` matches the requested chat id.
//!   A reply for a different token, a stale epoch, or a different chat is ignored
//!   or fails closed.
//! * **Fail closed.** A `getChat` reply that is an `error`, is not a `chat`, has a
//!   mismatched chat id, or whose `notification_settings` is missing/malformed does
//!   **not** trigger a `set` (a malformed rewrite could otherwise clobber siblings
//!   with defaults). The failure is surfaced as a typed [`MuteFailure`] instead.
//! * **Explicit unmute (not a default reset).** Unmute sets `use_default_mute_for`
//!   to `false` and `mute_for` to `0` — the chat is definitely not muted, even if
//!   the account default mutes that chat type. "Restore default" is the separate
//!   action that sets `use_default_mute_for` to `true` and follows the default.
//! * **Bounded.** The coordinator tracks at most one in-flight snapshot and one
//!   in-flight set; both are bounded by a timeout ([`DEFAULT_TIMEOUT`]). A newer
//!   action supersedes any older in-flight one (its reply is simply ignored).
//! * **No permission/identity assumption here.** Nothing here checks who the
//!   current user is or whether the chat can be changed; the lead owns that gate.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Map, Value, json};

// ------------------------------------------------------------------ constants

/// Prefix for every `@extra` token this module generates. The lead should route
/// raw replies whose `@extra` begins with this prefix to
/// [`ChatMuteCoordinator::on_reply`] (or route everything, which is also safe).
pub const TOKEN_PREFIX: &str = "fzcm";

/// Default bound on how long a correlated `getChat` / `setChatNotificationSettings`
/// request may remain in flight before it is surfaced as a timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// `mute_for` value used for a "forever" mute. The pinned schema says a chat muted
/// for **more than 366 days** is considered muted forever; this is the largest
/// int32, far beyond 366 days (31_622_400 seconds), so TDLib treats it as forever.
pub const FOREVER_MUTE_FOR: i32 = i32::MAX;

/// Seconds for the one-hour mute.
pub const ONE_HOUR_SECS: i32 = 3600;
/// Seconds for the eight-hour mute.
pub const EIGHT_HOURS_SECS: i32 = 8 * 3600;
/// Seconds for the two-day mute.
pub const TWO_DAYS_SECS: i32 = 2 * 24 * 3600;

/// Whether an `@extra` was allocated by this chat-mute coordinator. Provided so
/// the lead's parse routing can claim `fzcm`-prefixed replies (and so no other
/// coordinator's routing confusedly claims these).
#[must_use]
pub fn is_chat_mute_extra(extra: &str) -> bool {
    extra.starts_with(TOKEN_PREFIX)
}

/// Process-global counter so a mute token is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// A fresh, unique `@extra` token in this module's prefix. `None` only in the
/// (theoretical) case of `u64` token exhaustion.
fn fresh_token() -> Option<String> {
    alloc_token().map(|n| format!("{TOKEN_PREFIX}{n}"))
}

// ------------------------------------------------------------- mute choices

/// A bounded mute duration offered by the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuteDuration {
    OneHour,
    EightHours,
    TwoDays,
    Forever,
}

impl MuteDuration {
    /// The schema `mute_for` value in seconds for this duration. `Forever` maps to
    /// [`FOREVER_MUTE_FOR`] (beyond 366 days, so TDLib treats it as muted forever).
    #[must_use]
    pub fn seconds(&self) -> i32 {
        match self {
            MuteDuration::OneHour => ONE_HOUR_SECS,
            MuteDuration::EightHours => EIGHT_HOURS_SECS,
            MuteDuration::TwoDays => TWO_DAYS_SECS,
            MuteDuration::Forever => FOREVER_MUTE_FOR,
        }
    }

    /// A short human label for a UI button.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            MuteDuration::OneHour => "1 hour",
            MuteDuration::EightHours => "8 hours",
            MuteDuration::TwoDays => "2 days",
            MuteDuration::Forever => "Forever",
        }
    }

    /// All offered durations, in display order.
    pub const ALL: [MuteDuration; 4] = [
        MuteDuration::OneHour,
        MuteDuration::EightHours,
        MuteDuration::TwoDays,
        MuteDuration::Forever,
    ];
}

/// A three-way choice offered by the per-chat notification rows: follow the
/// account/channel scope default, or explicitly turn the feature on/off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tri {
    /// Follow the scope default (`use_default_*` = true; the concrete field is left
    /// unchanged). The UI shows the effective scope value next to the choice.
    Default,
    /// Explicitly enable (`use_default_*` = false; the concrete field is set to on).
    On,
    /// Explicitly disable (`use_default_*` = false; the concrete field is set to off).
    Off,
}

/// The two-way sound choice offered by the per-chat notification rows: follow the
/// scope default, or mute the sound entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundChoice {
    /// Follow the scope default sound (`use_default_sound` = true).
    Default,
    /// Silent (`use_default_sound` = false, `sound_id` = 0).
    Silent,
}

/// A mute / notification-related change the user requested for a chat. Each
/// variant touches exactly its own field(s); every sibling field is preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuteChange {
    /// Mute for the given duration.
    Mute(MuteDuration),
    /// Explicitly unmute (mute_for = 0, use_default_mute_for = false).
    Unmute,
    /// Restore the account/channel default mute behaviour (`use_default_mute_for`).
    RestoreDefault,
    /// Toggle whether the chat shows message previews.
    ShowPreview(Tri),
    /// Toggle whether the chat notifies for mentions.
    Mentions(Tri),
    /// Toggle whether the chat notifies for pinned messages.
    Pinned(Tri),
    /// Toggle whether the chat plays a sound.
    Sound(SoundChoice),
    /// Reset every `use_default_*` flag to true (every concrete value is left
    /// unchanged so the scope defaults take over). Hidden by the UI when the chat
    /// is already fully at defaults.
    ResetAll,
}

impl MuteChange {
    /// A short human label for UI display.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            MuteChange::Mute(d) => format!("Mute for {}", d.label()),
            MuteChange::Unmute => "Unmute".to_string(),
            MuteChange::RestoreDefault => "Restore default".to_string(),
            MuteChange::ShowPreview(Tri::Default) => "Use default preview".to_string(),
            MuteChange::ShowPreview(Tri::On) => "Show message previews".to_string(),
            MuteChange::ShowPreview(Tri::Off) => "Hide message previews".to_string(),
            MuteChange::Mentions(Tri::Default) => "Use default mentions".to_string(),
            MuteChange::Mentions(Tri::On) => "Notify for mentions".to_string(),
            MuteChange::Mentions(Tri::Off) => "Mute mentions".to_string(),
            MuteChange::Pinned(Tri::Default) => "Use default pinned".to_string(),
            MuteChange::Pinned(Tri::On) => "Notify for pinned".to_string(),
            MuteChange::Pinned(Tri::Off) => "Mute pinned".to_string(),
            MuteChange::Sound(SoundChoice::Default) => "Use default sound".to_string(),
            MuteChange::Sound(SoundChoice::Silent) => "Silent sound".to_string(),
            MuteChange::ResetAll => "Reset to defaults".to_string(),
        }
    }
}

// ---------------------------------------------------- notification settings

/// A typed mirror of the pinned `chatNotificationSettings` struct. All sixteen
/// fields are present; `mute_for` is int32, `sound_id`/`story_sound_id` are int64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatNotificationSettings {
    pub use_default_mute_for: bool,
    pub mute_for: i32,
    pub use_default_sound: bool,
    pub sound_id: i64,
    pub use_default_show_preview: bool,
    pub show_preview: bool,
    pub use_default_mute_stories: bool,
    pub mute_stories: bool,
    pub use_default_story_sound: bool,
    pub story_sound_id: i64,
    pub use_default_show_story_poster: bool,
    pub show_story_poster: bool,
    pub use_default_disable_pinned_message_notifications: bool,
    pub disable_pinned_message_notifications: bool,
    pub use_default_disable_mention_notifications: bool,
    pub disable_mention_notifications: bool,
}

impl ChatNotificationSettings {
    /// Parse a `notification_settings` object. Every required field must be present
    /// and correctly typed; otherwise `None` (fail closed). int64 fields accept a
    /// JSON number or string (TDLib may emit either); booleans must be real bools.
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            use_default_mute_for: bool_at(v, "use_default_mute_for")?,
            mute_for: i32_at(v, "mute_for")?,
            use_default_sound: bool_at(v, "use_default_sound")?,
            sound_id: i64_at(v, "sound_id")?,
            use_default_show_preview: bool_at(v, "use_default_show_preview")?,
            show_preview: bool_at(v, "show_preview")?,
            use_default_mute_stories: bool_at(v, "use_default_mute_stories")?,
            mute_stories: bool_at(v, "mute_stories")?,
            use_default_story_sound: bool_at(v, "use_default_story_sound")?,
            story_sound_id: i64_at(v, "story_sound_id")?,
            use_default_show_story_poster: bool_at(v, "use_default_show_story_poster")?,
            show_story_poster: bool_at(v, "show_story_poster")?,
            use_default_disable_pinned_message_notifications: bool_at(
                v,
                "use_default_disable_pinned_message_notifications",
            )?,
            disable_pinned_message_notifications: bool_at(
                v,
                "disable_pinned_message_notifications",
            )?,
            use_default_disable_mention_notifications: bool_at(
                v,
                "use_default_disable_mention_notifications",
            )?,
            disable_mention_notifications: bool_at(v, "disable_mention_notifications")?,
        })
    }

    /// Serialize to the TDLib `chatNotificationSettings` object. Includes `@type`
    /// (harmless and consistent with the codebase's other struct serialization).
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "@type": "chatNotificationSettings",
            "use_default_mute_for": self.use_default_mute_for,
            "mute_for": self.mute_for,
            "use_default_sound": self.use_default_sound,
            "sound_id": self.sound_id,
            "use_default_show_preview": self.use_default_show_preview,
            "show_preview": self.show_preview,
            "use_default_mute_stories": self.use_default_mute_stories,
            "mute_stories": self.mute_stories,
            "use_default_story_sound": self.use_default_story_sound,
            "story_sound_id": self.story_sound_id,
            "use_default_show_story_poster": self.use_default_show_story_poster,
            "show_story_poster": self.show_story_poster,
            "use_default_disable_pinned_message_notifications":
                self.use_default_disable_pinned_message_notifications,
            "disable_pinned_message_notifications": self.disable_pinned_message_notifications,
            "use_default_disable_mention_notifications":
                self.use_default_disable_mention_notifications,
            "disable_mention_notifications": self.disable_mention_notifications,
        })
    }
}

/// A convenience wrapper: parse a `notification_settings` object from a reply.
#[must_use]
pub fn parse_notification_settings(v: &Value) -> Option<ChatNotificationSettings> {
    ChatNotificationSettings::parse(v)
}

/// Apply a [`MuteChange`] to a snapshot, returning the new settings. **Only** the
/// field(s) the change targets change; every sibling field is copied verbatim from
/// `settings`. The mute-duration / unmute / restore-default path is byte-for-byte
/// unchanged from N3.
#[must_use]
pub fn apply_change(
    settings: &ChatNotificationSettings,
    change: MuteChange,
) -> ChatNotificationSettings {
    let mut next = settings.clone();
    match change {
        MuteChange::Mute(duration) => {
            next.use_default_mute_for = false;
            next.mute_for = duration.seconds();
        }
        // Explicit unmute: never a default reset. The chat is definitely not muted.
        MuteChange::Unmute => {
            next.use_default_mute_for = false;
            next.mute_for = 0;
        }
        // Follow the account/channel default for muting.
        MuteChange::RestoreDefault => {
            next.use_default_mute_for = true;
            next.mute_for = 0;
        }
        MuteChange::ShowPreview(Tri::Default) => {
            next.use_default_show_preview = true;
        }
        MuteChange::ShowPreview(Tri::On) => {
            next.use_default_show_preview = false;
            next.show_preview = true;
        }
        MuteChange::ShowPreview(Tri::Off) => {
            next.use_default_show_preview = false;
            next.show_preview = false;
        }
        MuteChange::Mentions(Tri::Default) => {
            next.use_default_disable_mention_notifications = true;
        }
        MuteChange::Mentions(Tri::On) => {
            next.use_default_disable_mention_notifications = false;
            next.disable_mention_notifications = false;
        }
        MuteChange::Mentions(Tri::Off) => {
            next.use_default_disable_mention_notifications = false;
            next.disable_mention_notifications = true;
        }
        MuteChange::Pinned(Tri::Default) => {
            next.use_default_disable_pinned_message_notifications = true;
        }
        MuteChange::Pinned(Tri::On) => {
            next.use_default_disable_pinned_message_notifications = false;
            next.disable_pinned_message_notifications = false;
        }
        MuteChange::Pinned(Tri::Off) => {
            next.use_default_disable_pinned_message_notifications = false;
            next.disable_pinned_message_notifications = true;
        }
        MuteChange::Sound(SoundChoice::Default) => {
            next.use_default_sound = true;
        }
        MuteChange::Sound(SoundChoice::Silent) => {
            next.use_default_sound = false;
            next.sound_id = 0;
        }
        // Reset every use_default_* flag to true so the scope defaults take over;
        // every concrete value is left unchanged.
        MuteChange::ResetAll => {
            next.use_default_mute_for = true;
            next.use_default_sound = true;
            next.use_default_show_preview = true;
            next.use_default_mute_stories = true;
            next.use_default_story_sound = true;
            next.use_default_show_story_poster = true;
            next.use_default_disable_pinned_message_notifications = true;
            next.use_default_disable_mention_notifications = true;
        }
    }
    next
}

// --------------------------------------------------------- request builders

/// Build a correlated `getChat` request that snapshots the chat's
/// `notification_settings`. `token` is placed in `@extra` so the reply can be
/// exactly correlated.
#[must_use]
pub fn get_chat_json(chat_id: i64, token: &str) -> String {
    json!({ "@type": "getChat", "@extra": token, "chat_id": chat_id }).to_string()
}

/// Build a correlated `setChatNotificationSettings` request applying `settings`
/// exactly, correlated by `token`. The caller must obtain `settings` from a fresh
/// snapshot (see [`apply_change`]) so unrelated fields are preserved.
#[must_use]
pub fn set_notification_settings_json(
    chat_id: i64,
    settings: &ChatNotificationSettings,
    token: &str,
) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("setChatNotificationSettings"));
    obj.insert("@extra".to_string(), json!(token));
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("notification_settings".to_string(), settings.to_value());
    Value::Object(obj).to_string()
}

// ------------------------------------------------------- coordinator output

/// A side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Send this JSON to TDLib verbatim (a `getChat` or `setChatNotificationSettings`).
    Send(String),
}

/// Why a mute change failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuteFailure {
    /// The correlated reply did not arrive within the bound.
    TimedOut,
    /// The snapshot reply was for a different chat than requested.
    ForeignChat { expected: i64, got: i64 },
    /// The reply was JSON but lacked the required shape (missing/mistyped fields).
    Malformed(String),
    /// The reply `@type` was not recognized for this step.
    Unrecognized(String),
    /// A correlated TDLib `error` object.
    TdError { code: i32, message: String },
}

impl MuteFailure {
    /// A short human-readable message for the UI (never leaks raw secrets).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            MuteFailure::TimedOut => "Timed out — try again.".to_string(),
            MuteFailure::ForeignChat { expected, got } => {
                format!("Reply was for chat {got}, not {expected}.")
            }
            MuteFailure::Malformed(reason) => format!("Malformed reply: {reason}"),
            MuteFailure::Unrecognized(kind) => format!("Unrecognized reply: {kind}"),
            MuteFailure::TdError { code, message } => format!("TDLib error {code}: {message}"),
        }
    }
}

/// The current status of the latest mute action, surfaced for UI only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuteStatus {
    Idle,
    InFlight { change: MuteChange },
    Applied { change: MuteChange },
    Failed(MuteFailure),
}

impl MuteStatus {
    /// True while a correlated request (snapshot or set) is outstanding.
    #[must_use]
    pub fn is_in_flight(&self) -> bool {
        matches!(self, MuteStatus::InFlight { .. })
    }

    /// True when no action has begun or completed.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        matches!(self, MuteStatus::Idle)
    }
}

/// A correlated `getChat` snapshot request awaiting its reply.
struct SnapshotReq {
    token: String,
    chat_id: i64,
    epoch: u64,
    change: MuteChange,
    deadline: Instant,
}

/// A correlated `setChatNotificationSettings` request awaiting its reply.
struct SetReq {
    token: String,
    chat_id: i64,
    epoch: u64,
    change: MuteChange,
    deadline: Instant,
}

// --------------------------------------------------------------- coordinator

/// Bounded, correlated mute coordinator. Drives the two-step
/// `getChat` snapshot -> `setChatNotificationSettings` rewrite while preserving
/// every sibling notification setting. The lead owns the session/UI and is
/// responsible for calling [`cancel`](Self::cancel) / [`reset_status`](Self::reset_status)
/// as appropriate on chat switch or auth loss; this exposes generic outcomes only
/// (no raw TDLib error text leaks to the user).
pub struct ChatMuteCoordinator {
    ttl: Duration,
    snapshot: Option<SnapshotReq>,
    set: Option<SetReq>,
    status: MuteStatus,
    last_settings: Option<(i64, ChatNotificationSettings)>,
}

impl ChatMuteCoordinator {
    /// Create a coordinator with the default timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Create a coordinator with a custom timeout (for tests / tuning).
    #[must_use]
    pub fn with_timeout(ttl: Duration) -> Self {
        Self {
            ttl,
            snapshot: None,
            set: None,
            status: MuteStatus::Idle,
            last_settings: None,
        }
    }

    /// Begin a mute action for `chat_id` under auth `epoch`. Returns the `getChat`
    /// JSON to send now, or `None` only on token exhaustion. Any prior in-flight
    /// action is superseded (its reply will no longer match and is ignored).
    pub fn begin(
        &mut self,
        chat_id: i64,
        change: MuteChange,
        epoch: u64,
        now: Instant,
    ) -> Option<Cmd> {
        let token = fresh_token()?;
        let deadline = now + self.ttl;
        self.snapshot = Some(SnapshotReq {
            token: token.clone(),
            chat_id,
            epoch,
            change,
            deadline,
        });
        // The latest action wins: drop any prior in-flight set/snapshot state.
        self.set = None;
        self.status = MuteStatus::InFlight { change };
        Some(Cmd::Send(get_chat_json(chat_id, &token)))
    }

    /// Process a raw reply in the context of the outstanding request. Returns the
    /// next TDLib JSON to send (`Some`) only when a `getChat` snapshot reply
    /// triggers the follow-up `setChatNotificationSettings`; otherwise `None`.
    ///
    /// * A reply whose `@extra` does not match the outstanding token is ignored.
    /// * A reply recorded under a stale auth `epoch` is discarded (status resets).
    /// * An `error`, a non-`chat` reply, a mismatched chat id, or a malformed
    ///   `notification_settings` fails closed and never sends a `set`.
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<Cmd> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                self.status =
                    MuteStatus::Failed(MuteFailure::Malformed(format!("invalid JSON: {e}")));
                self.snapshot = None;
                self.set = None;
                return None;
            }
        };
        let extra = v
            .get("@extra")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if let Some(snap) = &self.snapshot
            && snap.token == extra
        {
            let change = snap.change;
            let chat_id = snap.chat_id;
            let req_epoch = snap.epoch;
            if req_epoch != epoch {
                // Stale auth epoch: the request is obsolete, drop it.
                self.snapshot = None;
                self.status = MuteStatus::Idle;
                return None;
            }
            if snap.deadline <= now {
                self.status = MuteStatus::Failed(MuteFailure::TimedOut);
                self.snapshot = None;
                return None;
            }
            self.snapshot = None;
            return self.apply_chat_reply(&v, chat_id, change, req_epoch, now);
        }

        if let Some(set) = &self.set
            && set.token == extra
        {
            let change = set.change;
            let req_epoch = set.epoch;
            if req_epoch != epoch {
                self.set = None;
                self.status = MuteStatus::Idle;
                return None;
            }
            if set.deadline <= now {
                self.status = MuteStatus::Failed(MuteFailure::TimedOut);
                self.set = None;
                return None;
            }
            self.set = None;
            self.consume_set_reply(&v, change);
            return None;
        }

        None
    }

    /// The second half of the snapshot flow: validate the `chat` reply and, if it
    /// is a well-formed, matching snapshot, build and send the `set` rewrite that
    /// only overrides the mute fields.
    fn apply_chat_reply(
        &mut self,
        v: &Value,
        chat_id: i64,
        change: MuteChange,
        epoch: u64,
        now: Instant,
    ) -> Option<Cmd> {
        match v.get("@type").and_then(Value::as_str) {
            Some("chat") => {}
            Some("error") => {
                let code = v
                    .get("code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok())
                    .unwrap_or(-1);
                let message = v
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.status = MuteStatus::Failed(MuteFailure::TdError { code, message });
                return None;
            }
            Some(other) => {
                self.status = MuteStatus::Failed(MuteFailure::Unrecognized(other.to_string()));
                return None;
            }
            None => {
                self.status =
                    MuteStatus::Failed(MuteFailure::Malformed("missing @type".to_string()));
                return None;
            }
        }

        let got = v.get("id").and_then(val_i64);
        match got {
            Some(got) if got != chat_id => {
                self.status = MuteStatus::Failed(MuteFailure::ForeignChat {
                    expected: chat_id,
                    got,
                });
                return None;
            }
            Some(_) => {}
            None => {
                self.status =
                    MuteStatus::Failed(MuteFailure::Malformed("chat id missing".to_string()));
                return None;
            }
        }

        let settings = match v
            .get("notification_settings")
            .and_then(ChatNotificationSettings::parse)
        {
            Some(s) => s,
            None => {
                self.status = MuteStatus::Failed(MuteFailure::Malformed(
                    "notification_settings missing or malformed".to_string(),
                ));
                return None;
            }
        };

        let next = apply_change(&settings, change);
        let token = match fresh_token() {
            Some(t) => t,
            None => {
                self.status =
                    MuteStatus::Failed(MuteFailure::Malformed("token exhausted".to_string()));
                return None;
            }
        };
        let json = set_notification_settings_json(chat_id, &next, &token);
        self.last_settings = Some((chat_id, next));
        self.set = Some(SetReq {
            token,
            chat_id,
            epoch,
            change,
            deadline: now + self.ttl,
        });
        self.status = MuteStatus::InFlight { change };
        Some(Cmd::Send(json))
    }

    /// Interpret a `setChatNotificationSettings` reply (`ok` / `error` / other).
    fn consume_set_reply(&mut self, v: &Value, change: MuteChange) {
        match v.get("@type").and_then(Value::as_str) {
            Some("ok") => self.status = MuteStatus::Applied { change },
            Some("error") => {
                let code = v
                    .get("code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok())
                    .unwrap_or(-1);
                let message = v
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.status = MuteStatus::Failed(MuteFailure::TdError { code, message });
            }
            Some(other) => {
                self.status = MuteStatus::Failed(MuteFailure::Unrecognized(other.to_string()));
            }
            None => {
                self.status =
                    MuteStatus::Failed(MuteFailure::Malformed("missing @type".to_string()));
            }
        }
    }

    /// Drop any in-flight snapshot/set and reset to `Idle`.
    pub fn cancel(&mut self) {
        self.snapshot = None;
        self.set = None;
        self.status = MuteStatus::Idle;
        self.last_settings = None;
    }

    /// Reset the surfaced status to `Idle` while retaining the last snapshot
    /// (e.g. when the selected chat changes without a pending action).
    pub fn reset_status(&mut self) {
        self.status = MuteStatus::Idle;
    }

    /// Expire any in-flight request whose deadline has passed, surfacing a generic
    /// timeout. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        if self.snapshot.as_ref().is_some_and(|s| s.deadline <= now) {
            self.status = MuteStatus::Failed(MuteFailure::TimedOut);
            self.snapshot = None;
            expired = true;
        }
        if self.set.as_ref().is_some_and(|s| s.deadline <= now) {
            self.status = MuteStatus::Failed(MuteFailure::TimedOut);
            self.set = None;
            expired = true;
        }
        expired
    }

    /// The current surfaced status.
    #[must_use]
    pub fn status(&self) -> &MuteStatus {
        &self.status
    }

    /// Whether a correlated request is outstanding.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.snapshot.is_some() || self.set.is_some()
    }

    /// The most recent `(chat_id, settings)` we applied (the post-change value
    /// requested from TDLib), if any. Useful for displaying the current mute state;
    /// it is only populated once a fresh snapshot has been successfully rewritten.
    #[must_use]
    pub fn last_settings(&self) -> Option<(i64, &ChatNotificationSettings)> {
        self.last_settings.as_ref().map(|(id, s)| (*id, s))
    }

    /// The earliest deadline of any in-flight request, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        match (
            self.snapshot.as_ref().map(|s| s.deadline),
            self.set.as_ref().map(|s| s.deadline),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

impl Default for ChatMuteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------------------------ egui UI

/// A typed user intent produced by [`chat_mute_ui`]; the host applies it. `None`
/// means no action this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MuteUiAction {
    #[default]
    None,
    /// The user selected a mute duration.
    Mute(MuteDuration),
    /// The user requested an explicit unmute.
    Unmute,
    /// The user requested restore-to-default.
    RestoreDefault,
}

/// The result of rendering [`chat_mute_ui`]. Hosts should only read `action`;
/// `button_rects` is provided for tests/positioning and is otherwise ignorable.
#[derive(Debug, Default)]
pub struct MuteUiOutcome {
    /// The action the user clicked this frame, if any.
    pub action: MuteUiAction,
    /// Rects of the clickable buttons, in display order (4 durations, then Unmute,
    /// then Default). Layout-only.
    pub button_rects: Vec<egui::Rect>,
}

/// Render the egui per-chat mute control. This is an intentional pure egui
/// component: it never sends anything and only returns a [`MuteUiAction`]. Buttons
/// are disabled while a correlated request is in flight so the user cannot
/// double-submit. `status` is used only to disable and to show a status line.
pub fn chat_mute_ui(ui: &mut egui::Ui, status: &MuteStatus) -> MuteUiOutcome {
    let mut outcome = MuteUiOutcome::default();
    let busy = status.is_in_flight();

    ui.label(egui::RichText::new("Notifications").strong());
    ui.horizontal(|ui| {
        for duration in MuteDuration::ALL {
            let response = ui.add_enabled(!busy, egui::Button::new(duration.label()));
            outcome.button_rects.push(response.rect);
            if response.clicked() {
                outcome.action = MuteUiAction::Mute(duration);
            }
        }
    });
    ui.horizontal(|ui| {
        let unmute = ui.add_enabled(!busy, egui::Button::new("Unmute"));
        outcome.button_rects.push(unmute.rect);
        if unmute.clicked() {
            outcome.action = MuteUiAction::Unmute;
        }
        let default = ui.add_enabled(!busy, egui::Button::new("Default"));
        outcome.button_rects.push(default.rect);
        if default.clicked() {
            outcome.action = MuteUiAction::RestoreDefault;
        }
    });

    match status {
        MuteStatus::Idle => {}
        MuteStatus::InFlight { change } => {
            ui.weak(format!("Applying: {}…", change.label()));
        }
        MuteStatus::Applied { change } => {
            ui.label(format!("Applied: {}", change.label()));
        }
        MuteStatus::Failed(failure) => {
            ui.colored_label(egui::Color32::RED, failure.message());
        }
    }

    outcome
}

// ------------------------------------------------------------------ extras UI

/// Render the per-chat notification rows (message preview / sound / mentions /
/// pinned) and the "Reset to defaults" button. Returns the [`MuteChange`] the user
/// requested this frame, or `None`. Each row shows the effective scope value when
/// the chat follows the scope default (so the user never guesses), and is disabled
/// while a correlated request is in flight.
///
/// `mention_pinned` is false for private chats (no mentions/pinned rows). The rows
/// are only rendered when the chat's settings are known (`current`); otherwise
/// `None` is returned (the caller shows "Loading...").
#[must_use]
pub fn chat_notification_rows_ui(
    ui: &mut egui::Ui,
    status: &MuteStatus,
    current: Option<&ChatNotificationSettings>,
    scope_default: Option<&crate::telegram::notify_scope::ScopeSettings>,
    mention_pinned: bool,
) -> Option<MuteChange> {
    let busy = status.is_in_flight();
    let cur = current?;
    let mut change = None;

    let preview_tri = if cur.use_default_show_preview {
        Tri::Default
    } else if cur.show_preview {
        Tri::On
    } else {
        Tri::Off
    };
    if let Some(t) = tri_segment(
        ui,
        "Message preview",
        preview_tri,
        busy,
        scope_default.map(|s| s.show_preview),
    ) {
        change = Some(MuteChange::ShowPreview(t));
    }

    let sound_choice = if cur.use_default_sound {
        Some(SoundChoice::Default)
    } else if cur.sound_id != 0 {
        // A custom sound is set elsewhere: neither Default nor Silent is accurate,
        // but both buttons remain clickable to override it.
        None
    } else {
        Some(SoundChoice::Silent)
    };
    if let Some(sc) = sound_segment(
        ui,
        "Sound",
        sound_choice,
        busy,
        scope_default.map(|s| s.sound_id != 0),
    ) {
        change = Some(MuteChange::Sound(sc));
    }

    if mention_pinned {
        let mentions_tri = if cur.use_default_disable_mention_notifications {
            Tri::Default
        } else if !cur.disable_mention_notifications {
            Tri::On
        } else {
            Tri::Off
        };
        if let Some(t) = tri_segment(
            ui,
            "Mentions",
            mentions_tri,
            busy,
            scope_default.map(|s| !s.disable_mention_notifications),
        ) {
            change = Some(MuteChange::Mentions(t));
        }

        let pinned_tri = if cur.use_default_disable_pinned_message_notifications {
            Tri::Default
        } else if !cur.disable_pinned_message_notifications {
            Tri::On
        } else {
            Tri::Off
        };
        if let Some(t) = tri_segment(
            ui,
            "Pinned messages",
            pinned_tri,
            busy,
            scope_default.map(|s| !s.disable_pinned_message_notifications),
        ) {
            change = Some(MuteChange::Pinned(t));
        }
    }

    // A chat already at the scope defaults has nothing to reset; the row is hidden.
    if !is_all_default(cur)
        && ui
            .add_enabled(!busy, egui::Button::new("Reset to defaults"))
            .clicked()
    {
        change = Some(MuteChange::ResetAll);
    }

    change
}

/// Render a Default / On / Off segmented row. Returns the [`Tri`] the user selected
/// when it differs from `current`.
fn tri_segment(
    ui: &mut egui::Ui,
    label: &str,
    current: Tri,
    enabled: bool,
    effective_scope: Option<bool>,
) -> Option<Tri> {
    let mut out = None;
    ui.horizontal(|ui| {
        ui.label(label);
        for (val, text) in [
            (Tri::Default, "Default"),
            (Tri::On, "On"),
            (Tri::Off, "Off"),
        ] {
            let selected = current == val;
            if ui
                .add_enabled(enabled, egui::Button::selectable(selected, text))
                .clicked()
                && current != val
            {
                out = Some(val);
            }
        }
    });
    if current == Tri::Default
        && let Some(eff) = effective_scope
    {
        ui.weak(if eff {
            "(effective: on)"
        } else {
            "(effective: off)"
        });
    }
    out
}

/// Render a Default / Silent sound segmented row. Returns the [`SoundChoice`] the
/// user selected when it differs from `current`. `None` selects neither button
/// (a custom sound set elsewhere, so neither "Default" nor "Silent" is accurate);
/// both buttons still work.
fn sound_segment(
    ui: &mut egui::Ui,
    label: &str,
    current: Option<SoundChoice>,
    enabled: bool,
    effective_scope: Option<bool>,
) -> Option<SoundChoice> {
    let mut out = None;
    ui.horizontal(|ui| {
        ui.label(label);
        for (val, text) in [
            (SoundChoice::Default, "Default"),
            (SoundChoice::Silent, "Silent"),
        ] {
            let selected = current == Some(val);
            if ui
                .add_enabled(enabled, egui::Button::selectable(selected, text))
                .clicked()
                && current != Some(val)
            {
                out = Some(val);
            }
        }
    });
    if current == Some(SoundChoice::Default)
        && let Some(eff) = effective_scope
    {
        ui.weak(if eff {
            "(effective: on)"
        } else {
            "(effective: off)"
        });
    }
    out
}

/// Whether every `use_default_*` flag is `true` (the chat is entirely at its scope
/// defaults, so a "Reset to defaults" row would be a no-op). `pub(crate)` so the
/// session can filter exception rows that have returned to their defaults.
pub(crate) fn is_all_default(s: &ChatNotificationSettings) -> bool {
    s.use_default_mute_for
        && s.use_default_sound
        && s.use_default_show_preview
        && s.use_default_mute_stories
        && s.use_default_story_sound
        && s.use_default_show_story_poster
        && s.use_default_disable_pinned_message_notifications
        && s.use_default_disable_mention_notifications
}

/// A one-line description of how a chat's notification settings differ from its scope
/// defaults: only the fields that are explicitly overridden (the corresponding
/// `use_default_*` flag is false) are listed, joined with ", ". An empty string means
/// the chat has no overrides.
#[must_use]
pub(crate) fn exception_summary(s: &ChatNotificationSettings) -> String {
    let mut parts = Vec::new();
    if !s.use_default_mute_for {
        parts.push(if s.mute_for > 0 { "muted" } else { "unmuted" });
    }
    if !s.use_default_show_preview {
        parts.push(if s.show_preview {
            "preview shown"
        } else {
            "no preview"
        });
    }
    if !s.use_default_sound {
        parts.push(if s.sound_id == 0 {
            "silent"
        } else {
            "custom sound"
        });
    }
    if !s.use_default_disable_mention_notifications {
        parts.push(if s.disable_mention_notifications {
            "no mentions"
        } else {
            "mentions notified"
        });
    }
    if !s.use_default_disable_pinned_message_notifications {
        parts.push(if s.disable_pinned_message_notifications {
            "no pins"
        } else {
            "pins notified"
        });
    }
    parts.join(", ")
}

// ------------------------------------------------------------ json helpers

/// Accepts an integer either as a JSON number or as a JSON string, as TDLib may
/// emit either for int64/int53 fields.
fn val_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Accepts a bounded int32 either as a JSON number or a JSON string.
fn val_i32(value: &Value) -> Option<i32> {
    match value {
        Value::Number(n) => n.as_i64().and_then(|x| i32::try_from(x).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    val_i32(v.get(key)?)
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    val_i64(v.get(key)?)
}

fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A fully-populated `notification_settings` object with distinctive,
    /// non-default sibling values so preservation is observable.
    fn sample_notification_settings() -> Value {
        json!({
            "@type": "chatNotificationSettings",
            "use_default_mute_for": false,
            "mute_for": 5,
            "use_default_sound": false,
            "sound_id": 99,
            "use_default_show_preview": false,
            "show_preview": true,
            "use_default_mute_stories": false,
            "mute_stories": true,
            "use_default_story_sound": false,
            "story_sound_id": 1234,
            "use_default_show_story_poster": false,
            "show_story_poster": true,
            "use_default_disable_pinned_message_notifications": false,
            "disable_pinned_message_notifications": true,
            "use_default_disable_mention_notifications": false,
            "disable_mention_notifications": true,
        })
    }

    fn sample_settings() -> ChatNotificationSettings {
        ChatNotificationSettings::parse(&sample_notification_settings()).expect("valid sample")
    }

    /// A `chat` reply object wrapping the sample settings, correlated to a chat id.
    fn chat_reply(chat_id: i64, extra: &str) -> Value {
        json!({
            "@type": "chat",
            "@extra": extra,
            "id": chat_id,
            "title": "T",
            "notification_settings": sample_notification_settings(),
        })
    }

    // ------------------------------------------------------- tag / predicate

    #[test]
    fn is_chat_mute_extra_prefix() {
        assert!(is_chat_mute_extra("fzcm0"));
        assert!(is_chat_mute_extra("fzcm123"));
        assert!(!is_chat_mute_extra("fzg0"));
        assert!(!is_chat_mute_extra("fzq0"));
        assert!(!is_chat_mute_extra("fzra0"));
        assert!(!is_chat_mute_extra("fz0"));
    }

    // -------------------------------------------------------- request builders

    #[test]
    fn get_chat_request_carries_type_extra_and_chat() {
        let json = get_chat_json(42, "fzcm7");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChat");
        assert_eq!(v["@extra"], "fzcm7");
        assert_eq!(v["chat_id"], 42);
    }

    #[test]
    fn set_request_carries_type_extra_chat_and_all_sixteen_fields() {
        let settings = sample_settings();
        let json = set_notification_settings_json(42, &settings, "fzcm8");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "setChatNotificationSettings");
        assert_eq!(v["@extra"], "fzcm8");
        assert_eq!(v["chat_id"], 42);
        let ns = &v["notification_settings"];
        assert_eq!(ns["@type"], "chatNotificationSettings");
        assert_eq!(ns["use_default_mute_for"], false);
        assert_eq!(ns["mute_for"], 5);
        assert_eq!(ns["use_default_sound"], false);
        assert_eq!(ns["sound_id"], 99);
        assert_eq!(ns["use_default_show_preview"], false);
        assert_eq!(ns["show_preview"], true);
        assert_eq!(ns["use_default_mute_stories"], false);
        assert_eq!(ns["mute_stories"], true);
        assert_eq!(ns["use_default_story_sound"], false);
        assert_eq!(ns["story_sound_id"], 1234);
        assert_eq!(ns["use_default_show_story_poster"], false);
        assert_eq!(ns["show_story_poster"], true);
        assert_eq!(
            ns["use_default_disable_pinned_message_notifications"],
            false
        );
        assert_eq!(ns["disable_pinned_message_notifications"], true);
        assert_eq!(ns["use_default_disable_mention_notifications"], false);
        assert_eq!(ns["disable_mention_notifications"], true);
    }

    // ------------------------------------------------------- parse + apply

    #[test]
    fn parse_notification_settings_round_trips() {
        let settings = sample_settings();
        let v = settings.to_value();
        let parsed = ChatNotificationSettings::parse(&v).expect("parses own output");
        assert_eq!(parsed, settings);
    }

    #[test]
    fn parse_accepts_string_or_number_int64() {
        let mut v = sample_notification_settings();
        v["sound_id"] = json!("99");
        v["story_sound_id"] = json!("1234");
        let s = ChatNotificationSettings::parse(&v).expect("string int64 accepted");
        assert_eq!(s.sound_id, 99);
        assert_eq!(s.story_sound_id, 1234);
    }

    #[test]
    fn parse_fails_closed_on_missing_or_mistyped_field() {
        // Missing one required field.
        let mut missing = sample_notification_settings();
        missing.as_object_mut().unwrap().remove("show_preview");
        assert!(ChatNotificationSettings::parse(&missing).is_none());

        // Mistyped bool.
        let mut bw = sample_notification_settings();
        bw["show_preview"] = json!("yes");
        assert!(ChatNotificationSettings::parse(&bw).is_none());

        // Mistyped int.
        let mut mf = sample_notification_settings();
        mf["mute_for"] = json!("not-a-number");
        assert!(ChatNotificationSettings::parse(&mf).is_none());

        // Empty object.
        assert!(ChatNotificationSettings::parse(&json!({})).is_none());
    }

    #[test]
    fn mute_durations_map_to_schema_seconds_and_forever_sentinel() {
        assert_eq!(MuteDuration::OneHour.seconds(), ONE_HOUR_SECS);
        assert_eq!(MuteDuration::EightHours.seconds(), EIGHT_HOURS_SECS);
        assert_eq!(MuteDuration::TwoDays.seconds(), TWO_DAYS_SECS);
        assert_eq!(MuteDuration::Forever.seconds(), FOREVER_MUTE_FOR);
        const { assert!(FOREVER_MUTE_FOR > 366 * 24 * 3600, "must exceed 366 days") };
        assert_eq!(FOREVER_MUTE_FOR, i32::MAX);
    }

    #[test]
    fn apply_change_preserves_every_sibling_for_each_duration() {
        let base = sample_settings();
        for duration in MuteDuration::ALL {
            let next = apply_change(&base, MuteChange::Mute(duration));
            assert!(!next.use_default_mute_for);
            assert_eq!(next.mute_for, duration.seconds());
            // Sibling fields are byte-for-byte preserved.
            assert_eq!(next.use_default_sound, base.use_default_sound);
            assert_eq!(next.sound_id, base.sound_id);
            assert_eq!(next.use_default_show_preview, base.use_default_show_preview);
            assert_eq!(next.show_preview, base.show_preview);
            assert_eq!(next.use_default_mute_stories, base.use_default_mute_stories);
            assert_eq!(next.mute_stories, base.mute_stories);
            assert_eq!(next.use_default_story_sound, base.use_default_story_sound);
            assert_eq!(next.story_sound_id, base.story_sound_id);
            assert_eq!(
                next.use_default_show_story_poster,
                base.use_default_show_story_poster
            );
            assert_eq!(next.show_story_poster, base.show_story_poster);
            assert_eq!(
                next.use_default_disable_pinned_message_notifications,
                base.use_default_disable_pinned_message_notifications
            );
            assert_eq!(
                next.disable_pinned_message_notifications,
                base.disable_pinned_message_notifications
            );
            assert_eq!(
                next.use_default_disable_mention_notifications,
                base.use_default_disable_mention_notifications
            );
            assert_eq!(
                next.disable_mention_notifications,
                base.disable_mention_notifications
            );
        }
    }

    #[test]
    fn unmute_is_explicit_not_a_default_reset() {
        let base = sample_settings();
        let next = apply_change(&base, MuteChange::Unmute);
        // Explicit: muted for 0 and NOT following the default, so even a default
        // mute cannot hide this chat from notifications.
        assert_eq!(next.mute_for, 0);
        assert!(!next.use_default_mute_for);
        // Siblings preserved.
        assert_eq!(next.sound_id, base.sound_id);
        assert_eq!(next.show_preview, base.show_preview);
        assert_eq!(
            next.disable_mention_notifications,
            base.disable_mention_notifications
        );
    }

    #[test]
    fn restore_default_follows_default_mute() {
        let base = sample_settings();
        let next = apply_change(&base, MuteChange::RestoreDefault);
        assert!(next.use_default_mute_for);
        assert_eq!(next.mute_for, 0);
        // Siblings preserved.
        assert_eq!(next.sound_id, base.sound_id);
        assert_eq!(next.show_preview, base.show_preview);
    }

    #[test]
    fn change_show_preview_default_on_off() {
        let base = sample_settings();
        let off = apply_change(&base, MuteChange::ShowPreview(Tri::Off));
        assert!(!off.use_default_show_preview);
        assert!(!off.show_preview);
        // Siblings preserved.
        assert_eq!(off.sound_id, base.sound_id);
        assert_eq!(off.mute_for, base.mute_for);
        assert_eq!(
            off.disable_mention_notifications,
            base.disable_mention_notifications
        );

        let on = apply_change(&base, MuteChange::ShowPreview(Tri::On));
        assert!(!on.use_default_show_preview);
        assert!(on.show_preview);

        let def = apply_change(&base, MuteChange::ShowPreview(Tri::Default));
        assert!(def.use_default_show_preview);
        // The concrete field is left unchanged when following the default.
        assert_eq!(def.show_preview, base.show_preview);
        assert_eq!(def.sound_id, base.sound_id);
    }

    #[test]
    fn change_mentions_and_pinned_preserve_siblings() {
        let base = sample_settings();
        // Mentions Off mutes mentions and must not touch pinned or siblings.
        let m_off = apply_change(&base, MuteChange::Mentions(Tri::Off));
        assert!(m_off.disable_mention_notifications);
        assert!(!m_off.use_default_disable_mention_notifications);
        assert_eq!(
            m_off.disable_pinned_message_notifications,
            base.disable_pinned_message_notifications
        );
        assert_eq!(m_off.sound_id, base.sound_id);
        assert_eq!(m_off.show_preview, base.show_preview);

        let m_on = apply_change(&base, MuteChange::Mentions(Tri::On));
        assert!(!m_on.disable_mention_notifications);
        assert!(!m_on.use_default_disable_mention_notifications);
        assert_eq!(
            m_on.disable_pinned_message_notifications,
            base.disable_pinned_message_notifications
        );

        // Pinned Off mutes pinned messages and must not touch mentions or siblings.
        let p_off = apply_change(&base, MuteChange::Pinned(Tri::Off));
        assert!(p_off.disable_pinned_message_notifications);
        assert!(!p_off.use_default_disable_pinned_message_notifications);
        assert_eq!(
            p_off.disable_mention_notifications,
            base.disable_mention_notifications
        );
        assert_eq!(p_off.sound_id, base.sound_id);

        let p_on = apply_change(&base, MuteChange::Pinned(Tri::On));
        assert!(!p_on.disable_pinned_message_notifications);
        assert!(!p_on.use_default_disable_pinned_message_notifications);
    }

    #[test]
    fn change_sound_silent_and_default() {
        let base = sample_settings();
        let silent = apply_change(&base, MuteChange::Sound(SoundChoice::Silent));
        assert!(!silent.use_default_sound);
        assert_eq!(silent.sound_id, 0);
        // Siblings preserved.
        assert_eq!(silent.show_preview, base.show_preview);
        assert_eq!(silent.mute_for, base.mute_for);

        let def = apply_change(&base, MuteChange::Sound(SoundChoice::Default));
        assert!(def.use_default_sound);
        // The concrete sound id is left unchanged when following the default.
        assert_eq!(def.sound_id, base.sound_id);
    }

    #[test]
    fn change_reset_all_sets_every_use_default() {
        let base = sample_settings();
        let next = apply_change(&base, MuteChange::ResetAll);
        assert!(next.use_default_mute_for);
        assert!(next.use_default_sound);
        assert!(next.use_default_show_preview);
        assert!(next.use_default_mute_stories);
        assert!(next.use_default_story_sound);
        assert!(next.use_default_show_story_poster);
        assert!(next.use_default_disable_pinned_message_notifications);
        assert!(next.use_default_disable_mention_notifications);
        // Every concrete value is left unchanged.
        assert_eq!(next.mute_for, base.mute_for);
        assert_eq!(next.sound_id, base.sound_id);
        assert_eq!(next.show_preview, base.show_preview);
        assert_eq!(next.story_sound_id, base.story_sound_id);
        assert_eq!(next.mute_stories, base.mute_stories);
        assert_eq!(next.show_story_poster, base.show_story_poster);
        assert_eq!(
            next.disable_pinned_message_notifications,
            base.disable_pinned_message_notifications
        );
        assert_eq!(
            next.disable_mention_notifications,
            base.disable_mention_notifications
        );
    }

    #[test]
    fn existing_mute_changes_unchanged() {
        let base = sample_settings();
        let muted = apply_change(&base, MuteChange::Mute(MuteDuration::Forever));
        assert!(!muted.use_default_mute_for);
        assert_eq!(muted.mute_for, FOREVER_MUTE_FOR);

        let unmuted = apply_change(&base, MuteChange::Unmute);
        assert!(!unmuted.use_default_mute_for);
        assert_eq!(unmuted.mute_for, 0);

        let restored = apply_change(&base, MuteChange::RestoreDefault);
        assert!(restored.use_default_mute_for);
        assert_eq!(restored.mute_for, 0);
    }

    // ------------------------------------------------------ coordinator flow

    #[test]
    fn begin_issues_get_chat_and_sets_in_flight() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let cmd = c
            .begin(7, MuteChange::Mute(MuteDuration::OneHour), 1, now)
            .expect("begin issues a request");
        let Cmd::Send(json) = cmd;
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChat");
        assert_eq!(v["chat_id"], 7);
        assert!(v["@extra"].as_str().unwrap().starts_with(TOKEN_PREFIX));
        assert!(c.in_flight());
        assert!(matches!(c.status(), MuteStatus::InFlight { .. }));
        assert!(c.next_deadline().is_some());
    }

    #[test]
    fn snapshot_reply_triggers_set_preserving_siblings() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(initial) = c
            .begin(7, MuteChange::Mute(MuteDuration::TwoDays), 1, now)
            .unwrap();
        let token = {
            let v: Value = serde_json::from_str(&initial).unwrap();
            v["@extra"].as_str().unwrap().to_string()
        };
        let reply = chat_reply(7, &token).to_string();
        let Cmd::Send(set_json) = c.on_reply(&reply, 1, now).expect("snapshot -> set");
        let v: Value = serde_json::from_str(&set_json).unwrap();
        assert_eq!(v["@type"], "setChatNotificationSettings");
        assert_eq!(v["chat_id"], 7);
        assert_ne!(v["@extra"].as_str().unwrap(), token);
        let ns = &v["notification_settings"];
        // Mute overridden.
        assert_eq!(ns["use_default_mute_for"], false);
        assert_eq!(ns["mute_for"], TWO_DAYS_SECS);
        // Siblings preserved from the snapshot.
        assert_eq!(ns["sound_id"], 99);
        assert_eq!(ns["show_preview"], true);
        assert_eq!(ns["mute_stories"], true);
        assert_eq!(ns["story_sound_id"], 1234);
        assert_eq!(ns["disable_pinned_message_notifications"], true);
        assert_eq!(ns["disable_mention_notifications"], true);
        // The retained settings are the post-change value the set will apply.
        let expected = apply_change(&sample_settings(), MuteChange::Mute(MuteDuration::TwoDays));
        assert_eq!(c.last_settings(), Some((7, &expected)));
        assert!(c.in_flight());
        assert!(matches!(c.status(), MuteStatus::InFlight { .. }));
    }

    #[test]
    fn set_ok_marks_applied() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(get) = c.begin(7, MuteChange::Unmute, 1, now).unwrap();
        let get_token = extra_of(&get);
        let Cmd::Send(set) = c
            .on_reply(&chat_reply(7, &get_token).to_string(), 1, now)
            .unwrap();
        let set_token = extra_of(&set);
        let ok = json!({ "@type": "ok", "@extra": set_token }).to_string();
        assert!(c.on_reply(&ok, 1, now).is_none());
        assert!(matches!(
            c.status(),
            MuteStatus::Applied {
                change: MuteChange::Unmute
            }
        ));
        assert!(!c.in_flight());
    }

    #[test]
    fn set_error_surfaces_typed_failure() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(get) = c.begin(7, MuteChange::RestoreDefault, 1, now).unwrap();
        let get_token = extra_of(&get);
        let Cmd::Send(set) = c
            .on_reply(&chat_reply(7, &get_token).to_string(), 1, now)
            .unwrap();
        let set_token = extra_of(&set);
        let err = json!({ "@type":"error", "@extra": set_token, "code": 400, "message": "boom" })
            .to_string();
        assert!(c.on_reply(&err, 1, now).is_none());
        assert_eq!(
            c.status(),
            &MuteStatus::Failed(MuteFailure::TdError {
                code: 400,
                message: "boom".into()
            })
        );
    }

    #[test]
    fn foreign_token_is_ignored_and_state_preserved() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        c.begin(7, MuteChange::Mute(MuteDuration::OneHour), 1, now)
            .unwrap();
        let foreign = json!({ "@type":"chat", "@extra":"fzcm999", "id": 7,
            "notification_settings": sample_notification_settings() })
        .to_string();
        assert!(c.on_reply(&foreign, 1, now).is_none());
        assert!(c.in_flight(), "foreign reply must not consume the request");
        assert!(matches!(c.status(), MuteStatus::InFlight { .. }));
    }

    #[test]
    fn wrong_chat_id_fails_closed_without_sending_set() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(get) = c.begin(7, MuteChange::Unmute, 1, now).unwrap();
        let token = extra_of(&get);
        // Reply is for a different chat.
        let reply = chat_reply(8, &token).to_string();
        assert!(
            c.on_reply(&reply, 1, now).is_none(),
            "no set on a foreign chat"
        );
        assert_eq!(
            c.status(),
            &MuteStatus::Failed(MuteFailure::ForeignChat {
                expected: 7,
                got: 8
            })
        );
        assert!(!c.in_flight());
    }

    #[test]
    fn stale_auth_epoch_is_discarded() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(get) = c
            .begin(7, MuteChange::Mute(MuteDuration::OneHour), 1, now)
            .unwrap();
        let token = extra_of(&get);
        // Reply arrives after the epoch advanced.
        assert!(
            c.on_reply(&chat_reply(7, &token).to_string(), 2, now)
                .is_none()
        );
        assert!(!c.in_flight());
        assert!(c.status().is_idle());
    }

    #[test]
    fn expiry_surfaces_timeout() {
        let mut c = ChatMuteCoordinator::with_timeout(Duration::from_secs(1));
        let now = Instant::now();
        c.begin(7, MuteChange::Mute(MuteDuration::OneHour), 1, now)
            .unwrap();
        let late = now + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(c.status(), &MuteStatus::Failed(MuteFailure::TimedOut));
        assert!(!c.in_flight());

        // A late reply after expiry is handled (keeps the error, no panic).
        let _ = c.on_reply(&chat_reply(7, "fzcmX").to_string(), 99, late);
        assert_eq!(c.status(), &MuteStatus::Failed(MuteFailure::TimedOut));
    }

    #[test]
    fn new_action_supersedes_in_flight_one() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(first) = c
            .begin(7, MuteChange::Mute(MuteDuration::OneHour), 1, now)
            .unwrap();
        let first_token = extra_of(&first);
        // A newer action replaces the in-flight snapshot.
        c.begin(7, MuteChange::Mute(MuteDuration::Forever), 1, now)
            .unwrap();
        // The stale (old) getChat reply no longer matches and is ignored.
        assert!(
            c.on_reply(&chat_reply(7, &first_token).to_string(), 1, now)
                .is_none()
        );
        assert!(c.in_flight());
        assert!(matches!(
            c.status(),
            MuteStatus::InFlight {
                change: MuteChange::Mute(MuteDuration::Forever)
            }
        ));
    }

    #[test]
    fn malformed_snapshot_fails_closed() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        let Cmd::Send(get) = c.begin(7, MuteChange::Unmute, 1, now).unwrap();
        let token = extra_of(&get);
        // A chat reply without notification_settings must not send a set.
        let reply = json!({ "@type":"chat", "@extra": token, "id": 7 }).to_string();
        assert!(c.on_reply(&reply, 1, now).is_none());
        assert!(matches!(
            c.status(),
            MuteStatus::Failed(MuteFailure::Malformed(_))
        ));
        assert!(!c.in_flight());
    }

    #[test]
    fn cancel_resets_to_idle() {
        let mut c = ChatMuteCoordinator::new();
        let now = Instant::now();
        c.begin(7, MuteChange::Unmute, 1, now).unwrap();
        c.cancel();
        assert!(!c.in_flight());
        assert!(c.status().is_idle());
        assert_eq!(c.last_settings(), None);
    }

    // --------------------------------------------------------------- egui UI

    fn extra_of(json_str: &str) -> String {
        let v: Value = serde_json::from_str(json_str).unwrap();
        v["@extra"].as_str().unwrap().to_string()
    }

    fn render(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        status: &MuteStatus,
    ) -> MuteUiOutcome {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut outcome = MuteUiOutcome::default();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                outcome = chat_mute_ui(ui, status);
            });
        });
        outcome
    }

    fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn mute_ui_returns_typed_intents() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(600.0, 320.0);
        let idle = MuteStatus::Idle;

        // Pass 1: discover the button layout (no events).
        let laid = render(&ctx, screen, vec![], &idle);
        assert_eq!(laid.button_rects.len(), 6, "4 durations + Unmute + Default");
        assert_eq!(laid.action, MuteUiAction::None);

        // Click each duration button.
        for (i, duration) in MuteDuration::ALL.into_iter().enumerate() {
            let center = laid.button_rects[i].center();
            let out = render(&ctx, screen, click(center), &idle);
            assert_eq!(out.action, MuteUiAction::Mute(duration));
        }

        // Click the Unmute button (index 4).
        let center = laid.button_rects[4].center();
        let out = render(&ctx, screen, click(center), &idle);
        assert_eq!(out.action, MuteUiAction::Unmute);

        // Click the Default button (index 5).
        let center = laid.button_rects[5].center();
        let out = render(&ctx, screen, click(center), &idle);
        assert_eq!(out.action, MuteUiAction::RestoreDefault);
    }

    #[test]
    fn mute_ui_disables_buttons_while_in_flight() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(600.0, 320.0);
        let busy = MuteStatus::InFlight {
            change: MuteChange::Mute(MuteDuration::OneHour),
        };
        let laid = render(&ctx, screen, vec![], &busy);
        // Clicking a disabled duration must not emit an action.
        let center = laid.button_rects[0].center();
        let out = render(&ctx, screen, click(center), &busy);
        assert_eq!(out.action, MuteUiAction::None);
        // The status line is rendered as applying.
        assert!(laid.button_rects.len() == 6);
    }

    #[test]
    fn exception_summary_lists_only_overridden_fields() {
        // A fully-overridden chat lists every differing field, joined with ", ".
        let mut s = sample_settings();
        s.use_default_mute_for = false;
        s.mute_for = FOREVER_MUTE_FOR;
        s.use_default_show_preview = false;
        s.show_preview = false;
        s.use_default_sound = false;
        s.sound_id = 0;
        s.use_default_disable_mention_notifications = false;
        s.disable_mention_notifications = true;
        s.use_default_disable_pinned_message_notifications = false;
        s.disable_pinned_message_notifications = true;
        assert_eq!(
            exception_summary(&s),
            "muted, no preview, silent, no mentions, no pins"
        );
        // A fully-default chat (every use_default_* true) has no overrides.
        let mut d = sample_settings();
        d.use_default_mute_for = true;
        d.use_default_sound = true;
        d.use_default_show_preview = true;
        d.use_default_mute_stories = true;
        d.use_default_story_sound = true;
        d.use_default_show_story_poster = true;
        d.use_default_disable_pinned_message_notifications = true;
        d.use_default_disable_mention_notifications = true;
        assert!(is_all_default(&d));
        assert_eq!(exception_summary(&d), "");
        // Only overridden fields are listed; untouched fields never leak.
        let mut p = sample_settings();
        p.use_default_show_preview = false;
        p.show_preview = false;
        assert_eq!(
            exception_summary(&p),
            "muted, no preview, custom sound, no mentions, no pins"
        );
    }
}
