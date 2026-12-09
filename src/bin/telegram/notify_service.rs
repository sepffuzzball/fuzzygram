//! Background notification service (`fznotify`) that decides and dispatches
//! desktop notifications off the UI thread.
//!
//! eframe 0.33 has no logic-only hook: [`eframe::App::update`] runs only on a
//! redraw, and repaint requests can be ignored while the window is hidden or
//! minimized. Today's notification lane is driven on the UI thread, so it stops
//! when the window is hidden. This module moves the *decision* plus the
//! *dispatch* (badge counter, synthesized sound, desktop toast) onto a
//! dedicated worker thread, fed directly from the per-account `tdlib` worker
//! threads, so a message still notifies even when [`eframe::App::update`] never
//! runs again.
//!
//! The tap is installed on each [`crate::telegram::client::TdClient`] *before*
//! any event can arrive; the client worker calls the pure
//! [`notify_input`] on every parsed [`TgEvent`] and, when it yields a
//! [`NotifyInput`], sends it through an unbounded std mpsc channel to this
//! service. The send never blocks and never panics if the service is gone.
//!
//! The decision rule is the pure [`decide`] function: it takes the recorded
//! [`NotifyInput::NewMessage`], the service's per-slot cache (chat titles /
//! user ids / notification settings, user display names), the published
//! [`NotifyPrefs`] snapshot, the [`UiPresence`], the per-slot
//! [`NotifySlot`] account snapshot, the shared [`PrivacyPrefs`], and a clock,
//! and returns a [`NotifyDecision`]. It reuses [`NotificationPolicy`],
//! [`compose_toast`], [`mask_spoiler_spans`] and [`friendly_label`] verbatim;
//! nothing is re-implemented.
//!
//! Shared state is written by the UI and read by the service, each behind its
//! own [`Mutex`]. Guards are held only to copy/clone a value, never across a
//! call that may lock the same mutex, so there is no lock-order hazard. Every
//! lock is poison-safe.
//!
//! No chat id, title, name, message text, alias or path is ever logged here.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crate::telegram::chat_mute::ChatNotificationSettings;
use crate::telegram::desktop_notify::{
    DbusToasts, ToastAction, ToastInput, ToastRequest, ToastSink, ToastTarget, coalesce_key,
    compose_toast,
};
use crate::telegram::filters::{CompiledAlerts, CompiledFilters, FilterVerdict};
use crate::telegram::model::{
    AuthState, ChatKind, ChatUpdate, ContentKind, NotificationBody, NotificationGroupKind,
    NotificationItem, TgEvent,
};
use crate::telegram::notifications::{NotificationPolicy, Notifier, SoundPlayer};
use crate::telegram::notify_scope::{NotifyScope, ScopeMute};
use crate::telegram::privacy_prefs::PrivacyPrefs;
use crate::telegram::rich_text::{TextEntity, mask_spoiler_spans};
use crate::telegram::session::friendly_label;
use crate::telegram::streamer::display_name as streamer_display_name;

/// The channel carrying (account slot, notification input) from each client
/// worker to the service. Sends are always non-blocking; a dead service never
/// causes a panic.
pub type NotifyTap = std::sync::mpsc::Sender<(u32, NotifyInput)>;

/// A poison-safe lock helper: if a thread panicked while holding `m`, reuse its
/// data rather than propagating the poison.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A sink that can issue a raw JSON command to a per-account client, used by the
/// notification service to drive `viewMessages`/`sendMessage` off the UI thread.
/// A slot without a registered handle simply has no sink, so commands are
/// dropped. Implemented by the client command handle (see `client.rs`).
pub trait TdCommandSink: Send + Sync {
    /// Send `json` as a TDLib request on the client's command queue.
    fn send_json(&self, json: String);
}

/// A request the background notification service pushes to the UI thread, read
/// once per frame by the host.
#[derive(Debug, Clone, PartialEq)]
pub enum UiRequest {
    /// Open a chat on the given account slot. When `focus_composer` is set, the
    /// chat is opened with the composer focused (for a non-inline reply).
    OpenChat {
        slot: u32,
        chat_id: i64,
        focus_composer: bool,
    },
}

/// The bound on the service -> UI request queue (drop oldest when full).
const MAX_UI_QUEUE: usize = 16;

// ------------------------------------------------------------------ inputs

/// Notification-relevant data extracted on the client worker thread by the pure
/// [`notify_input`]. Owned, never a reference into a [`TgEvent`], so no clone
/// of a message is required.
#[derive(Debug, Clone, PartialEq)]
pub enum NotifyInput {
    /// A confirmed, non-pending new message (incoming or outgoing).
    NewMessage {
        chat_id: i64,
        /// The message id, used to dedupe against a later group notification.
        message_id: i64,
        is_outgoing: bool,
        content_kind: ContentKind,
        /// Raw message text (or media label), used for filter/keyword matching.
        text: String,
        /// Rich-text entities (for spoiler masking of the toast body).
        entities: Vec<TextEntity>,
        /// Sender user id, when the sender is a plain user.
        sender: Option<i64>,
        /// Sender chat id, when the sender is a `messageSenderChat`.
        sender_chat: Option<i64>,
        /// Forum topic id, when the message is inside a forum topic.
        topic_id: Option<i32>,
    },
    /// A TDLib notification group. TDLib has already applied account/chat mute
    /// rules; the service drives toasts/sounds/badges directly from this.
    NotificationGroup {
        group_id: i32,
        kind: NotificationGroupKind,
        chat_id: i64,
        settings_chat_id: i64,
        sound_id: i64,
        total_count: i32,
        added: Vec<NotificationItem>,
        removed: Vec<i32>,
    },
    /// TDLib's authoritative active-notification-group list. Only records group
    /// state; never raises or closes toasts/sounds/badges itself.
    ActiveNotifications { groups: Vec<(i32, i64, Vec<i32>)> },
    /// A full chat object arrived (`updateNewChat` or a `chat` reply).
    ChatAdded {
        chat_id: i64,
        title: String,
        user_id: Option<i64>,
        is_group: bool,
        notification_settings: Option<ChatNotificationSettings>,
        /// The account-level notification scope the chat belongs to (private /
        /// group / channel), used only when the chat inherits the scope default.
        scope: NotifyScope,
    },
    /// A chat title changed (`updateChatTitle`).
    ChatTitleChanged { chat_id: i64, title: String },
    /// A chat's notification settings changed (`updateChatNotificationSettings`).
    ChatSettingsChanged {
        chat_id: i64,
        settings: ChatNotificationSettings,
    },
    /// A user name changed (`updateUser` or a `user` reply).
    UserNameChanged { user_id: i64, name: String },
    /// A resolved toast action, forwarded from the desktop worker when the user
    /// clicks a toast, or enters an inline reply.
    ToastAction {
        target: ToastTarget,
        action: ToastAction,
    },
    /// The account logged out / authorization closed; drop the slot cache and
    /// command handle.
    AuthClosed,
    /// Explicitly forget a slot's cache and command handle (account removed).
    /// Sent by the host.
    ForgetSlot,
}

/// Extract a [`NotifyInput`] from a parsed [`TgEvent`], or `None` when the
/// event carries nothing the notification lane needs. Pure and side-effect
/// free; never blocks.
#[must_use]
pub fn notify_input(ev: &TgEvent) -> Option<NotifyInput> {
    match ev {
        TgEvent::NewMessage(m) => Some(NotifyInput::NewMessage {
            chat_id: m.chat_id,
            message_id: m.id,
            is_outgoing: m.is_outgoing,
            content_kind: m.content_kind,
            text: m.text.clone(),
            entities: m.entities.clone(),
            sender: m.sender,
            sender_chat: m.sender_chat,
            topic_id: m.topic_id,
        }),
        TgEvent::NotificationGroup {
            group_id,
            kind,
            chat_id,
            settings_chat_id,
            sound_id,
            total_count,
            added,
            removed,
        } => Some(NotifyInput::NotificationGroup {
            group_id: *group_id,
            kind: *kind,
            chat_id: *chat_id,
            settings_chat_id: *settings_chat_id,
            sound_id: *sound_id,
            total_count: *total_count,
            added: added.clone(),
            removed: removed.clone(),
        }),
        TgEvent::ActiveNotifications { groups } => Some(NotifyInput::ActiveNotifications {
            groups: groups.clone(),
        }),
        TgEvent::Chat(update) => match update {
            ChatUpdate::Full(c) => Some(NotifyInput::ChatAdded {
                chat_id: c.id,
                title: c.title.clone(),
                user_id: c.user_id,
                is_group: matches!(
                    c.kind,
                    ChatKind::BasicGroup | ChatKind::Supergroup { is_channel: false }
                ),
                notification_settings: c.notification_settings.clone(),
                scope: NotifyScope::from_chat_kind(&c.kind),
            }),
            ChatUpdate::Title { chat_id, title } => Some(NotifyInput::ChatTitleChanged {
                chat_id: *chat_id,
                title: title.clone(),
            }),
            ChatUpdate::NotificationSettings { chat_id, settings } => {
                Some(NotifyInput::ChatSettingsChanged {
                    chat_id: *chat_id,
                    settings: settings.clone(),
                })
            }
            _ => None,
        },
        TgEvent::User { user_id, info } => Some(NotifyInput::UserNameChanged {
            user_id: *user_id,
            name: info.name.clone(),
        }),
        TgEvent::Auth(AuthState::Closed, _) => Some(NotifyInput::AuthClosed),
        _ => None,
    }
}

// ------------------------------------------------------------------ shared state

/// The UI-side presence snapshot published every frame, read by the service.
///
/// Hidden or minimized counts as *not* focused: see [`UiPresence::focused`].
#[derive(Debug, Clone, Copy)]
pub struct UiPresence {
    /// Whether the OS reported keyboard focus to the window.
    pub app_focused: bool,
    /// Whether the window is currently shown (not hidden to tray / minimized).
    pub window_visible: bool,
    /// Whether the OS reported the window minimized.
    pub minimized: bool,
    /// The currently active account slot.
    pub active_slot: u32,
    /// The chat open on the active account, if any.
    pub open_chat_id: Option<i64>,
}

impl UiPresence {
    /// The effective focused state used by the notification policy: the window
    /// must be visible, focused, *and* not minimized to count as "the user is
    /// looking at it".
    #[must_use]
    pub fn focused(&self) -> bool {
        self.app_focused && self.window_visible && !self.minimized
    }
}

/// The presence snapshot after the window is hidden (to tray or minimized):
/// both the focus and the visibility are cleared, so a hidden window is never
/// treated as "the user is looking at it" by the notification policy. Pure;
/// the `minimized`/`active_slot`/`open_chat_id` fields are preserved so a
/// later show can restore a faithful snapshot.
#[must_use]
pub fn presence_after_hide(p: UiPresence) -> UiPresence {
    UiPresence {
        app_focused: false,
        window_visible: false,
        minimized: p.minimized,
        active_slot: p.active_slot,
        open_chat_id: p.open_chat_id,
    }
}

/// A per-slot snapshot of the user's account notification settings (mute and
/// sound), read from the registry by the host and published to the service.
#[derive(Debug, Clone)]
pub struct NotifySlot {
    /// The account slot this snapshot is for.
    pub slot: u32,
    /// Whether this account's notifications are muted.
    pub notify_muted: bool,
    /// The sound id for this account, if any (None/unknown means silent).
    pub sound: Option<String>,
}

impl NotifySlot {
    /// An empty (unmuted, silent) snapshot for `slot`, used before the host
    /// publishes a real one.
    #[must_use]
    pub fn silent(slot: u32) -> Self {
        Self {
            slot,
            notify_muted: false,
            sound: None,
        }
    }
}

/// A per-slot snapshot of the notification decision inputs that only change
/// rarely. Built by the session and published to the service only when one of
/// the inputs actually changes (the host compares for equality before
/// replacing, so the service never sees a fresh Arc unless the content moved).
#[derive(Clone, PartialEq)]
pub struct NotifyPrefs {
    /// The account slot string used for scope/alias keys.
    pub slot: String,
    /// The local aliases keyed `"{slot}:{user_id}"`.
    pub aliases: BTreeMap<String, String>,
    /// The compiled filter rules (only enabled rules).
    pub compiled_filters: CompiledFilters,
    /// The compiled keyword alerts (only enabled alerts).
    pub compiled_alerts: CompiledAlerts,
    /// The locally-hidden chat ids.
    pub hidden_chats: HashSet<i64>,
    /// The account-level notification mute triple per scope, used only when a chat
    /// inherits the account default (`use_default_mute_for`). Each scope reads as
    /// muted only when the corresponding `scopeNotificationSettings.mute_for > 0`.
    pub scope_muted: ScopeMute,
}

