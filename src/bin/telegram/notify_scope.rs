//! Notification *scope* settings (account-level defaults) and the exceptions list.
//!
//! This module owns the account-scope slice of notification settings: the typed
//! [`NotifyScope`] enum, a fail-closed mirror of TDLib's `scopeNotificationSettings`
//! ([`ScopeSettings`]), the JSON builders for `getScopeNotificationSettings` /
//! `setScopeNotificationSettings` / `getChatNotificationSettingsExceptions` /
//! `resetAllNotificationSettings`, and the ([`NotifyScopeState`]) that tracks the
//! per-scope defaults and per-scope exception lists with bounded in-flight
//! correlation. It deliberately does **not** touch the session or UI: the lead
//! wires it in, sends each JSON verbatim, routes `updateScopeNotificationSettings`
//! and the correlated `scopeNotificationSettings` / `chats` replies back here
//! (via the exact `fzno` / `fzne` `@extra` correlation), and publishes the
//! resulting mute triple to the notification service.
//!
//! # Pinned schema
//!
//! Pinned against the project's `docs/td_api.tl`:
//!
//! ```text
//! scopeNotificationSettings mute_for:int32 sound_id:int64 show_preview:Bool
//!     use_default_mute_stories:Bool mute_stories:Bool story_sound_id:int64
//!     show_story_poster:Bool disable_pinned_message_notifications:Bool
//!     disable_mention_notifications:Bool = ScopeNotificationSettings;
//! notificationSettingsScopePrivateChats / GroupChats / ChannelChats = NotificationSettingsScope;
//! getScopeNotificationSettings scope:NotificationSettingsScope = ScopeNotificationSettings;
//! setScopeNotificationSettings scope:NotificationSettingsScope
//!     notification_settings:scopeNotificationSettings = Ok;
//! getChatNotificationSettingsExceptions scope:NotificationSettingsScope compare_sound:Bool = Chats;
//! resetAllNotificationSettings = Ok;
//! ```
//!
//! # Correlation discipline
//!
//! * **Exact per-lane prefixes.** Scope-settings requests use `fzno<digits>` and
//!   exceptions requests use `fzne<digits>`, both strictly decimal-digit suffixes.
//!   `fzne` is free in the crate; `fzns` is *not* used here because it already
//!   belongs to the network-stats controller, whose token tail is canonical hex -
//!   and every decimal-digit tail is also a valid canonical-hex tail, so the two
//!   lanes would steal each other's replies. (`fzno` is prefix-disjoint from every
//!   other lane and from `fzns`.)
//! * **Bounded.** The state keeps at most one in-flight exceptions request per
//!   scope; settings requests are re-armed at most once per Ready entry and track
//!   their `@extra` -> scope correlation. A reply whose `@extra` is not pending is
//!   dropped (fail closed).
//! * **Fail closed.** `ScopeSettings::parse` returns `None` on any missing or
//!   mistyped field; an unknown scope (not yet received) reads as *not muted*.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::telegram::chat_mute::ChatNotificationSettings;
use crate::telegram::chat_mute::FOREVER_MUTE_FOR;
use crate::telegram::model::ChatKind;

// ---------------------------------------------------------- constants

/// Prefix for every scope-settings `@extra` token. Chosen to be neither a prefix
/// of, nor prefixed by, any other `fz...` tag in the crate (see the module docs).
pub const SCOPE_SETTINGS_EXTRA_PREFIX: &str = "fzno";
/// Prefix for every exceptions-list `@extra` token (`getChatNotificationSettingsExceptions`).
pub const SCOPE_EXCEPTIONS_EXTRA_PREFIX: &str = "fzne";

