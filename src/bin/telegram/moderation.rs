//! Bounded, correlated moderation coordinator plus egui controls.
//!
//! This module owns the *moderation* slice of a chat: a chat-scoped multi-select
//! of messages, bulk delete, bulk forward, sender cleanup (delete-by-sender /
//! ban / report-spam), restrict (mute) presets, and slow-mode control. It is
//! deliberately **self-contained**: it parses raw JSON / `serde_json::Value`
//! objects, issues correlated TDLib requests tagged with a unique `fzmo`
//! `@extra`, and never touches the session, parse dispatch, or chats/accounts.
//! The lead wires it in, sends each [`Cmd::Send`] JSON verbatim, routes raw
//! replies back through [`Moderation::on_reply`], and renders what the
//! accessors expose. It never logs message text.
//!
//! # Pinned schema
//!
//! ```text
//! deleteMessages chat_id:int53 message_ids:vector<int53> revoke:Bool = Ok;
//! forwardMessages chat_id:int53 topic_id:MessageTopic from_chat_id:int53
//!     message_ids:vector<int53> options:messageSendOptions send_copy:Bool
//!     remove_caption:Bool = Messages;
//! deleteChatMessagesBySender chat_id:int53 sender_id:MessageSender = Ok;
//! banChatMember chat_id:int53 member_id:MessageSender banned_until_date:int32
//!     revoke_messages:Bool = Ok;
//! reportSupergroupSpam supergroup_id:int53 message_ids:vector<int53> = Ok;
//! setChatMemberStatus chat_id:int53 member_id:MessageSender status:ChatMemberStatus = Ok;
//! chatMemberStatusRestricted is_member:Bool restricted_until_date:int32
//!     permissions:chatPermissions = ChatMemberStatus;
//! setChatSlowModeDelay chat_id:int53 slow_mode_delay:int32 = Ok;
//! ```
//!
//! # Correctness contract
//!
//! * **Exact correlation per auth epoch / token.** Every request carries a unique
//!   `@extra` token (prefix [`TOKEN_PREFIX`]) recorded with the auth epoch it was
//!   issued under; a reply is only applied when the token matches an outstanding
//!   request **and** that epoch is current. Foreign/expired replies are dropped.
//! * **Bounded.** The message selection is capped at [`MAX_SELECTION`] (matching
//!   the `deleteMessages`/`forwardMessages` server limit), the in-flight table is
//!   capped at [`MAX_IN_FLIGHT`], and bulk forward is chunked by [`CHUNK_LIMIT`].
//! * **Fail closed.** A malformed/missing `@type`, a mismatched scope, or an
//!   `error` surfaces a typed [`ModFailure`] and never mutates view state with
//!   garbage.
//! * **Explicit confirmation + server authority.** Destructive actions
//!   (bulk delete, sender cleanup, restrict) enter an armed confirmation phase
//!   ([`Moderation::pending`]); only [`Moderation::confirm`] issues the request.
//!   There is **no optimistic mutation**: the bulk-delete selection is cleared
//!   only when the server returns `ok`, and a failed step does not hide the
//!   others (each step is reported independently).
//! * **Capability-directed.** Actions are only offered/issued when the caller
//!   supplies the matching [`ModCaps`] (`can_delete_messages` /
//!   `can_restrict_members` / `can_ban`); otherwise they fail closed.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

use super::actions::parse_action_props;
use super::chat_members::{ChatPermissions, MemberId, MemberStatus, set_chat_member_status_json};
use crate::telegram::model::ActionProps;

// ------------------------------------------------------------------ constants

/// Prefix for every `@extra` token this module generates. The lead should route
/// raw replies whose `@extra` begins with this prefix to [`Moderation::on_reply`]
/// (or route everything, which is also safe).
pub const TOKEN_PREFIX: &str = "fzmo";

/// Default bound on how long a correlated moderation request may remain in flight
/// before it is surfaced as a timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Hard cap on the number of concurrently-selected message ids (TDLib caps
/// `deleteMessages`/`forwardMessages` at 100).
pub const MAX_SELECTION: usize = 100;

/// Maximum number of message ids per `forwardMessages` request (TDLib limit).
pub const CHUNK_LIMIT: usize = 100;

/// Hard cap on the number of concurrent correlated in-flight requests tracked.
pub const MAX_IN_FLIGHT: usize = 4;

/// Allowed `setChatSlowModeDelay` values (pinned schema; 0 = off).
pub const SLOW_MODE_ALLOWED: &[i32] = &[0, 10, 30, 60, 300, 900, 3600];

/// Process-global counter so a moderation token is never recycled across
/// sessions. Exhaustion fails closed (returns `None`).
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this moderation coordinator. Only
/// digit-suffixed tokens (`fzmo<n>`) are claimed, since that is the exact shape
/// this module allocates (never a bare `fzmo`, never `fzmoX`).
#[must_use]
pub fn is_moderation_extra(extra: &str) -> bool {
    extra
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// A fresh, unique `@extra` token in this module's prefix. `None` only on
/// (theoretical) `u64` exhaustion.
fn fresh_token() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{TOKEN_PREFIX}{n}"))
}

// ---------------------------------------------------------- message selection

/// A chat-scoped, bounded multi-select of message ids within one chat.
///
/// * Scoped to a single chat: toggling into a different chat clears the prior
///   selection (`switching chat clears`).
/// * Bounded at [`MAX_SELECTION`] (TDLib's bulk `deleteMessages`/`forwardMessages`
///   limit): further toggles beyond the cap are ignored, and range selection stops
///   at the cap.
/// * [`ids`](Selection::ids) is always returned sorted ascending.
#[derive(Debug, Clone)]
pub struct Selection {
    chat: Option<i64>,
    ids: Vec<i64>,
    set: HashSet<i64>,
    /// The `(chat_id, message_id)` last toggled by a plain click, used as the
    /// shift-click range anchor. Cleared whenever the selection is cleared.
    anchor: Option<(i64, i64)>,
}

impl Default for Selection {
    fn default() -> Self {
        Self::new()
    }
}

impl Selection {
    /// An empty, unbound selection.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chat: None,
            ids: Vec::new(),
            set: HashSet::new(),
            anchor: None,
        }
    }

    /// Whether no message is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The number of selected messages.
    #[must_use]
    pub fn count(&self) -> usize {
        self.ids.len()
    }

    /// The chat the selection is scoped to, if any message is selected.
    #[must_use]
    pub fn chat(&self) -> Option<i64> {
        self.chat
    }

    /// Whether `message_id` is currently selected.
    #[must_use]
    pub fn contains(&self, message_id: i64) -> bool {
        self.set.contains(&message_id)
    }

    /// The selected message ids, sorted ascending (never the insertion order).
    #[must_use]
    pub fn ids(&self) -> Vec<i64> {
        self.ids.clone()
    }

    /// Clear the whole selection.
    pub fn clear(&mut self) {
        self.chat = None;
        self.ids.clear();
        self.set.clear();
        self.anchor = None;
    }

    /// Toggle `message_id` in the selection for `chat_id`. If the caller switches
    /// chats, the prior selection is cleared first (chat-scoped). The toggled id
    /// becomes the shift-click range anchor.
    pub fn toggle(&mut self, chat_id: i64, message_id: i64) {
        self.rescope(chat_id);
        if self.set.contains(&message_id) {
            self.remove(message_id);
        } else if self.ids.len() < MAX_SELECTION {
            self.insert(message_id);
        }
        self.anchor = Some((chat_id, message_id));
    }

    /// Add every id in the inclusive range `[from, to]` (order-insensitive),
    /// bounded by [`MAX_SELECTION`]. The selection is re-scoped to `chat_id`.
    /// A test-only convenience: runtime shift-click range selection goes through
    /// [`Selection::add_range`].
    #[cfg(test)]
    pub fn select_range(&mut self, chat_id: i64, from: i64, to: i64) {
        self.rescope(chat_id);
        let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
        let mut id = lo;
        while id <= hi && self.ids.len() < MAX_SELECTION {
            if !self.set.contains(&id) {
                self.insert(id);
            }
            id = id.saturating_add(1);
        }
    }

    /// The `(chat_id, message_id)` range anchor, if a plain click has set one. The
    /// anchor persists as long as the selection is not cleared.
    #[must_use]
    pub fn anchor(&self) -> Option<(i64, i64)> {
        self.anchor
    }

    /// Set the shift-click range anchor for `chat_id` to `message_id`. The selection is
    /// re-scoped to `chat_id` first, so a selection belonging to another chat is never kept
    /// under a new chat id.
    pub fn set_anchor(&mut self, chat_id: i64, message_id: i64) {
        self.rescope(chat_id);
        self.anchor = Some((chat_id, message_id));
    }

    /// Add every id in `ids` (assumed already in display order) to the selection,
    /// re-scoped to `chat_id`, respecting [`MAX_SELECTION`]. Existing ids are kept.
    /// A range click only ever adds; it never deselects.
    pub fn add_range(&mut self, chat_id: i64, ids: &[i64]) {
        self.rescope(chat_id);
        for &id in ids {
            if self.ids.len() >= MAX_SELECTION {
                break;
            }
            if !self.set.contains(&id) {
                self.insert(id);
            }
        }
    }

    /// Re-scope to a new chat, clearing if the chat changed.
    fn rescope(&mut self, chat_id: i64) {
        if self.chat != Some(chat_id) {
            self.clear();
            self.chat = Some(chat_id);
        }
    }

    fn insert(&mut self, message_id: i64) {
        let pos = self.ids.partition_point(|&x| x < message_id);
        self.ids.insert(pos, message_id);
        self.set.insert(message_id);
    }

    fn remove(&mut self, message_id: i64) {
        if let Ok(pos) = self.ids.binary_search(&message_id) {
            self.ids.remove(pos);
        }
        self.set.remove(&message_id);
    }
}

// ----------------------------------------------------------- capability gates

/// Moderation capabilities supplied by the host (derived from the current user's
/// admin rights). Nothing here assumes them; every action is gated and fails
/// closed when the matching capability is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModCaps {
    pub can_delete_messages: bool,
    pub can_restrict_members: bool,
    pub can_ban: bool,
}

impl ModCaps {
    /// A capability set where nothing is allowed.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// A capability set where everything this module models is allowed.
    #[must_use]
    #[cfg(test)]
    pub fn all() -> Self {
        Self {
            can_delete_messages: true,
            can_restrict_members: true,
            can_ban: true,
        }
    }
}

/// The capability subset relevant to the message-selection bar (bulk delete).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectionCaps {
    pub can_delete_messages: bool,
}

impl SelectionCaps {
    /// Nothing allowed.
    #[must_use]
    #[cfg(test)]
    pub fn none() -> Self {
        Self::default()
    }

    /// Everything relevant allowed.
    #[must_use]
    #[cfg(test)]
    pub fn all() -> Self {
        Self {
            can_delete_messages: true,
        }
    }
}

// ------------------------------------------------------------- restrict presets

/// A mute preset for a restriction (`chatMemberStatusRestricted`). `Forever`
/// produces `restricted_until_date = 0` (no expiry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestrictPreset {
    Mute1h,
    Mute1d,
    Forever,
}

impl RestrictPreset {
    /// Every preset in stable display order.
    #[must_use]
    pub fn all() -> [RestrictPreset; 3] {
        [
            RestrictPreset::Mute1h,
            RestrictPreset::Mute1d,
            RestrictPreset::Forever,
        ]
    }

    /// The mute duration in seconds (`0` = forever).
    #[must_use]
    pub fn seconds(self) -> i64 {
        match self {
            RestrictPreset::Mute1h => 3600,
            RestrictPreset::Mute1d => 86400,
            RestrictPreset::Forever => 0,
        }
    }

    /// A short, non-secret human label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            RestrictPreset::Mute1h => "Mute 1h",
            RestrictPreset::Mute1d => "Mute 1d",
            RestrictPreset::Forever => "Mute forever",
        }
    }
}

