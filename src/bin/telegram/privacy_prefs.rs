//! Persisted privacy preferences and their shared data model.
//!
//! Provides the serializable [`PrivacyPrefs`] document plus the enums that model
//! its more structured fields: [`NotificationRedaction`] (what to hide in a
//! desktop notification), [`FilterScope`]/[`FilterAction`] (which chats/topics a
//! filter or keyword alert applies to) and the [`FilterRule`]/[`KeywordAlert`]
//! records themselves. The module carries no application state; the host loads,
//! persists and applies [`PrivacyPrefs`], and the session reads a clone of it
//! during rendering.
//!
//! Persistence fails closed: a corrupt or incompatible document is rejected (an
//! unknown field or bad enum/value) and falls back to [`PrivacyPrefs::default`]
//! with a path-free error, and every successfully parsed document is sanitized
//! (aliases/rules capped, values trimmed/truncated, rule ids deduped) so a
//! hand-edited file can never grow unbounded.
use std::collections::{BTreeMap, HashSet};

/// The maximum number of local aliases retained. On load the map is truncated to
/// the first 2000 keys so a hand-edited oversized file never grows the store.
pub const MAX_ALIASES: usize = 2000;
/// The maximum number of filter rules retained (first N kept on load).
pub const MAX_FILTERS: usize = 500;
/// The maximum number of keyword alerts retained (first N kept on load).
pub const MAX_KEYWORD_ALERTS: usize = 200;
/// The maximum number of characters in a persisted alias value (char-boundary safe).
pub const MAX_ALIAS_VALUE_CHARS: usize = 64;
/// The maximum number of characters in a persisted filter/keyword pattern (char-boundary safe).
pub const MAX_PATTERN_CHARS: usize = 512;

/// What to hide in a desktop notification when a private message arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationRedaction {
    /// Show everything (text and sender).
    Off,
    /// Hide the message text but show the sender.
    HideText,
    /// Hide the sender but show the message text.
    HideSender,
    /// Hide both the message text and the sender.
    HideBoth,
}
impl NotificationRedaction {
    /// All redactions in a stable order.
    pub const ALL: [NotificationRedaction; 4] = [
        NotificationRedaction::Off,
        NotificationRedaction::HideText,
        NotificationRedaction::HideSender,
        NotificationRedaction::HideBoth,
    ];
    /// Stable serializable id. Never changes across versions.
    #[cfg(test)]
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            NotificationRedaction::Off => "off",
            NotificationRedaction::HideText => "hide_text",
            NotificationRedaction::HideSender => "hide_sender",
            NotificationRedaction::HideBoth => "hide_both",
        }
    }
    /// Human-readable label for menus.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            NotificationRedaction::Off => "Off",
            NotificationRedaction::HideText => "Hide text",
            NotificationRedaction::HideSender => "Hide sender",
            NotificationRedaction::HideBoth => "Hide both",
        }
    }
    /// Parse a stable [`Self::id`].
    #[cfg(test)]
    #[must_use]
    pub fn parse(id: &str) -> Option<NotificationRedaction> {
        match id {
            "off" => Some(NotificationRedaction::Off),
            "hide_text" => Some(NotificationRedaction::HideText),
            "hide_sender" => Some(NotificationRedaction::HideSender),
            "hide_both" => Some(NotificationRedaction::HideBoth),
            _ => None,
        }
    }
}

/// The scope a filter rule or keyword alert applies to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilterScope {
    /// Applies to every chat/topic, regardless of slot or topic.
    Global,
    /// Applies to a single chat (all topics within it) on one account slot.
    Chat {
        /// The account slot string (the same `"{slot}:{chat_id}"` key prefix the
        /// appearance prefs use for per-chat wallpapers).
        slot: String,
        chat_id: i64,
    },
    /// Applies to a single topic within a single chat on one account slot.
    Topic {
        /// The account slot string (the same `"{slot}:{chat_id}"` key prefix the
        /// appearance prefs use for per-chat wallpapers).
        slot: String,
        chat_id: i64,
        topic_id: i64,
    },
}
impl FilterScope {
    /// Whether this scope covers the given (slot, chat, optional topic).
    ///
    /// [`FilterScope::Global`] always applies. [`FilterScope::Chat`] matches the
    /// slot and chat regardless of topic (so it covers the whole chat, including
    /// every topic). [`FilterScope::Topic`] requires an exact topic match.
    #[allow(dead_code)]
    #[must_use]
    pub fn applies_to(&self, slot: &str, chat_id: i64, topic_id: Option<i64>) -> bool {
        match self {
            FilterScope::Global => true,
            FilterScope::Chat {
                slot: s,
                chat_id: id,
            } => s == slot && *id == chat_id,
            FilterScope::Topic {
                slot: s,
                chat_id: id,
                topic_id: topic,
            } => Some(*topic) == topic_id && s == slot && *id == chat_id,
        }
    }
}

/// What a matching filter rule does to the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterAction {
    /// Drop the message from the timeline entirely.
    Hide,
    /// Keep the row but obscure the content.
    Conceal,
    /// Always show the message (overrides other hiding rules).
    Reveal,
}
impl FilterAction {
    /// All actions in a stable order.
    pub const ALL: [FilterAction; 3] = [
        FilterAction::Hide,
        FilterAction::Conceal,
        FilterAction::Reveal,
    ];
    /// Human-readable label for menus.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            FilterAction::Hide => "Hide",
            FilterAction::Conceal => "Conceal",
            FilterAction::Reveal => "Reveal",
        }
    }
}

/// A single filter rule: match a pattern in a message and apply an action.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterRule {
    pub id: u64,
    pub scope: FilterScope,
    pub pattern: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    pub action: FilterAction,
    pub enabled: bool,
}

/// A single keyword alert: match a pattern in a message and notify on it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeywordAlert {
    pub id: u64,
    pub scope: FilterScope,
    pub pattern: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    pub enabled: bool,
}