/// Shared state written by the UI and read by the notification service. Each
/// field is behind its own `Mutex`; guards are never held across a call that
/// may lock the same mutex.
pub struct SharedState {
    pub presence: Mutex<UiPresence>,
    pub prefs: Mutex<HashMap<u32, Arc<NotifyPrefs>>>,
    pub privacy: Mutex<Arc<PrivacyPrefs>>,
    pub slots: Mutex<HashMap<u32, NotifySlot>>,
    pub notifier: Mutex<Notifier>,
    pub sink: Mutex<Box<dyn ToastSink>>,
    pub player: Mutex<Box<dyn SoundPlayer>>,
    /// Per-slot raw JSON command sinks, used by the service to drive
    /// `viewMessages`/`sendMessage` off the UI thread. Registered when a client
    /// is created and removed on `ForgetSlot`/`AuthClosed`/teardown.
    pub cmd_sinks: Mutex<HashMap<u32, Arc<dyn TdCommandSink>>>,
    /// A bounded service -> UI request queue (see [`UiRequest`]).
    pub ui_requests: Mutex<VecDeque<UiRequest>>,
    /// Monotonic count of inputs the service has processed (any variant). Used by
    /// tests to await deterministic completion; never observed by the UI.
    pub processed: Mutex<u64>,
}

impl SharedState {
    /// An empty shared state (no presence, no prefs, default privacy, a real
    /// toast sink and a real sound player).
    #[must_use]
    pub fn new() -> Self {
        Self {
            presence: Mutex::new(UiPresence {
                app_focused: false,
                window_visible: true,
                minimized: false,
                active_slot: 0,
                open_chat_id: None,
            }),
            prefs: Mutex::new(HashMap::new()),
            privacy: Mutex::new(Arc::new(PrivacyPrefs::default())),
            slots: Mutex::new(HashMap::new()),
            notifier: Mutex::new(Notifier::new()),
            sink: Mutex::new(Box::new(crate::telegram::desktop_notify::DbusToasts::new())),
            player: Mutex::new(Box::new(
                crate::telegram::notifications::AudioSoundPlayer::new(),
            )),
            cmd_sinks: Mutex::new(HashMap::new()),
            ui_requests: Mutex::new(VecDeque::new()),
            processed: Mutex::new(0),
        }
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self::new()
    }
}

/// The number of inputs the service has processed so far (monotonic). Used only
/// by tests to await deterministic completion.
#[cfg(test)]
#[must_use]
pub fn processed(shared: &SharedState) -> u64 {
    *lock(&shared.processed)
}

/// Publish the UI presence snapshot. Called every frame.
pub fn set_presence(shared: &SharedState, presence: UiPresence) {
    *lock(&shared.presence) = presence;
}

/// Publish the current privacy preferences. Called whenever they may change.
pub fn set_privacy(shared: &SharedState, privacy: Arc<PrivacyPrefs>) {
    *lock(&shared.privacy) = privacy;
}

/// Publish (or replace) a per-slot account notification snapshot.
pub fn set_slot(shared: &SharedState, slot: NotifySlot) {
    lock(&shared.slots).insert(slot.slot, slot);
}

/// Publish a `NotifyPrefs` snapshot for `slot`, replacing any prior value only
/// when the new snapshot differs from the stored one. An unchanged snapshot is
/// left untouched so the service keeps the same Arc (and does not recompile a
/// rule set on every frame).
pub fn publish_prefs(shared: &SharedState, slot: u32, prefs: Arc<NotifyPrefs>) {
    let mut map = lock(&shared.prefs);
    let changed = map
        .get(&slot)
        .is_none_or(|existing| existing.as_ref() != prefs.as_ref());
    if changed {
        map.insert(slot, prefs);
    }
}

/// The per-slot pending badge count, read by the account switcher.
#[must_use]
pub fn pending_badge(shared: &SharedState, slot: u32) -> u64 {
    lock(&shared.notifier).pending(slot)
}

/// Clear a slot's pending badge count (the user viewed that account's chats).
pub fn clear_badge(shared: &SharedState, slot: u32) {
    lock(&shared.notifier).clear(slot);
}

/// Replace the toast sink with a real [`DbusToasts`] wired to forward resolved
/// actions back through `tap`. Called by the host once the tap channel exists.
pub fn set_toast_tap(shared: &SharedState, tap: NotifyTap) {
    *lock(&shared.sink) = Box::new(DbusToasts::with_tap(tap));
}

/// Register (or replace) the per-account raw JSON command sink for `slot`.
pub fn set_command_sink(shared: &SharedState, slot: u32, sink: Arc<dyn TdCommandSink>) {
    lock(&shared.cmd_sinks).insert(slot, sink);
}

/// Remove the per-account raw JSON command sink for `slot`, if any.
pub fn remove_command_sink(shared: &SharedState, slot: u32) {
    lock(&shared.cmd_sinks).remove(&slot);
}

/// Push a request to the UI thread, dropping the oldest entry when the bounded
/// queue is full (never blocks).
pub fn push_ui_request(shared: &SharedState, req: UiRequest) {
    let mut queue = lock(&shared.ui_requests);
    if queue.len() >= MAX_UI_QUEUE {
        queue.pop_front();
    }
    queue.push_back(req);
}

/// Pop the next pending request for the UI thread, if any.
#[must_use]
pub fn pop_ui_request(shared: &SharedState) -> Option<UiRequest> {
    lock(&shared.ui_requests).pop_front()
}

/// Wait (bounded) until the service has processed at least `min` inputs, or
/// `timeout` elapses. Returns `()` after either condition; tests should assert
/// on the observable outcome, not on returning. Never sleeps longer than the
/// scheduler's quantum per iteration.
#[cfg(test)]
pub fn wait_processed(shared: &SharedState, min: u64, timeout: std::time::Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while processed(shared) < min {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::yield_now();
    }
}

// ------------------------------------------------------------------ service cache

/// The maximum number of `(chat_id, message_id)` pairs a slot remembers having
/// toasted, before the oldest entries are evicted.
const MAX_TOASTED: usize = 512;

/// A bounded FIFO set of `(chat_id, message_id)` pairs this slot has already
/// toasted. Used so a later `notificationGroupTypeMentions` group (or a
/// `NewMessage` keyword-alert) never double-toasts the same message.
#[derive(Debug, Default)]
struct BoundedToastSet {
    members: HashSet<(i64, i64)>,
    order: std::collections::VecDeque<(i64, i64)>,
}

impl BoundedToastSet {
    fn contains(&self, key: &(i64, i64)) -> bool {
        self.members.contains(key)
    }

    fn insert(&mut self, key: (i64, i64)) {
        if self.members.insert(key) {
            self.order.push_back(key);
            if self.order.len() > MAX_TOASTED
                && let Some(oldest) = self.order.pop_front()
            {
                self.members.remove(&oldest);
            }
        }
    }
}

/// The service's own per-slot cache of chat and user display data. Not shared;
/// cleared on [`NotifyInput::AuthClosed`] and [`NotifyInput::ForgetSlot`].
#[derive(Debug, Default)]
pub struct SlotCache {
    pub chats: HashMap<i64, ChatEntry>,
    pub users: HashMap<i64, String>,
    /// Notification-group state: active notification ids per group id.
    pub active_ids: HashMap<i32, HashSet<i32>>,
    /// Notification-group state: chat id per group id (used to close a toast).
    pub group_chat: HashMap<i32, i64>,
    /// The `(chat_id, message_id)` pairs this slot has already toasted.
    toasted: BoundedToastSet,
}

/// One cached chat's display data and authoritative notification settings.
#[derive(Debug)]
pub struct ChatEntry {
    pub title: String,
    pub user_id: Option<i64>,
    pub is_group: bool,
    pub notification_settings: Option<ChatNotificationSettings>,
    /// The account-level notification scope the chat belongs to. Used only when the
    /// chat inherits the scope default mute (`use_default_mute_for`), so the
    /// per-scope default decides whether it is muted.
    pub scope: NotifyScope,
}

impl ChatEntry {
    fn default_for(chat_id: i64) -> Self {
        let _ = chat_id;
        Self {
            title: "Chat".to_string(),
            user_id: None,
            is_group: false,
            notification_settings: None,
            scope: NotifyScope::Private,
        }
    }
}

// ------------------------------------------------------------------ decision

/// The outcome of a notification decision.
#[derive(Debug)]
pub struct NotifyDecision {
    /// Whether the per-account pending badge should be incremented.
    pub badge: bool,
    /// The sound id to play, if any (already filtered for silent ids; the
    /// global 1.5 s rate limit is still applied by the dispatcher).
    pub sound: Option<String>,
    /// The desktop toast to raise, if any.
    pub toast: Option<ToastRequest>,
}

/// Resolve a display name against an optional local alias, mirroring
/// `session::display_name_for` (which reads the alias from privacy prefs).
fn display_name_for<'a>(real: &'a str, user_id: Option<i64>, prefs: &'a NotifyPrefs) -> &'a str {
    match user_id {
        Some(uid) => {
            let alias = prefs
                .aliases
                .get(&PrivacyPrefs::alias_key(&prefs.slot, uid))
                .map(String::as_str);
            streamer_display_name(real, alias)
        }
        None => real,
    }
}

/// An empty decision: no badge, no sound, no toast.
fn empty_decision() -> NotifyDecision {
    NotifyDecision {
        badge: false,
        sound: None,
        toast: None,
    }
}

/// The message id a notification item represents, if any. `None` for bodies
/// that carry no real message (new secret chat, new call, unknown).
fn notification_message_id(item: &NotificationItem) -> Option<i64> {
    match &item.body {
        NotificationBody::NewMessage { message, .. } => Some(message.id),
        NotificationBody::NewPushMessage { message_id, .. } => Some(*message_id),
        NotificationBody::Other => None,
    }
}

/// Decide what to notify for a parsed event. Pure and side-effect free; no
/// threads, no shared state, no clock dependence on anything but `_now`.
///
/// Dispatches on the exact input variant:
/// * [`NotifyInput::NewMessage`] -> [`decide_new_message`] (TDLib's
///   `updateNewMessage` path; only acts on a keyword alert in a muted chat).
/// * [`NotifyInput::NotificationGroup`] -> [`decide_notification`] on the last
///   added notification (TDLib's authoritative notification source).
/// * Everything else -> an empty decision.
///
/// The filter/keyword verdicts are always computed from the *raw* message text,
/// while the toast body goes through spoiler masking and [`friendly_label`].
#[must_use]
pub fn decide(
    input: &NotifyInput,
    cache: &SlotCache,
    prefs: &NotifyPrefs,
    presence: &UiPresence,
    slot_prefs: NotifySlot,
    privacy: &PrivacyPrefs,
    _now: Instant,
) -> NotifyDecision {
    match input {
        NotifyInput::NewMessage { .. } => {
            decide_new_message(input, cache, prefs, presence, slot_prefs, privacy)
        }
        NotifyInput::NotificationGroup {
            kind,
            chat_id,
            sound_id,
            added,
            ..
        } => added
            .last()
            .map(|item| {
                decide_notification(
                    *kind,
                    *chat_id,
                    *sound_id,
                    item,
                    cache,
                    prefs,
                    presence,
                    slot_prefs.clone(),
                    privacy,
                )
            })
            .unwrap_or_else(empty_decision),
        NotifyInput::ActiveNotifications { .. }
        | NotifyInput::ChatAdded { .. }
        | NotifyInput::ChatTitleChanged { .. }
        | NotifyInput::ChatSettingsChanged { .. }
        | NotifyInput::UserNameChanged { .. }
        | NotifyInput::ToastAction { .. }
        | NotifyInput::AuthClosed
        | NotifyInput::ForgetSlot => empty_decision(),
    }
}