/// Whether `extra` is one of this lane's own `fzno`-prefixed scope-settings tags.
/// The exact shape is `fzno` followed by one or more ASCII decimal digits.
#[must_use]
pub fn is_scope_settings_extra(extra: &str) -> bool {
    extra
        .strip_prefix(SCOPE_SETTINGS_EXTRA_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `extra` is one of this lane's own `fzne`-prefixed exceptions tags.
/// The exact shape is `fzne` followed by one or more ASCII decimal digits.
#[must_use]
pub fn is_exception_extra(extra: &str) -> bool {
    extra
        .strip_prefix(SCOPE_EXCEPTIONS_EXTRA_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

// ---------------------------------------------------------- scope kind

/// The three account-level notification scopes. Mirrors TDLib's
/// `NotificationSettingsScope` union (as an enum the host can dispatch on);
/// no raw JSON leaks out of the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotifyScope {
    Private,
    Group,
    Channel,
}

impl NotifyScope {
    /// All three scopes, in display order.
    pub const ALL: [NotifyScope; 3] = [
        NotifyScope::Private,
        NotifyScope::Group,
        NotifyScope::Channel,
    ];

    /// The TDLib `@type` string for this scope.
    #[must_use]
    pub fn tl_name(&self) -> &'static str {
        match self {
            NotifyScope::Private => "notificationSettingsScopePrivateChats",
            NotifyScope::Group => "notificationSettingsScopeGroupChats",
            NotifyScope::Channel => "notificationSettingsScopeChannelChats",
        }
    }

    /// Parse a scope from its TDLib `@type` name. `None` for anything that is not
    /// a known `NotificationSettingsScope` (fail closed: an unknown scope is dropped).
    #[must_use]
    pub fn from_tl_name(name: &str) -> Option<NotifyScope> {
        match name {
            "notificationSettingsScopePrivateChats" => Some(NotifyScope::Private),
            "notificationSettingsScopeGroupChats" => Some(NotifyScope::Group),
            "notificationSettingsScopeChannelChats" => Some(NotifyScope::Channel),
            _ => None,
        }
    }

    /// A 0-based index for array indexing (`0` private, `1` group, `2` channel).
    #[must_use]
    pub fn index(&self) -> usize {
        match self {
            NotifyScope::Private => 0,
            NotifyScope::Group => 1,
            NotifyScope::Channel => 2,
        }
    }

    /// The scope a chat kind belongs to. Private, secret and unknown chats map to
    /// the private scope; basic groups and ordinary (non-channel) supergroups map
    /// to the group scope; a channel supergroup maps to the channel scope.
    #[must_use]
    pub fn from_chat_kind(kind: &ChatKind) -> NotifyScope {
        match kind {
            ChatKind::Private | ChatKind::Secret { .. } | ChatKind::Unknown => NotifyScope::Private,
            ChatKind::BasicGroup | ChatKind::Supergroup { is_channel: false } => NotifyScope::Group,
            ChatKind::Supergroup { is_channel: true } => NotifyScope::Channel,
        }
    }
}

// ---------------------------------------------------------- settings mirror

/// A typed mirror of the pinned `scopeNotificationSettings` struct. All nine
/// fields are present; `mute_for` is int32, `sound_id`/`story_sound_id` are int64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSettings {
    pub mute_for: i32,
    pub sound_id: i64,
    pub show_preview: bool,
    pub use_default_mute_stories: bool,
    pub mute_stories: bool,
    pub story_sound_id: i64,
    pub show_story_poster: bool,
    pub disable_pinned_message_notifications: bool,
    pub disable_mention_notifications: bool,
}

impl ScopeSettings {
    /// Parse a `scopeNotificationSettings` object. Every required field must be
    /// present and correctly typed; otherwise `None` (fail closed). int64 fields
    /// accept a JSON number or string (TDLib may emit either).
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            mute_for: i32_at(v, "mute_for")?,
            sound_id: i64_at(v, "sound_id")?,
            show_preview: bool_at(v, "show_preview")?,
            use_default_mute_stories: bool_at(v, "use_default_mute_stories")?,
            mute_stories: bool_at(v, "mute_stories")?,
            story_sound_id: i64_at(v, "story_sound_id")?,
            show_story_poster: bool_at(v, "show_story_poster")?,
            disable_pinned_message_notifications: bool_at(
                v,
                "disable_pinned_message_notifications",
            )?,
            disable_mention_notifications: bool_at(v, "disable_mention_notifications")?,
        })
    }

    /// Serialize to the TDLib `scopeNotificationSettings` object. Includes `@type`
    /// (harmless and consistent with the codebase's other struct serialization).
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "@type": "scopeNotificationSettings",
            "mute_for": self.mute_for,
            "sound_id": self.sound_id,
            "show_preview": self.show_preview,
            "use_default_mute_stories": self.use_default_mute_stories,
            "mute_stories": self.mute_stories,
            "story_sound_id": self.story_sound_id,
            "show_story_poster": self.show_story_poster,
            "disable_pinned_message_notifications": self.disable_pinned_message_notifications,
            "disable_mention_notifications": self.disable_mention_notifications,
        })
    }

    /// Whether this scope is muted (mute_for > 0). The schema considers a chat
    /// muted for more than 366 days to be muted forever; any positive value means
    /// the scope mutes its chats, so `0` is the only "not muted" case.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.mute_for > 0
    }
}