/// A staged mutation to the filter-rule list, produced by surfaces that cannot write
/// the shared [`PrivacyPrefs`] (e.g. the per-chat filters window in the session).
/// The host drains these and applies them via [`PrivacyPrefs::apply_filter_edit`];
/// the host's own settings editor mutates the prefs directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterEdit {
    /// Add a brand-new rule with the given scope and options. The id is assigned by
    /// [`PrivacyPrefs::apply_filter_edit`] on application.
    Add {
        scope: FilterScope,
        pattern: String,
        is_regex: bool,
        case_sensitive: bool,
        action: FilterAction,
    },
    /// Replace the rule with the given id wholesale (the caller supplies the full
    /// [`FilterRule`], including the unchanged fields).
    Update(FilterRule),
    /// Remove the rule with the given id, if present.
    Remove(u64),
}

/// A staged mutation to the keyword-alert list, produced by surfaces that cannot
/// write the shared [`PrivacyPrefs`] (e.g. the per-chat filters window in the
/// session). The host drains these and applies them via
/// [`PrivacyPrefs::apply_alert_edit`]; the host's own settings editor mutates the
/// prefs directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertEdit {
    /// Add a brand-new alert with the given scope and options. The id is assigned by
    /// [`PrivacyPrefs::apply_alert_edit`] on application.
    Add {
        scope: FilterScope,
        pattern: String,
        is_regex: bool,
        case_sensitive: bool,
    },
    /// Replace the alert with the given id wholesale (the caller supplies the full
    /// [`KeywordAlert`], including the unchanged fields).
    Update(KeywordAlert),
    /// Remove the alert with the given id, if present.
    Remove(u64),
}