/// Decide what to notify for a raw `updateNewMessage` (`NotifyInput::NewMessage`).
///
/// TDLib sends a [`NotifyInput::NotificationGroup`] for any chat it intends to
/// notify. Only a chat our cache considers **muted** is *not* going to produce a
/// notification group, so this path stays silent except that it always badges (as
/// an unread message) and, when a keyword alert matches (and is not Hide-filtered),
/// also raises a sound and a labelled toast.
#[must_use]
fn decide_new_message(
    input: &NotifyInput,
    cache: &SlotCache,
    prefs: &NotifyPrefs,
    presence: &UiPresence,
    slot_prefs: NotifySlot,
    privacy: &PrivacyPrefs,
) -> NotifyDecision {
    let NotifyInput::NewMessage {
        chat_id,
        message_id,
        is_outgoing,
        content_kind,
        text,
        entities,
        sender,
        sender_chat,
        topic_id,
    } = input
    else {
        return empty_decision();
    };
    let (chat_id, is_outgoing) = (*chat_id, *is_outgoing);
    let chat = cache.chats.get(&chat_id);
    let chat_title = chat
        .map(|c| display_name_for(c.title.as_str(), c.user_id, prefs).to_string())
        .unwrap_or_else(|| "Chat".to_string());
    let is_group = chat.map(|c| c.is_group).unwrap_or(false);
    let sender_name = if is_outgoing || !is_group {
        None
    } else if let Some(uid) = sender {
        let real = cache.users.get(uid).map(String::as_str).unwrap_or("User");
        Some(display_name_for(real, Some(*uid), prefs).to_string())
    } else if let Some(cid) = sender_chat {
        let title = cache
            .chats
            .get(cid)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| "Chat".to_string());
        Some(title)
    } else {
        None
    };
    // The toast body is spoiler-masked / emoji-labelled, but the filter and
    // keyword verdicts always match on the raw text (exactly as before).
    let display_text = if *content_kind == ContentKind::Text {
        mask_spoiler_spans(text, entities)
    } else {
        friendly_label(text)
    };
    let scope = chat.map(|c| c.scope).unwrap_or(NotifyScope::Private);
    let chat_muted = crate::telegram::notify_scope::effective_chat_muted(
        chat.and_then(|c| c.notification_settings.as_ref()),
        scope,
        prefs.scope_muted,
    );
    let chat_hidden_locally = prefs.hidden_chats.contains(&chat_id);
    let filter = if is_outgoing {
        FilterVerdict::Show
    } else {
        let match_text = if *content_kind == ContentKind::Text {
            text.as_str()
        } else {
            ""
        };
        let topic = topic_id.map(i64::from);
        prefs
            .compiled_filters
            .verdict(&prefs.slot, chat_id, topic, match_text)
    };
    let keyword_alert = if is_outgoing || *content_kind != ContentKind::Text {
        false
    } else {
        let topic = topic_id.map(i64::from);
        prefs
            .compiled_alerts
            .matches(&prefs.slot, chat_id, topic, text)
    };
    let alert = keyword_alert && filter != FilterVerdict::Hide;
    // A non-muted chat is notified by TDLib via a notification group; do nothing
    // here. A muted chat is not, so it always badges (unread) here; only a
    // keyword alert additionally raises a sound and a labelled toast.
    if !chat_muted {
        return empty_decision();
    }
    let is_active_account = presence.active_slot == slot_prefs.slot;
    let is_open_chat = presence.open_chat_id == Some(chat_id);
    let policy = NotificationPolicy::should_notify(
        slot_prefs.notify_muted,
        false,
        is_outgoing,
        presence.focused(),
        is_active_account,
        is_open_chat,
    );
    let open_focused = presence.focused() && is_active_account && is_open_chat;
    let badge = policy.show_badge && !slot_prefs.notify_muted && !open_focused;
    let sound = if alert && policy.play_sound {
        let id = slot_prefs.sound.as_deref().unwrap_or("none");
        if id != "none" {
            Some(id.to_string())
        } else {
            None
        }
    } else {
        None
    };
    let toast = if alert && policy.play_sound {
        if filter == FilterVerdict::Hide {
            None
        } else {
            compose_toast(
                &ToastInput {
                    slot: slot_prefs.slot.to_string(),
                    chat_id,
                    chat_title,
                    sender_name,
                    text: display_text,
                    chat_hidden_locally,
                    keyword_alert,
                    show_preview: true,
                    target: ToastTarget {
                        slot: slot_prefs.slot,
                        chat_id,
                        message_id: *message_id,
                        is_private: !is_group,
                        topic: *topic_id,
                    },
                },
                privacy,
            )
            .map(|mut req| {
                if filter == FilterVerdict::Conceal {
                    req.body = "Filtered message".to_string();
                }
                req
            })
        }
    } else {
        None
    };
    NotifyDecision {
        badge,
        sound,
        toast,
    }
}

/// Decide what to notify for one notification inside an [`NotifyInput::NotificationGroup`].
///
/// TDLib has already applied the account/chat mute rules, so this never
/// re-computes chat mute (a muted chat does not produce a group at all). The
/// filter Hide/Conceal verdicts and keyword-alert labelling still apply to the
/// message text, and an account mute / focused-open chat suppress everything.
/// Sound requires the notification not be silent (`is_silent`), the group's
/// `sound_id` to be non-zero, and the account sound to not be `"none"`.
#[must_use]
#[allow(clippy::too_many_arguments)]
fn decide_notification(
    kind: NotificationGroupKind,
    chat_id: i64,
    sound_id: i64,
    item: &NotificationItem,
    cache: &SlotCache,
    prefs: &NotifyPrefs,
    presence: &UiPresence,
    slot_prefs: NotifySlot,
    privacy: &PrivacyPrefs,
) -> NotifyDecision {
    // Secret-chat / call / unknown group kinds carry no ordinary message
    // notification; produce nothing.
    if matches!(
        kind,
        NotificationGroupKind::SecretChat
            | NotificationGroupKind::Calls
            | NotificationGroupKind::Other
    ) {
        return empty_decision();
    }
    let message_id = notification_message_id(item).unwrap_or_default();
    let (
        is_outgoing,
        text,
        entities,
        content_kind,
        sender,
        sender_chat,
        topic_id,
        show_preview,
        is_silent,
        push_sender_name,
    ) = match &item.body {
        NotificationBody::NewMessage {
            message,
            show_preview,
        } => (
            message.is_outgoing,
            message.text.clone(),
            message.entities.clone(),
            message.content_kind,
            message.sender,
            message.sender_chat,
            message.topic_id,
            *show_preview,
            item.is_silent,
            None,
        ),
        NotificationBody::NewPushMessage {
            message_id: _,
            sender_name,
            is_outgoing,
            text,
        } => (
            *is_outgoing,
            text.clone().unwrap_or_default(),
            Vec::new(),
            ContentKind::Text,
            None,
            None,
            None,
            true,
            item.is_silent,
            Some(sender_name.clone()),
        ),
        NotificationBody::Other => return empty_decision(),
    };
    if is_outgoing {
        return empty_decision();
    }
    let chat = cache.chats.get(&chat_id);
    let chat_title = chat
        .map(|c| display_name_for(c.title.as_str(), c.user_id, prefs).to_string())
        .unwrap_or_else(|| "Chat".to_string());
    let is_group = chat.map(|c| c.is_group).unwrap_or(false);
    let sender_name = if !is_group {
        None
    } else if let Some(push_name) = push_sender_name {
        Some(display_name_for(&push_name, None, prefs).to_string())
    } else if let Some(uid) = sender {
        let real = cache.users.get(&uid).map(String::as_str).unwrap_or("User");
        Some(display_name_for(real, Some(uid), prefs).to_string())
    } else if let Some(cid) = sender_chat {
        let title = cache
            .chats
            .get(&cid)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| "Chat".to_string());
        Some(title)
    } else {
        None
    };
    let display_text = if content_kind == ContentKind::Text {
        mask_spoiler_spans(&text, &entities)
    } else {
        friendly_label(&text)
    };
    let chat_hidden_locally = prefs.hidden_chats.contains(&chat_id);
    let filter = {
        let match_text = if content_kind == ContentKind::Text {
            text.as_str()
        } else {
            ""
        };
        let topic = topic_id.map(i64::from);
        prefs
            .compiled_filters
            .verdict(&prefs.slot, chat_id, topic, match_text)
    };
    let keyword_alert = if content_kind != ContentKind::Text {
        false
    } else {
        let topic = topic_id.map(i64::from);
        prefs
            .compiled_alerts
            .matches(&prefs.slot, chat_id, topic, &text)
    };
    let is_active_account = presence.active_slot == slot_prefs.slot;
    let is_open_chat = presence.open_chat_id == Some(chat_id);
    // TDLib already applied chat mute; pass chat_muted=false so it is not
    // re-computed (a muted chat produces no notification group at all).
    let policy = NotificationPolicy::should_notify(
        slot_prefs.notify_muted,
        false,
        is_outgoing,
        presence.focused(),
        is_active_account,
        is_open_chat,
    );
    let open_focused = presence.focused() && is_active_account && is_open_chat;
    let badge = policy.show_badge && !slot_prefs.notify_muted && !open_focused;
    let sound = if policy.play_sound && !is_silent && sound_id != 0 {
        let id = slot_prefs.sound.as_deref().unwrap_or("none");
        if id != "none" {
            Some(id.to_string())
        } else {
            None
        }
    } else {
        None
    };
    let toast = if policy.play_sound {
        if filter == FilterVerdict::Hide {
            None
        } else {
            compose_toast(
                &ToastInput {
                    slot: slot_prefs.slot.to_string(),
                    chat_id,
                    chat_title,
                    sender_name,
                    text: display_text,
                    chat_hidden_locally,
                    keyword_alert,
                    show_preview,
                    target: ToastTarget {
                        slot: slot_prefs.slot,
                        chat_id,
                        message_id,
                        is_private: !is_group,
                        topic: topic_id,
                    },
                },
                privacy,
            )
            .map(|mut req| {
                if filter == FilterVerdict::Conceal {
                    req.body = "Filtered message".to_string();
                }
                req
            })
        }
    } else {
        None
    };
    NotifyDecision {
        badge,
        sound,
        toast,
    }
}

// ------------------------------------------------------------------ service loop

fn default_prefs(slot: &str) -> NotifyPrefs {
    let privacy = PrivacyPrefs::default();
    NotifyPrefs {
        slot: slot.to_string(),
        aliases: privacy.aliases.clone(),
        compiled_filters: CompiledFilters::from_prefs(&privacy),
        compiled_alerts: CompiledAlerts::from_prefs(&privacy),
        hidden_chats: HashSet::new(),
        scope_muted: ScopeMute {
            private: false,
            group: false,
            channel: false,
        },
    }
}

/// Dispatch a decision against the shared notifier, the sound player and the
/// toast sink. Recording a badge requests a repaint through `wake`. Each guard
/// is scoped so no two locks are held at once.
fn dispatch(
    decision: NotifyDecision,
    slot: u32,
    now: Instant,
    shared: &SharedState,
    wake: &Arc<dyn Fn() + Send + Sync>,
) {
    if decision.badge {
        lock(&shared.notifier).record(slot, now);
        wake();
    }
    if let Some(sound_id) = decision.sound {
        // A silent ("none") slot never reserves the global cooldown, so a muted
        // account can never swallow the next audible notice from another slot.
        let allowed = lock(&shared.notifier).allow_sound(now);
        if allowed {
            let _ = lock(&shared.player).play(&sound_id);
        }
    }
    if let Some(req) = decision.toast {
        lock(&shared.sink).show(req);
    }
}

/// Ask the toast sink to close the toast for a chat (and forget its key), so
/// TDLib-dismissed notifications never leave a stale toast on screen.
fn close_toast(slot: u32, chat_id: i64, shared: &SharedState) {
    let key = coalesce_key(&slot.to_string(), chat_id);
    lock(&shared.sink).close(&key);
}

/// The maximum characters an inline reply may carry before it falls back to
/// opening the chat with the composer focused (matching TDLib's message limit).
const MAX_INLINE_REPLY_CHARS: usize = 4096;

/// Handle a resolved toast action from the desktop worker. `Open`/`Reply` push a
/// UI request; `MarkRead` (and any `InlineReply`) send client commands and close
/// the toast. A slot with no registered command handle silently sends nothing and
/// never panics.
fn toast_action(
    target: ToastTarget,
    action: &ToastAction,
    shared: &SharedState,
    wake: &Arc<dyn Fn() + Send + Sync>,
) {
    match action {
        ToastAction::Open => {
            push_ui_request(
                shared,
                UiRequest::OpenChat {
                    slot: target.slot,
                    chat_id: target.chat_id,
                    focus_composer: false,
                },
            );
            wake();
        }
        ToastAction::Reply => {
            push_ui_request(
                shared,
                UiRequest::OpenChat {
                    slot: target.slot,
                    chat_id: target.chat_id,
                    focus_composer: true,
                },
            );
            wake();
        }
        ToastAction::MarkRead => {
            send_command(
                shared,
                target.slot,
                view_messages_json(target.chat_id, target.message_id),
            );
            close_toast(target.slot, target.chat_id, shared);
        }
        ToastAction::InlineReply(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                // An empty reply sends nothing and does not navigate.
                return;
            }
            if trimmed.chars().count() > MAX_INLINE_REPLY_CHARS {
                // Too long for an inline reply: open the chat with the composer
                // focused so the user can send it there.
                push_ui_request(
                    shared,
                    UiRequest::OpenChat {
                        slot: target.slot,
                        chat_id: target.chat_id,
                        focus_composer: true,
                    },
                );
                wake();
                return;
            }
            send_command(shared, target.slot, inline_reply_json(&target, trimmed));
            // Mark the message read, then close the toast.
            send_command(
                shared,
                target.slot,
                view_messages_json(target.chat_id, target.message_id),
            );
            close_toast(target.slot, target.chat_id, shared);
        }
    }
}