// ---------------------------------------------------------- scope change

/// One field-level change to a scope's defaults. Each variant touches exactly one
/// field of [`ScopeSettings`]; every sibling field is preserved verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeChange {
    /// Mute/unmute the scope. `muted` maps `mute_for` to [`FOREVER_MUTE_FOR`] /
    /// `0` (the same "forever" value the per-chat mute lane uses).
    Muted { muted: bool },
    /// Enable/disable message previews for the scope.
    Preview { show: bool },
    /// Enable/disable sound for the scope. `silent` maps `sound_id` to `0`;
    /// otherwise the TDLib "app default" `-1` is used.
    Sound { silent: bool },
    /// Enable/disable mention notifications. `notify` is the inverse of the
    /// server's `disable_mention_notifications` flag.
    Mentions { notify: bool },
    /// Enable/disable pinned-message notifications. `notify` is the inverse of the
    /// server's `disable_pinned_message_notifications` flag.
    Pinned { notify: bool },
}

/// Apply a [`ScopeChange`] to a snapshot, returning the new settings. **Only** the
/// field the change targets changes; every sibling field is copied from `settings`.
#[must_use]
pub fn apply_scope_change(settings: &ScopeSettings, change: ScopeChange) -> ScopeSettings {
    let mut next = settings.clone();
    match change {
        ScopeChange::Muted { muted } => next.mute_for = if muted { FOREVER_MUTE_FOR } else { 0 },
        ScopeChange::Preview { show } => next.show_preview = show,
        ScopeChange::Sound { silent } => {
            next.sound_id = if silent { 0 } else { -1 };
        }
        ScopeChange::Mentions { notify } => next.disable_mention_notifications = !notify,
        ScopeChange::Pinned { notify } => next.disable_pinned_message_notifications = !notify,
    }
    next
}

// ---------------------------------------------------------- mute snapshot

/// The account-level mute triple published to the notification service, used only
/// when a chat inherits the account default (`use_default_mute_for`). An
/// unknown/not-yet-received scope reports `false` (never muted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeMute {
    pub private: bool,
    pub group: bool,
    pub channel: bool,
}

impl ScopeMute {
    /// The mute flag for `scope`.
    #[must_use]
    pub fn r#for(&self, scope: NotifyScope) -> bool {
        match scope {
            NotifyScope::Private => self.private,
            NotifyScope::Group => self.group,
            NotifyScope::Channel => self.channel,
        }
    }
}

/// The effective mute decision for a chat, given its per-chat notification
/// settings (if known), the scope it belongs to, and the account-level
/// scope-mute triple.
///
/// * A chat with no settings yet (`None`) is treated as *not muted* (fail open to
///   the visible default: an unknown chat should not be silently silenced).
/// * When `use_default_mute_for` is set, the chat inherits the scope's default
///   mute for `scope` (from `scope_muted`).
/// * Otherwise the chat's explicit `mute_for` decides: any positive value mutes.
///
/// This is the single source of truth for "is this chat muted" so the toast
/// policy (`decide_new_message`) and the unread badge count (`badge_unread`)
/// can never disagree about the same chat.
#[must_use]
pub fn effective_chat_muted(
    settings: Option<&ChatNotificationSettings>,
    scope: NotifyScope,
    scope_muted: ScopeMute,
) -> bool {
    let Some(s) = settings else {
        return false;
    };
    if s.use_default_mute_for {
        scope_muted.r#for(scope)
    } else {
        s.mute_for > 0
    }
}

// ---------------------------------------------------------- request builders

fn scope_obj(scope: NotifyScope) -> Value {
    json!({ "@type": scope.tl_name() })
}

/// Build a correlated `getScopeNotificationSettings` request for `scope`.
#[must_use]
pub fn get_scope_settings_json(scope: NotifyScope, extra: &str) -> String {
    json!({
        "@type": "getScopeNotificationSettings",
        "@extra": extra,
        "scope": scope_obj(scope),
    })
    .to_string()
}