/// User-facing privacy preferences, persisted as JSON.
///
/// Container-level `#[serde(default)]` means a missing/partial field falls back to
/// the corresponding `Default` value (e.g. an older or hand-edited file still
/// loads). `deny_unknown_fields` rejects a document carrying a field this version
/// does not know, so a forward-incompatible file fails closed to [`Default`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PrivacyPrefs {
    /// Hide mature media in the timeline.
    pub sfw_mode: bool,
    /// Redact private details (sender/name) during capture/streaming.
    pub streamer_mode: bool,
    /// Whether to raise desktop notifications at all.
    pub desktop_notifications: bool,
    /// How much of a desktop notification's content is redacted.
    pub notification_redaction: NotificationRedaction,
    /// Strip tracking query parameters from message links.
    pub link_cleanup: bool,
    /// Local display aliases, keyed `"{slot}:{user_id}"`.
    pub aliases: BTreeMap<String, String>,
    /// Per-chat/per-topic filter rules.
    pub filters: Vec<FilterRule>,
    /// Per-chat/per-topic keyword alerts.
    pub keyword_alerts: Vec<KeywordAlert>,
}
impl Default for PrivacyPrefs {
    fn default() -> Self {
        Self {
            sfw_mode: false,
            streamer_mode: false,
            desktop_notifications: false,
            notification_redaction: NotificationRedaction::Off,
            link_cleanup: true,
            aliases: BTreeMap::new(),
            filters: Vec::new(),
            keyword_alerts: Vec::new(),
        }
    }
}
impl PrivacyPrefs {
    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// Parse from JSON, failing closed.
    ///
    /// An invalid document (unknown field, bad enum/value) returns [`Self::default`]
    /// together with a path-free error message. A valid document is sanitized
    /// (capped, trimmed/truncated, deduped) before being returned.
    #[must_use]
    pub fn from_json(json: &str) -> (PrivacyPrefs, Option<String>) {
        match serde_json::from_str::<PrivacyPrefs>(json) {
            Ok(mut prefs) => {
                prefs.sanitize();
                (prefs, None)
            }
            Err(err) => (
                PrivacyPrefs::default(),
                Some(format!("invalid privacy settings: {err}")),
            ),
        }
    }
    /// The alias key string for a (slot, user) pair.
    #[allow(dead_code)]
    #[must_use]
    pub fn alias_key(slot: &str, user_id: i64) -> String {
        format!("{slot}:{user_id}")
    }
    /// The local alias for a (slot, user) pair, if one was stored.
    #[allow(dead_code)]
    #[must_use]
    pub fn alias_for(&self, slot: &str, user_id: i64) -> Option<&str> {
        self.aliases
            .get(&Self::alias_key(slot, user_id))
            .map(String::as_str)
    }
    /// Set (or, with `None`/empty, remove) the local alias for a (slot, user) pair.
    ///
    /// The value is sanitized exactly the way [`Self::from_json`] sanitizes a loaded
    /// document: trim, truncate to [`MAX_ALIAS_VALUE_CHARS`] characters, then trim
    /// again (so a single pass is idempotent). An empty (after trimming) value or
    /// `None` removes the alias. A brand-new key is only inserted while the alias
    /// map has fewer than [`MAX_ALIASES`] entries; at the cap a new key is refused
    /// (any pre-existing alias for the same key is still updated).
    pub fn set_alias(&mut self, slot: &str, user_id: i64, alias: Option<&str>) {
        let key = Self::alias_key(slot, user_id);
        let Some(raw) = alias else {
            self.aliases.remove(&key);
            return;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.aliases.remove(&key);
            return;
        }
        let value = truncate_chars(trimmed, MAX_ALIAS_VALUE_CHARS).trim();
        if value.is_empty() {
            self.aliases.remove(&key);
        } else if self.aliases.contains_key(&key) || self.aliases.len() < MAX_ALIASES {
            self.aliases.insert(key, value.to_string());
        }
    }
    /// The next rule id that does not collide with any existing filter or keyword
    /// alert, for callers that add a new rule. Uses `max + 1` when that does not
    /// overflow; otherwise returns the smallest unused id starting from 1. Never
    /// panics.
    #[allow(dead_code)]
    #[must_use]
    pub fn next_rule_id(&self) -> u64 {
        let mut max = 0u64;
        for rule in &self.filters {
            max = max.max(rule.id);
        }
        for rule in &self.keyword_alerts {
            max = max.max(rule.id);
        }
        if let Some(next) = max.checked_add(1) {
            // `max` is above every used id, so `max + 1` is always unused.
            return next;
        }
        // `max == u64::MAX`: fall back to the smallest unused id starting from 1.
        let used: HashSet<u64> = self
            .filters
            .iter()
            .map(|r| r.id)
            .chain(self.keyword_alerts.iter().map(|r| r.id))
            .collect();
        (1u64..)
            .find(|id| !used.contains(id))
            .expect("u64 always has a gap among a bounded set of ids")
    }
    /// Apply a staged [`FilterEdit`] to the filter-rule list.
    ///
    /// * [`FilterEdit::Add`] appends a new rule with a fresh id, respecting the
    ///   [`MAX_FILTERS`] cap (an Add at the cap is ignored). The pattern is
    ///   sanitized (trim, truncate to [`MAX_PATTERN_CHARS`]); an empty pattern is
    ///   dropped (the Add is ignored).
    /// * [`FilterEdit::Update`] replaces the rule with the matching id. The pattern
    ///   is sanitized; an empty resulting pattern drops the rule.
    /// * [`FilterEdit::Remove`] deletes the matching rule, if present.
    ///
    /// Never panics; unknown ids are ignored.
    pub fn apply_filter_edit(&mut self, edit: &FilterEdit) {
        match edit {
            FilterEdit::Add {
                scope,
                pattern,
                is_regex,
                case_sensitive,
                action,
            } => {
                if self.filters.len() >= MAX_FILTERS {
                    return;
                }
                let pattern = sanitize_filter_pattern(pattern);
                if pattern.is_empty() {
                    return;
                }
                self.filters.push(FilterRule {
                    id: self.next_rule_id(),
                    scope: scope.clone(),
                    pattern,
                    is_regex: *is_regex,
                    case_sensitive: *case_sensitive,
                    action: *action,
                    enabled: true,
                });
            }
            FilterEdit::Update(rule) => {
                let pattern = sanitize_filter_pattern(&rule.pattern);
                if pattern.is_empty() {
                    self.filters.retain(|r| r.id != rule.id);
                    return;
                }
                if let Some(existing) = self.filters.iter_mut().find(|r| r.id == rule.id) {
                    existing.scope = rule.scope.clone();
                    existing.pattern = pattern;
                    existing.is_regex = rule.is_regex;
                    existing.case_sensitive = rule.case_sensitive;
                    existing.action = rule.action;
                    existing.enabled = rule.enabled;
                }
            }
            FilterEdit::Remove(id) => {
                self.filters.retain(|r| r.id != *id);
            }
        }
    }
    /// Apply a staged [`AlertEdit`] to the keyword-alert list.
    ///
    /// * [`AlertEdit::Add`] appends a new alert with a fresh id, respecting the
    ///   [`MAX_KEYWORD_ALERTS`] cap (an Add at the cap is ignored). The pattern is
    ///   sanitized (trim, truncate to [`MAX_PATTERN_CHARS`]); an empty pattern is
    ///   dropped (the Add is ignored).
    /// * [`AlertEdit::Update`] replaces the alert with the matching id. The pattern
    ///   is sanitized; an empty resulting pattern drops the alert.
    /// * [`AlertEdit::Remove`] deletes the matching alert, if present.
    ///
    /// Never panics; unknown ids are ignored.
    pub fn apply_alert_edit(&mut self, edit: &AlertEdit) {
        match edit {
            AlertEdit::Add {
                scope,
                pattern,
                is_regex,
                case_sensitive,
            } => {
                if self.keyword_alerts.len() >= MAX_KEYWORD_ALERTS {
                    return;
                }
                let pattern = sanitize_filter_pattern(pattern);
                if pattern.is_empty() {
                    return;
                }
                self.keyword_alerts.push(KeywordAlert {
                    id: self.next_rule_id(),
                    scope: scope.clone(),
                    pattern,
                    is_regex: *is_regex,
                    case_sensitive: *case_sensitive,
                    enabled: true,
                });
            }
            AlertEdit::Update(alert) => {
                let pattern = sanitize_filter_pattern(&alert.pattern);
                if pattern.is_empty() {
                    self.keyword_alerts.retain(|a| a.id != alert.id);
                    return;
                }
                if let Some(existing) = self.keyword_alerts.iter_mut().find(|a| a.id == alert.id) {
                    existing.scope = alert.scope.clone();
                    existing.pattern = pattern;
                    existing.is_regex = alert.is_regex;
                    existing.case_sensitive = alert.case_sensitive;
                    existing.enabled = alert.enabled;
                }
            }
            AlertEdit::Remove(id) => {
                self.keyword_alerts.retain(|a| a.id != *id);
            }
        }
    }
    /// Apply every load-time cap/cleanup so a hand-edited file stays bounded.
    fn sanitize(&mut self) {
        // Aliases: cap count, then drop empty/whitespace-only values and truncate the
        // rest (char-boundary safe).
        if self.aliases.len() > MAX_ALIASES {
            let kept: BTreeMap<String, String> = std::mem::take(&mut self.aliases)
                .into_iter()
                .take(MAX_ALIASES)
                .collect();
            self.aliases = kept;
        }
        let mut clean_aliases = BTreeMap::new();
        for (key, value) in std::mem::take(&mut self.aliases) {
            if !valid_alias_key(&key) {
                continue;
            }
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            // Trim, truncate, then trim again so a single pass is idempotent.
            let value = truncate_chars(value, MAX_ALIAS_VALUE_CHARS).trim();
            clean_aliases.insert(key, value.to_string());
        }
        self.aliases = clean_aliases;

        sanitize_rules(&mut self.filters, MAX_FILTERS);
        sanitize_rules(&mut self.keyword_alerts, MAX_KEYWORD_ALERTS);
        self.dedupe_rule_ids();
    }
    /// Ensure filter and keyword-alert ids are globally unique. Every id in both lists
    /// is reserved first, then each later duplicate is reassigned to a fresh unused id.
    /// Allocation never uses unchecked `+= 1`, never assigns a taken id, and never panics
    /// even when the lists contain `u64::MAX`.
    fn dedupe_rule_ids(&mut self) {
        // Reserve every id in both lists so a fresh id never collides with an original.
        let mut max = 0u64;
        let mut used: HashSet<u64> = HashSet::new();
        for rule in &self.filters {
            used.insert(rule.id);
            max = max.max(rule.id);
        }
        for rule in &self.keyword_alerts {
            used.insert(rule.id);
            max = max.max(rule.id);
        }
        // `claimed` tracks ids already assigned to an output rule in this pass; a rule
        // whose id was already claimed is a duplicate and is moved to a fresh id.
        let mut claimed: HashSet<u64> = HashSet::new();
        for rule in &mut self.filters {
            if claimed.insert(rule.id) {
                continue;
            }
            let fresh = allocate_rule_id(&used, max);
            used.insert(fresh);
            claimed.insert(fresh);
            max = max.max(fresh);
            rule.id = fresh;
        }
        for rule in &mut self.keyword_alerts {
            if claimed.insert(rule.id) {
                continue;
            }
            let fresh = allocate_rule_id(&used, max);
            used.insert(fresh);
            claimed.insert(fresh);
            max = max.max(fresh);
            rule.id = fresh;
        }
    }
}