/// Send `json` to the per-account command sink, if one is registered. A slot
/// with no live client simply drops the command (no panic).
fn send_command(shared: &SharedState, slot: u32, json: String) {
    let sink = { lock(&shared.cmd_sinks).get(&slot).cloned() };
    if let Some(sink) = sink {
        sink.send_json(json);
    }
}

/// The `viewMessages` request body marking `message_id` read, attributed to the
/// TDLib notification source and forced (a toast click is an explicit read).
fn view_messages_json(chat_id: i64, message_id: i64) -> String {
    serde_json::json!({
        "@type": "viewMessages",
        "chat_id": chat_id,
        "message_ids": [message_id],
        "source": {"@type": "messageSourceNotification"},
        "force_read": true,
    })
    .to_string()
}

/// The `sendMessage` request body for an inline reply. Never parses markdown:
/// the text is sent verbatim with no entities. `reply_to` is
/// `inputMessageReplyToMessage` only for a non-private (group) chat, else `null`.
/// The forum topic is built with the same `messageTopicForum` shape the session
/// uses for topic sends.
fn inline_reply_json(target: &ToastTarget, text: &str) -> String {
    let topic_id = match target.topic {
        Some(forum_topic_id) => serde_json::json!({
            "@type": "messageTopicForum",
            "forum_topic_id": forum_topic_id,
        }),
        None => serde_json::Value::Null,
    };
    let reply_to = if target.is_private {
        serde_json::Value::Null
    } else {
        serde_json::json!({
            "@type": "inputMessageReplyToMessage",
            "message_id": target.message_id,
            "quote": null,
            "checklist_task_id": 0,
            "poll_option_id": "",
        })
    };
    serde_json::json!({
        "@type": "sendMessage",
        "@extra": "fznotify",
        "chat_id": target.chat_id,
        "topic_id": topic_id,
        "reply_to": reply_to,
        "options": null,
        "reply_markup": null,
        "input_message_content": {
            "@type": "inputMessageText",
            "text": {"@type": "formattedText", "text": text, "entities": []},
            "link_preview_options": null,
            "clear_draft": false,
        },
    })
    .to_string()
}

/// Read the per-slot decision context from shared state. Guards are held only
/// to copy/clone, never across a call that may lock the same mutex.
#[allow(clippy::type_complexity)]
fn decision_context(
    shared: &SharedState,
    slot: u32,
) -> (Arc<NotifyPrefs>, NotifySlot, Arc<PrivacyPrefs>, UiPresence) {
    let prefs = { lock(&shared.prefs).get(&slot).cloned() }
        .unwrap_or_else(|| Arc::new(default_prefs(&slot.to_string())));
    let slot_prefs = {
        let guard = lock(&shared.slots);
        guard
            .get(&slot)
            .cloned()
            .unwrap_or_else(|| NotifySlot::silent(slot))
    };
    let privacy = { lock(&shared.privacy).clone() };
    let presence = { *lock(&shared.presence) };
    (prefs, slot_prefs, privacy, presence)
}

/// True if any group of this slot mapped to `chat_id` still has at least one
/// active notification id. Drives the "only close when no group is left" rule:
/// a toast for a chat is closed only when no group of that slot for the chat has
/// any active notification left (so a partial removal, or another still-active
/// group for the same chat, keeps the toast open).
fn chat_has_active_group(
    group_chat: &HashMap<i32, i64>,
    active_ids: &HashMap<i32, HashSet<i32>>,
    chat_id: i64,
) -> bool {
    group_chat
        .iter()
        .any(|(gid, cid)| *cid == chat_id && active_ids.get(gid).is_some_and(|ids| !ids.is_empty()))
}

/// The notification service thread: drains the tap channel, maintains the
/// per-slot cache, and decides/dispatches each new message.
fn service_loop(
    rx: Receiver<(u32, NotifyInput)>,
    shared: Arc<SharedState>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut cache: HashMap<u32, SlotCache> = HashMap::new();
    while let Ok((slot, input)) = rx.recv() {
        let now = Instant::now();
        match &input {
            NotifyInput::NewMessage {
                chat_id,
                message_id,
                ..
            } => {
                let (prefs, slot_prefs, privacy, presence) = decision_context(&shared, slot);
                let (chat_id, message_id) = (*chat_id, *message_id);
                let decision = decide(
                    &input,
                    cache.entry(slot).or_default(),
                    &prefs,
                    &presence,
                    slot_prefs,
                    &privacy,
                    now,
                );
                // A keyword-alert toast is recorded so a later message group for
                // the same message never double-toasts.
                if decision.toast.is_some() {
                    cache
                        .entry(slot)
                        .or_default()
                        .toasted
                        .insert((chat_id, message_id));
                }
                dispatch(decision, slot, now, &shared, &wake);
            }
            NotifyInput::NotificationGroup {
                group_id,
                kind: _,
                chat_id,
                settings_chat_id: _,
                sound_id: _,
                total_count: _,
                added,
                removed,
            } => {
                let (group_id, chat_id) = (*group_id, *chat_id);
                let slot_cache = cache.entry(slot).or_default();
                // Track the group's chat and set of active notification ids.
                slot_cache.group_chat.insert(group_id, chat_id);
                let active = slot_cache.active_ids.entry(group_id).or_default();
                // Active ids are NOTIFICATION ids (TDLib's small int32
                // `notification.id`), never message ids: `added` carries an
                // `item.id` for every notification, and `removed` carries
                // `removed_notification_ids` in the same id space.
                for item in added {
                    active.insert(item.id);
                }
                for rid in removed {
                    active.remove(rid);
                }
                // Close only when NO group mapped to this chat has any active
                // notification left. An update that both adds and removes, or a
                // second still-active group for the same chat, keeps the toast
                // open. A removal never closes a just-shown toast.
                let close_needed =
                    !chat_has_active_group(&slot_cache.group_chat, &slot_cache.active_ids, chat_id);
                let (prefs, slot_prefs, privacy, presence) = decision_context(&shared, slot);
                // Decide on the last added notification, unless it was already
                // toasted exactly (a duplicate report, or a message the
                // `NewMessage` keyword-alert path already toasted).
                let decision = match added.last() {
                    Some(item) => {
                        let already = notification_message_id(item)
                            .is_some_and(|mid| slot_cache.toasted.contains(&(chat_id, mid)));
                        if already {
                            empty_decision()
                        } else {
                            let d = decide(
                                &input, slot_cache, &prefs, &presence, slot_prefs, &privacy, now,
                            );
                            if let Some(mid) = notification_message_id(item)
                                && d.toast.is_some()
                            {
                                slot_cache.toasted.insert((chat_id, mid));
                            }
                            d
                        }
                    }
                    None => empty_decision(),
                };
                if close_needed {
                    close_toast(slot, chat_id, &shared);
                }
                dispatch(decision, slot, now, &shared, &wake);
            }
            NotifyInput::ActiveNotifications { groups } => {
                let slot_cache = cache.entry(slot).or_default();
                let mut live: HashSet<i32> = HashSet::new();
                for (group_id, chat_id, ids) in groups {
                    live.insert(*group_id);
                    slot_cache.group_chat.insert(*group_id, *chat_id);
                    slot_cache
                        .active_ids
                        .insert(*group_id, ids.iter().copied().collect());
                }
                // A group TDLib no longer reports no longer has active
                // notifications: drop its state and, only if no other group for
                // that chat still has active notifications, close the chat's
                // (now stale) toast. The same "wait for all groups of the chat"
                // rule applies here as in the NotificationGroup arm.
                let stale: Vec<i32> = slot_cache
                    .group_chat
                    .keys()
                    .copied()
                    .filter(|gid| !live.contains(gid))
                    .collect();
                let mut stale_chats: Vec<i64> = Vec::new();
                for gid in &stale {
                    if let Some(cid) = slot_cache.group_chat.remove(gid)
                        && !stale_chats.contains(&cid)
                    {
                        stale_chats.push(cid);
                    }
                    slot_cache.active_ids.remove(gid);
                }
                for chat_id in stale_chats {
                    if !chat_has_active_group(
                        &slot_cache.group_chat,
                        &slot_cache.active_ids,
                        chat_id,
                    ) {
                        close_toast(slot, chat_id, &shared);
                    }
                }
            }
            NotifyInput::ChatAdded {
                chat_id,
                title,
                user_id,
                is_group,
                notification_settings,
                scope,
            } => {
                let slot_cache = cache.entry(slot).or_default();
                slot_cache.chats.insert(
                    *chat_id,
                    ChatEntry {
                        title: title.clone(),
                        user_id: *user_id,
                        is_group: *is_group,
                        notification_settings: notification_settings.clone(),
                        scope: *scope,
                    },
                );
            }
            NotifyInput::ChatTitleChanged { chat_id, title } => {
                let slot_cache = cache.entry(slot).or_default();
                let entry = slot_cache
                    .chats
                    .entry(*chat_id)
                    .or_insert_with(|| ChatEntry::default_for(*chat_id));
                entry.title = title.clone();
            }
            NotifyInput::ChatSettingsChanged { chat_id, settings } => {
                let slot_cache = cache.entry(slot).or_default();
                let entry = slot_cache
                    .chats
                    .entry(*chat_id)
                    .or_insert_with(|| ChatEntry::default_for(*chat_id));
                entry.notification_settings = Some(settings.clone());
            }
            NotifyInput::UserNameChanged { user_id, name } => {
                cache
                    .entry(slot)
                    .or_default()
                    .users
                    .insert(*user_id, name.clone());
            }
            NotifyInput::ToastAction { target, action } => {
                toast_action(*target, action, &shared, &wake);
            }
            NotifyInput::AuthClosed | NotifyInput::ForgetSlot => {
                cache.remove(&slot);
                remove_command_sink(&shared, slot);
            }
        }
        *lock(&shared.processed) += 1;
    }
}

