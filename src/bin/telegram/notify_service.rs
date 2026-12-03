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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crate::telegram::chat_mute::ChatNotificationSettings;
use crate::telegram::desktop_notify::{ToastInput, ToastRequest, ToastSink, compose_toast};
use crate::telegram::filters::{CompiledAlerts, CompiledFilters, FilterVerdict};
use crate::telegram::model::{AuthState, ChatKind, ChatUpdate, ContentKind, TgEvent};
use crate::telegram::notifications::{NotificationPolicy, Notifier, SoundPlayer};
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

// ------------------------------------------------------------------ inputs

/// Notification-relevant data extracted on the client worker thread by the pure
/// [`notify_input`]. Owned, never a reference into a [`TgEvent`], so no clone
/// of a message is required.
#[derive(Debug, Clone, PartialEq)]
pub enum NotifyInput {
    /// A confirmed, non-pending new message (incoming or outgoing).
    NewMessage {
        chat_id: i64,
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
    /// A full chat object arrived (`updateNewChat` or a `chat` reply).
    ChatAdded {
        chat_id: i64,
        title: String,
        user_id: Option<i64>,
        is_group: bool,
        notification_settings: Option<ChatNotificationSettings>,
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
    /// The account logged out / authorization closed; drop the slot cache.
    AuthClosed,
    /// Explicitly forget a slot's cache (account removed). Sent by the host.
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
            is_outgoing: m.is_outgoing,
            content_kind: m.content_kind,
            text: m.text.clone(),
            entities: m.entities.clone(),
            sender: m.sender,
            sender_chat: m.sender_chat,
            topic_id: m.topic_id,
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
    /// Whether the account's default notification mute is on.
    pub default_notification_muted: bool,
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

/// The service's own per-slot cache of chat and user display data. Not shared;
/// cleared on [`NotifyInput::AuthClosed`] and [`NotifyInput::ForgetSlot`].
#[derive(Debug, Default)]
pub struct SlotCache {
    pub chats: HashMap<i64, ChatEntry>,
    pub users: HashMap<i64, String>,
}

/// One cached chat's display data and authoritative notification settings.
#[derive(Debug)]
pub struct ChatEntry {
    pub title: String,
    pub user_id: Option<i64>,
    pub is_group: bool,
    pub notification_settings: Option<ChatNotificationSettings>,
}

impl ChatEntry {
    fn default_for(chat_id: i64) -> Self {
        let _ = chat_id;
        Self {
            title: "Chat".to_string(),
            user_id: None,
            is_group: false,
            notification_settings: None,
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

/// Decide what to notify for a new message. Pure and side-effect free; no
/// threads, no shared state, no clock dependence on anything but `_now`.
///
/// Runs the exact same rule as the host's old `process_notifications` (which
/// drained `incoming_notices`): the filter/keyword verdicts are computed from
/// the *raw* message text, while the toast body goes through spoiler masking
/// and [`friendly_label`]; a keyword alert bypasses chat mute unless the
/// message is Hide-filtered; account mute, outgoing messages and the focused
/// open chat all suppress sound/toast exactly as before.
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
    let NotifyInput::NewMessage {
        chat_id,
        is_outgoing,
        content_kind,
        text,
        entities,
        sender,
        sender_chat,
        topic_id,
    } = input
    else {
        return NotifyDecision {
            badge: false,
            sound: None,
            toast: None,
        };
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
    let chat_muted = chat
        .and_then(|c| c.notification_settings.as_ref())
        .map(|s| {
            if s.use_default_mute_for {
                prefs.default_notification_muted
            } else {
                s.mute_for > 0
            }
        })
        .unwrap_or(false);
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
    let alert_bypasses_mute = keyword_alert && filter != FilterVerdict::Hide;
    let effective_chat_muted = if alert_bypasses_mute {
        false
    } else {
        chat_muted
    };
    let is_active_account = presence.active_slot == slot_prefs.slot;
    let is_open_chat = presence.open_chat_id == Some(chat_id);
    let policy = NotificationPolicy::should_notify(
        slot_prefs.notify_muted,
        effective_chat_muted,
        is_outgoing,
        presence.focused(),
        is_active_account,
        is_open_chat,
    );
    let open_focused = presence.focused() && is_active_account && is_open_chat;
    let badge = policy.show_badge && !slot_prefs.notify_muted && !open_focused;
    let sound = if policy.play_sound {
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
        default_notification_muted: false,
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
            NotifyInput::NewMessage { .. } => {
                let prefs = {
                    let guard = lock(&shared.prefs);
                    guard.get(&slot).cloned()
                };
                let prefs = prefs.unwrap_or_else(|| Arc::new(default_prefs(&slot.to_string())));
                let slot_prefs = {
                    let guard = lock(&shared.slots);
                    guard
                        .get(&slot)
                        .cloned()
                        .unwrap_or_else(|| NotifySlot::silent(slot))
                };
                let privacy = { lock(&shared.privacy).clone() };
                let presence = { *lock(&shared.presence) };
                let decision = decide(
                    &input,
                    cache.entry(slot).or_default(),
                    &prefs,
                    &presence,
                    slot_prefs,
                    &privacy,
                    now,
                );
                dispatch(decision, slot, now, &shared, &wake);
            }
            NotifyInput::ChatAdded {
                chat_id,
                title,
                user_id,
                is_group,
                notification_settings,
            } => {
                let slot_cache = cache.entry(slot).or_default();
                slot_cache.chats.insert(
                    *chat_id,
                    ChatEntry {
                        title: title.clone(),
                        user_id: *user_id,
                        is_group: *is_group,
                        notification_settings: notification_settings.clone(),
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
            NotifyInput::AuthClosed | NotifyInput::ForgetSlot => {
                cache.remove(&slot);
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
    use crate::telegram::model::Message;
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
            default_notification_muted: false,
        }
    }

    /// A [`NotifyPrefs`] for slot "0" with explicit aliases and a default-mute
    /// flag; used to test alias resolution and the default-mute path in
    /// [`decide`].
    fn prefs_aliased(
        aliases: BTreeMap<String, String>,
        default_notification_muted: bool,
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
            default_notification_muted,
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
        let mut cache = SlotCache::default();
        cache.chats.insert(
            chat_id,
            ChatEntry {
                title: title.to_string(),
                user_id: None,
                is_group: false,
                notification_settings: settings,
            },
        );
        cache
    }

    fn new_message(chat_id: i64, text: &str) -> NotifyInput {
        NotifyInput::NewMessage {
            chat_id,
            is_outgoing: false,
            content_kind: ContentKind::Text,
            text: text.to_string(),
            entities: Vec::new(),
            sender: None,
            sender_chat: None,
            topic_id: None,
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
            &new_message(10, "hi"),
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
    fn decide_masks_spoiler_text_in_toast_body() {
        let prefs = prefs_with(Vec::new(), Vec::new());
        let cache = SlotCache::default();
        let slot = NotifySlot {
            slot: 0,
            notify_muted: false,
            sound: Some("chime".to_string()),
        };
        let mut input = new_message(10, "see the spoiler: soon");
        // Mark the trailing "soon" (utf16 offsets 17..21) as a spoiler.
        let NotifyInput::NewMessage { entities, .. } = &mut input else {
            unreachable!()
        };
        entities.push(TextEntity {
            offset_utf16: 17,
            length_utf16: 4,
            kind: EntityKind::Spoiler,
        });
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
            &new_message(10, "hi"),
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
            &new_message(10, "hi"),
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
            &new_message(10, "hi"),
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
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        // Authorization closes: the cache must be dropped.
        tx.send((0, NotifyInput::AuthClosed)).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        // A new message in the now-unknown chat must not resolve to the old title.
        tx.send((0, new_message(10, "hi"))).unwrap();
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
            id: 10,
            title: "Project Alpha".to_string(),
            unread_count: 0,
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
            false,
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
        let private = new_message(10, "hi");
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
        let group = NotifyInput::NewMessage {
            chat_id: 20,
            is_outgoing: false,
            content_kind: ContentKind::Text,
            text: "hi".to_string(),
            entities: Vec::new(),
            sender: Some(99),
            sender_chat: None,
            topic_id: None,
        };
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
        let channel = NotifyInput::NewMessage {
            chat_id: 20,
            is_outgoing: false,
            content_kind: ContentKind::Text,
            text: "hi".to_string(),
            entities: Vec::new(),
            sender: None,
            sender_chat: Some(30),
            topic_id: None,
        };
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
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((0, new_message(10, "hi"))).unwrap();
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
                default_notification_muted: true,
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
            &new_message(10, "hi"),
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
            &new_message(10, "hi"),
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
            &new_message(10, "hi"),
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
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(4000));
        tx.send((0, new_message(10, "hi"))).unwrap();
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
            },
        ))
        .unwrap();
        wait_processed(&shared, 1, Duration::from_millis(4000));
        // Feed one message once: the service must raise exactly one toast, never a
        // duplicate (the session applies the event but does not re-feed the tap).
        tx.send((0, new_message(10, "hi"))).unwrap();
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
        };
        // Populate the cache, then AuthClosed clears it: the next message cannot
        // resolve the old chat title.
        tx.send((0, added.clone())).unwrap();
        wait_processed(&shared, 1, Duration::from_millis(2000));
        tx.send((0, new_message(10, "hi"))).unwrap();
        wait_processed(&shared, 2, Duration::from_millis(2000));
        tx.send((0, NotifyInput::AuthClosed)).unwrap();
        wait_processed(&shared, 3, Duration::from_millis(2000));
        tx.send((0, new_message(10, "hi"))).unwrap();
        wait_processed(&shared, 4, Duration::from_millis(2000));
        // Repopulate the cache, then ForgetSlot also clears it.
        tx.send((0, added)).unwrap();
        wait_processed(&shared, 5, Duration::from_millis(2000));
        tx.send((0, NotifyInput::ForgetSlot)).unwrap();
        wait_processed(&shared, 6, Duration::from_millis(2000));
        tx.send((0, new_message(10, "hi"))).unwrap();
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
        tx.send((0, new_message(10, "hi"))).unwrap();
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
}