/// Cap a rule list at `cap` entries (keep first N), drop rules with a whitespace-only
/// pattern or an invalid scope slot, and truncate each remaining pattern (char-boundary
/// safe).
fn sanitize_rules<T>(rules: &mut Vec<T>, cap: usize)
where
    T: RuleLike,
{
    if rules.len() > cap {
        rules.truncate(cap);
    }
    rules.retain(|rule| rule.valid_scope() && !rule.trimmed_pattern().is_empty());
    for rule in rules.iter_mut() {
        rule.truncate_pattern();
    }
}

/// Internal method shim so the generic [`sanitize_rules`] can work on both
/// [`FilterRule`] and [`KeywordAlert`] without duplicating the sanitize body.
trait RuleLike {
    /// Whether the trimmed pattern is empty (meaning the rule is useless).
    fn trimmed_pattern(&self) -> &str;
    /// Whether the rule's scope slot (for `Chat`/`Topic` scopes) is valid.
    fn valid_scope(&self) -> bool;
    /// Trim, then truncate the pattern to [`MAX_PATTERN_CHARS`] characters, then trim
    /// again so a single pass is idempotent.
    fn truncate_pattern(&mut self);
}
impl RuleLike for FilterRule {
    fn trimmed_pattern(&self) -> &str {
        self.pattern.trim()
    }
    fn valid_scope(&self) -> bool {
        scope_slot_valid(&self.scope)
    }
    fn truncate_pattern(&mut self) {
        self.pattern = truncate_chars(self.pattern.trim(), MAX_PATTERN_CHARS)
            .trim()
            .to_string();
    }
}
impl RuleLike for KeywordAlert {
    fn trimmed_pattern(&self) -> &str {
        self.pattern.trim()
    }
    fn valid_scope(&self) -> bool {
        scope_slot_valid(&self.scope)
    }
    fn truncate_pattern(&mut self) {
        self.pattern = truncate_chars(self.pattern.trim(), MAX_PATTERN_CHARS)
            .trim()
            .to_string();
    }
}

/// Return at most `max` chars of `s`, never splitting a multi-byte char.
fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Sanitize a filter pattern the way loading sanitizes a persisted one: trim, then
/// truncate to [`MAX_PATTERN_CHARS`] characters, then trim again so a single pass
/// is idempotent. Returns an owned string (so an incoming `&str` is never aliased by
/// an edit buffer).
fn sanitize_filter_pattern(pattern: &str) -> String {
    truncate_chars(pattern.trim(), MAX_PATTERN_CHARS)
        .trim()
        .to_string()
}