/// Build a correlated `setScopeNotificationSettings` request applying `settings`
/// exactly, correlated by `extra`.
#[must_use]
pub fn set_scope_settings_json(
    scope: NotifyScope,
    settings: &ScopeSettings,
    extra: &str,
) -> String {
    let mut obj = Map::new();
    obj.insert("@type".to_string(), json!("setScopeNotificationSettings"));
    obj.insert("@extra".to_string(), json!(extra));
    obj.insert("scope".to_string(), scope_obj(scope));
    obj.insert("notification_settings".to_string(), settings.to_value());
    Value::Object(obj).to_string()
}

/// Build a correlated `setScopeNotificationSettings` request that applies `change`
/// to the *current* `settings` snapshot (only the toggled field differs), exactly
/// as the UI needs: a full rewrite so unmatched fields are never silently reset.
#[must_use]
pub fn set_scope_settings_change_json(
    scope: NotifyScope,
    current: &ScopeSettings,
    change: ScopeChange,
    extra: &str,
) -> String {
    let next = apply_scope_change(current, change);
    set_scope_settings_json(scope, &next, extra)
}

/// Build a correlated `getChatNotificationSettingsExceptions` request for `scope`.
/// `compare_sound` is true so the reply lists every scope exception regardless of
/// sound state (the UI shows any differing setting).
#[must_use]
pub fn get_exceptions_json(scope: NotifyScope, compare_sound: bool, extra: &str) -> String {
    json!({
        "@type": "getChatNotificationSettingsExceptions",
        "@extra": extra,
        "scope": scope_obj(scope),
        "compare_sound": compare_sound,
    })
    .to_string()
}

/// Build a correlated `resetAllNotificationSettings` request.
#[must_use]
pub fn reset_all_json(extra: &str) -> String {
    json!({ "@type": "resetAllNotificationSettings", "@extra": extra }).to_string()
}

/// Parse a `scope` field (a `{ "@type": notificationSettingsScopeX }` object) into a
/// [`NotifyScope`]. `None` when the object is missing, not an object, or names an
/// unknown scope (fail closed; the caller drops the update).
#[must_use]
pub fn scope_from_value(v: &Value) -> Option<NotifyScope> {
    NotifyScope::from_tl_name(v.get("@type")?.as_str()?)
}

/// Parse a `chats` reply's `chat_ids` vector. `None` when `chat_ids` is missing or
/// any element is not a valid int64 (fail closed). The `total_count` field is not
/// trusted: the actual vector length is authoritative.
#[must_use]
pub fn parse_exception_chat_ids(v: &Value) -> Option<Vec<i64>> {
    let ids = v.get("chat_ids")?.as_array()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(val_i64(id)?);
    }
    Some(out)
}

// ---------------------------------------------------------- state

/// The status of a scope's exception chat list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExceptionList {
    /// A `getChatNotificationSettingsExceptions` request is in flight, or none has
    /// been issued yet in this account session.
    Loading,
    /// The last successful reply. The chat ids are authoritative; an empty list
    /// means the scope has no exceptions.
    Loaded(Vec<i64>),
    /// The last request failed closed (a correlated `error` or a malformed reply).
    Failed,
}

/// The per-session scope-notification state: the three scope defaults, the three
/// per-scope exception lists, and the bounded in-flight correlation maps. Cleared
/// on account auth reset; never more than one exceptions request per scope.
#[derive(Debug)]
pub struct NotifyScopeState {
    /// The last-received defaults for each scope (`None` until received).
    pub settings: [Option<ScopeSettings>; 3],
    /// The exception chat list per scope (resolved from `state.chats` by the host).
    pub exceptions: [ExceptionList; 3],
    settings_pending: HashMap<String, NotifyScope>,
    exceptions_pending: HashMap<String, NotifyScope>,
    next_extra: u64,
}

impl Default for NotifyScopeState {
    fn default() -> Self {
        Self::new()
    }
}