/// Spawn the `fznotify` service thread. `rx` is the tap channel receiver; the
/// callers keep the other end(s) of the channel (one per client) alive. The
/// toast sink and sound player are read from `shared` on every dispatch.
pub fn spawn(
    rx: Receiver<(u32, NotifyInput)>,
    shared: Arc<SharedState>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("fznotify".to_string())
        .spawn(move || service_loop(rx, shared, wake))
        .expect("spawn fznotify service")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::desktop_notify::RecordingToasts;
    use crate::telegram::model::{Message, UnreadReactionState};
    use crate::telegram::privacy_prefs::{FilterAction, FilterRule, FilterScope, KeywordAlert};
    use crate::telegram::rich_text::{EntityKind, TextEntity};
    use std::time::Duration;

    /// A minimal [`Message`] (text content, no sender, no topic) for `decide` and
    /// `notify_input` tests. Carries no content beyond what a test sets.
    fn message(chat_id: i64, is_outgoing: bool, text: &str) -> Message {
        Message {
            id: 1,
            chat_id,
            is_outgoing,
            date: 100,
            text: text.to_string(),
            plain_text: true,
            reply_to: None,
            sender: None,
            sender_chat: None,
            content_kind: ContentKind::Text,
            media: None,
            document: None,
            media_album_id: 0,
            content_file_id: None,
            media_gate: Default::default(),
            reactions: None,
            unread_reaction_state: UnreadReactionState::Unknown,
            poll: None,
            custom_emoji: Vec::new(),
            service_notice: None,
            topic_id: None,
            entities: Vec::new(),
            edit_date: 0,
            forward_origin: None,
            views: None,
            forwards: None,
            reply_count: None,
            author_signature: String::new(),
            via_bot_user_id: 0,
            story: None,
            speech: None,
        }
    }

    /// A muted-by-TDLib notification settings block (`use_default_mute_for` false,
    /// `mute_for > 0`), used to simulate a chat that is muted by the server.
    fn muted_child_settings() -> ChatNotificationSettings {
        ChatNotificationSettings {
            use_default_mute_for: false,
            mute_for: 300,
            use_default_sound: true,
            sound_id: 0,
            use_default_show_preview: true,
            show_preview: true,
            use_default_mute_stories: true,
            mute_stories: false,
            use_default_story_sound: true,
            story_sound_id: 0,
            use_default_show_story_poster: true,
            show_story_poster: true,
            use_default_disable_pinned_message_notifications: true,
            disable_pinned_message_notifications: false,
            use_default_disable_mention_notifications: true,
            disable_mention_notifications: false,
        }
    }

    /// An unmuted-by-TDLib notification settings block (`use_default_mute_for`
    /// false, `mute_for` 0), used to simulate a chat that is not muted.
    fn unmuted_child_settings() -> ChatNotificationSettings {
        ChatNotificationSettings {
            use_default_mute_for: false,
            mute_for: 0,
            ..muted_child_settings()
        }
    }

    /// A [`ChatNotificationSettings`] that defers to the account default mute
    /// flag (`use_default_mute_for` true), used to exercise the default-mute path
    /// in `decide`.
    fn default_mute_child_settings() -> ChatNotificationSettings {
        ChatNotificationSettings {
            use_default_mute_for: true,
            mute_for: 0,
            ..muted_child_settings()
        }
    }

    /// A [`NotifyPrefs`] for slot "0" built from explicit filter/alert rules plus
    /// the default account settings (no aliases, no hidden chats, no default mute).
    fn prefs_with(filters: Vec<FilterRule>, alerts: Vec<KeywordAlert>) -> NotifyPrefs {
        let p = PrivacyPrefs {
            filters,
            keyword_alerts: alerts,
            ..PrivacyPrefs::default()
        };
        NotifyPrefs {
            slot: "0".to_string(),
            aliases: p.aliases.clone(),
            compiled_filters: CompiledFilters::from_prefs(&p),
            compiled_alerts: CompiledAlerts::from_prefs(&p),
            hidden_chats: HashSet::new(),
            scope_muted: ScopeMute {
                private: false,
                group: false,
                channel: false,
            },
        }
    }

    /// A [`NotifyPrefs`] for slot "0" with explicit aliases and a per-scope mute
    /// triple; used to test alias resolution and the default-mute path in
    /// [`decide`].
    fn prefs_aliased(
        aliases: BTreeMap<String, String>,
        scope_muted: ScopeMute,
        alerts: Vec<KeywordAlert>,
    ) -> NotifyPrefs {
        let p = PrivacyPrefs {
            keyword_alerts: alerts,
            ..PrivacyPrefs::default()
        };
        NotifyPrefs {
            slot: "0".to_string(),
            aliases,
            compiled_filters: CompiledFilters::from_prefs(&p),
            compiled_alerts: CompiledAlerts::from_prefs(&p),
            hidden_chats: HashSet::new(),
            scope_muted,
        }
    }

    /// Default privacy (desktop notifications off) with a toggle flag.
    fn privacy(desktop_notifications: bool) -> PrivacyPrefs {
        PrivacyPrefs {
            desktop_notifications,
            ..PrivacyPrefs::default()
        }
    }

    /// A presence snapshot with no app focus, no open chat, active slot 0.
    fn unfocused() -> UiPresence {
        UiPresence {
            app_focused: false,
            window_visible: true,
            minimized: false,
            active_slot: 0,
            open_chat_id: None,
        }
    }

    /// A chat entry with the given title and mute settings in a bare slot cache.
    fn cache_with_chat(
        chat_id: i64,
        title: &str,
        settings: Option<ChatNotificationSettings>,
    ) -> SlotCache {
        cache_with_chat_scope(chat_id, title, settings, NotifyScope::Private)
    }

    /// A chat entry with the given title, mute settings and notification scope.
    fn cache_with_chat_scope(
        chat_id: i64,
        title: &str,
        settings: Option<ChatNotificationSettings>,
        scope: NotifyScope,
    ) -> SlotCache {
        let mut cache = SlotCache::default();
        cache.chats.insert(
            chat_id,
            ChatEntry {
                title: title.to_string(),
                user_id: None,
                is_group: !matches!(scope, NotifyScope::Private),
                notification_settings: settings,
                scope,
            },
        );
        cache
    }

    fn new_message(chat_id: i64, text: &str) -> NotifyInput {
        NotifyInput::NewMessage {
            chat_id,
            message_id: 1,
            is_outgoing: false,
            content_kind: ContentKind::Text,
            text: text.to_string(),
            entities: Vec::new(),
            sender: None,
            sender_chat: None,
            topic_id: None,
        }
    }

    /// A [`NotifyInput::NotificationGroup`] carrying one ordinary message
    /// notification, in the exact shape TDLib reports for a non-silent group.
    /// This is the authoritative source for the ordinary toast/badge/sound path.
    fn group_message(chat_id: i64, text: &str) -> NotifyInput {
        group_input(chat_id, message(chat_id, false, text))
    }

    /// Wrap a [`Message`] into a one-item notification-group input.
    fn group_input(chat_id: i64, message: Message) -> NotifyInput {
        NotifyInput::NotificationGroup {
            group_id: message.id as i32,
            kind: NotificationGroupKind::Messages,
            chat_id,
            settings_chat_id: 0,
            sound_id: 1,
            total_count: 1,
            added: vec![NotificationItem {
                id: message.id as i32,
                date: message.date,
                is_silent: false,
                body: NotificationBody::NewMessage {
                    message: Box::new(message),
                    show_preview: true,
                },
            }],
            removed: Vec::new(),
        }
    }

    #[test]
    fn notify_input_maps_new_message_to_owned_plain_data() {
        let msg = message(10, false, "hello");
        let ev = TgEvent::NewMessage(msg);
        let input = notify_input(&ev).expect("NewMessage must map");
        match input {
            NotifyInput::NewMessage {
                chat_id,
                is_outgoing,
                content_kind,
                text,
                sender,
                sender_chat,
                topic_id,
                ..
            } => {
                assert_eq!(chat_id, 10);
                assert!(!is_outgoing);
                assert_eq!(content_kind, ContentKind::Text);
                assert_eq!(text, "hello");
                assert_eq!(sender, None);
                assert_eq!(sender_chat, None);
                assert_eq!(topic_id, None);
            }
            other => panic!("expected NewMessage, got {other:?}"),
        }
    }

    #[test]
    fn notify_input_maps_chat_title_user_and_auth_closed_and_ignores_rest() {
        // A chat title change.
        let title = TgEvent::Chat(ChatUpdate::Title {
            chat_id: 7,
            title: "Rust".to_string(),
        });
        assert_eq!(
            notify_input(&title),
            Some(NotifyInput::ChatTitleChanged {
                chat_id: 7,
                title: "Rust".to_string(),
            })
        );
        // A user name change.
        let user = TgEvent::User {
            user_id: 9,
            info: crate::telegram::model::UserInfo {
                kind: crate::telegram::model::UserKind::Regular,
                name: "Ava".to_string(),
                avatar: None,
                username: None,
                first_name: "Ava".to_string(),
                last_name: String::new(),
                profile_photo_id: None,
                is_premium: false,
            },
        };
        assert_eq!(
            notify_input(&user),
            Some(NotifyInput::UserNameChanged {
                user_id: 9,
                name: "Ava".to_string(),
            })
        );
        // Authorization closed.
        let closed = TgEvent::Auth(AuthState::Closed, serde_json::Value::Null);
        assert_eq!(notify_input(&closed), Some(NotifyInput::AuthClosed));
        // A chat-list position update carries nothing the notification lane needs.
        let position = TgEvent::Chat(ChatUpdate::Positions {
            chat_id: 5,
            positions: Vec::new(),
        });
        assert_eq!(notify_input(&position), None);
    }

    #[test]
    fn decide_suppresses_badge_for_muted_account() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: true,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(false),
            Instant::now(),
        );
        assert!(!decision.badge, "a muted account must not badge");
        assert!(decision.sound.is_none(), "a muted account must not sound");
        assert!(decision.toast.is_none(), "a muted account must not toast");
    }

    #[test]
    fn decide_chat_mute_suppresses_toast_unless_keyword_alert() {
        let prefs = prefs_with(
            Vec::new(),
            vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
        );
        let cache = cache_with_chat(10, "Project Alpha", Some(muted_child_settings()));
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.badge, "an incoming message must badge");
        assert_eq!(decision.sound.as_deref(), Some("chime"));
        let toast = decision
            .toast
            .expect("a keyword alert must toast a muted chat");
        assert_eq!(toast.summary, "Keyword alert: Project Alpha");
        assert_eq!(toast.body, "hi");
    }

    #[test]
    fn decide_keyword_alert_still_blocked_by_account_mute() {
        let prefs = prefs_with(
            Vec::new(),
            vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
        );
        // The chat is TDLib-muted but the alert would bypass it; the *account* mute
        // must still suppress everything.
        let cache = cache_with_chat(10, "Project Alpha", Some(muted_child_settings()));
        let slot = NotifySlot {
            slot: 0,
            notify_muted: true,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(!decision.badge, "an account mute must suppress the badge");
        assert!(
            decision.sound.is_none(),
            "an account mute must suppress sound"
        );
        assert!(
            decision.toast.is_none(),
            "an account mute must suppress the toast"
        );
    }

    #[test]
    fn new_message_default_mute_uses_group_scope() {
        let mut prefs = prefs_with(Vec::new(), Vec::new());
        prefs.scope_muted.group = true;
        // The chat inherits the account default mute; the group scope is muted, so the
        // chat must be treated as muted (badge, no toast/sound).
        let cache = cache_with_chat_scope(
            10,
            "Rust Guild",
            Some(default_mute_child_settings()),
            NotifyScope::Group,
        );
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.badge, "a scope-muted chat must still badge");
        assert!(
            decision.toast.is_none(),
            "a group-scope-muted chat must not toast"
        );
        assert!(decision.sound.is_none());
    }

    #[test]
    fn new_message_default_mute_uses_channel_scope() {
        let mut prefs = prefs_with(Vec::new(), Vec::new());
        prefs.scope_muted.channel = true;
        let cache = cache_with_chat_scope(
            10,
            "Announcements",
            Some(default_mute_child_settings()),
            NotifyScope::Channel,
        );
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(
            decision.badge,
            "a channel-scope-muted chat must still badge"
        );
        assert!(
            decision.toast.is_none(),
            "a channel-scope-muted chat must not toast"
        );
    }

    #[test]
    fn new_message_explicit_unmute_overrides_muted_scope() {
        let mut prefs = prefs_with(Vec::new(), Vec::new());
        prefs.scope_muted.group = true;
        // The chat explicitly unmutes (`use_default_mute_for` false, `mute_for` 0), so
        // even though the group scope is muted the chat is never treated as muted.
        let cache = cache_with_chat_scope(
            10,
            "Rust Guild",
            Some(unmuted_child_settings()),
            NotifyScope::Group,
        );
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(
            !decision.badge,
            "an explicitly unmuted chat must not be treated as muted by a muted scope"
        );
        assert!(decision.sound.is_none());
        assert!(decision.toast.is_none());
    }

    #[test]
    fn decide_masks_spoiler_text_in_toast_body() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let mut msg = message(10, false, "see the spoiler: soon");
        // Mark the trailing "soon" (utf16 offsets 17..21) as a spoiler.
        msg.entities.push(TextEntity {
            offset_utf16: 17,
            length_utf16: 4,
            kind: EntityKind::Spoiler,
        });
        let input = group_input(10, msg);
        let decision = decide(
            &input,
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        let toast = decision.toast.expect("an unmuted chat must toast");
        assert!(
            !toast.body.contains("soon"),
            "spoiler text must not leak into the toast body"
        );
    }

    #[test]
    fn decide_hide_filter_suppresses_toast() {
        let prefs = prefs_with(
            vec![FilterRule {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                action: FilterAction::Hide,
                enabled: true,
            }],
            Vec::new(),
        );
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert_eq!(decision.sound.as_deref(), Some("chime"));
        assert!(
            decision.toast.is_none(),
            "a Hide verdict must suppress the toast"
        );
    }

    #[test]
    fn decide_conceal_verdict_uses_placeholder_body() {
        let prefs = prefs_with(
            vec![FilterRule {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                action: FilterAction::Conceal,
                enabled: true,
            }],
            Vec::new(),
        );
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        let toast = decision
            .toast
            .expect("a Conceal verdict must still raise a toast");
        assert_eq!(
            toast.body, "Filtered message",
            "a Conceal verdict must not leak the matched text"
        );
    }

    #[test]
    fn decide_focused_open_chat_produces_no_badge_or_sound() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = cache_with_chat(10, "Open", None);
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let presence = UiPresence {
            app_focused: true,
            window_visible: true,
            minimized: false,
            active_slot: 0,
            open_chat_id: Some(10),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &presence,
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(!decision.badge, "the focused open chat must not badge");
        assert!(
            decision.sound.is_none(),
            "the focused open chat must not sound"
        );
        assert!(
            decision.toast.is_none(),
            "the focused open chat must not toast"
        );
    }

    #[test]
    fn auth_closed_clears_the_slot_cache() {
        let (tx, rx) = std::sync::mpsc::channel::<(u32, NotifyInput)>();
        let shared = Arc::new(SharedState::new());
        // Enable desktop notifications and record toasts instead of talking to D-Bus.
        *lock(&shared.privacy) = Arc::new(privacy(true));
        *lock(&shared.sink) = Box::new(RecordingToasts::default());
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let thread = spawn(rx, shared.clone(), wake);
        // Populate the slot cache with a chat titled "Project Alpha".
        tx.send((
            0,
            NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: None,
                is_group: false,
                notification_settings: None,
                scope: NotifyScope::Private,
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // Authorization closes: the cache must be dropped.
        tx.send((0, NotifyInput::AuthClosed)).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        // A new message in the now-unknown chat must not resolve to the old title.
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        let toasts = {
            let guard = lock(&shared.sink);
            let rec = guard
                .as_ref()
                .as_any()
                .downcast_ref::<RecordingToasts>()
                .expect("recording sink");
            rec.0.clone()
        };
        assert_eq!(toasts.len(), 1);
        assert!(
            !toasts[0].summary.contains("Project Alpha"),
            "the cleared cache must not leak the old chat title"
        );
        drop(tx);
        let _ = thread.join();
    }

    /// The toast requests recorded by the shared recording sink.
    fn recorded_toasts(shared: &SharedState) -> Vec<ToastRequest> {
        let guard = lock(&shared.sink);
        let rec = guard
            .as_ref()
            .as_any()
            .downcast_ref::<RecordingToasts>()
            .expect("recording sink");
        rec.0.clone()
    }

    /// Start a real service thread with a recording sink, desktop notifications
    /// on, an unmuted slot, and an unfocused presence. `tx` is the tap sender the
    /// caller feeds; the returned thread must be joined at the end.
    fn service_with_recording_sink() -> (
        std::sync::mpsc::Sender<(u32, NotifyInput)>,
        Arc<SharedState>,
        std::thread::JoinHandle<()>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel::<(u32, NotifyInput)>();
        let shared = Arc::new(SharedState::new());
        set_privacy(&shared, Arc::new(privacy(true)));
        *lock(&shared.sink) = Box::new(RecordingToasts::default());
        set_slot(
            &shared,
            NotifySlot {
                slot: 0,
                notify_muted: false,
                sound: None,
            },
        );
        set_presence(&shared, unfocused());
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let thread = spawn(rx, shared.clone(), wake);
        (tx, shared, thread)
    }

    /// A chat entry for `chat_id` with the given title, optionally a private peer
    /// user id, and no recorded mute settings.
    fn bare_chat(_chat_id: i64, title: &str, user_id: Option<i64>, is_group: bool) -> ChatEntry {
        ChatEntry {
            title: title.to_string(),
            user_id,
            is_group,
            notification_settings: None,
            scope: if is_group {
                NotifyScope::Group
            } else {
                NotifyScope::Private
            },
        }
    }

    #[test]
    fn notify_input_maps_new_message_and_state_updates() {
        // A confirmed new message carries every notification-relevant field.
        let msg = message(10, false, "hello");
        assert_eq!(
            notify_input(&TgEvent::NewMessage(msg)),
            Some(NotifyInput::NewMessage {
                chat_id: 10,
                message_id: 1,
                is_outgoing: false,
                content_kind: ContentKind::Text,
                text: "hello".to_string(),
                entities: Vec::new(),
                sender: None,
                sender_chat: None,
                topic_id: None,
            })
        );
        // A full chat object is reported as a chat addition (title / peer user id /
        // group flag / notification settings), never as a title-only change.
        let info = crate::telegram::model::ChatInfo {
            is_translatable: false,
            id: 10,
            title: "Project Alpha".to_string(),
            unread_count: 0,
            unread_mention_count: 0,
            unread_reaction_count: 0,
            last_message: None,
            order: Some(100),
            positions: Vec::new(),
            kind: ChatKind::Private,
            user_id: Some(10),
            supergroup_id: None,
            avatar: None,
            permissions: crate::telegram::model::ChatPermissions::default(),
            message_auto_delete_time: None,
            notification_settings: Some(unmuted_child_settings()),
            video_chat: None,
        };
        assert_eq!(
            notify_input(&TgEvent::Chat(ChatUpdate::Full(info))),
            Some(NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: Some(10),
                is_group: false,
                notification_settings: Some(unmuted_child_settings()),
                scope: NotifyScope::Private,
            })
        );
        // An explicit notification-settings change is its own mapped input.
        let settings = muted_child_settings();
        assert_eq!(
            notify_input(&TgEvent::Chat(ChatUpdate::NotificationSettings {
                chat_id: 10,
                settings: settings.clone(),
            })),
            Some(NotifyInput::ChatSettingsChanged {
                chat_id: 10,
                settings,
            })
        );
    }

    #[test]
    fn notify_decide_uses_cached_title_alias_and_sender() {
        let prefs = prefs_aliased(
            BTreeMap::from([
                ("0:10".to_string(), "Sis".to_string()),
                ("0:99".to_string(), "Bobby".to_string()),
            ]),
            ScopeMute {
                private: false,
                group: false,
                channel: false,
            },
            Vec::new(),
        );
        let mut cache = SlotCache::default();
        cache
            .chats
            .insert(10, bare_chat(10, "Alice Smith", Some(10), false));
        cache
            .chats
            .insert(20, bare_chat(20, "Rust Guild", None, true));
        cache
            .chats
            .insert(30, bare_chat(30, "Announcements", None, true));
        cache.users.insert(99, "Bob".to_string());
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let now = Instant::now();

        // A private chat's title is replaced by its alias.
        let private = group_message(10, "hi");
        let decision = decide(
            &private,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        let toast = decision.toast.expect("a private chat must toast");
        assert!(
            toast.summary.contains("Sis"),
            "the private chat title must resolve through the alias: {toast:?}"
        );
        assert!(
            !toast.summary.contains("Alice Smith"),
            "the raw private chat title must not leak into the toast: {toast:?}"
        );

        // A group sender name resolves through the users cache and the alias.
        let mut group_message = message(20, false, "hi");
        group_message.sender = Some(99);
        let group = group_input(20, group_message);
        let decision = decide(
            &group,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        let toast = decision.toast.expect("a group message must toast");
        assert!(
            toast.summary.contains("Bobby"),
            "the group sender must resolve through the users cache plus alias: {toast:?}"
        );
        assert!(
            toast.summary.contains("Rust Guild"),
            "the group chat title must be shown: {toast:?}"
        );

        // A channel/bot sender_chat name resolves to the cached chat title.
        let mut channel_message = message(20, false, "hi");
        channel_message.sender_chat = Some(30);
        let channel = group_input(20, channel_message);
        let decision = decide(
            &channel,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        let toast = decision.toast.expect("a sender_chat message must toast");
        assert!(
            toast.summary.contains("Announcements"),
            "the sender_chat name must resolve to the cached chat title: {toast:?}"
        );
    }

    #[test]
    fn notify_chat_settings_update_changes_mute() {
        let (tx, shared, thread) = service_with_recording_sink();
        // Chat added unmuted: a message must toast.
        tx.send((
            0,
            NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: None,
                is_group: false,
                notification_settings: Some(unmuted_child_settings()),
                scope: NotifyScope::Private,
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "an unmuted chat must raise a toast"
        );

        // Chat settings change to mute_for > 0: the same message must not toast.
        tx.send((
            0,
            NotifyInput::ChatSettingsChanged {
                chat_id: 10,
                settings: muted_child_settings(),
            },
        ))
        .unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        tx.send((0, new_message(10, "hi"))).unwrap();
        wait_processed(&shared, 4, Duration::from_millis(2000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "a chat muted by mute_for must not toast"
        );

        // A settings change to use_default_mute_for with a default-muted account
        // must also suppress the toast.
        tx.send((
            0,
            NotifyInput::ChatSettingsChanged {
                chat_id: 10,
                settings: default_mute_child_settings(),
            },
        ))
        .unwrap();
        wait_processed(&shared, 5, Duration::from_millis(2000));
        let p = PrivacyPrefs::default();
        publish_prefs(
            &shared,
            0,
            Arc::new(NotifyPrefs {
                slot: "0".to_string(),
                aliases: p.aliases.clone(),
                compiled_filters: CompiledFilters::from_prefs(&p),
                compiled_alerts: CompiledAlerts::from_prefs(&p),
                hidden_chats: HashSet::new(),
                scope_muted: ScopeMute {
                    private: true,
                    group: true,
                    channel: true,
                },
            }),
        );
        tx.send((0, new_message(10, "hi"))).unwrap();
        wait_processed(&shared, 6, Duration::from_millis(2000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "a default-muted account must suppress the toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_open_focused_chat_suppresses_sound_and_toast() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = cache_with_chat(10, "Open", None);
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let presence = UiPresence {
            app_focused: true,
            window_visible: true,
            minimized: false,
            active_slot: 0,
            open_chat_id: Some(10),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &presence,
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(!decision.badge, "the focused open chat must not badge");
        assert!(
            decision.sound.is_none(),
            "the focused open chat must not sound"
        );
        assert!(
            decision.toast.is_none(),
            "the focused open chat must not toast"
        );
    }

    #[test]
    fn notify_hidden_or_minimized_window_counts_as_unfocused() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = cache_with_chat(10, "Open", None);
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        // The open chat is hidden to tray: even though the OS still reports focus,
        // an invisible window must notify (badge and toast).
        let hidden = UiPresence {
            app_focused: true,
            window_visible: false,
            minimized: false,
            active_slot: 0,
            open_chat_id: Some(10),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &hidden,
            slot.clone(),
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.badge, "a hidden window must badge");
        assert!(
            decision.toast.is_some(),
            "a hidden window must raise a toast"
        );
        // The same open chat but minimized while visible: minimized counts as not
        // focused, so it must notify too.
        let minimized = UiPresence {
            app_focused: true,
            window_visible: true,
            minimized: true,
            active_slot: 0,
            open_chat_id: Some(10),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &minimized,
            slot.clone(),
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.badge, "a minimized window must badge");
        assert!(
            decision.toast.is_some(),
            "a minimized window must raise a toast"
        );
        // The hide helper clears focus and visibility so a later message is never
        // treated as "the user is looking at it".
        let focused = UiPresence {
            app_focused: true,
            window_visible: true,
            minimized: false,
            active_slot: 0,
            open_chat_id: Some(10),
        };
        let after = presence_after_hide(focused);
        assert!(!after.focused(), "a hidden window must not be focused");
        assert!(!after.app_focused);
        assert!(!after.window_visible);
    }

    #[test]
    fn notify_service_delivers_without_ui_update() {
        let (tx, shared, thread) = service_with_recording_sink();
        // No session, no App::update, no publish_notify_state: only the setters
        // and the tap channel. A message still notifies.
        tx.send((
            0,
            NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: None,
                is_group: false,
                notification_settings: None,
                scope: NotifyScope::Private,
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(4000));
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(4000));
        let toasts = recorded_toasts(&shared);
        assert_eq!(toasts.len(), 1, "the service must deliver without the UI");
        assert!(
            toasts[0].summary.contains("Project Alpha"),
            "the toast must use the cached chat title: {toasts:?}"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_exactly_one_toast_per_message() {
        let (tx, shared, thread) = service_with_recording_sink();
        tx.send((
            0,
            NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: None,
                is_group: false,
                notification_settings: None,
                scope: NotifyScope::Private,
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(4000));
        // Feed one message once: the service must raise exactly one toast, never a
        // duplicate (the session applies the event but does not re-feed the tap).
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(4000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "one message must raise exactly one toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_auth_closed_and_forget_slot_clear_cache() {
        let (tx, shared, thread) = service_with_recording_sink();
        let added = NotifyInput::ChatAdded {
            chat_id: 10,
            title: "Project Alpha".to_string(),
            user_id: None,
            is_group: false,
            notification_settings: None,
            scope: NotifyScope::Private,
        };
        // Populate the cache, then AuthClosed clears it: the next message cannot
        // resolve the old chat title.
        tx.send((0, added.clone())).unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        tx.send((0, NotifyInput::AuthClosed)).unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 4, Duration::from_millis(2000));
        // Repopulate the cache, then ForgetSlot also clears it.
        tx.send((0, added)).unwrap();
        wait_processed(&shared, 5, Duration::from_millis(2000));
        tx.send((0, NotifyInput::ForgetSlot)).unwrap();
        wait_processed(&shared, 6, Duration::from_millis(2000));
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 7, Duration::from_millis(2000));
        let toasts = recorded_toasts(&shared);
        assert_eq!(toasts.len(), 3, "one toast per delivered message");
        assert!(
            toasts[0].summary.contains("Project Alpha"),
            "the first toast must use the cached title: {toasts:?}"
        );
        assert!(
            !toasts[1].summary.contains("Project Alpha"),
            "an AuthClosed-cleared cache must not leak the old title: {toasts:?}"
        );
        assert!(
            !toasts[2].summary.contains("Project Alpha"),
            "a ForgetSlot-cleared cache must not leak the old title: {toasts:?}"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_pending_badge_shared_with_ui() {
        let (tx, shared, thread) = service_with_recording_sink();
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(
            pending_badge(&shared, 0),
            1,
            "the service must record the pending badge"
        );
        clear_badge(&shared, 0);
        assert_eq!(
            pending_badge(&shared, 0),
            0,
            "clearing the badge must reset it"
        );
        drop(tx);
        let _ = thread.join();
    }

    /// The toast-close keys recorded by the shared recording sink.
    fn recorded_closes(shared: &SharedState) -> Vec<String> {
        let guard = lock(&shared.sink);
        let rec = guard
            .as_ref()
            .as_any()
            .downcast_ref::<RecordingToasts>()
            .expect("recording sink");
        rec.1.clone()
    }

    /// Build a one-item notification-group input with full control over the
    /// group kind, sound id and the notification item.
    fn group_input_with_item(
        chat_id: i64,
        kind: NotificationGroupKind,
        sound_id: i64,
        item: NotificationItem,
        removed: Vec<i32>,
    ) -> NotifyInput {
        NotifyInput::NotificationGroup {
            group_id: item.id,
            kind,
            chat_id,
            settings_chat_id: 0,
            sound_id,
            total_count: 1,
            added: vec![item],
            removed,
        }
    }

    /// A notification item with the given body and silent flag.
    fn item(id: i32, is_silent: bool, body: NotificationBody) -> NotificationItem {
        NotificationItem {
            id,
            date: 100,
            is_silent,
            body,
        }
    }

    /// A non-silent [`NotificationBody::NewMessage`] item whose notification id
    /// and message id can differ: real message ids are large (e.g. 1048576),
    /// while TDLib notification ids are small int32 (e.g. 5). The two never
    /// share an id space.
    fn item_with_message(id: i32, message_id: i64) -> NotificationItem {
        let mut message = message(10, false, "hi");
        message.id = message_id;
        item(
            id,
            false,
            NotificationBody::NewMessage {
                message: Box::new(message),
                show_preview: true,
            },
        )
    }

    /// Build a notification-group input with full control over the group id and
    /// the added/removed lists (used to exercise the group-id/notification-id
    /// close rules with realistic, distinct id spaces).
    #[allow(clippy::too_many_arguments)]
    fn group_input_full(
        group_id: i32,
        chat_id: i64,
        kind: NotificationGroupKind,
        sound_id: i64,
        added: Vec<NotificationItem>,
        removed: Vec<i32>,
    ) -> NotifyInput {
        NotifyInput::NotificationGroup {
            group_id,
            kind,
            chat_id,
            settings_chat_id: 0,
            sound_id,
            total_count: added.len() as i32,
            added,
            removed,
        }
    }

    #[test]
    fn notify_input_maps_notification_group_to_owned_data() {
        let ev = TgEvent::NotificationGroup {
            group_id: 5,
            kind: NotificationGroupKind::Messages,
            chat_id: 10,
            settings_chat_id: 0,
            sound_id: 1,
            total_count: 1,
            added: vec![item(
                1,
                false,
                NotificationBody::NewMessage {
                    message: Box::new(message(10, false, "hi")),
                    show_preview: true,
                },
            )],
            removed: vec![2],
        };
        let input = notify_input(&ev).expect("a notification group must map");
        match input {
            NotifyInput::NotificationGroup {
                group_id,
                kind,
                chat_id,
                settings_chat_id,
                sound_id,
                total_count,
                added,
                removed,
            } => {
                assert_eq!(group_id, 5);
                assert_eq!(kind, NotificationGroupKind::Messages);
                assert_eq!(chat_id, 10);
                assert_eq!(settings_chat_id, 0);
                assert_eq!(sound_id, 1);
                assert_eq!(total_count, 1);
                assert_eq!(added.len(), 1);
                assert_eq!(removed, vec![2]);
            }
            other => panic!("expected a notification group, got {other:?}"),
        }
    }

    #[test]
    fn notify_input_maps_active_notifications_to_owned_data() {
        let ev = TgEvent::ActiveNotifications {
            groups: vec![(5, 10, vec![1, 2])],
        };
        let input = notify_input(&ev).expect("active notifications must map");
        match input {
            NotifyInput::ActiveNotifications { groups } => {
                assert_eq!(groups, vec![(5, 10, vec![1, 2])]);
            }
            other => panic!("expected active notifications, got {other:?}"),
        }
    }

    #[test]
    fn decide_notification_toasts_an_unmuted_chat() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &group_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.badge, "an unmuted chat must badge");
        assert_eq!(decision.sound.as_deref(), Some("chime"));
        assert!(decision.toast.is_some(), "an unmuted chat must toast");
    }

    #[test]
    fn decide_notification_sound_requires_non_silent_and_nonzero() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let now = Instant::now();
        let body = || NotificationBody::NewMessage {
            message: Box::new(message(10, false, "hi")),
            show_preview: true,
        };
        // A silent notification never sounds.
        let silent = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            1,
            item(1, true, body()),
            vec![],
        );
        let decision = decide(
            &silent,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        assert!(
            decision.sound.is_none(),
            "a silent notification must not sound"
        );
        // A zero group sound id never sounds.
        let zero = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            0,
            item(1, false, body()),
            vec![],
        );
        let decision = decide(
            &zero,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        assert!(decision.sound.is_none(), "a zero sound id must not sound");
        // A normal non-silent group with a nonzero sound id sounds.
        let audible = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            1,
            item(1, false, body()),
            vec![],
        );
        let decision = decide(
            &audible,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        assert_eq!(decision.sound.as_deref(), Some("chime"));
    }

    #[test]
    fn decide_notification_push_message_uses_text_or_new_message() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let now = Instant::now();
        let with_text = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            1,
            item(
                1,
                false,
                NotificationBody::NewPushMessage {
                    message_id: 9,
                    sender_name: "Bob".to_string(),
                    is_outgoing: false,
                    text: Some("hi there".to_string()),
                },
            ),
            vec![],
        );
        let decision = decide(
            &with_text,
            &cache,
            &prefs,
            &unfocused(),
            slot.clone(),
            &privacy(true),
            now,
        );
        let toast = decision.toast.expect("a push message must toast");
        assert!(
            toast.body.contains("hi there"),
            "push text must be shown: {toast:?}"
        );
        // A push message without text falls back to "New message" (never blank).
        let no_text = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            1,
            item(
                2,
                false,
                NotificationBody::NewPushMessage {
                    message_id: 10,
                    sender_name: "Bob".to_string(),
                    is_outgoing: false,
                    text: None,
                },
            ),
            vec![],
        );
        let decision = decide(
            &no_text,
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            now,
        );
        let toast = decision.toast.expect("a text-less push message must toast");
        assert_eq!(toast.body, "New message");
    }

    #[test]
    fn decide_notification_show_preview_false_redacts_body() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = cache_with_chat(10, "Project Alpha", None);
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let hidden = group_input_with_item(
            10,
            NotificationGroupKind::Messages,
            1,
            item(
                1,
                false,
                NotificationBody::NewMessage {
                    message: Box::new(message(10, false, "hi")),
                    show_preview: false,
                },
            ),
            vec![],
        );
        let decision = decide(
            &hidden,
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        let toast = decision.toast.expect("a hidden-preview message must toast");
        assert_eq!(toast.body, "New message");
        assert_eq!(toast.summary, "Project Alpha");
    }

    #[test]
    fn decide_notification_secret_chat_and_call_produce_no_toast() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let now = Instant::now();
        for kind in [
            NotificationGroupKind::SecretChat,
            NotificationGroupKind::Calls,
            NotificationGroupKind::Other,
        ] {
            let input = group_input_with_item(
                10,
                kind,
                1,
                item(
                    1,
                    false,
                    NotificationBody::NewMessage {
                        message: Box::new(message(10, false, "hi")),
                        show_preview: true,
                    },
                ),
                vec![],
            );
            let decision = decide(
                &input,
                &cache,
                &prefs,
                &unfocused(),
                slot.clone(),
                &privacy(true),
                now,
            );
            assert!(!decision.badge, "{kind:?} must not badge");
            assert!(decision.sound.is_none(), "{kind:?} must not sound");
            assert!(decision.toast.is_none(), "{kind:?} must not toast");
        }
    }

    #[test]
    fn decide_notification_mentions_group_toasts() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let input = group_input_with_item(
            10,
            NotificationGroupKind::Mentions,
            1,
            item(
                1,
                false,
                NotificationBody::NewMessage {
                    message: Box::new(message(10, false, "hi")),
                    show_preview: true,
                },
            ),
            vec![],
        );
        let decision = decide(
            &input,
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        assert!(decision.toast.is_some(), "a mentions group must toast");
    }

    #[test]
    fn decide_new_message_unmuted_chat_is_silent() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let decision = decide(
            &new_message(10, "hi"),
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        // TDLib will notify this chat via a group; the raw NewMessage path must
        // stay fully silent (no badge, no sound, no toast).
        assert!(!decision.badge, "an unmuted-chat NewMessage must not badge");
        assert!(
            decision.sound.is_none(),
            "an unmuted-chat NewMessage must not sound"
        );
        assert!(
            decision.toast.is_none(),
            "an unmuted-chat NewMessage must not toast"
        );
    }

    #[test]
    fn notify_removed_ids_close_toast() {
        let (tx, shared, thread) = service_with_recording_sink();
        // A notification with notification id 5 but a large real message id
        // (1048576): the id spaces are distinct, so a removal must use the
        // NOTIFICATION id, never the message id.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(5, 1048576)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(recorded_toasts(&shared).len(), 1);
        // TDLib drops the group's notifications (removed_notification_ids = [5]):
        // the toast must close.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                Vec::new(),
                vec![5],
            ),
        ))
        .unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            vec!["0:10".to_string()],
            "removing the last notification id must close the chat toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_partial_removal_keeps_toast() {
        let (tx, shared, thread) = service_with_recording_sink();
        // Two active notifications in one group: ids 5 (message 1048576) and 6
        // (message 2097152). Both notification and message ids are distinct.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(5, 1048576), item_with_message(6, 2097152)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // Removing only one of the two active notification ids must NOT close the
        // toast: another active id for the same chat remains.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                Vec::new(),
                vec![5],
            ),
        ))
        .unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            Vec::<String>::new(),
            "a partial removal must keep the chat toast open"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_add_and_remove_oldest_in_same_update_keeps_toast() {
        let (tx, shared, thread) = service_with_recording_sink();
        // One update that simultaneously removes the oldest notification id (5)
        // and adds a new one (7, message 2097152): the group still has an active
        // notification, so the toast must never be closed, but the new
        // notification must be shown.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(7, 2097152)],
                vec![5],
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "the new notification must toast"
        );
        assert_eq!(
            recorded_closes(&shared),
            Vec::<String>::new(),
            "an update that both adds and removes must never close the toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn notify_close_waits_for_all_groups_of_chat() {
        let (tx, shared, thread) = service_with_recording_sink();
        // Two separate groups for the same chat (Messages and Mentions). A toast
        // is raised for each; removal must only close when NO group for the chat
        // still has an active notification.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(5, 1048576)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((
            0,
            group_input_full(
                6,
                10,
                NotificationGroupKind::Mentions,
                1,
                vec![item_with_message(6, 2097152)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(recorded_toasts(&shared).len(), 2, "one toast per group");
        // Emptying only the Messages group leaves the Mentions group active: no close.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                Vec::new(),
                vec![5],
            ),
        ))
        .unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            Vec::<String>::new(),
            "emptying one group of a chat must not close it while another is active"
        );
        // Emptying the last remaining group closes the chat toast exactly once.
        tx.send((
            0,
            group_input_full(
                6,
                10,
                NotificationGroupKind::Mentions,
                1,
                Vec::new(),
                vec![6],
            ),
        ))
        .unwrap();
        wait_processed(&shared, 4, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            vec!["0:10".to_string()],
            "emptying every group of a chat must close its toast once"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn service_active_notifications_close_stale_group_toasts() {
        let (tx, shared, thread) = service_with_recording_sink();
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(5, 1048576)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(recorded_toasts(&shared).len(), 1);
        // TDLib reports only a different active group: group id 5 (chat 10) is no
        // longer active, so its chat toast must close.
        tx.send((
            0,
            NotifyInput::ActiveNotifications {
                groups: vec![(9, 11, vec![1])],
            },
        ))
        .unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            vec!["0:10".to_string()],
            "a stale active group must close its chat toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn service_active_notifications_stale_group_respects_other_chat_group() {
        let (tx, shared, thread) = service_with_recording_sink();
        // Two groups for the same chat (Messages and Mentions), both active.
        tx.send((
            0,
            group_input_full(
                5,
                10,
                NotificationGroupKind::Messages,
                1,
                vec![item_with_message(5, 1048576)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((
            0,
            group_input_full(
                6,
                10,
                NotificationGroupKind::Mentions,
                1,
                vec![item_with_message(6, 2097152)],
                Vec::new(),
            ),
        ))
        .unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(recorded_toasts(&shared).len(), 2);
        // TDLib stops reporting group 5 but keeps group 6 for the same chat: the
        // stale pruning must NOT close, because another group is still active.
        tx.send((
            0,
            NotifyInput::ActiveNotifications {
                groups: vec![(6, 10, vec![6])],
            },
        ))
        .unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            Vec::<String>::new(),
            "a stale group for a chat with another active group must not close"
        );
        // Now TDLib reports nothing active: the chat toast must close once.
        tx.send((0, NotifyInput::ActiveNotifications { groups: Vec::new() }))
            .unwrap();
        wait_processed(&shared, 4, Duration::from_millis(2000));
        assert_eq!(
            recorded_closes(&shared),
            vec!["0:10".to_string()],
            "an empty active list must close the chat toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn service_new_message_keyword_alert_records_dedupe_no_double_toast() {
        let (tx, shared, thread) = service_with_recording_sink();
        // A muted-by-TDLib chat plus a keyword alert: the NewMessage keyword-alert
        // path is the only thing that may toast here.
        tx.send((
            0,
            NotifyInput::ChatAdded {
                chat_id: 10,
                title: "Project Alpha".to_string(),
                user_id: None,
                is_group: false,
                notification_settings: Some(muted_child_settings()),
                scope: NotifyScope::Private,
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        let prefs = prefs_with(
            Vec::new(),
            vec![KeywordAlert {
                id: 1,
                scope: FilterScope::Global,
                pattern: "hi".to_string(),
                is_regex: false,
                case_sensitive: false,
                enabled: true,
            }],
        );
        publish_prefs(&shared, 0, Arc::new(prefs));
        // A matching message toasts and records the (chat, message) dedupe entry.
        tx.send((0, new_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        assert_eq!(recorded_toasts(&shared).len(), 1);
        // A later group carrying the same message id must not double-toast.
        tx.send((0, group_message(10, "hi"))).unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        assert_eq!(
            recorded_toasts(&shared).len(),
            1,
            "a message already toasted must never double-toast"
        );
        drop(tx);
        let _ = thread.join();
    }

    /// A test [`TdCommandSink`] that captures raw JSON payloads for assertions.
    #[derive(Default)]
    struct FakeCommandSink {
        commands: Mutex<Vec<String>>,
    }

    impl FakeCommandSink {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// The JSON payloads captured so far.
        fn commands(&self) -> Vec<String> {
            self.commands
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    impl TdCommandSink for FakeCommandSink {
        fn send_json(&self, json: String) {
            self.commands
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(json);
        }
    }

    /// A group-chat routing target; private chats use `target_private`.
    fn target_group(slot: u32, chat_id: i64, message_id: i64, topic: Option<i32>) -> ToastTarget {
        ToastTarget {
            slot,
            chat_id,
            message_id,
            is_private: false,
            topic,
        }
    }

    /// A private-chat routing target.
    fn target_private(slot: u32, chat_id: i64, message_id: i64) -> ToastTarget {
        ToastTarget {
            slot,
            chat_id,
            message_id,
            is_private: true,
            topic: None,
        }
    }

    /// A [`NotifyInput::ToastAction`] for the given target/action.
    fn toast_action_input(target: ToastTarget, action: ToastAction) -> NotifyInput {
        NotifyInput::ToastAction { target, action }
    }

    #[test]
    fn toast_action_open_pushes_open_chat_ui_request() {
        let (tx, shared, thread) = service_with_recording_sink();
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((0, toast_action_input(target, ToastAction::Open)))
            .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(
            pop_ui_request(&shared),
            Some(UiRequest::OpenChat {
                slot: 0,
                chat_id: 777_000_123,
                focus_composer: false,
            })
        );
        assert_eq!(pop_ui_request(&shared), None);
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_reply_pushes_focus_composer_ui_request() {
        let (tx, shared, thread) = service_with_recording_sink();
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((0, toast_action_input(target, ToastAction::Reply)))
            .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert_eq!(
            pop_ui_request(&shared),
            Some(UiRequest::OpenChat {
                slot: 0,
                chat_id: 777_000_123,
                focus_composer: true,
            })
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_mark_read_sends_view_messages_and_closes() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((0, toast_action_input(target, ToastAction::MarkRead)))
            .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        let cmds = sink.commands();
        assert_eq!(cmds.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(&cmds[0]).expect("valid json");
        assert_eq!(parsed["@type"], "viewMessages");
        assert_eq!(parsed["chat_id"], 777_000_123);
        assert_eq!(parsed["message_ids"][0], 2_097_152);
        assert_eq!(parsed["source"]["@type"], "messageSourceNotification");
        assert_eq!(parsed["force_read"], true);
        // Marking read closes the toast for the chat.
        assert_eq!(
            recorded_closes(&shared),
            vec![coalesce_key("0", 777_000_123)]
        );
        // No UI request is pushed.
        assert_eq!(pop_ui_request(&shared), None);
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_empty_inline_reply_sends_nothing() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((
            0,
            toast_action_input(target, ToastAction::InlineReply("   ".to_string())),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // No command, no close, no navigation.
        assert!(sink.commands().is_empty());
        assert!(recorded_closes(&shared).is_empty());
        assert_eq!(pop_ui_request(&shared), None);
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_overlong_inline_reply_falls_back_to_composer() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        let long = "x".repeat(MAX_INLINE_REPLY_CHARS + 1);
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((
            0,
            toast_action_input(target, ToastAction::InlineReply(long)),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // No command is sent; the chat opens with the composer focused.
        assert!(sink.commands().is_empty());
        assert_eq!(
            pop_ui_request(&shared),
            Some(UiRequest::OpenChat {
                slot: 0,
                chat_id: 777_000_123,
                focus_composer: true,
            })
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_inline_reply_group_replies_to_message() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        let target = target_group(0, -1_001_234_567_890, 1_048_576, Some(9));
        tx.send((
            0,
            toast_action_input(target, ToastAction::InlineReply("  hi there  ".to_string())),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        let cmds = sink.commands();
        assert_eq!(cmds.len(), 2);
        let send: serde_json::Value = serde_json::from_str(&cmds[0]).expect("valid json");
        assert_eq!(send["@type"], "sendMessage");
        assert_eq!(send["chat_id"], -1_001_234_567_890i64);
        assert_eq!(send["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(send["topic_id"]["forum_topic_id"], 9);
        // A group reply always attaches the exact reply_to payload for the source
        // message (never null).
        assert_eq!(
            send["reply_to"],
            serde_json::json!({
                "@type": "inputMessageReplyToMessage",
                "message_id": 1_048_576,
                "quote": null,
                "checklist_task_id": 0,
                "poll_option_id": "",
            })
        );
        assert_eq!(send["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(
            send["input_message_content"]["text"]["text"], "hi there",
            "the reply is trimmed and sent verbatim"
        );
        // The reply marks the source message read, never parses markdown.
        let view: serde_json::Value = serde_json::from_str(&cmds[1]).expect("valid json");
        assert_eq!(view["@type"], "viewMessages");
        assert_eq!(view["message_ids"][0], 1_048_576);
        assert_eq!(
            recorded_closes(&shared),
            vec![coalesce_key("0", -1_001_234_567_890)]
        );
        assert_eq!(pop_ui_request(&shared), None);
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_inline_reply_forum_topic_sets_topic_id() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        // A group message inside a forum topic routes the reply with topic_id set.
        let target = target_group(0, -1_001_234_567_890, 1_048_576, Some(42));
        tx.send((
            0,
            toast_action_input(target, ToastAction::InlineReply("hi".to_string())),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        let cmds = sink.commands();
        assert_eq!(cmds.len(), 2);
        let send: serde_json::Value = serde_json::from_str(&cmds[0]).expect("valid json");
        assert_eq!(send["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(send["topic_id"]["forum_topic_id"], 42);
        assert_eq!(
            send["reply_to"]["message_id"], 1_048_576,
            "a forum reply still quotes the source message"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_inline_reply_private_omits_reply_to() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((
            0,
            toast_action_input(target, ToastAction::InlineReply("hi".to_string())),
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        let cmds = sink.commands();
        assert_eq!(cmds.len(), 2);
        let send: serde_json::Value = serde_json::from_str(&cmds[0]).expect("valid json");
        assert_eq!(send["chat_id"], 777_000_123);
        assert_eq!(send["topic_id"], serde_json::Value::Null);
        assert_eq!(send["reply_to"], serde_json::Value::Null);
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_without_command_sink_sends_nothing() {
        let (tx, shared, thread) = service_with_recording_sink();
        // No command sink is registered for slot 0.
        let target = target_private(0, 777_000_123, 2_097_152);
        tx.send((0, toast_action_input(target, ToastAction::MarkRead)))
            .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // The close still happens; the command send is silently dropped.
        assert_eq!(
            recorded_closes(&shared),
            vec![coalesce_key("0", 777_000_123)]
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn toast_action_forget_slot_removes_command_sink() {
        let (tx, shared, thread) = service_with_recording_sink();
        let sink = FakeCommandSink::new();
        set_command_sink(&shared, 0, sink.clone());
        tx.send((0, NotifyInput::ForgetSlot)).unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        assert!(
            lock(&shared.cmd_sinks).get(&0).is_none(),
            "ForgetSlot must drop the slot command sink"
        );
        drop(tx);
        let _ = thread.join();
    }

    #[test]
    fn compose_toast_carries_target_on_keyword_alert() {
        // A keyword-alert toast from a muted group routes to its chat with actions.
        let privacy = privacy(true);
        // "hi" in a muted group with an open unfocused slot -> a toast is composed.
        let input = crate::telegram::desktop_notify::ToastInput {
            slot: "0".to_string(),
            chat_id: -1_001_234_567_890,
            chat_title: "Group".to_string(),
            sender_name: Some("Alice".to_string()),
            text: "hi there".to_string(),
            chat_hidden_locally: false,
            keyword_alert: true,
            show_preview: true,
            target: target_group(0, -1_001_234_567_890, 1_048_576, Some(9)),
        };
        let req = crate::telegram::desktop_notify::compose_toast(&input, &privacy).expect("toast");
        assert_eq!(
            req.target,
            Some(target_group(0, -1_001_234_567_890, 1_048_576, Some(9)))
        );
    }

    #[test]
    fn toast_target_carries_message_id_from_group() {
        // A group notification with a small notification id (5) must route to the
        // real message id (2097152), never to the notification id.
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let input = group_input_with_item(
            -1_001_234_567_890,
            NotificationGroupKind::Messages,
            1,
            item_with_message(5, 2_097_152),
            vec![],
        );
        let decision = decide(
            &input,
            &cache,
            &prefs,
            &unfocused(),
            slot,
            &privacy(true),
            Instant::now(),
        );
        let req = decision.toast.expect("an unmuted chat must toast");
        let target = req.target.expect("a toast must carry a routing target");
        assert_eq!(
            target.message_id, 2_097_152,
            "the toast must route to the message id, not the notification id"
        );
        assert_eq!(target.chat_id, -1_001_234_567_890);
    }

    #[test]
    fn scope_mute_change_republishes_notify_prefs() {
        use std::sync::Arc;
        let shared = SharedState::new();
        // Publish a prefs snapshot whose scope-mute triple has a group mute.
        let mut first = prefs_with(Vec::new(), Vec::new());
        first.scope_muted = ScopeMute {
            private: false,
            group: true,
            channel: false,
        };
        publish_prefs(&shared, 7, Arc::new(first));
        let stored = { lock(&shared.prefs).get(&7).cloned() }.expect("first prefs stored");
        assert!(stored.scope_muted.group);
        // A change that alters ONLY the scope-mute triple must still republish: the
        // `NotifyPrefs` PartialEq compares `scope_muted`, so publish_prefs detects the
        // change and replaces the stored Arc (it is not a no-op).
        let mut second = stored.as_ref().clone();
        second.scope_muted.group = false;
        second.scope_muted.private = true;
        assert_ne!(stored.scope_muted, second.scope_muted);
        publish_prefs(&shared, 7, Arc::new(second));
        let after = { lock(&shared.prefs).get(&7).cloned() }.expect("prefs republished");
        assert!(after.scope_muted.private);
        assert!(!after.scope_muted.group);
    }
}