/// A valid account slot is 1 to 10 ASCII digits.
fn is_valid_slot(slot: &str) -> bool {
    !slot.is_empty() && slot.len() <= 10 && slot.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `scope` has a valid slot (for `Chat`/`Topic` scopes). `Global` is always valid.
fn scope_slot_valid(scope: &FilterScope) -> bool {
    match scope {
        FilterScope::Global => true,
        FilterScope::Chat { slot, .. } | FilterScope::Topic { slot, .. } => is_valid_slot(slot),
    }
}

/// Whether an alias key is exactly `"{valid slot}:{i64}"`: the slot is 1-10 ASCII digits
/// and the part after the `:` parses as an `i64`.
fn valid_alias_key(key: &str) -> bool {
    let Some((slot, user)) = key.split_once(':') else {
        return false;
    };
    is_valid_slot(slot) && user.parse::<i64>().is_ok()
}

/// Allocate a fresh rule id using the allocation rule: `max + 1` when that does not
/// overflow (always unused because `max` is above every taken id), otherwise the smallest
/// unused id starting from 1. Never panics.
fn allocate_rule_id(used: &HashSet<u64>, max: u64) -> u64 {
    if let Some(next) = max.checked_add(1) {
        return next;
    }
    (1u64..)
        .find(|id| !used.contains(id))
        .expect("u64 always has a gap among a bounded set of ids")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rule(id: u64, pattern: &str) -> FilterRule {
        FilterRule {
            id,
            scope: FilterScope::Global,
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            action: FilterAction::Hide,
            enabled: true,
        }
    }

    fn rule_with_scope(id: u64, scope: FilterScope, pattern: &str) -> FilterRule {
        FilterRule {
            id,
            scope,
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            action: FilterAction::Hide,
            enabled: true,
        }
    }

    fn alert_with_scope(id: u64, scope: FilterScope, pattern: &str) -> KeywordAlert {
        KeywordAlert {
            id,
            scope,
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            enabled: true,
        }
    }

    #[test]
    fn defaults_are_specified() {
        let prefs = PrivacyPrefs::default();
        assert!(!prefs.sfw_mode);
        assert!(!prefs.streamer_mode);
        assert!(!prefs.desktop_notifications);
        assert_eq!(prefs.notification_redaction, NotificationRedaction::Off);
        assert!(prefs.link_cleanup);
        assert!(prefs.aliases.is_empty());
        assert!(prefs.filters.is_empty());
        assert!(prefs.keyword_alerts.is_empty());
    }

    #[test]
    fn json_round_trip() {
        let mut prefs = PrivacyPrefs {
            sfw_mode: true,
            link_cleanup: false,
            notification_redaction: NotificationRedaction::HideBoth,
            ..Default::default()
        };
        prefs
            .aliases
            .insert("0:42".to_string(), "Alice".to_string());
        prefs.filters.push(sample_rule(1, "spoiler"));
        prefs.keyword_alerts.push(KeywordAlert {
            id: 2,
            scope: FilterScope::Topic {
                slot: "0".to_string(),
                chat_id: 9,
                topic_id: 7,
            },
            pattern: "🔔".to_string(),
            is_regex: true,
            case_sensitive: false,
            enabled: false,
        });
        let json = prefs.to_json();
        let (back, err) = PrivacyPrefs::from_json(&json);
        assert!(err.is_none(), "unexpected error: {err:?}");
        assert_eq!(back, prefs);
    }

    #[test]
    fn unknown_field_is_rejected() {
        let (prefs, err) = PrivacyPrefs::from_json(r#"{"sfw_mode":true,"bogus":1}"#);
        assert!(err.is_some());
        assert_eq!(prefs, PrivacyPrefs::default());
    }

    #[test]
    fn partial_json_loads_with_defaults() {
        let (prefs, err) = PrivacyPrefs::from_json(r#"{"sfw_mode":true}"#);
        assert!(err.is_none(), "unexpected error: {err:?}");
        assert!(prefs.sfw_mode);
        assert!(!prefs.streamer_mode);
        assert!(!prefs.desktop_notifications);
        assert_eq!(prefs.notification_redaction, NotificationRedaction::Off);
        assert!(prefs.link_cleanup);
        assert!(prefs.aliases.is_empty());
        assert!(prefs.filters.is_empty());
        assert!(prefs.keyword_alerts.is_empty());
    }

    #[test]
    fn corrupt_json_falls_back_to_default() {
        let (prefs, err) = PrivacyPrefs::from_json("not json at all");
        assert!(err.is_some());
        assert_eq!(prefs, PrivacyPrefs::default());
    }

    #[test]
    fn aliases_are_capped_and_cleaned() {
        let mut prefs = PrivacyPrefs::default();
        for i in 0..(MAX_ALIASES + 5) {
            prefs
                .aliases
                .insert(format!("0:{i}"), format!("  name {i}  "));
        }
        prefs
            .aliases
            .insert("9:9".to_string(), "will be dropped".to_string());
        // Insert more so the cap keeps the first MAX_ALIASES keys; "9:9" sorts after
        // "0:...", so it is dropped by the cap, not by the empty-trim.
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.aliases.len(), MAX_ALIASES);
        // Stored values are trimmed.
        for value in back.aliases.values() {
            assert_eq!(value, value.trim());
        }
    }

    #[test]
    fn alias_values_are_trimmed_dropped_and_truncated() {
        let mut prefs = PrivacyPrefs::default();
        prefs.aliases.insert("0:1".to_string(), "   ".to_string());
        prefs
            .aliases
            .insert("0:2".to_string(), "  Jane  ".to_string());
        // 70 'x' chars plus surrounding whitespace -> trimmed to 70, truncated to 64.
        let long = "x".repeat(70);
        prefs
            .aliases
            .insert("0:3".to_string(), format!("  {long}  "));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert!(!back.aliases.contains_key("0:1"), "empty alias dropped");
        assert_eq!(back.aliases.get("0:2").map(String::as_str), Some("Jane"));
        let stored = back.aliases.get("0:3").expect("long alias kept");
        assert_eq!(stored.chars().count(), MAX_ALIAS_VALUE_CHARS);
        assert!(stored.chars().all(|c| c == 'x'));
    }

    #[test]
    fn filters_are_capped_and_empty_patterns_dropped() {
        let mut prefs = PrivacyPrefs::default();
        for i in 0..(MAX_FILTERS + 3) {
            prefs
                .filters
                .push(sample_rule(i as u64, &format!("pat {i}")));
        }
        prefs
            .filters
            .push(sample_rule(MAX_FILTERS as u64 + 10, "   "));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.filters.len(), MAX_FILTERS);
        assert!(back.filters.iter().all(|r| !r.pattern.is_empty()));
    }

    #[test]
    fn keyword_alerts_are_capped_and_empty_patterns_dropped() {
        let mut prefs = PrivacyPrefs::default();
        for i in 0..(MAX_KEYWORD_ALERTS + 3) {
            prefs.keyword_alerts.push(KeywordAlert {
                id: i as u64,
                scope: FilterScope::Global,
                pattern: format!("kw {i}"),
                is_regex: false,
                case_sensitive: true,
                enabled: true,
            });
        }
        prefs.keyword_alerts.push(KeywordAlert {
            id: MAX_KEYWORD_ALERTS as u64 + 1,
            scope: FilterScope::Global,
            pattern: "  ".to_string(),
            is_regex: false,
            case_sensitive: true,
            enabled: true,
        });
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.keyword_alerts.len(), MAX_KEYWORD_ALERTS);
        assert!(back.keyword_alerts.iter().all(|a| !a.pattern.is_empty()));
    }

    #[test]
    fn patterns_are_truncated() {
        let mut prefs = PrivacyPrefs::default();
        let long = "y".repeat(600);
        prefs.filters.push(sample_rule(1, &long));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.filters[0].pattern.chars().count(), MAX_PATTERN_CHARS);
        assert!(back.filters[0].pattern.chars().all(|c| c == 'y'));
    }

    #[test]
    fn duplicate_rule_ids_are_reassigned() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "a"));
        prefs.filters.push(sample_rule(5, "b"));
        prefs.filters.push(sample_rule(5, "c"));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.filters.len(), 3);
        let mut ids: Vec<u64> = back.filters.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3, "ids must be unique");
        assert!(ids.contains(&5), "first occurrence keeps its id");
    }

    #[test]
    fn next_rule_id_skips_existing() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(3, "a"));
        prefs.filters.push(sample_rule(7, "b"));
        prefs.keyword_alerts.push(KeywordAlert {
            id: 11,
            scope: FilterScope::Global,
            pattern: "x".to_string(),
            is_regex: false,
            case_sensitive: true,
            enabled: true,
        });
        assert_eq!(prefs.next_rule_id(), 12);
        assert_eq!(PrivacyPrefs::default().next_rule_id(), 1);
    }

    #[test]
    fn notification_redaction_id_parse_round_trip() {
        for &redaction in &NotificationRedaction::ALL {
            assert_eq!(
                NotificationRedaction::parse(redaction.id()),
                Some(redaction)
            );
        }
        assert_eq!(NotificationRedaction::parse("bogus"), None);
    }

    #[test]
    fn filter_scope_applies_to_cases() {
        let global = FilterScope::Global;
        assert!(global.applies_to("0", 1, None));
        assert!(global.applies_to("1", 99, Some(4)));

        let chat = FilterScope::Chat {
            slot: "0".to_string(),
            chat_id: 10,
        };
        assert!(chat.applies_to("0", 10, None));
        assert!(chat.applies_to("0", 10, Some(3)), "chat covers any topic");
        assert!(!chat.applies_to("1", 10, None), "wrong slot");
        assert!(!chat.applies_to("0", 11, None), "wrong chat");

        let topic = FilterScope::Topic {
            slot: "0".to_string(),
            chat_id: 10,
            topic_id: 7,
        };
        assert!(topic.applies_to("0", 10, Some(7)));
        assert!(
            !topic.applies_to("0", 10, None),
            "topic scope ignores no-topic"
        );
        assert!(!topic.applies_to("0", 10, Some(8)), "wrong topic");
        assert!(!topic.applies_to("1", 10, Some(7)), "wrong slot");
    }

    #[test]
    fn alias_key_and_alias_for() {
        assert_eq!(PrivacyPrefs::alias_key("0", 42), "0:42");
        let mut prefs = PrivacyPrefs::default();
        prefs
            .aliases
            .insert("0:42".to_string(), "Alice".to_string());
        assert_eq!(prefs.alias_for("0", 42), Some("Alice"));
        assert_eq!(prefs.alias_for("1", 42), None);
        assert_eq!(prefs.alias_for("0", 7), None);
    }

    #[test]
    fn set_alias_sets_sanitized_value() {
        let mut prefs = PrivacyPrefs::default();
        prefs.set_alias("0", 42, Some("  Alice  "));
        assert_eq!(prefs.alias_for("0", 42), Some("Alice"));
        // The stored value is truncated to the alias char cap, exactly like load.
        prefs.set_alias("0", 43, Some(&"x".repeat(MAX_ALIAS_VALUE_CHARS + 10)));
        assert_eq!(
            prefs.alias_for("0", 43).map(str::chars).map(|c| c.count()),
            Some(MAX_ALIAS_VALUE_CHARS)
        );
    }

    #[test]
    fn set_alias_none_or_empty_removes() {
        let mut prefs = PrivacyPrefs::default();
        prefs.set_alias("0", 42, Some("Alice"));
        assert_eq!(prefs.alias_for("0", 42), Some("Alice"));
        prefs.set_alias("0", 42, None);
        assert_eq!(prefs.alias_for("0", 42), None);
        prefs.set_alias("0", 43, Some("Bob"));
        prefs.set_alias("0", 43, Some("  "));
        assert_eq!(prefs.alias_for("0", 43), None);
    }

    #[test]
    fn set_alias_refuses_new_key_at_cap_but_updates_existing() {
        let mut prefs = PrivacyPrefs::default();
        let mut i = 0;
        while prefs.aliases.len() < MAX_ALIASES {
            assert!(
                prefs
                    .aliases
                    .insert(PrivacyPrefs::alias_key("0", i), "x".to_string())
                    .is_none()
            );
            i += 1;
        }
        assert_eq!(prefs.aliases.len(), MAX_ALIASES);
        // A brand-new key is refused at the cap.
        prefs.set_alias("0", i, Some("new"));
        assert_eq!(prefs.alias_for("0", i), None);
        // An existing key is still updated at the cap.
        prefs.set_alias("0", 5, Some("updated"));
        assert_eq!(prefs.alias_for("0", 5), Some("updated"));
        // And a removal still works at the cap.
        prefs.set_alias("0", 6, None);
        assert_eq!(prefs.alias_for("0", 6), None);
    }

    #[test]
    fn next_rule_id_with_max_id_does_not_overflow() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(u64::MAX, "a"));
        // `u64::MAX + 1` overflows, so it must fall back to the smallest unused id (1).
        assert_eq!(prefs.next_rule_id(), 1);
        let used: Vec<u64> = prefs.filters.iter().map(|r| r.id).collect();
        assert!(!used.contains(&1), "next id must be unused");
    }

    #[test]
    fn duplicate_ids_at_max_are_deduped_without_panic() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(u64::MAX, "a"));
        prefs.filters.push(sample_rule(u64::MAX, "b"));
        prefs
            .keyword_alerts
            .push(alert_with_scope(u64::MAX, FilterScope::Global, "x"));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none(), "unexpected error: {err:?}");
        let mut all: Vec<u64> = back
            .filters
            .iter()
            .map(|r| r.id)
            .chain(back.keyword_alerts.iter().map(|a| a.id))
            .collect();
        let total = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), total, "all ids must be unique");
        assert!(all.contains(&u64::MAX), "the first MAX id is kept");
    }

    #[test]
    fn filter_scope_rejects_unknown_fields() {
        let bad = r#"{"kind":"chat","slot":"0","chat_id":5,"bogus":1}"#;
        assert!(serde_json::from_str::<FilterScope>(bad).is_err());
        let ok_chat = r#"{"kind":"chat","slot":"0","chat_id":5}"#;
        assert!(serde_json::from_str::<FilterScope>(ok_chat).is_ok());
        let ok_topic = r#"{"kind":"topic","slot":"0","chat_id":5,"topic_id":7}"#;
        assert!(serde_json::from_str::<FilterScope>(ok_topic).is_ok());
        let ok_global = r#"{"kind":"global"}"#;
        assert!(serde_json::from_str::<FilterScope>(ok_global).is_ok());
    }

    #[test]
    fn rules_with_invalid_slot_are_dropped() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(rule_with_scope(
            1,
            FilterScope::Chat {
                slot: "0".to_string(),
                chat_id: 5,
            },
            "ok",
        ));
        prefs.filters.push(rule_with_scope(
            2,
            FilterScope::Chat {
                slot: "".to_string(),
                chat_id: 5,
            },
            "empty slot",
        ));
        prefs.filters.push(rule_with_scope(
            3,
            FilterScope::Topic {
                slot: "12a".to_string(),
                chat_id: 5,
                topic_id: 1,
            },
            "non-digit slot",
        ));
        prefs.filters.push(rule_with_scope(
            4,
            FilterScope::Chat {
                slot: "12345678901".to_string(),
                chat_id: 5,
            },
            "eleven digit slot",
        ));
        prefs.keyword_alerts.push(alert_with_scope(
            5,
            FilterScope::Chat {
                slot: "0x".to_string(),
                chat_id: 1,
            },
            "kw",
        ));
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.filters.len(), 1, "only the valid slot survives");
        assert_eq!(back.filters[0].id, 1);
        assert_eq!(back.keyword_alerts.len(), 0, "invalid alert slot dropped");
    }

    #[test]
    fn aliases_with_invalid_keys_are_dropped() {
        let mut prefs = PrivacyPrefs::default();
        prefs
            .aliases
            .insert("0:42".to_string(), "valid".to_string());
        prefs
            .aliases
            .insert("0:abc".to_string(), "bad user".to_string());
        prefs
            .aliases
            .insert(":42".to_string(), "empty slot".to_string());
        prefs
            .aliases
            .insert("0:".to_string(), "empty user".to_string());
        prefs
            .aliases
            .insert("12345678901:42".to_string(), "long slot".to_string());
        prefs
            .aliases
            .insert("a:42".to_string(), "non digit slot".to_string());
        prefs
            .aliases
            .insert("0:-5".to_string(), "negative user".to_string());
        let (back, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none());
        assert_eq!(back.aliases.len(), 2, "0:42 and 0:-5 are the valid keys");
        assert_eq!(back.aliases.get("0:42").map(String::as_str), Some("valid"));
        assert_eq!(
            back.aliases.get("0:-5").map(String::as_str),
            Some("negative user")
        );
    }

    #[test]
    fn pattern_sanitize_is_idempotent_and_strips_trailing_space() {
        // 511 `x` + a space + more text: truncation to 512 chars lands exactly after the
        // space, so the trim-after-truncate must strip it and the result must be stable.
        let pattern = format!("{}{}", "x".repeat(511), " more text");
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(1, &pattern));
        let (once, err) = PrivacyPrefs::from_json(&prefs.to_json());
        assert!(err.is_none(), "unexpected error: {err:?}");
        let once_pattern = once.filters[0].pattern.clone();
        assert!(!once_pattern.ends_with(' '), "no trailing whitespace");
        assert_eq!(once_pattern.chars().count(), 511);
        let (twice, err) = PrivacyPrefs::from_json(&once.to_json());
        assert!(err.is_none(), "unexpected error: {err:?}");
        assert_eq!(twice.filters[0].pattern, once_pattern, "idempotent");
    }

    #[test]
    fn apply_edit_add_assigns_fresh_id_and_sanitizes_pattern() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(3, "a"));
        let edit = FilterEdit::Add {
            scope: FilterScope::Global,
            pattern: "  keyword  ".to_string(),
            is_regex: false,
            case_sensitive: false,
            action: FilterAction::Conceal,
        };
        prefs.apply_filter_edit(&edit);
        assert_eq!(prefs.filters.len(), 2);
        let added = &prefs.filters[1];
        assert_eq!(added.id, 4, "the next rule id must be assigned");
        assert_eq!(added.pattern, "keyword", "the pattern must be trimmed");
        assert_eq!(added.action, FilterAction::Conceal);
        assert!(added.enabled);
        assert_eq!(added.scope, FilterScope::Global);
    }

    #[test]
    fn apply_edit_add_drops_empty_pattern() {
        let mut prefs = PrivacyPrefs::default();
        let edit = FilterEdit::Add {
            scope: FilterScope::Global,
            pattern: "   ".to_string(),
            is_regex: false,
            case_sensitive: false,
            action: FilterAction::Hide,
        };
        prefs.apply_filter_edit(&edit);
        assert!(prefs.filters.is_empty(), "an empty pattern must be dropped");
    }

    #[test]
    fn apply_edit_add_respects_cap() {
        let mut prefs = PrivacyPrefs::default();
        for i in 0..MAX_FILTERS {
            prefs
                .filters
                .push(sample_rule(i as u64, &format!("pat {i}")));
        }
        let edit = FilterEdit::Add {
            scope: FilterScope::Global,
            pattern: "over".to_string(),
            is_regex: false,
            case_sensitive: false,
            action: FilterAction::Hide,
        };
        prefs.apply_filter_edit(&edit);
        assert_eq!(
            prefs.filters.len(),
            MAX_FILTERS,
            "at the cap, Add is ignored"
        );
    }

    #[test]
    fn apply_edit_update_replaces_and_sanitizes() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "old"));
        let mut updated = sample_rule(5, "new");
        updated.is_regex = true;
        updated.case_sensitive = true;
        updated.action = FilterAction::Reveal;
        updated.enabled = false;
        prefs.apply_filter_edit(&FilterEdit::Update(updated));
        assert_eq!(prefs.filters.len(), 1);
        let rule = &prefs.filters[0];
        assert_eq!(rule.pattern, "new");
        assert!(rule.is_regex);
        assert!(rule.case_sensitive);
        assert_eq!(rule.action, FilterAction::Reveal);
        assert!(!rule.enabled);
    }

    #[test]
    fn apply_edit_update_sanitizes_pattern() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "old"));
        let updated = sample_rule(5, "  padded  ");
        prefs.apply_filter_edit(&FilterEdit::Update(updated));
        assert_eq!(prefs.filters[0].pattern, "padded");
    }

    #[test]
    fn apply_edit_update_drops_rule_on_empty_pattern() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "old"));
        let updated = sample_rule(5, "   ");
        prefs.apply_filter_edit(&FilterEdit::Update(updated));
        assert!(
            prefs.filters.is_empty(),
            "an empty pattern must drop the rule"
        );
    }

    #[test]
    fn apply_edit_update_unknown_id_is_ignored() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "old"));
        let updated = sample_rule(99, "new");
        prefs.apply_filter_edit(&FilterEdit::Update(updated));
        assert_eq!(prefs.filters.len(), 1);
        assert_eq!(prefs.filters[0].pattern, "old");
    }

    #[test]
    fn apply_edit_remove_deletes_matching_rule() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(5, "a"));
        prefs.filters.push(sample_rule(6, "b"));
        prefs.apply_filter_edit(&FilterEdit::Remove(5));
        assert_eq!(prefs.filters.len(), 1);
        assert_eq!(prefs.filters[0].id, 6);
        // Removing an unknown id is a no-op.
        prefs.apply_filter_edit(&FilterEdit::Remove(1234));
        assert_eq!(prefs.filters.len(), 1);
    }

    fn sample_alert(id: u64, pattern: &str) -> KeywordAlert {
        KeywordAlert {
            id,
            scope: FilterScope::Global,
            pattern: pattern.to_string(),
            is_regex: false,
            case_sensitive: true,
            enabled: true,
        }
    }

    #[test]
    fn apply_alert_add_assigns_fresh_id_and_sanitizes_pattern() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(3, "a"));
        prefs.keyword_alerts.push(sample_alert(7, "b"));
        let edit = AlertEdit::Add {
            scope: FilterScope::Global,
            pattern: "  keyword  ".to_string(),
            is_regex: false,
            case_sensitive: false,
        };
        prefs.apply_alert_edit(&edit);
        assert_eq!(prefs.keyword_alerts.len(), 2);
        let added = &prefs.keyword_alerts[1];
        assert_eq!(
            added.id, 8,
            "the next rule id (shared space) must be assigned"
        );
        assert_eq!(added.pattern, "keyword", "the pattern must be trimmed");
        assert!(added.enabled);
        assert_eq!(added.scope, FilterScope::Global);
    }

    #[test]
    fn apply_alert_add_drops_empty_pattern() {
        let mut prefs = PrivacyPrefs::default();
        let edit = AlertEdit::Add {
            scope: FilterScope::Global,
            pattern: "   ".to_string(),
            is_regex: false,
            case_sensitive: false,
        };
        prefs.apply_alert_edit(&edit);
        assert!(
            prefs.keyword_alerts.is_empty(),
            "an empty pattern must be dropped"
        );
    }

    #[test]
    fn apply_alert_add_respects_cap() {
        let mut prefs = PrivacyPrefs::default();
        for i in 0..MAX_KEYWORD_ALERTS {
            prefs
                .keyword_alerts
                .push(sample_alert(i as u64, &format!("kw {i}")));
        }
        let edit = AlertEdit::Add {
            scope: FilterScope::Global,
            pattern: "over".to_string(),
            is_regex: false,
            case_sensitive: false,
        };
        prefs.apply_alert_edit(&edit);
        assert_eq!(
            prefs.keyword_alerts.len(),
            MAX_KEYWORD_ALERTS,
            "at the cap, Add is ignored"
        );
    }

    #[test]
    fn apply_alert_update_replaces_and_sanitizes() {
        let mut prefs = PrivacyPrefs::default();
        prefs.keyword_alerts.push(sample_alert(5, "old"));
        let mut updated = sample_alert(5, "new");
        updated.is_regex = true;
        updated.case_sensitive = true;
        updated.enabled = false;
        prefs.apply_alert_edit(&AlertEdit::Update(updated));
        assert_eq!(prefs.keyword_alerts.len(), 1);
        let alert = &prefs.keyword_alerts[0];
        assert_eq!(alert.pattern, "new");
        assert!(alert.is_regex);
        assert!(alert.case_sensitive);
        assert!(!alert.enabled);
    }

    #[test]
    fn apply_alert_update_drops_alert_on_empty_pattern() {
        let mut prefs = PrivacyPrefs::default();
        prefs.keyword_alerts.push(sample_alert(5, "old"));
        let updated = sample_alert(5, "   ");
        prefs.apply_alert_edit(&AlertEdit::Update(updated));
        assert!(
            prefs.keyword_alerts.is_empty(),
            "an empty pattern must drop the alert"
        );
    }

    #[test]
    fn apply_alert_update_unknown_id_is_ignored() {
        let mut prefs = PrivacyPrefs::default();
        prefs.keyword_alerts.push(sample_alert(5, "old"));
        let updated = sample_alert(99, "new");
        prefs.apply_alert_edit(&AlertEdit::Update(updated));
        assert_eq!(prefs.keyword_alerts.len(), 1);
        assert_eq!(prefs.keyword_alerts[0].pattern, "old");
    }

    #[test]
    fn apply_alert_remove_deletes_matching_alert() {
        let mut prefs = PrivacyPrefs::default();
        prefs.keyword_alerts.push(sample_alert(5, "a"));
        prefs.keyword_alerts.push(sample_alert(6, "b"));
        prefs.apply_alert_edit(&AlertEdit::Remove(5));
        assert_eq!(prefs.keyword_alerts.len(), 1);
        assert_eq!(prefs.keyword_alerts[0].id, 6);
        // Removing an unknown id is a no-op.
        prefs.apply_alert_edit(&AlertEdit::Remove(1234));
        assert_eq!(prefs.keyword_alerts.len(), 1);
    }

    #[test]
    fn alert_and_filter_ids_share_a_global_space() {
        let mut prefs = PrivacyPrefs::default();
        prefs.filters.push(sample_rule(3, "a"));
        prefs.apply_alert_edit(&AlertEdit::Add {
            scope: FilterScope::Global,
            pattern: "kw".to_string(),
            is_regex: false,
            case_sensitive: false,
        });
        // The alert must not collide with the existing filter id 3.
        assert_eq!(prefs.keyword_alerts[0].id, 4);
        // The next filter id skips both spaces.
        prefs.apply_filter_edit(&FilterEdit::Add {
            scope: FilterScope::Global,
            pattern: "f".to_string(),
            is_regex: false,
            case_sensitive: false,
            action: FilterAction::Hide,
        });
        assert_eq!(prefs.filters[1].id, 5);
    }
}