impl NotifyScopeState {
    /// Create an empty scope state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            settings: [None, None, None],
            exceptions: [
                ExceptionList::Loading,
                ExceptionList::Loading,
                ExceptionList::Loading,
            ],
            settings_pending: HashMap::new(),
            exceptions_pending: HashMap::new(),
            next_extra: 0,
        }
    }

    /// Drop every stored default and exception list and every in-flight correlation.
    /// The token counter is retained so a fresh account never reuses a token.
    pub fn reset(&mut self) {
        self.settings = [None, None, None];
        self.exceptions = [
            ExceptionList::Loading,
            ExceptionList::Loading,
            ExceptionList::Loading,
        ];
        self.settings_pending.clear();
        self.exceptions_pending.clear();
    }

    /// A fresh `fzno<digits>` scope-settings `@extra` token.
    fn fresh_settings_extra(&mut self) -> String {
        let n = self.next_extra;
        self.next_extra = self.next_extra.wrapping_add(1);
        format!("{SCOPE_SETTINGS_EXTRA_PREFIX}{n}")
    }

    /// A fresh `fzne<digits>` exceptions `@extra` token.
    fn fresh_exceptions_extra(&mut self) -> String {
        let n = self.next_extra;
        self.next_extra = self.next_extra.wrapping_add(1);
        format!("{SCOPE_EXCEPTIONS_EXTRA_PREFIX}{n}")
    }

    /// A fresh `fzno<digits>` token for a fire-and-forget scope-lane request
    /// (`setScopeNotificationSettings` / `resetAllNotificationSettings`). The reply
    /// is deliberately not correlated into [`settings_pending`], so an `ok`/`error`
    /// is simply dropped (there is no optimistic mutation to roll back).
    pub fn next_settings_extra(&mut self) -> String {
        self.fresh_settings_extra()
    }

    /// Record a new scope-settings request for `scope` under `extra`. Returns the
    /// generated `@extra` so the caller can send the correlated request.
    pub fn begin_settings(&mut self, scope: NotifyScope) -> String {
        let extra = self.fresh_settings_extra();
        self.settings_pending.insert(extra.clone(), scope);
        extra
    }

    /// Resolve a correlated scope-settings reply, consuming the pending entry.
    /// `None` when the `@extra` is not pending (a foreign/stale reply).
    pub fn take_settings(&mut self, extra: &str) -> Option<NotifyScope> {
        self.settings_pending.remove(extra)
    }

    /// Record a fresh exceptions request for `scope` under a new `@extra`, unless a
    /// request for the same scope is already in flight (kept to one per scope).
    /// Returns `None` when suppressed. The current list is set to `Loading` only
    /// when it is not already in flight (a refresh hides the stale list).
    pub fn begin_exceptions(&mut self, scope: NotifyScope) -> Option<String> {
        if self.exceptions_pending.values().any(|s| *s == scope) {
            return None;
        }
        self.exceptions[scope.index()] = ExceptionList::Loading;
        let extra = self.fresh_exceptions_extra();
        self.exceptions_pending.insert(extra.clone(), scope);
        Some(extra)
    }

    /// Resolve a correlated exceptions reply, consuming the pending entry.
    /// `None` when the `@extra` is not pending.
    pub fn take_exceptions(&mut self, extra: &str) -> Option<NotifyScope> {
        self.exceptions_pending.remove(extra)
    }

    /// Whether an exceptions request is outstanding for `scope`.
    #[must_use]
    pub fn exceptions_in_flight(&self, scope: NotifyScope) -> bool {
        self.exceptions_pending.values().any(|s| *s == scope)
    }

    /// Store the authoritative defaults for `scope`.
    pub fn store_settings(&mut self, scope: NotifyScope, settings: ScopeSettings) {
        self.settings[scope.index()] = Some(settings);
    }

    /// Store the exception chat ids for `scope` (marked `Loaded`).
    pub fn store_exceptions(&mut self, scope: NotifyScope, chat_ids: Vec<i64>) {
        self.exceptions[scope.index()] = ExceptionList::Loaded(chat_ids);
    }

    /// Mark the exceptions request for `scope` as failed closed.
    pub fn fail_exceptions(&mut self, scope: NotifyScope) {
        self.exceptions[scope.index()] = ExceptionList::Failed;
    }

    /// Clear every stored exception list to the empty `Loaded` state (used after a
    /// global reset, where every chat returns to defaults). In-flight correlations
    /// are dropped so a late `chats` reply for an abandoned scope cannot repopulate a
    /// stale id list (its `@extra` is no longer pending and is ignored).
    pub fn clear_exceptions(&mut self) {
        for list in &mut self.exceptions {
            *list = ExceptionList::Loaded(Vec::new());
        }
        self.exceptions_pending.clear();
    }

    /// The defaults for `scope`, if received.
    #[must_use]
    pub fn settings(&self, scope: NotifyScope) -> Option<&ScopeSettings> {
        self.settings[scope.index()].as_ref()
    }

    /// The exception list for `scope`.
    #[must_use]
    pub fn exceptions(&self, scope: NotifyScope) -> &ExceptionList {
        &self.exceptions[scope.index()]
    }

    /// The published scope-mute triple. An unknown (not-yet-received) scope reads
    /// as false (never muted), matching the previous `default_notification_muted`
    /// fail-closed default while now being scope-accurate.
    #[must_use]
    pub fn scope_muted(&self) -> ScopeMute {
        let muted = |scope: NotifyScope| self.settings(scope).is_some_and(ScopeSettings::is_muted);
        ScopeMute {
            private: muted(NotifyScope::Private),
            group: muted(NotifyScope::Group),
            channel: muted(NotifyScope::Channel),
        }
    }
}