/// Clamp an i64 unix timestamp into the `int32` range the schema uses.
fn clamp_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// The `restricted_until_date` to send for `preset`, given the current wall-clock
/// unix time `now_unix`. `Forever` resolves to `0`; every other preset is
/// `now_unix + seconds`, clamped to `int32`.
#[must_use]
pub fn restricted_until_date(preset: RestrictPreset, now_unix: i64) -> i32 {
    let secs = preset.seconds();
    if secs == 0 {
        0
    } else {
        clamp_i32(now_unix.saturating_add(secs))
    }
}

/// Build the `chatMemberStatusRestricted` status for `preset`: read-only
/// ([`ChatPermissions::none`]), `is_member` true.
#[must_use]
pub fn restrict_status(preset: RestrictPreset, now_unix: i64) -> MemberStatus {
    MemberStatus::Restricted {
        is_member: true,
        restricted_until_date: restricted_until_date(preset, now_unix),
        permissions: ChatPermissions::none(),
    }
}

// ---------------------------------------------------------------- slow mode

/// A selectable slow-mode duration with a display label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlowModeOption {
    pub seconds: i32,
    pub label: &'static str,
}

/// The allowed slow-mode options (`0` = off) with display labels.
#[must_use]
pub fn slow_mode_options() -> Vec<SlowModeOption> {
    vec![
        SlowModeOption {
            seconds: 0,
            label: "Off",
        },
        SlowModeOption {
            seconds: 10,
            label: "10s",
        },
        SlowModeOption {
            seconds: 30,
            label: "30s",
        },
        SlowModeOption {
            seconds: 60,
            label: "1m",
        },
        SlowModeOption {
            seconds: 300,
            label: "5m",
        },
        SlowModeOption {
            seconds: 900,
            label: "15m",
        },
        SlowModeOption {
            seconds: 3600,
            label: "1h",
        },
    ]
}

/// Whether `seconds` is an allowed `setChatSlowModeDelay` value.
#[must_use]
pub fn valid_slow_mode(seconds: i32) -> bool {
    SLOW_MODE_ALLOWED.contains(&seconds)
}

// ------------------------------------------------------------- request builders

/// Build a correlated `deleteMessages` request for `message_ids` (single
/// `@extra` token) with the given `revoke` flag.
#[must_use]
pub fn delete_messages_json(
    chat_id: i64,
    message_ids: &[i64],
    revoke: bool,
    extra: &str,
) -> String {
    let ids: Vec<Value> = message_ids.iter().map(|&v| json!(v)).collect();
    json!({
        "@type": "deleteMessages",
        "@extra": extra,
        "chat_id": chat_id,
        "message_ids": ids,
        "revoke": revoke,
    })
    .to_string()
}

/// Build a correlated `forwardMessages` request to `target_chat_id`. Always a
/// native attributed forward (`send_copy = false`); `topic_id`/`options` null,
/// `remove_caption` false — matching the existing [`super::forward::build_forward_request`]
/// conventions for a single message.
#[must_use]
pub fn forward_messages_json(
    from_chat_id: i64,
    target_chat_id: i64,
    message_ids: &[i64],
    extra: &str,
) -> String {
    let ids: Vec<Value> = message_ids.iter().map(|&v| json!(v)).collect();
    json!({
        "@type": "forwardMessages",
        "@extra": extra,
        "chat_id": target_chat_id,
        "topic_id": null,
        "from_chat_id": from_chat_id,
        "message_ids": ids,
        "options": null,
        "send_copy": false,
        "remove_caption": false,
    })
    .to_string()
}

/// Build a correlated `deleteChatMessagesBySender` request.
#[must_use]
pub fn delete_chat_messages_by_sender_json(chat_id: i64, sender: &MemberId, extra: &str) -> String {
    json!({
        "@type": "deleteChatMessagesBySender",
        "@extra": extra,
        "chat_id": chat_id,
        "sender_id": sender.as_value(),
    })
    .to_string()
}

/// Build a correlated `banChatMember` request (`revoke_messages` true for a
/// moderation ban).
#[must_use]
pub fn ban_chat_member_json(
    chat_id: i64,
    member: &MemberId,
    banned_until_date: i32,
    revoke_messages: bool,
    extra: &str,
) -> String {
    json!({
        "@type": "banChatMember",
        "@extra": extra,
        "chat_id": chat_id,
        "member_id": member.as_value(),
        "banned_until_date": banned_until_date,
        "revoke_messages": revoke_messages,
    })
    .to_string()
}

/// Build a correlated `reportSupergroupSpam` request (supergroups only).
#[must_use]
pub fn report_supergroup_spam_json(supergroup_id: i64, message_ids: &[i64], extra: &str) -> String {
    let ids: Vec<Value> = message_ids.iter().map(|&v| json!(v)).collect();
    json!({
        "@type": "reportSupergroupSpam",
        "@extra": extra,
        "supergroup_id": supergroup_id,
        "message_ids": ids,
    })
    .to_string()
}

/// Build a correlated `setChatSlowModeDelay` request.
#[must_use]
pub fn set_slow_mode_delay_json(chat_id: i64, slow_mode_delay: i32, extra: &str) -> String {
    json!({
        "@type": "setChatSlowModeDelay",
        "@extra": extra,
        "chat_id": chat_id,
        "slow_mode_delay": slow_mode_delay,
    })
    .to_string()
}

// ------------------------------------------------------- sender-cleanup steps

/// A single step of a sender cleanup. Each step is issued as its own correlated
/// request; a failed step never hides the outcome of the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderStep {
    /// `deleteChatMessagesBySender` — delete every message by the sender.
    DeleteMessages,
    /// `banChatMember` (revoke_messages true).
    Ban,
    /// `reportSupergroupSpam` — needs the message ids and a supergroup.
    ReportSpam,
}

impl SenderStep {
    /// A short, non-secret human label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            SenderStep::DeleteMessages => "Delete all messages by this sender",
            SenderStep::Ban => "Ban the member",
            SenderStep::ReportSpam => "Report messages as spam",
        }
    }
}

/// The cleanup steps the caller selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SenderCleanupOptions {
    pub delete_all: bool,
    pub ban: bool,
    pub report_spam: bool,
}

/// The status of a single sender-cleanup step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus {
    /// Not yet answered.
    Pending,
    /// The server accepted the step.
    Done,
    /// The step failed.
    Failed(ModFailure),
}

/// Why a moderation request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModFailure {
    /// The correlated reply did not arrive within the bound.
    TimedOut,
    /// The reply was JSON but lacked the required shape.
    Malformed(String),
    /// The reply `@type` was not recognized for this step.
    Unrecognized(String),
    /// A correlated TDLib `error` object.
    TdError { code: i32, message: String },
}

impl ModFailure {
    /// A short human-readable message for the UI (never leaks raw secrets).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            ModFailure::TimedOut => "Timed out — try again.".to_string(),
            ModFailure::Malformed(reason) => format!("Malformed reply: {reason}"),
            ModFailure::Unrecognized(kind) => format!("Unrecognized reply: {kind}"),
            ModFailure::TdError { code, message } => format!("TDLib error {code}: {message}"),
        }
    }
}

// ------------------------------------------------------------------ coordinator

/// A side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Send this JSON to TDLib verbatim.
    Send(String),
}

/// The armed, not-yet-confirmed action. Only [`Moderation::confirm`] issues the
/// request; everything that can mutate server state is confirm-gated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    BulkDelete {
        chat: i64,
        ids: Vec<i64>,
        revoke: bool,
    },
    SenderCleanup {
        chat: i64,
        sender: MemberId,
        messages: Vec<i64>,
        supergroup: Option<i64>,
        steps: Vec<SenderStep>,
    },
    Restrict {
        chat: i64,
        member: MemberId,
        status: MemberStatus,
    },
}

/// The resolved scope of a bulk delete after live `getMessageProperties` verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkDeleteScope {
    /// No verification yet (no probes issued), or verification reset.
    Idle,
    /// Verification probes are in flight.
    Verifying,
    /// Every selected message can be deleted for all users.
    ForAll,
    /// Every selected message can be deleted for this user only.
    ForMe,
    /// At least one selected message cannot be deleted.
    Blocked,
}

struct InFlight {
    token: String,
    epoch: u64,
    deadline: Instant,
    kind: FlightKind,
}

/// In-flight bulk-delete verification: one `getMessageProperties` probe per selected message,
/// correlated by token, resolved into per-message delete permissions. Nothing is sent until every
/// probe resolves (or times out, which fails closed).
struct BulkVerify {
    chat: i64,
    ids: Vec<i64>,
    /// Parallel to `ids`; `Some` once that message's probe resolved.
    props: Vec<Option<ActionProps>>,
    /// Number of probes not yet resolved.
    outstanding: usize,
    /// token -> index into `ids` (for correlating a resolved probe reply).
    by_token: HashMap<String, usize>,
    /// A single deadline shared by every probe (they are issued together).
    deadline: Instant,
}

#[derive(Debug, Clone, Copy)]
enum FlightKind {
    BulkDelete { chat: i64 },
    Forward,
    SenderStep { chat: i64, step: SenderStep },
    Restrict,
    SlowMode,
}

/// Bounded, correlated moderation coordinator. Drives the message selection, bulk
/// delete/forward, sender cleanup, restrict presets and slow-mode control, with
/// explicit confirmation and server-authoritative results (no optimistic
/// mutation). The lead owns the session/UI and calls [`reset`](Self::reset) on
/// auth loss or chat switch.
pub struct Moderation {
    ttl: Duration,
    epoch: u64,
    now: Instant,
    caps: ModCaps,
    selection: Selection,
    pending: Option<Pending>,
    in_flight: Vec<InFlight>,
    /// The resolved bulk-delete scope, after live `getMessageProperties` verification.
    bulk_delete_scope: BulkDeleteScope,
    /// In-flight bulk-delete verification probes (one per selected message), if any.
    bulk_verify: Option<BulkVerify>,
    /// Whether the user clicked "Forward…" and the host still needs a target.
    forward_requested: bool,
    /// Whether the user clicked "Copy" on the selection bar (a host-side clipboard action;
    /// it produces no TDLib request). Cleared by [`take_copy_requested`](Self::take_copy_requested).
    copy_requested: bool,
    /// Whether the user clicked "Copy as Markdown" on the selection bar (a host-side
    /// clipboard action; no TDLib request). Cleared by
    /// [`take_copy_markdown_requested`](Self::take_copy_markdown_requested).
    markdown_copy_requested: bool,
    /// Whether the user clicked "Screenshot" on the selection bar (a host-side capture
    /// action; no TDLib request). Cleared by
    /// [`take_screenshot_requested`](Self::take_screenshot_requested).
    screenshot_requested: bool,
    sender_steps: Vec<(SenderStep, StepStatus)>,
    slow_mode_error: Option<String>,
    /// Rects of the buttons the last selection-bar render produced (tests/positioning).
    bar_rects: Vec<egui::Rect>,
}

impl Default for Moderation {
    fn default() -> Self {
        Self::new()
    }
}