// ---------------------------------------------------------- json helpers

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

    fn sample_scope_settings() -> Value {
        json!({
            "@type": "scopeNotificationSettings",
            "mute_for": 5,
            "sound_id": 77,
            "show_preview": true,
            "use_default_mute_stories": true,
            "mute_stories": false,
            "story_sound_id": 1234,
            "show_story_poster": true,
            "disable_pinned_message_notifications": false,
            "disable_mention_notifications": true,
        })
    }

    fn sample_settings() -> ScopeSettings {
        ScopeSettings::parse(&sample_scope_settings()).expect("valid sample")
    }

    #[test]
    fn scope_from_chat_kind_maps_private_group_channel() {
        use crate::telegram::model::ChatKind;
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::Private),
            NotifyScope::Private
        );
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::Secret {
                secret_chat_id: 1,
                user_id: 7
            }),
            NotifyScope::Private
        );
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::Unknown),
            NotifyScope::Private
        );
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::BasicGroup),
            NotifyScope::Group
        );
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::Supergroup { is_channel: false }),
            NotifyScope::Group
        );
        assert_eq!(
            NotifyScope::from_chat_kind(&ChatKind::Supergroup { is_channel: true }),
            NotifyScope::Channel
        );
    }

    #[test]
    fn scope_settings_parse_round_trip() {
        let settings = sample_settings();
        let v = settings.to_value();
        let parsed = ScopeSettings::parse(&v).expect("parses its own output");
        assert_eq!(parsed, settings);
    }

    #[test]
    fn scope_settings_parse_missing_field_none() {
        // Any one missing required field -> None (fail closed).
        let mut missing = sample_scope_settings();
        missing.as_object_mut().unwrap().remove("show_preview");
        assert!(ScopeSettings::parse(&missing).is_none());

        let mut mistyped = sample_scope_settings();
        mistyped["mute_for"] = json!("not-a-number");
        assert!(ScopeSettings::parse(&mistyped).is_none());

        let mut bad_bool = sample_scope_settings();
        bad_bool["show_preview"] = json!("yes");
        assert!(ScopeSettings::parse(&bad_bool).is_none());

        assert!(ScopeSettings::parse(&json!({})).is_none());
    }

    #[test]
    fn set_scope_settings_json_changes_only_toggled_field() {
        let current = sample_settings();
        for change in [
            ScopeChange::Muted { muted: true },
            ScopeChange::Muted { muted: false },
            ScopeChange::Preview { show: false },
            ScopeChange::Sound { silent: true },
            ScopeChange::Sound { silent: false },
            ScopeChange::Mentions { notify: false },
            ScopeChange::Pinned { notify: false },
        ] {
            let json =
                set_scope_settings_change_json(NotifyScope::Group, &current, change, "fzno7");
            let v: Value = serde_json::from_str(&json).unwrap();
            assert_eq!(v["@type"], "setScopeNotificationSettings");
            assert_eq!(v["@extra"], "fzno7");
            assert_eq!(v["scope"]["@type"], "notificationSettingsScopeGroupChats");
            let ns = &v["notification_settings"];
            let expected = apply_scope_change(&current, change);
            // Every sibling field is preserved; only the toggled field differs.
            assert_eq!(ns["mute_for"], expected.mute_for);
            assert_eq!(ns["sound_id"], expected.sound_id);
            assert_eq!(ns["show_preview"], expected.show_preview);
            assert_eq!(
                ns["use_default_mute_stories"],
                expected.use_default_mute_stories
            );
            assert_eq!(ns["mute_stories"], expected.mute_stories);
            assert_eq!(ns["story_sound_id"], expected.story_sound_id);
            assert_eq!(ns["show_story_poster"], expected.show_story_poster);
            assert_eq!(
                ns["disable_pinned_message_notifications"],
                expected.disable_pinned_message_notifications
            );
            assert_eq!(
                ns["disable_mention_notifications"],
                expected.disable_mention_notifications
            );
        }
    }

    #[test]
    fn scope_and_exception_extras_never_claim_other_lanes() {
        // The unread-jump lane and this scope lane must never claim each other's tags.
        assert!(is_scope_settings_extra("fzno17"));
        assert!(is_exception_extra("fzne17"));
        // A transfer / unread-jump tag is never claimed by the scope lanes.
        assert!(!is_scope_settings_extra("fzup1"));
        assert!(!is_scope_settings_extra("fzu17"));
        assert!(!is_scope_settings_extra("fzne17"));
        assert!(!is_exception_extra("fzno17"));
        assert!(!is_exception_extra("fzup1"));
        assert!(!is_exception_extra("fzns7"));
        // The network-stats lane keeps its own `fzns<hex>` tags.
        assert!(crate::telegram::network_stats::is_network_stats_extra(
            "fzns7"
        ));
        assert!(!is_scope_settings_extra("fzns7"));
        // Bare prefixes / malformed tails are never claimed.
        assert!(!is_scope_settings_extra("fzno"));
        assert!(!is_scope_settings_extra("fznoa"));
        assert!(!is_exception_extra("fzne"));
        assert!(!is_exception_extra("fznex"));
    }

    #[test]
    fn scope_state_scope_muted_is_false_until_received() {
        let mut state = NotifyScopeState::new();
        let mute = state.scope_muted();
        assert!(!mute.r#for(NotifyScope::Private));
        assert!(!mute.r#for(NotifyScope::Group));
        assert!(!mute.r#for(NotifyScope::Channel));

        let mut settings = sample_settings();
        settings.mute_for = FOREVER_MUTE_FOR;
        state.store_settings(NotifyScope::Group, settings.clone());
        let mute = state.scope_muted();
        assert!(!mute.r#for(NotifyScope::Private));
        assert!(mute.r#for(NotifyScope::Group));
        assert!(!mute.r#for(NotifyScope::Channel));

        settings.mute_for = 0;
        state.store_settings(NotifyScope::Group, settings);
        let mute = state.scope_muted();
        assert!(!mute.r#for(NotifyScope::Group));
    }

    /// A fully-populated, explicit (non-default) per-chat settings block. Use
    /// default flags are toggled per test so the mute decision is observable.
    fn chat_settings(mute_for: i32, use_default_mute_for: bool) -> ChatNotificationSettings {
        ChatNotificationSettings {
            use_default_mute_for,
            mute_for,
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

    #[test]
    fn effective_chat_muted_none_is_unmuted() {
        // A chat with no settings yet is never muted (fail open).
        let mute = ScopeMute {
            private: false,
            group: true,
            channel: true,
        };
        assert!(!effective_chat_muted(None, NotifyScope::Group, mute));
    }

    #[test]
    fn effective_chat_muted_uses_scope_when_default() {
        let mute = ScopeMute {
            private: false,
            group: true,
            channel: false,
        };
        // The chat inherits the account default: the scope's mute flag decides.
        let s = chat_settings(0, true);
        assert!(effective_chat_muted(Some(&s), NotifyScope::Group, mute));
        assert!(!effective_chat_muted(Some(&s), NotifyScope::Private, mute));
        // A muted scope mutes even a chat whose own mute_for is 0.
        let mute_off = ScopeMute {
            private: true,
            group: false,
            channel: true,
        };
        assert!(!effective_chat_muted(
            Some(&s),
            NotifyScope::Group,
            mute_off
        ));
    }

    #[test]
    fn effective_chat_muted_explicit_overrides_scope() {
        // An explicit mute_for overrides the scope default either way.
        let mute = ScopeMute {
            private: false,
            group: false,
            channel: false,
        };
        // Explicitly muted (use_default_mute_for false, mute_for > 0) stays muted
        // even though the scope is unmuted.
        assert!(effective_chat_muted(
            Some(&chat_settings(300, false)),
            NotifyScope::Group,
            mute
        ));
        // Explicitly unmuted (use_default_mute_for false, mute_for 0) stays unmuted
        // even though the scope is muted.
        let group_muted = ScopeMute {
            private: false,
            group: true,
            channel: false,
        };
        assert!(!effective_chat_muted(
            Some(&chat_settings(0, false)),
            NotifyScope::Group,
            group_muted
        ));
    }
}