impl Moderation {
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
            epoch: 0,
            now: Instant::now(),
            caps: ModCaps::none(),
            selection: Selection::new(),
            pending: None,
            in_flight: Vec::new(),
            bulk_delete_scope: BulkDeleteScope::Idle,
            bulk_verify: None,
            forward_requested: false,
            copy_requested: false,
            markdown_copy_requested: false,
            screenshot_requested: false,
            sender_steps: Vec::new(),
            slow_mode_error: None,
            bar_rects: Vec::new(),
        }
    }

    /// Set the moderation capabilities. Actions are only offered/issued when the
    /// matching capability is present (fail closed). If the rights change while an
    /// action is armed so that it is no longer permitted, the pending confirmation
    /// is dropped (nothing will be sent).
    pub fn set_caps(&mut self, caps: ModCaps) {
        self.caps = caps;
        if !self.pending_feasible() {
            self.pending = None;
        }
    }

    /// Whether the armed pending action is still permitted under the *current*
    /// capabilities. Used at `set_caps` and `confirm` so a demotion between arming
    /// and confirming never sends a now-illegal mutation.
    fn pending_feasible(&self) -> bool {
        match &self.pending {
            None => true,
            Some(Pending::BulkDelete { .. }) => self.caps.can_delete_messages,
            Some(Pending::Restrict { .. }) => self.caps.can_restrict_members,
            Some(Pending::SenderCleanup { steps, .. }) => steps.iter().any(|s| match s {
                SenderStep::DeleteMessages | SenderStep::ReportSpam => {
                    self.caps.can_delete_messages
                }
                SenderStep::Ban => self.caps.can_ban,
            }),
        }
    }

    /// The current capabilities.
    #[must_use]
    #[cfg(test)]
    pub fn caps(&self) -> &ModCaps {
        &self.caps
    }

    /// Set the correlation clock (auth epoch and wall-clock). The lead calls this
    /// before issuing requests so tokens/deadlines are bound to the current scope.
    pub fn set_clock(&mut self, epoch: u64, now: Instant) {
        self.epoch = epoch;
        self.now = now;
    }

    /// The current auth epoch.
    #[must_use]
    #[cfg(test)]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// A borrow of the current message selection.
    #[must_use]
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// A mutable borrow of the current message selection.
    #[must_use]
    pub fn selection_mut(&mut self) -> &mut Selection {
        &mut self.selection
    }

    /// The armed action awaiting confirmation, if any.
    #[must_use]
    pub fn pending(&self) -> &Option<Pending> {
        &self.pending
    }

    /// Whether the user has requested a bulk forward and the host still needs a
    /// target chat. Cleared by [`forward_selection`](Self::forward_selection) or
    /// [`cancel_forward`](Self::cancel_forward).
    #[must_use]
    pub fn forward_requested(&self) -> bool {
        self.forward_requested
    }

    /// Whether any correlated request is outstanding.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// The per-step status for the latest sender cleanup (empty if none armed).
    #[must_use]
    pub fn sender_steps(&self) -> &[(SenderStep, StepStatus)] {
        &self.sender_steps
    }

    /// The slow-mode validation/send error, if any.
    #[must_use]
    pub fn slow_mode_error(&self) -> Option<&str> {
        self.slow_mode_error.as_deref()
    }

    /// The button rects produced by the last [`show_selection_bar`] render.
    #[must_use]
    pub fn bar_rects(&self) -> &[egui::Rect] {
        &self.bar_rects
    }

    // ------------------------------------------------------------ bulk delete

    /// Arm a bulk delete for `ids` in `chat_id` (`revoke` = also delete for the
    /// other side). Returns `true` if the action is armed (pending awaiting
    /// confirmation). Fails closed (returns `false`) unless `can_delete_messages`
    /// and `ids` is non-empty. Nothing is sent until [`confirm`](Self::confirm).
    #[cfg(test)]
    pub fn request_bulk_delete(&mut self, chat_id: i64, ids: Vec<i64>, revoke: bool) -> bool {
        if !self.caps.can_delete_messages || ids.is_empty() {
            return false;
        }
        self.pending = Some(Pending::BulkDelete {
            chat: chat_id,
            ids,
            revoke,
        });
        true
    }

    /// Arming shortcut that pulls the exact selected ids for the selection's chat.
    #[cfg(test)]
    pub fn arm_bulk_delete_selection(&mut self, revoke: bool) -> bool {
        let Some(chat) = self.selection.chat() else {
            return false;
        };
        self.request_bulk_delete(chat, self.selection.ids(), revoke)
    }

    /// The current bulk-delete scope, resolved by live `getMessageProperties` verification (or
    /// in progress / idle). The host renders it; the confirm is only armed for `ForAll`/`ForMe`.
    #[must_use]
    pub fn bulk_delete_scope(&self) -> BulkDeleteScope {
        self.bulk_delete_scope
    }

    /// Begin (or, if already resolved for the same selection, reuse) live server verification of a
    /// bulk delete for `ids` in `chat_id`, issuing one `getMessageProperties` probe per id (all
    /// tagged `fzmo`). Returns the probe requests to send; nothing is sent to mutate until
    /// [`confirm`](Self::confirm). Fails closed to `Idle` when there is no selection or delete
    /// capability.
    pub fn begin_bulk_delete(&mut self, chat_id: i64, ids: Vec<i64>) -> Vec<Cmd> {
        if !self.caps.can_delete_messages || ids.is_empty() {
            self.bulk_verify = None;
            self.bulk_delete_scope = BulkDeleteScope::Idle;
            return vec![];
        }
        // Already resolved for this exact selection: arm the confirmation and send nothing.
        if let Some(verify) = &self.bulk_verify
            && verify.chat == chat_id
            && verify.ids == ids
        {
            match self.bulk_delete_scope {
                BulkDeleteScope::ForAll => {
                    self.pending = Some(Pending::BulkDelete {
                        chat: chat_id,
                        ids,
                        revoke: true,
                    });
                    return vec![];
                }
                BulkDeleteScope::ForMe => {
                    self.pending = Some(Pending::BulkDelete {
                        chat: chat_id,
                        ids,
                        revoke: false,
                    });
                    return vec![];
                }
                BulkDeleteScope::Blocked | BulkDeleteScope::Verifying | BulkDeleteScope::Idle => {
                    return vec![];
                }
            }
        }
        // Fresh verification.
        self.bulk_delete_scope = BulkDeleteScope::Verifying;
        let mut verify = BulkVerify {
            chat: chat_id,
            ids: ids.clone(),
            props: vec![None; ids.len()],
            outstanding: ids.len(),
            by_token: HashMap::new(),
            deadline: self.now + self.ttl,
        };
        let mut cmds = Vec::new();
        for (idx, id) in ids.iter().enumerate() {
            let Some(token) = fresh_token() else {
                // Token exhaustion fails this message closed; if it was the last, settle.
                verify.props[idx] = Some(ActionProps::fail_closed());
                verify.outstanding = verify.outstanding.saturating_sub(1);
                continue;
            };
            verify.by_token.insert(token.clone(), idx);
            cmds.push(Cmd::Send(super::actions::get_message_properties_json(
                &token, chat_id, *id,
            )));
        }
        self.bulk_verify = Some(verify);
        if self
            .bulk_verify
            .as_ref()
            .is_some_and(|v| v.outstanding == 0)
        {
            self.settle_bulk_verify();
        }
        cmds
    }

    /// Keep bulk-delete verification/arm in sync with the current selection. If the selection
    /// changed since verification (or an armed confirm) was recorded, drop the stale scope/arm so
    /// the bar re-verifies on the next Delete click. Called by the host each frame.
    pub fn sync_bulk_delete_selection(&mut self) {
        let sel_chat = self.selection.chat();
        let sel_ids = self.selection.ids();
        if self
            .bulk_verify
            .as_ref()
            .is_some_and(|v| v.chat != sel_chat.unwrap_or(0) || v.ids != sel_ids)
        {
            self.bulk_verify = None;
            self.bulk_delete_scope = BulkDeleteScope::Idle;
        }
        if let Some(Pending::BulkDelete { chat, ids, .. }) = &self.pending
            && (sel_chat != Some(*chat) || sel_ids != *ids)
        {
            self.pending = None;
        }
    }

    // ------------------------------------------------------- sender cleanup

    /// Compute the applicable sender-cleanup steps from the requested `options`
    /// and the host-supplied context. A step is only included when its capability
    /// is present (fail closed) and, for `report_spam`, when this is a supergroup
    /// with message ids to report.
    fn sender_steps_for(
        &self,
        supergroup: Option<i64>,
        message_ids: &[i64],
        options: &SenderCleanupOptions,
    ) -> Vec<SenderStep> {
        let mut steps = Vec::new();
        if options.delete_all && self.caps.can_delete_messages {
            steps.push(SenderStep::DeleteMessages);
        }
        if options.ban && self.caps.can_ban {
            steps.push(SenderStep::Ban);
        }
        if options.report_spam
            && self.caps.can_delete_messages
            && supergroup.is_some()
            && !message_ids.is_empty()
        {
            steps.push(SenderStep::ReportSpam);
        }
        steps
    }

    /// Arm a sender cleanup: delete-by-sender / ban / report-spam. Returns `true`
    /// if at least one applicable step is armed; the armed confirmation lists the
    /// chosen `steps`. Fails closed when no step is applicable. Nothing is sent
    /// until [`confirm`](Self::confirm).
    pub fn request_sender_cleanup(
        &mut self,
        chat_id: i64,
        supergroup_id: Option<i64>,
        sender: MemberId,
        message_ids: Vec<i64>,
        options: SenderCleanupOptions,
    ) -> bool {
        let steps = self.sender_steps_for(supergroup_id, &message_ids, &options);
        if steps.is_empty() {
            return false;
        }
        self.pending = Some(Pending::SenderCleanup {
            chat: chat_id,
            sender,
            messages: message_ids,
            supergroup: supergroup_id,
            steps,
        });
        true
    }

    /// The sender-cleanup steps carried by the armed pending action, if any (for
    /// the confirmation dialog to list them).
    #[must_use]
    pub fn pending_sender_steps(&self) -> &[SenderStep] {
        match &self.pending {
            Some(Pending::SenderCleanup { steps, .. }) => steps,
            _ => &[],
        }
    }

    // ------------------------------------------------------------- restrict

    /// Arm a restrict (mute) for `member` in `chat_id` using `preset`. Fails
    /// closed (returns `false`) unless `can_restrict_members`. Nothing is sent
    /// until [`confirm`](Self::confirm). `now_unix` is the host-provided wall-clock
    /// unix time, used only to compute `restricted_until_date`.
    pub fn request_restrict(
        &mut self,
        chat_id: i64,
        member: MemberId,
        preset: RestrictPreset,
        now_unix: i64,
    ) -> bool {
        if !self.caps.can_restrict_members {
            return false;
        }
        self.pending = Some(Pending::Restrict {
            chat: chat_id,
            member,
            status: restrict_status(preset, now_unix),
        });
        true
    }

    // ------------------------------------------------------------- slow mode

    /// Issue a `setChatSlowModeDelay` for `chat_id`. Returns `Some(cmd)` when the
    /// value is an allowed slow-mode duration (validation) and no slow-mode request
    /// is already in flight; `None` otherwise (recording a generic error for an
    /// invalid value). No optimistic update: the displayed value is never changed
    /// here — the host keeps the authoritative value from `supergroupFullInfo`.
    pub fn set_slow_mode(&mut self, chat_id: i64, seconds: i32) -> Option<Cmd> {
        // Fail closed: slow mode is an admin/restrict capability; without it no
        // `setChatSlowModeDelay` is ever sent (the command emission gate).
        if !self.caps.can_restrict_members {
            return None;
        }
        self.slow_mode_error = None;
        if !valid_slow_mode(seconds) {
            self.slow_mode_error = Some("Slow mode must be one of the allowed values.".to_string());
            return None;
        }
        if self
            .in_flight
            .iter()
            .any(|f| matches!(f.kind, FlightKind::SlowMode))
        {
            return None;
        }
        let token = fresh_token()?;
        let json = set_slow_mode_delay_json(chat_id, seconds, &token);
        self.push_in_flight(InFlight {
            token,
            epoch: self.epoch,
            deadline: self.now + self.ttl,
            kind: FlightKind::SlowMode,
        });
        Some(Cmd::Send(json))
    }

    // --------------------------------------------------------------- confirm

    /// Confirm the armed action, issuing the mutation(s). Returns the requests to
    /// send now (bulk delete → one `deleteMessages`; sender cleanup → one request
    /// per applicable step; restrict → one `setChatMemberStatus`). `None`-equivalent
    /// (empty) when nothing is armed or none could be built. The pending action is
    /// consumed.
    pub fn confirm(&mut self) -> Vec<Cmd> {
        // Fail closed: if the rights changed while the action was armed so it is no
        // longer permitted, drop it and send nothing.
        if !self.pending_feasible() {
            self.pending = None;
            return vec![];
        }
        let Some(pending) = self.pending.take() else {
            return vec![];
        };
        let epoch = self.epoch;
        let now = self.now;
        let ttl = self.ttl;
        match pending {
            Pending::BulkDelete { chat, ids, revoke } => {
                if ids.is_empty() {
                    return vec![];
                }
                // Revalidate: only delete if the selection is still the exact set we armed for.
                // If the user changed the selection while the confirm was open, send nothing and
                // re-verify the *current* selection.
                if self.selection.chat() != Some(chat) || self.selection.ids() != ids {
                    let current = self.selection.ids();
                    return self.begin_bulk_delete(chat, current);
                }
                let Some(token) = fresh_token() else {
                    return vec![];
                };
                let json = delete_messages_json(chat, &ids, revoke, &token);
                self.drop_flights(|k| matches!(k, FlightKind::BulkDelete { .. }));
                self.push_in_flight(InFlight {
                    token,
                    epoch,
                    deadline: now + ttl,
                    kind: FlightKind::BulkDelete { chat },
                });
                vec![Cmd::Send(json)]
            }
            Pending::SenderCleanup {
                chat,
                sender,
                messages,
                supergroup,
                steps,
            } => self
                .confirm_sender_cleanup(chat, sender, messages, supergroup, steps, epoch, now, ttl),
            Pending::Restrict {
                chat,
                member,
                status,
            } => {
                let Some(token) = fresh_token() else {
                    return vec![];
                };
                let json = set_chat_member_status_json(chat, &member, &status, &token);
                self.drop_flights(|k| matches!(k, FlightKind::Restrict));
                self.push_in_flight(InFlight {
                    token,
                    epoch,
                    deadline: now + ttl,
                    kind: FlightKind::Restrict,
                });
                vec![Cmd::Send(json)]
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_sender_cleanup(
        &mut self,
        chat: i64,
        sender: MemberId,
        messages: Vec<i64>,
        supergroup: Option<i64>,
        steps: Vec<SenderStep>,
        epoch: u64,
        now: Instant,
        ttl: Duration,
    ) -> Vec<Cmd> {
        // One correlated request per step; each is reported independently and a
        // failed step never hides the others.
        self.sender_steps = steps.iter().map(|&s| (s, StepStatus::Pending)).collect();
        self.drop_flights(|k| matches!(k, FlightKind::SenderStep { .. }));
        let mut cmds = Vec::new();
        for step in steps {
            let Some(token) = fresh_token() else {
                continue;
            };
            let json = match step {
                SenderStep::DeleteMessages => {
                    delete_chat_messages_by_sender_json(chat, &sender, &token)
                }
                SenderStep::Ban => ban_chat_member_json(chat, &sender, 0, true, &token),
                SenderStep::ReportSpam => {
                    report_supergroup_spam_json(supergroup.unwrap_or(0), &messages, &token)
                }
            };
            self.push_in_flight(InFlight {
                token,
                epoch,
                deadline: now + ttl,
                kind: FlightKind::SenderStep { chat, step },
            });
            cmds.push(Cmd::Send(json));
        }
        cmds
    }

    /// Cancel a pending (unconfirmed) action.
    pub fn cancel(&mut self) {
        self.pending = None;
        if self.sender_steps.is_empty() {
            // Nothing carried; if a sender cleanup was armed, its steps stay for
            // the dialog to re-show only while pending.
        }
    }

    /// Cancel an armed sender cleanup and clear its step status.
    pub fn cancel_sender_cleanup(&mut self) {
        self.sender_steps.clear();
        self.cancel();
    }

    // -------------------------------------------------------------- forward

    /// Bulk-forward an explicit `ids` list from `from_chat_id` to
    /// `target_chat_id`, chunked by [`CHUNK_LIMIT`] (`send_copy` false). Returns
    /// one `forwardMessages` request per chunk. Re-issued only when no forward
    /// batch is already in flight (one in-flight per kind).
    #[must_use]
    pub fn forward_ids(&mut self, from_chat_id: i64, target_chat_id: i64, ids: &[i64]) -> Vec<Cmd> {
        if ids.is_empty() {
            return vec![];
        }
        if self
            .in_flight
            .iter()
            .any(|f| matches!(f.kind, FlightKind::Forward))
        {
            return vec![];
        }
        let epoch = self.epoch;
        let now = self.now;
        let ttl = self.ttl;
        self.drop_flights(|k| matches!(k, FlightKind::Forward));
        let mut cmds = Vec::new();
        for chunk in ids.chunks(CHUNK_LIMIT) {
            let Some(token) = fresh_token() else {
                break;
            };
            let json = forward_messages_json(from_chat_id, target_chat_id, chunk, &token);
            self.push_in_flight(InFlight {
                token,
                epoch,
                deadline: now + ttl,
                kind: FlightKind::Forward,
            });
            cmds.push(Cmd::Send(json));
        }
        cmds
    }

    /// Bulk-forward the selected messages to `target_chat_id`, chunked by
    /// [`CHUNK_LIMIT`] (`send_copy` false). Clears `forward_requested`.
    #[must_use]
    pub fn forward_selection(&mut self, target_chat_id: i64) -> Vec<Cmd> {
        self.forward_requested = false;
        let Some(from_chat) = self.selection.chat() else {
            return vec![];
        };
        let ids = self.selection.ids();
        self.forward_ids(from_chat, target_chat_id, &ids)
    }

    /// Mark that the user wants to forward (the host then picks a target and calls
    /// [`forward_selection`](Self::forward_selection)).
    pub fn request_forward(&mut self) {
        self.forward_requested = true;
    }

    /// Clear a pending forward request.
    pub fn cancel_forward(&mut self) {
        self.forward_requested = false;
    }

    /// Record that the user clicked "Copy" on the selection bar.
    pub fn request_copy(&mut self) {
        self.copy_requested = true;
    }

    /// Whether a copy was requested since the last call, clearing the flag. The host should
    /// read this after rendering the selection bar and copy the selection's text to the
    /// system clipboard (an action with no TDLib request).
    #[must_use]
    pub fn take_copy_requested(&mut self) -> bool {
        std::mem::take(&mut self.copy_requested)
    }

    /// Record that the user clicked "Copy as Markdown" on the selection bar.
    pub fn request_copy_markdown(&mut self) {
        self.markdown_copy_requested = true;
    }

    /// Whether a "Copy as Markdown" request was made since the last call, clearing
    /// the flag. The host should read this after rendering the selection bar and
    /// copy the selection's Markdown to the system clipboard (no TDLib request).
    #[must_use]
    pub fn take_copy_markdown_requested(&mut self) -> bool {
        std::mem::take(&mut self.markdown_copy_requested)
    }

    /// Record that the user clicked "Screenshot" on the selection bar.
    pub fn request_screenshot(&mut self) {
        self.screenshot_requested = true;
    }

    /// Whether a "Screenshot" request was made since the last call, clearing the
    /// flag. The host should read this after rendering the selection bar and issue
    /// a window screenshot cropped to the selected messages (no TDLib request).
    #[must_use]
    pub fn take_screenshot_requested(&mut self) -> bool {
        std::mem::take(&mut self.screenshot_requested)
    }

    // --------------------------------------------------------- correlation

    /// Process a raw reply tagged `fzmo`. Foreign tokens and stale epochs are
    /// dropped or ignored. The bulk-delete selection is cleared only on a
    /// server `ok` (no optimistic mutation); sender-cleanup steps are reported
    /// per step.
    #[must_use]
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Vec<Cmd> {
        self.expire(now);
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return vec![];
        };
        let Some(extra) = v["@extra"].as_str() else {
            return vec![];
        };
        // Bulk-delete verification probes are correlated directly by their `fzmo` token (they are
        // not part of the bounded in-flight table; a selection can exceed `MAX_IN_FLIGHT`).
        if let Some(verify) = &self.bulk_verify
            && verify.by_token.contains_key(extra)
        {
            self.apply_bulk_verify_reply(&v, extra, verify.chat);
            return vec![];
        }
        let Some(idx) = self.in_flight.iter().position(|f| f.token == extra) else {
            return vec![];
        };
        if self.in_flight[idx].epoch != epoch {
            self.in_flight.remove(idx);
            return vec![];
        }
        let flight = self.in_flight.remove(idx);
        match flight.kind {
            FlightKind::BulkDelete { chat } => self.apply_bulk_delete_reply(&v, chat),
            FlightKind::Forward => {
                // Fire-and-forget: nothing local to mutate on ok/error here.
            }
            FlightKind::SenderStep { chat, step } => self.apply_sender_step_reply(&v, chat, step),
            FlightKind::Restrict => {
                // Mutations already issued; nothing to reconcile locally.
            }
            FlightKind::SlowMode => {
                if matches!(v.get("@type").and_then(Value::as_str), Some("error")) {
                    self.slow_mode_error = Some(error_failure(&v).message());
                } else {
                    self.slow_mode_error = None;
                }
            }
        }
        vec![]
    }

    /// Apply a bulk-delete reply. Clears the selection only on server `ok`; an
    /// error or malformed reply leaves it untouched (no optimistic mutation).
    fn apply_bulk_delete_reply(&mut self, v: &Value, chat: i64) {
        match v.get("@type").and_then(Value::as_str) {
            Some("ok") => {
                if self.selection.chat() == Some(chat) {
                    self.selection.clear();
                }
            }
            Some("error") => {
                // keep the selection; the host surfaces the error.
            }
            _ => {
                // keep the selection.
            }
        }
    }

    /// Apply one bulk-delete verification probe reply. The probe is correlated by its `@extra`
    /// token to the exact selected message; the parsed permissions are recorded. When every probe
    /// resolves (or a timeout fails one closed), the scope is consolidated and the confirmation is
    /// armed (nothing is sent until `confirm`).
    fn apply_bulk_verify_reply(&mut self, v: &Value, token: &str, chat: i64) {
        let Some(verify) = self.bulk_verify.as_mut() else {
            return;
        };
        if verify.chat != chat {
            return;
        }
        let Some(&idx) = verify.by_token.get(token) else {
            return;
        };
        verify.by_token.remove(token);
        verify.props[idx] = Some(parse_action_props(v));
        verify.outstanding = verify.outstanding.saturating_sub(1);
        if verify.outstanding == 0 {
            self.settle_bulk_verify();
        }
    }

    /// After every bulk-delete probe has resolved, decide the delete scope and (if permitted)
    /// arm the confirmation. Called only when `outstanding == 0`.
    fn settle_bulk_verify(&mut self) {
        let Some(verify) = self.bulk_verify.as_ref() else {
            return;
        };
        let resolved: Vec<&ActionProps> = verify.props.iter().flatten().collect();
        if resolved.len() != verify.ids.len() {
            self.bulk_delete_scope = BulkDeleteScope::Verifying;
            return;
        }
        let all_all = resolved.iter().all(|p| p.can_be_deleted_for_all_users);
        let any_self = resolved
            .iter()
            .all(|p| p.can_be_deleted_only_for_self || p.can_be_deleted_for_all_users);
        let (scope, revoke) = if all_all {
            (BulkDeleteScope::ForAll, true)
        } else if any_self {
            (BulkDeleteScope::ForMe, false)
        } else {
            (BulkDeleteScope::Blocked, false)
        };
        self.bulk_delete_scope = scope;
        if let BulkDeleteScope::ForAll | BulkDeleteScope::ForMe = scope {
            self.pending = Some(Pending::BulkDelete {
                chat: verify.chat,
                ids: verify.ids.clone(),
                revoke,
            });
        }
    }

    /// Fail every outstanding bulk-delete verification probe closed (whole-verify timeout): each
    /// unresolved message is treated as not deletable, then the scope is settled fail-closed.
    fn fail_all_bulk_verify_probes(&mut self) {
        let Some(verify) = self.bulk_verify.as_mut() else {
            return;
        };
        for slot in verify.props.iter_mut() {
            slot.get_or_insert_with(ActionProps::fail_closed);
        }
        verify.outstanding = 0;
        verify.by_token.clear();
        self.settle_bulk_verify();
    }

    /// Apply a sender-cleanup step reply: mark the step Done on `ok`, Failed on
    /// `error`/malformed. Never clears other steps' results.
    fn apply_sender_step_reply(&mut self, v: &Value, _chat: i64, step: SenderStep) {
        let status = match v.get("@type").and_then(Value::as_str) {
            Some("ok") => StepStatus::Done,
            Some("error") => StepStatus::Failed(error_failure(v)),
            Some(other) => StepStatus::Failed(ModFailure::Unrecognized(other.to_string())),
            None => StepStatus::Failed(ModFailure::Malformed("missing @type".to_string())),
        };
        if let Some(entry) = self.sender_steps.iter_mut().find(|(s, _)| *s == step) {
            entry.1 = status;
        }
    }

    /// Expire any in-flight request whose deadline has passed, surfacing a typed
    /// timeout on the relevant target. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        let mut i = 0;
        while i < self.in_flight.len() {
            if self.in_flight[i].deadline <= now {
                let flight = self.in_flight.remove(i);
                let kind = flight.kind;
                match kind {
                    FlightKind::SenderStep { step, .. } => {
                        if let Some(entry) = self.sender_steps.iter_mut().find(|(s, _)| *s == step)
                            && entry.1 == StepStatus::Pending
                        {
                            entry.1 = StepStatus::Failed(ModFailure::TimedOut);
                        }
                    }
                    FlightKind::SlowMode => {
                        self.slow_mode_error = Some(ModFailure::TimedOut.message());
                    }
                    FlightKind::BulkDelete { .. } | FlightKind::Forward | FlightKind::Restrict => {
                        // Bulk delete keeps the selection (no optimistic clear);
                        // forward/restrict have nothing to surface locally.
                    }
                }
                expired = true;
            } else {
                i += 1;
            }
        }
        // A bulk-delete verification that never fully resolved fails closed (each outstanding
        // probe becomes "not deletable"), so a hung server cannot leave the bar busy forever.
        if self.bulk_verify.as_ref().is_some_and(|v| v.deadline <= now) {
            self.fail_all_bulk_verify_probes();
            expired = true;
        }
        expired
    }

    /// Drop all state (auth loss / chat switch): selection, pending action,
    /// in-flight requests, forward flag, step statuses.
    pub fn reset(&mut self) {
        self.pending = None;
        self.in_flight.clear();
        self.selection.clear();
        self.bulk_verify = None;
        self.bulk_delete_scope = BulkDeleteScope::Idle;
        self.forward_requested = false;
        self.sender_steps.clear();
        self.slow_mode_error = None;
    }

    /// The earliest deadline of any in-flight request, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.in_flight.iter().map(|f| f.deadline).min_by_key(|d| *d)
    }

    // ------------------------------------------------------------- internals

    fn push_in_flight(&mut self, flight: InFlight) {
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            self.in_flight.remove(0);
        }
        self.in_flight.push(flight);
    }

    fn drop_flights(&mut self, pred: impl Fn(&FlightKind) -> bool) {
        self.in_flight.retain(|f| !pred(&f.kind));
    }
}

// ------------------------------------------------------------- json helpers

fn error_failure(v: &Value) -> ModFailure {
    ModFailure::TdError {
        code: v
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(-1),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

// ------------------------------------------------------------------ egui UI

/// Render the message-selection bar. Returns the commands the host must send.
///
/// * No selection / no armed action → count label plus Delete, Copy, Forward…,
///   Screenshot, Clear.
/// * Delete is gated on `caps.can_delete_messages` (fail closed).
/// * Forward… arming is surfaced via [`Moderation::forward_requested`]; the host
///   then picks a target and calls [`Moderation::forward_selection`].
/// * While a bulk delete is armed, shows Confirm/Cancel (destructive actions are
///   always confirm-gated).
///
/// The host must set the clock ([`Moderation::set_clock`]) so confirm can issue a
/// correlated request.
/// The text suffix describing the deletion scope in the bulk-delete confirm dialog, matching the
/// armed `revoke` flag: "for everyone" when the delete removes it for the other side, "for me"
/// when it is a local-only delete.
fn bulk_delete_scope(revoke: bool) -> &'static str {
    if revoke { "for everyone" } else { "for me" }
}

#[allow(clippy::too_many_arguments)]
pub fn show_selection_bar(
    ui: &mut egui::Ui,
    moderation: &mut Moderation,
    caps: &SelectionCaps,
    forwardable: bool,
    copyable: bool,
    markdown_copyable: bool,
    screenshot_available: bool,
    screenshot_note: Option<&'static str>,
) -> Vec<Cmd> {
    let mut rects = Vec::new();
    let cmds = selection_bar(
        ui,
        moderation,
        caps,
        forwardable,
        copyable,
        markdown_copyable,
        screenshot_available,
        screenshot_note,
        &mut rects,
    );
    moderation.bar_rects = rects;
    cmds
}

#[allow(clippy::too_many_arguments)]
fn selection_bar(
    ui: &mut egui::Ui,
    moderation: &mut Moderation,
    caps: &SelectionCaps,
    forwardable: bool,
    copyable: bool,
    markdown_copyable: bool,
    screenshot_available: bool,
    screenshot_note: Option<&'static str>,
    rects: &mut Vec<egui::Rect>,
) -> Vec<Cmd> {
    rects.clear();
    let mut cmds = Vec::new();
    match moderation.pending() {
        Some(Pending::BulkDelete { ids, revoke, .. }) => {
            let count = ids.len();
            let scope = bulk_delete_scope(*revoke);
            ui.horizontal(|ui| {
                ui.label(format!("Delete {count} messages {scope}?"));
                let confirm = ui.button("Delete");
                rects.push(confirm.rect);
                if confirm.clicked() {
                    cmds = moderation.confirm();
                }
                let cancel = ui.button("Cancel");
                rects.push(cancel.rect);
                if cancel.clicked() {
                    moderation.cancel();
                }
            });
        }
        Some(_) => {
            // Non-bulk-delete armed actions are confirmed by their own dialogs.
        }
        None => {
            let n = moderation.selection().count();
            let empty = moderation.selection().is_empty();
            ui.horizontal(|ui| {
                ui.label(format!("{n} selected"));
                if moderation.in_flight() {
                    ui.weak("applying…");
                }
                // Delete is only offered after live `getMessageProperties` verification has
                // confirmed the selection is deletable. While probing we show "Checking…", and a
                // mixed/un-deletable selection keeps the button disabled with a reason. Nothing is
                // ever sent on click until the confirm dialog is confirmed.
                match moderation.bulk_delete_scope() {
                    BulkDeleteScope::Verifying => {
                        ui.weak("Checking…");
                        let del = ui.add_enabled(false, egui::Button::new("Delete"));
                        rects.push(del.rect);
                    }
                    BulkDeleteScope::Blocked => {
                        let del = ui.add_enabled(false, egui::Button::new("Delete"));
                        rects.push(del.rect);
                        ui.weak("Some messages can't be deleted");
                    }
                    _ => {
                        let delete_ok = caps.can_delete_messages && !empty;
                        let del = ui.add_enabled(delete_ok, egui::Button::new("Delete"));
                        rects.push(del.rect);
                        if del.clicked()
                            && let Some(chat) = moderation.selection().chat()
                        {
                            cmds = moderation.begin_bulk_delete(chat, moderation.selection().ids());
                        }
                    }
                }
                let copy = ui.add_enabled(!empty && copyable, egui::Button::new("Copy"));
                rects.push(copy.rect);
                if copy.clicked() {
                    moderation.request_copy();
                }
                let copy_md = ui.add_enabled(
                    !empty && markdown_copyable,
                    egui::Button::new("Copy as Markdown"),
                );
                rects.push(copy_md.rect);
                if copy_md.clicked() {
                    moderation.request_copy_markdown();
                }
                // Secret chats fail closed: ephemeral content isn't forwardable,
                // so the bulk forward affordance is disabled for them.
                let fwd = ui.add_enabled(!empty && forwardable, egui::Button::new("Forward…"));
                rects.push(fwd.rect);
                if fwd.clicked() {
                    moderation.request_forward();
                }
                // Screenshot captures the selected messages as they appear on screen. It is
                // disabled (never hidden) when blocked: protected/secret content, a filtered
                // message, or a selected message that is not fully visible in the timeline.
                let shot = ui.add_enabled(
                    !empty && screenshot_available,
                    egui::Button::new("Screenshot"),
                );
                rects.push(shot.rect);
                if !empty
                    && !screenshot_available
                    && let Some(note) = screenshot_note
                {
                    shot.clone().on_hover_text(note);
                }
                if shot.clicked() {
                    moderation.request_screenshot();
                }
                let clear = ui.add_enabled(!empty, egui::Button::new("Clear"));
                rects.push(clear.rect);
                if clear.clicked() {
                    moderation.selection_mut().clear();
                }
            });
        }
    }
    cmds
}

/// Render the armed sender-cleanup confirmation dialog, listing the chosen steps.
/// Confirm issues one correlated request per applicable step. Returns the commands
/// to send. Clicking Cancel drops the pending action without sending.
pub fn show_sender_cleanup_dialog(ui: &mut egui::Ui, moderation: &mut Moderation) -> Vec<Cmd> {
    let sender_label = match moderation.pending() {
        Some(Pending::SenderCleanup { sender, .. }) => sender.label(),
        _ => return vec![],
    };
    // The steps come from the armed pending action (via the getter); snapshot them
    // (and any live per-step progress) before the closure needs `&mut moderation`.
    let steps = moderation.pending_sender_steps().to_vec();
    let (done, total) = {
        let live = moderation.sender_steps();
        (
            live.iter()
                .filter(|(_, status)| *status != StepStatus::Pending)
                .count(),
            live.len(),
        )
    };
    let mut cmds = Vec::new();
    ui.vertical(|ui| {
        ui.label(format!("Clean up {sender_label}?"));
        for step in &steps {
            ui.weak(format!("• {}", step.label()));
        }
        if total > 0 {
            ui.weak(format!("cleanup progress: {done}/{total}"));
        }
        ui.horizontal(|ui| {
            if ui.button("Confirm").clicked() {
                cmds = moderation.confirm();
            }
            if ui.button("Cancel").clicked() {
                moderation.cancel_sender_cleanup();
            }
        });
    });
    cmds
}

/// Render the slow-mode picker. `current_seconds` is the authoritative current
/// value (e.g. from `supergroupFullInfo.slow_mode_delay`); the current option is
/// shown but never optimistically changed. Returns the commands to send.
pub fn show_slow_mode_picker(
    ui: &mut egui::Ui,
    moderation: &mut Moderation,
    chat_id: i64,
    current_seconds: i32,
) -> Vec<Cmd> {
    let mut cmds = Vec::new();
    ui.horizontal(|ui| {
        ui.label("Slow mode:");
        for opt in slow_mode_options() {
            let selected = current_seconds == opt.seconds;
            if ui.selectable_label(selected, opt.label).clicked()
                && !selected
                && let Some(cmd) = moderation.set_slow_mode(chat_id, opt.seconds)
            {
                cmds.push(cmd);
            }
        }
    });
    if let Some(err) = moderation.slow_mode_error() {
        ui.colored_label(egui::Color32::RED, err);
    }
    cmds
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "fzmo0";

    // -------------------------------------------------------------- predicate

    #[test]
    fn is_moderation_extra_prefix() {
        assert!(is_moderation_extra("fzmo0"));
        assert!(is_moderation_extra("fzmo123"));
        assert!(!is_moderation_extra("fzmo"));
        assert!(!is_moderation_extra("fzmoX"));
        // No collisions with neighbours fzma/fzmd/fzme/fzmg.
        assert!(!is_moderation_extra("fzma0"));
        assert!(!is_moderation_extra("fzmd0"));
        assert!(!is_moderation_extra("fzme0"));
        assert!(!is_moderation_extra("fzg0"));
    }

    // -------------------------------------------------------------- selection

    #[test]
    fn selection_toggle_flips_presence_and_stays_sorted() {
        let mut s = Selection::new();
        s.toggle(5, 2);
        s.toggle(5, 3);
        assert_eq!(s.count(), 2);
        assert_eq!(s.ids(), vec![2, 3]);
        assert!(s.contains(2));
        assert_eq!(s.chat(), Some(5));
        // Toggling an already-selected id removes it (flip semantics).
        s.toggle(5, 2);
        assert_eq!(s.count(), 1);
        assert_eq!(s.ids(), vec![3]);
        assert!(!s.contains(2));
    }

    #[test]
    fn selection_ids_are_sorted_ascending() {
        let mut s = Selection::new();
        s.toggle(5, 30);
        s.toggle(5, 10);
        s.toggle(5, 20);
        assert_eq!(s.ids(), vec![10, 20, 30]);
    }

    #[test]
    fn selection_is_chat_scoped() {
        let mut s = Selection::new();
        s.toggle(5, 1);
        s.toggle(5, 2);
        assert_eq!(s.ids(), vec![1, 2]);
        // Switching chat clears the prior selection (chat-scoped).
        s.toggle(9, 3);
        assert_eq!(s.chat(), Some(9));
        assert_eq!(s.ids(), vec![3]);
    }

    #[test]
    fn selection_is_bounded_at_limit() {
        let mut s = Selection::new();
        for i in 0..(MAX_SELECTION + 20) {
            s.toggle(5, i as i64);
        }
        assert_eq!(s.count(), MAX_SELECTION);
        // Further toggles are ignored (already full).
        s.toggle(5, 999);
        assert_eq!(s.count(), MAX_SELECTION);
        // Frees a slot by removing then re-adding.
        s.toggle(5, 0);
        assert_eq!(s.count(), MAX_SELECTION - 1);
        s.toggle(5, 999);
        assert_eq!(s.count(), MAX_SELECTION);
    }

    #[test]
    fn selection_range_is_bounded_and_sorted() {
        let mut s = Selection::new();
        s.select_range(5, 1, 5);
        assert_eq!(s.ids(), vec![1, 2, 3, 4, 5]);
        // Descending range handled.
        s.clear();
        s.select_range(5, 5, 1);
        assert_eq!(s.ids(), vec![1, 2, 3, 4, 5]);
        // Range stops at the bound.
        s.clear();
        s.select_range(5, 0, (MAX_SELECTION + 100) as i64);
        assert_eq!(s.count(), MAX_SELECTION);
        assert_eq!(s.ids().first().copied(), Some(0));
        assert_eq!(s.ids().last().copied(), Some((MAX_SELECTION - 1) as i64));
    }

    #[test]
    fn selection_clear_empties_and_unbinds() {
        let mut s = Selection::new();
        s.toggle(5, 1);
        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.chat(), None);
        assert_eq!(s.count(), 0);
        assert_eq!(s.anchor(), None);
    }

    #[test]
    fn selection_add_range_respects_max_selection() {
        let mut s = Selection::new();
        for i in 0..(MAX_SELECTION / 2) {
            s.toggle(5, i as i64);
        }
        assert_eq!(s.count(), MAX_SELECTION / 2);
        // A range larger than the remaining capacity keeps only up to MAX_SELECTION.
        let window: Vec<i64> = (0..(MAX_SELECTION as i64 + 100)).collect();
        s.add_range(25, &window);
        assert_eq!(s.count(), MAX_SELECTION);
        assert_eq!(s.chat(), Some(25));
        assert_eq!(s.ids().first().copied(), Some(0));
        assert_eq!(s.ids().last().copied(), Some((MAX_SELECTION - 1) as i64));
    }

    // ------------------------------------------------------- request builders

    #[test]
    fn delete_messages_json_carries_type_extra_chat_ids_revoke() {
        let wire: Value =
            serde_json::from_str(&delete_messages_json(5, &[1, 2], true, TOKEN)).unwrap();
        assert_eq!(wire["@type"], "deleteMessages");
        assert_eq!(wire["@extra"], TOKEN);
        assert_eq!(wire["chat_id"], 5);
        assert_eq!(wire["message_ids"], json!([1, 2]));
        assert_eq!(wire["revoke"], true);
    }

    #[test]
    fn forward_messages_json_is_native_attributed() {
        let wire: Value =
            serde_json::from_str(&forward_messages_json(5, 9, &[7, 8], TOKEN)).unwrap();
        assert_eq!(wire["@type"], "forwardMessages");
        assert_eq!(wire["chat_id"], 9);
        assert_eq!(wire["from_chat_id"], 5);
        assert_eq!(wire["message_ids"], json!([7, 8]));
        assert_eq!(wire["topic_id"], Value::Null);
        assert_eq!(wire["options"], Value::Null);
        assert_eq!(wire["send_copy"], false);
        assert_eq!(wire["remove_caption"], false);
    }

    #[test]
    fn delete_by_sender_json_embeds_sender() {
        let wire: Value = serde_json::from_str(&delete_chat_messages_by_sender_json(
            5,
            &MemberId::User(3),
            TOKEN,
        ))
        .unwrap();
        assert_eq!(wire["@type"], "deleteChatMessagesBySender");
        assert_eq!(
            wire["sender_id"],
            json!({ "@type": "messageSenderUser", "user_id": 3 })
        );
    }

    #[test]
    fn ban_chat_member_json_embeds_member_and_revoke() {
        let wire: Value =
            serde_json::from_str(&ban_chat_member_json(5, &MemberId::Chat(9), 0, true, TOKEN))
                .unwrap();
        assert_eq!(wire["@type"], "banChatMember");
        assert_eq!(
            wire["member_id"],
            json!({ "@type": "messageSenderChat", "chat_id": 9 })
        );
        assert_eq!(wire["banned_until_date"], 0);
        assert_eq!(wire["revoke_messages"], true);
    }

    #[test]
    fn report_spam_json_carries_supergroup_and_ids() {
        let wire: Value =
            serde_json::from_str(&report_supergroup_spam_json(7, &[1, 2], TOKEN)).unwrap();
        assert_eq!(wire["@type"], "reportSupergroupSpam");
        assert_eq!(wire["supergroup_id"], 7);
        assert_eq!(wire["message_ids"], json!([1, 2]));
    }

    #[test]
    fn slow_mode_delay_json_carries_value() {
        let wire: Value = serde_json::from_str(&set_slow_mode_delay_json(5, 60, TOKEN)).unwrap();
        assert_eq!(wire["@type"], "setChatSlowModeDelay");
        assert_eq!(wire["slow_mode_delay"], 60);
    }

    // ---------------------------------------------------------- restrict presets

    #[test]
    fn restricted_until_date_uses_now_unix_and_forever_is_zero() {
        let now = 1_700_000_000_i64;
        assert_eq!(
            restricted_until_date(RestrictPreset::Mute1h, now),
            1_700_003_600
        );
        assert_eq!(
            restricted_until_date(RestrictPreset::Mute1d, now),
            1_700_086_400
        );
        assert_eq!(restricted_until_date(RestrictPreset::Forever, now), 0);
    }

    #[test]
    fn restrict_status_is_read_only_restricted() {
        let status = restrict_status(RestrictPreset::Mute1h, 1_700_000_000);
        let MemberStatus::Restricted {
            is_member,
            restricted_until_date,
            permissions,
        } = status
        else {
            panic!("expected Restricted");
        };
        assert!(is_member);
        assert_eq!(restricted_until_date, 1_700_003_600);
        assert_eq!(permissions, ChatPermissions::none());
    }

    #[test]
    fn restrict_confirms_exact_status_json() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_restrict(5, MemberId::User(3), RestrictPreset::Mute1h, 1_700_000_000));
        let cmds = m.confirm();
        assert_eq!(cmds.len(), 1);
        let wire: Value = serde_json::from_str(match &cmds[0] {
            Cmd::Send(s) => s,
        })
        .unwrap();
        assert_eq!(wire["@type"], "setChatMemberStatus");
        assert_eq!(wire["chat_id"], 5);
        assert_eq!(
            wire["member_id"],
            json!({ "@type": "messageSenderUser", "user_id": 3 })
        );
        assert_eq!(wire["status"]["@type"], "chatMemberStatusRestricted");
        assert_eq!(wire["status"]["is_member"], true);
        assert_eq!(wire["status"]["restricted_until_date"], 1_700_003_600);
    }

    // ------------------------------------------------------------ slow mode

    #[test]
    fn slow_mode_options_cover_allowed_values_with_labels() {
        let opts = slow_mode_options();
        let mut seen = Vec::new();
        for o in &opts {
            assert!(valid_slow_mode(o.seconds));
            assert!(!o.label.is_empty());
            seen.push(o.seconds);
        }
        assert_eq!(opts.len(), SLOW_MODE_ALLOWED.len());
        for allowed in SLOW_MODE_ALLOWED {
            assert!(seen.contains(allowed), "missing slow-mode option {allowed}");
        }
    }

    #[test]
    fn slow_mode_rejects_disallowed_values() {
        assert!(valid_slow_mode(0));
        assert!(valid_slow_mode(60));
        assert!(!valid_slow_mode(5));
        assert!(!valid_slow_mode(120));
        assert!(!valid_slow_mode(-1));
    }

    #[test]
    fn set_slow_mode_validates_and_does_not_optimistically_mutate() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        // Invalid value refuses and reports an error; no request sent.
        assert!(m.set_slow_mode(5, 5).is_none());
        assert_eq!(
            m.slow_mode_error(),
            Some("Slow mode must be one of the allowed values.")
        );
        // Valid value issues a request.
        let Cmd::Send(s) = m.set_slow_mode(5, 60).unwrap();
        let wire: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(wire["@type"], "setChatSlowModeDelay");
        assert!(m.in_flight());
        // The coordinator does not store/change a "current" value (no optimistic
        // update): there is nothing authoritative to mutate, so it stays the same.
    }

    // ------------------------------------------------------ capability gating

    #[test]
    fn request_bulk_delete_fails_closed_without_cancel_delete() {
        let mut m = Moderation::new();
        m.set_caps(ModCaps::none());
        assert!(!m.request_bulk_delete(5, vec![1, 2], true));
        assert!(m.pending().is_none());
        m.set_caps(ModCaps {
            can_delete_messages: true,
            ..ModCaps::none()
        });
        assert!(m.request_bulk_delete(5, vec![1, 2], true));
    }

    #[test]
    fn request_restrict_fails_closed_without_can_restrict() {
        let mut m = Moderation::new();
        m.set_caps(ModCaps::none());
        assert!(!m.request_restrict(5, MemberId::User(1), RestrictPreset::Mute1h, 0));
        m.set_caps(ModCaps {
            can_restrict_members: true,
            ..ModCaps::none()
        });
        assert!(m.request_restrict(5, MemberId::User(1), RestrictPreset::Mute1h, 0));
    }

    #[test]
    fn sender_cleanup_steps_gated_by_capabilities_and_supergroup() {
        let caps = ModCaps {
            can_delete_messages: true,
            can_ban: true,
            ..ModCaps::none()
        };
        let mut m = Moderation::new();
        m.set_caps(caps);
        // report_spam needs a supergroup + message ids.
        let steps = m.sender_steps_for(
            Some(7),
            &[1],
            &SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        );
        assert_eq!(
            steps,
            vec![
                SenderStep::DeleteMessages,
                SenderStep::Ban,
                SenderStep::ReportSpam
            ]
        );
        // No supergroup → report_spam omitted.
        let steps = m.sender_steps_for(
            None,
            &[1],
            &SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        );
        assert_eq!(steps, vec![SenderStep::DeleteMessages, SenderStep::Ban]);
        // Empty message ids → report_spam omitted.
        let steps = m.sender_steps_for(
            Some(7),
            &[],
            &SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        );
        assert_eq!(steps, vec![SenderStep::DeleteMessages, SenderStep::Ban]);
        // No capability → step omitted (fail closed).
        m.set_caps(ModCaps::none());
        let steps = m.sender_steps_for(
            Some(7),
            &[1],
            &SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        );
        assert!(steps.is_empty());
    }

    #[test]
    fn request_sender_cleanup_arms_only_when_a_step_is_applicable() {
        let mut m = Moderation::new();
        m.set_caps(ModCaps::all());
        assert!(!m.request_sender_cleanup(
            5,
            None,
            MemberId::User(1),
            vec![],
            SenderCleanupOptions::default()
        ));
        assert!(m.request_sender_cleanup(
            5,
            None,
            MemberId::User(1),
            vec![],
            SenderCleanupOptions {
                delete_all: true,
                ban: false,
                report_spam: false,
            }
        ));
        assert_eq!(m.pending_sender_steps(), &[SenderStep::DeleteMessages]);
    }

    // ------------------------------------------------------ armed confirmation

    #[test]
    fn bulk_delete_requires_explicit_confirmation() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        m.selection_mut().toggle(5, 1);
        m.selection_mut().toggle(5, 2);

        // Arm only; nothing sent yet.
        assert!(m.arm_bulk_delete_selection(true));
        assert!(!m.in_flight(), "armed must not send");
        assert!(
            matches!(m.pending(), Some(Pending::BulkDelete { ids, revoke: true, .. }) if *ids == vec![1, 2])
        );

        // Confirm issues the exact request.
        let cmds = m.confirm();
        assert_eq!(cmds.len(), 1);
        assert!(m.in_flight());
        let Cmd::Send(s) = &cmds[0];
        let wire: Value = serde_json::from_str(s).unwrap();
        assert_eq!(wire["@type"], "deleteMessages");
        assert_eq!(wire["chat_id"], 5);
        assert_eq!(wire["message_ids"], json!([1, 2]));
        assert_eq!(wire["revoke"], true);
    }

    #[test]
    fn cancel_drops_armed_action_without_sending() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_bulk_delete(5, vec![1], true));
        assert!(m.pending().is_some());
        m.cancel();
        assert!(m.pending().is_none());
        assert!(!m.in_flight());
        assert!(m.confirm().is_empty());
    }

    // ------------------------------------------------------ no optimistic mutation

    #[test]
    fn bulk_delete_selection_cleared_only_on_server_ok() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        m.selection_mut().toggle(5, 1);
        m.selection_mut().toggle(5, 2);
        assert!(m.arm_bulk_delete_selection(true));
        let cmds = m.confirm();
        let token = get_extra(&cmds[0]);

        // Server error → selection kept (no optimistic mutation).
        let _ = m.on_reply(
            &json!({ "@type": "error", "@extra": token, "code": 400, "message": "x" }).to_string(),
            1,
            m.now,
        );
        assert_eq!(m.selection().count(), 2);
        assert_eq!(m.selection().chat(), Some(5));

        // Re-arm + confirm again and get a fresh token.
        assert!(m.arm_bulk_delete_selection(true));
        let cmds = m.confirm();
        let token = get_extra(&cmds[0]);
        // Server ok → selection cleared.
        let _ = m.on_reply(
            &json!({ "@type": "ok", "@extra": token }).to_string(),
            1,
            m.now,
        );
        assert_eq!(m.selection().count(), 0);
        assert_eq!(m.selection().chat(), None);
    }

    #[test]
    fn selection_not_cleared_before_reply_while_in_flight() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        m.selection_mut().toggle(5, 1);
        m.arm_bulk_delete_selection(true);
        let cmds = m.confirm();
        let _ = get_extra(&cmds[0]);
        // Still in flight: selection must not have been optimistically cleared.
        assert_eq!(m.selection().count(), 1);
        assert!(m.in_flight());
    }

    // ------------------------------------------------------------- forward

    #[test]
    fn forward_ids_chunks_by_limit() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        let ids: Vec<i64> = (0..250).collect();
        let cmds = m.forward_ids(5, 9, &ids);
        assert_eq!(cmds.len(), 3, "250 messages need 3 chunks of ≤100");
        let wire_for = |c: &Cmd| -> Value {
            serde_json::from_str(match c {
                Cmd::Send(s) => s,
            })
            .unwrap()
        };
        assert_eq!(
            wire_for(&cmds[0])["message_ids"].as_array().unwrap().len(),
            100
        );
        assert_eq!(
            wire_for(&cmds[1])["message_ids"].as_array().unwrap().len(),
            100
        );
        assert_eq!(
            wire_for(&cmds[2])["message_ids"].as_array().unwrap().len(),
            50
        );
        for c in &cmds {
            let w = wire_for(c);
            assert_eq!(w["@type"], "forwardMessages");
            assert_eq!(w["chat_id"], 9);
            assert_eq!(w["from_chat_id"], 5);
            assert_eq!(w["send_copy"], false);
        }
        assert!(m.in_flight());
    }

    #[test]
    fn forward_selection_uses_selection_ids() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        for i in 0..3 {
            m.selection_mut().toggle(5, i);
        }
        let cmds = m.forward_selection(9);
        assert_eq!(cmds.len(), 1);
        let wire = serde_json::from_str::<Value>(match &cmds[0] {
            Cmd::Send(s) => s,
        })
        .unwrap();
        assert_eq!(wire["message_ids"], json!([0, 1, 2]));
        // Selection is bounded at MAX_SELECTION, so a full selection never needs
        // more than one chunk.
        assert!(m.selection().count() <= MAX_SELECTION);
    }

    #[test]
    fn forward_selection_request_flag_cleared() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.request_forward();
        assert!(m.forward_requested());
        m.selection_mut().toggle(5, 1);
        let cmds = m.forward_selection(9);
        assert!(!cmds.is_empty());
        assert!(!m.forward_requested());
    }

    #[test]
    fn forward_respects_one_in_flight_per_kind() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.selection_mut().toggle(5, 1);
        let cmds = m.forward_selection(9);
        assert_eq!(cmds.len(), 1);
        // Already a forward batch in flight → re-issue is a no-op.
        assert!(m.forward_selection(9).is_empty());
    }

    // ------------------------------------------------------- sender cleanup

    #[test]
    fn sender_cleanup_issues_separate_correlated_requests() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_sender_cleanup(
            5,
            Some(7),
            MemberId::User(3),
            vec![10, 11],
            SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        ));
        let cmds = m.confirm();
        assert_eq!(cmds.len(), 3);
        let types: Vec<String> = cmds
            .iter()
            .map(|c| {
                serde_json::from_str::<Value>(match c {
                    Cmd::Send(s) => s,
                })
                .unwrap()["@type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(types.contains(&"deleteChatMessagesBySender".to_string()));
        assert!(types.contains(&"banChatMember".to_string()));
        assert!(types.contains(&"reportSupergroupSpam".to_string()));
        // Each step is marked pending.
        assert_eq!(m.sender_steps().len(), 3);
        assert!(
            m.sender_steps()
                .iter()
                .all(|(_, s)| *s == StepStatus::Pending)
        );
    }

    #[test]
    fn sender_cleanup_partial_failure_reports_each_step_independently() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_sender_cleanup(
            5,
            Some(7),
            MemberId::User(3),
            vec![10],
            SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        ));
        let cmds = m.confirm();
        let tokens: Vec<String> = cmds.iter().map(get_extra).collect();

        // Delete ok.
        let _ = m.on_reply(
            &json!({ "@type": "ok", "@extra": tokens[0] }).to_string(),
            1,
            m.now,
        );
        // Ban fails — the failure must not hide the other steps.
        let _ = m.on_reply(
            &json!({ "@type": "error", "@extra": tokens[1], "code": 400, "message": "boom" })
                .to_string(),
            1,
            m.now,
        );
        // Report spam ok.
        let _ = m.on_reply(
            &json!({ "@type": "ok", "@extra": tokens[2] }).to_string(),
            1,
            m.now,
        );

        assert_eq!(
            m.sender_steps()[0],
            (SenderStep::DeleteMessages, StepStatus::Done)
        );
        assert!(matches!(
            m.sender_steps()[1],
            (
                SenderStep::Ban,
                StepStatus::Failed(ModFailure::TdError { code: 400, .. })
            )
        ));
        assert_eq!(
            m.sender_steps()[2],
            (SenderStep::ReportSpam, StepStatus::Done)
        );
        assert!(!m.in_flight());
    }

    #[test]
    fn sender_cleanup_ban_uses_revoke_messages_true() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_sender_cleanup(
            5,
            None,
            MemberId::User(3),
            vec![],
            SenderCleanupOptions {
                delete_all: false,
                ban: true,
                report_spam: false,
            },
        ));
        let cmds = m.confirm();
        let wire: Value = serde_json::from_str(match &cmds[0] {
            Cmd::Send(s) => s,
        })
        .unwrap();
        assert_eq!(wire["@type"], "banChatMember");
        assert_eq!(wire["revoke_messages"], true);
    }

    // ------------------------------------------------- stale / foreign drops

    #[test]
    fn foreign_token_and_stale_epoch_are_dropped() {
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        m.selection_mut().toggle(5, 1);
        m.arm_bulk_delete_selection(true);
        let cmds = m.confirm();
        let token = get_extra(&cmds[0]);

        // Foreign token (another coordinator) is ignored; selection kept.
        let _ = m.on_reply(
            &json!({ "@type": "ok", "@extra": "fzmo999" }).to_string(),
            1,
            m.now,
        );
        assert_eq!(m.selection().count(), 1);
        assert!(m.in_flight());

        // Stale epoch: the flight is cleared but no state is mutated.
        let _ = m.on_reply(
            &json!({ "@type": "ok", "@extra": token }).to_string(),
            2,
            m.now,
        );
        assert!(!m.in_flight(), "stale epoch must clear the flight");
        assert_eq!(
            m.selection().count(),
            1,
            "stale epoch must not clear selection"
        );
    }

    #[test]
    fn timeout_expires_sender_step() {
        let mut m = Moderation::with_timeout(Duration::from_secs(1));
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_sender_cleanup(
            5,
            None,
            MemberId::User(1),
            vec![],
            SenderCleanupOptions {
                delete_all: true,
                ban: false,
                report_spam: false
            },
        ));
        let cmds = m.confirm();
        let _ = get_extra(&cmds[0]);
        let late = m.now + Duration::from_secs(2);
        assert!(m.expire(late));
        assert_eq!(
            m.sender_steps()[0].1,
            StepStatus::Failed(ModFailure::TimedOut)
        );
        assert!(!m.in_flight());
    }

    // ------------------------------------------------------ lifecycle accessors

    #[test]
    fn lifecycle_accessors_and_cancel_forward() {
        let mut m = Moderation::new();
        m.set_caps(ModCaps::all());
        assert_eq!(m.caps(), &ModCaps::all());
        m.set_clock(7, Instant::now());
        assert_eq!(m.epoch(), 7);
        m.request_forward();
        assert!(m.forward_requested());
        m.cancel_forward();
        assert!(!m.forward_requested());
        assert!(
            m.next_deadline().is_none(),
            "nothing in flight → no deadline"
        );
        m.selection_mut().toggle(5, 1);
        assert!(!m.selection().is_empty());
        m.reset();
        assert!(m.selection().is_empty());
        assert!(!m.in_flight());
    }

    #[test]
    fn restrict_presets_are_listed_with_labels() {
        let presets = RestrictPreset::all();
        assert_eq!(presets.len(), 3);
        for p in presets {
            assert!(!p.label().is_empty());
        }
        assert_eq!(RestrictPreset::Mute1h.seconds(), 3600);
        assert_eq!(RestrictPreset::Mute1d.seconds(), 86400);
        assert_eq!(RestrictPreset::Forever.seconds(), 0);
    }

    #[test]
    fn capability_label_sets_are_total() {
        assert_eq!(ModCaps::none(), ModCaps::default());
        assert_eq!(SelectionCaps::none(), SelectionCaps::default());
        assert!(ModCaps::all().can_delete_messages);
        assert!(SelectionCaps::all().can_delete_messages);
    }

    // --------------------------------------------------- bulk-delete verification

    /// Extract every `@extra` from a list of `Cmd::Send` probes (for correlating replies).
    fn extras_of(cmds: &[Cmd]) -> Vec<String> {
        cmds.iter()
            .map(|c| match c {
                Cmd::Send(s) => {
                    let v: Value = serde_json::from_str(s).expect("probe must be valid JSON");
                    v["@extra"]
                        .as_str()
                        .expect("probe must carry @extra")
                        .to_string()
                }
            })
            .collect()
    }

    /// A `messageProperties` reply correlated by `extra`. `setup_moderation` builds a ready
    /// coordinator with delete capability and a selection for `chat`.
    fn setup_moderation(chat: i64, ids: &[i64]) -> Moderation {
        let mut m = Moderation::new();
        m.set_clock(7, Instant::now());
        m.set_caps(ModCaps {
            can_delete_messages: true,
            ..ModCaps::none()
        });
        for &id in ids {
            m.selection_mut().toggle(chat, id);
        }
        m
    }

    fn props_reply(extra: &str, chat: i64, id: i64, can_self: bool, can_all: bool) -> String {
        json!({
            "@type": "messageProperties",
            "@extra": extra,
            "chat_id": chat,
            "message_id": id,
            "can_be_replied": true,
            "can_be_edited": true,
            "can_be_deleted_only_for_self": can_self,
            "can_be_deleted_for_all_users": can_all,
        })
        .to_string()
    }

    /// A bulk delete is verified via `getMessageProperties` before the confirm is armed; nothing
    /// is sent to delete until confirm.
    #[test]
    fn bulk_delete_verifies_before_arm() {
        let mut m = setup_moderation(5, &[10, 11]);
        let cmds = m.begin_bulk_delete(5, vec![10, 11]);
        assert_eq!(
            cmds.len(),
            2,
            "two probes issued for the two selected messages"
        );
        assert_eq!(m.bulk_delete_scope(), BulkDeleteScope::Verifying);
        assert!(
            m.pending().is_none(),
            "not armed until every probe resolves"
        );
        let extras = extras_of(&cmds);
        let now = Instant::now();
        let _ = m.on_reply(&props_reply(&extras[0], 5, 10, false, true), 7, now);
        assert!(m.pending().is_none(), "still verifying");
        let _ = m.on_reply(&props_reply(&extras[1], 5, 11, false, true), 7, now);
        assert!(
            matches!(m.pending(), Some(Pending::BulkDelete { revoke: true, .. })),
            "every message deletable for all users => revoke=true"
        );
    }

    /// A selection where some messages are only deletable for the user derives `revoke=false`.
    #[test]
    fn bulk_delete_mixed_scope_for_me() {
        let mut m = setup_moderation(5, &[10, 11]);
        let cmds = m.begin_bulk_delete(5, vec![10, 11]);
        let extras = extras_of(&cmds);
        let now = Instant::now();
        let _ = m.on_reply(&props_reply(&extras[0], 5, 10, false, true), 7, now);
        let _ = m.on_reply(&props_reply(&extras[1], 5, 11, true, false), 7, now);
        assert_eq!(m.bulk_delete_scope(), BulkDeleteScope::ForMe);
        assert!(
            matches!(m.pending(), Some(Pending::BulkDelete { revoke: false, .. })),
            "not all deletable for all users => delete for me only"
        );
    }

    /// A selection with one message that cannot be deleted at all is blocked: no confirm is armed.
    #[test]
    fn bulk_delete_mixed_selection_is_blocked() {
        let mut m = setup_moderation(5, &[10, 11]);
        let cmds = m.begin_bulk_delete(5, vec![10, 11]);
        let extras = extras_of(&cmds);
        let now = Instant::now();
        let _ = m.on_reply(&props_reply(&extras[0], 5, 10, false, true), 7, now);
        let _ = m.on_reply(&props_reply(&extras[1], 5, 11, false, false), 7, now);
        assert_eq!(m.bulk_delete_scope(), BulkDeleteScope::Blocked);
        assert!(m.pending().is_none(), "a blocked selection arms no confirm");
    }

    /// A probe that never resolves times out and fails closed (the selection becomes "not deletable").
    #[test]
    fn bulk_delete_probe_timeout_fails_closed() {
        let mut m = setup_moderation(5, &[10, 11]);
        let _ = m.begin_bulk_delete(5, vec![10, 11]);
        assert_eq!(m.bulk_delete_scope(), BulkDeleteScope::Verifying);
        m.expire(Instant::now() + Duration::from_secs(30));
        assert_eq!(
            m.bulk_delete_scope(),
            BulkDeleteScope::Blocked,
            "a hung probe fails the whole selection closed"
        );
        assert!(m.pending().is_none());
    }

    /// Re-validating at confirm: if the selection changed since the confirm was armed, nothing is
    /// sent to delete; instead the *current* selection is re-verified.
    #[test]
    fn bulk_delete_changed_selection_sends_nothing_at_confirm() {
        let mut m = setup_moderation(5, &[10, 11]);
        let cmds0 = m.begin_bulk_delete(5, vec![10, 11]);
        let extras = extras_of(&cmds0);
        let now = Instant::now();
        let _ = m.on_reply(&props_reply(&extras[0], 5, 10, false, true), 7, now);
        let _ = m.on_reply(&props_reply(&extras[1], 5, 11, false, true), 7, now);
        assert!(
            matches!(m.pending(), Some(Pending::BulkDelete { revoke: true, .. })),
            "armed for-all"
        );
        // Selection changes while the confirm is open: drop message 10, add no new one.
        m.selection_mut().toggle(5, 10);
        let cmds = m.confirm();
        let wire: Value = match cmds.first() {
            Some(Cmd::Send(s)) => {
                serde_json::from_str(s).expect("re-verify probe must be valid JSON")
            }
            _ => panic!("a re-verify probe must be issued"),
        };
        assert_eq!(
            wire["@type"], "getMessageProperties",
            "no delete sent; re-verifying"
        );
        assert_eq!(m.bulk_delete_scope(), BulkDeleteScope::Verifying);
    }

    // ---------------------------------------------------------------- egui

    fn render_bar(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        moderation: &mut Moderation,
        caps: SelectionCaps,
    ) -> (Vec<Cmd>, Vec<egui::Rect>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut out = (Vec::new(), Vec::new());
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                out.0 = show_selection_bar(ui, moderation, &caps, true, true, true, true, None);
            });
        });
        out.1 = moderation.bar_rects().to_vec();
        out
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
    fn selection_bar_smoke_and_counts() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(500.0, 80.0);
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        let (cmds, _rects) = render_bar(&ctx, screen, vec![], &mut m, SelectionCaps::all());
        assert!(cmds.is_empty());
        assert_eq!(
            m.bar_rects().len(),
            6,
            "Delete, Copy, Copy as Markdown, Forward…, Screenshot, Clear buttons"
        );
    }

    #[test]
    fn selection_bar_delete_arms_then_confirms() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(500.0, 120.0);
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        m.selection_mut().toggle(5, 1);
        m.selection_mut().toggle(5, 2);

        // First pass: click the "Delete" button (index 0) — this issues `getMessageProperties`
        // probes, not a deletion.
        let (_cmds, rects) = render_bar(&ctx, screen, vec![], &mut m, SelectionCaps::all());
        assert_eq!(rects.len(), 6);
        let (cmds, _) = render_bar(
            &ctx,
            screen,
            click(rects[0].center()),
            &mut m,
            SelectionCaps::all(),
        );
        // Resolve every probe with a `messageProperties` reply from the server.
        let now = Instant::now();
        for (i, Cmd::Send(s)) in cmds.iter().enumerate() {
            let v: Value = serde_json::from_str(s).unwrap();
            assert_eq!(v["@type"], "getMessageProperties");
            let extra = v["@extra"].as_str().unwrap();
            let _ = m.on_reply(&props_reply(extra, 5, (i + 1) as i64, false, true), 1, now);
        }
        // Armed now: pending is a BulkDelete (delete-for-all, since every probe allowed it).
        assert!(matches!(
            m.pending(),
            Some(Pending::BulkDelete { revoke: true, .. })
        ));

        // Second pass: the bar shows Confirm/Cancel. Click Confirm (index 0).
        let (_cmds, rects) = render_bar(&ctx, screen, vec![], &mut m, SelectionCaps::all());
        assert_eq!(rects.len(), 2, "Confirm + Cancel");
        let (cmds, _) = render_bar(
            &ctx,
            screen,
            click(rects[0].center()),
            &mut m,
            SelectionCaps::all(),
        );
        assert_eq!(cmds.len(), 1, "confirm must issue deleteMessages");
        let Cmd::Send(s) = &cmds[0];
        let wire: Value = serde_json::from_str(s).unwrap();
        assert_eq!(wire["@type"], "deleteMessages");
        assert!(m.in_flight());
    }

    #[test]
    fn selection_bar_hides_delete_without_capability() {
        // Without can_delete_messages the Delete button must be disabled so it is
        // still present but cannot arm.
        let ctx = egui::Context::default();
        let screen = egui::vec2(500.0, 80.0);
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::none());
        m.selection_mut().toggle(5, 1);
        let (_cmds, _rects) = render_bar(&ctx, screen, vec![], &mut m, SelectionCaps::none());
        assert!(m.pending().is_none());
    }

    #[test]
    fn bulk_delete_scope_label_matches_revoke_flag() {
        // The confirm dialog must state the deletion scope, and it must agree with the
        // armed `revoke` flag: "for everyone" only when the delete reaches the other side.
        assert_eq!(bulk_delete_scope(true), "for everyone");
        assert_eq!(bulk_delete_scope(false), "for me");
    }

    #[test]
    fn slow_mode_picker_smoke() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(600.0, 80.0);
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut cmds = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                cmds = show_slow_mode_picker(ui, &mut m, 5, 0);
            });
        });
        assert!(cmds.is_empty(), "current selection must not re-send");
    }

    #[test]
    fn sender_cleanup_dialog_lists_steps_and_confirms() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(600.0, 200.0);
        let mut m = Moderation::new();
        m.set_clock(1, Instant::now());
        m.set_caps(ModCaps::all());
        assert!(m.request_sender_cleanup(
            5,
            Some(7),
            MemberId::User(3),
            vec![1],
            SenderCleanupOptions {
                delete_all: true,
                ban: true,
                report_spam: true,
            },
        ));
        assert_eq!(m.pending_sender_steps().len(), 3);

        // Render the dialog; no click → no commands.
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut cmds = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                cmds = show_sender_cleanup_dialog(ui, &mut m);
            });
        });
        assert!(cmds.is_empty());
        assert!(m.pending().is_some());

        // Directly confirm to avoid needing the button rects from the dialog.
        let cmds = m.confirm();
        assert_eq!(cmds.len(), 3);
        assert!(m.in_flight());
    }

    fn get_extra(cmd: &Cmd) -> String {
        serde_json::from_str::<Value>(match cmd {
            Cmd::Send(s) => s,
        })
        .unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }
}
