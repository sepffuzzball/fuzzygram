//! Persisted user-controlled message display preferences and their shared data model.
//!
//! Provides the serializable [`MessagePrefs`] document plus the [`TimeFormat`]
//! enum that selects between a 12-hour and a 24-hour clock for message send
//! times. The host loads, persists and applies [`MessagePrefs`], and each
//! session reads a clone of it while rendering message timestamps.
//!
//! The document carries no application state and is side-effect free: it exposes
//! only pure helpers ([`MessagePrefs::from_json`]) so a hand-written or older
//! file can never push a value outside its supported set.
//!
//! # Defaults
//!
//! The default time format is 24-hour (`TimeFormat::H24`), which reproduces the
//! historical short `HH:MM` display. The format toolbar is off by default and
//! replacements are enabled by default (but the replacement list starts empty),
//! so with no configured rules typing behaves exactly as it always did.
//!
//! # Composer data
//!
//! [`MessagePrefs`] also carries the composer-only data that is shared by all
//! accounts: the optional formatting toolbar toggle, saved message templates
//! and text-replacement rules. Each is bounded and sanitized on load so a
//! hand-edited or oversized file cannot push the UI out of its supported range.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// The clock convention for message send/edit times.
///
/// Each variant maps to one user-facing "Time format" choice in the settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TimeFormat {
    /// 24-hour clock (e.g. `14:05`).
    #[default]
    H24,
    /// 12-hour clock (e.g. `2:05 PM`).
    H12,
}

/// A saved composer template: a named block of (markup) text inserted at the
/// caret. Stored locally and shared by all accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub name: String,
    pub text: String,
}

/// A persisted keyboard-shortcut override: the action id (see
/// [`crate::telegram::shortcuts::ShortcutAction::id`]) and a binding string in the
/// canonical `"Ctrl+Shift+X"` format. Only overrides are stored; the default table
/// always lives in code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutOverride {
    pub action: String,
    pub binding: String,
}

/// A persisted per-item message-menu preference: the item id (see
/// [`crate::telegram::message_menu::MenuItemId::id`]) and whether it is visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuItemPref {
    pub id: String,
    pub visible: bool,
}

/// A single text replacement rule: the typed word `from` is replaced by `to`
/// when a space is typed immediately after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replacement {
    pub from: String,
    pub to: String,
}

/// Hard caps for the composer data lists. Kept private and applied only in
/// [`MessagePrefs::sanitize`].
pub const MAX_TEMPLATES: usize = 50;
pub const MAX_REPLACEMENTS: usize = 100;
const TEMPLATE_NAME_MAX: usize = 64;
const TEMPLATE_TEXT_MAX: usize = 4096;
const REPLACEMENT_FROM_MAX: usize = 32;
const REPLACEMENT_TO_MAX: usize = 1024;

/// Persisted message display preferences.
///
/// Every field is individually user-controlled. Fields are `#[serde(default)]`
/// so a document written before a field existed, or one hand-edited to drop a
/// field, fills the missing value with the historical default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MessagePrefs {
    /// The clock convention for displayed message send/edit times.
    pub time_format: TimeFormat,
    /// Whether the optional composer formatting toolbar (Bold/Italic/Quote/...)
    /// is shown above the composer input. Off by default so the look is
    /// unchanged.
    pub show_format_toolbar: bool,
    /// Saved composer templates (a named block of text inserted at the caret).
    pub templates: Vec<Template>,
    /// Text-replacement rules applied when a space is typed after a matching
    /// word. Shared by all accounts; not seeded, so it starts empty.
    pub replacements: Vec<Replacement>,
    /// Whether the text-replacement rules are active. On by default, but with
    /// an empty rule list typing behaves exactly as before.
    pub replacements_enabled: bool,
    /// Per-action keyboard-shortcut overrides. Empty by default, so every action
    /// uses its default binding (reproducing the historical shortcuts exactly).
    pub shortcut_overrides: Vec<ShortcutOverride>,
    /// Per-item message-menu visibility/order. Empty by default, which resolves to
    /// the default order with every item visible.
    pub message_menu: Vec<MenuItemPref>,
}

impl Default for MessagePrefs {
    fn default() -> Self {
        Self {
            time_format: TimeFormat::H24,
            show_format_toolbar: false,
            templates: Vec::new(),
            replacements: Vec::new(),
            replacements_enabled: true,
            shortcut_overrides: Vec::new(),
            message_menu: Vec::new(),
        }
    }
}

impl MessagePrefs {
    /// Serialize to canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// Parse from JSON, failing closed.
    ///
    /// An invalid document returns [`Self::default`] together with a path-free
    /// error message. A valid document is sanitized before being returned, so a
    /// hand-edited file can never push a value outside its supported set.
    #[must_use]
    pub fn from_json(json: &str) -> (MessagePrefs, Option<String>) {
        match serde_json::from_str::<MessagePrefs>(json) {
            Ok(mut prefs) => {
                prefs.sanitize();
                (prefs, None)
            }
            Err(err) => (
                MessagePrefs::default(),
                Some(format!("invalid message settings: {err}")),
            ),
        }
    }
    /// Clamp every field into its supported set. Idempotent.
    ///
    /// - Templates are capped at [`MAX_TEMPLATES`]; entries are kept only when
    ///   the trimmed name is 1..=`TEMPLATE_NAME_MAX` characters and the text is
    ///   1..=`TEMPLATE_TEXT_MAX` characters. Invalid entries are dropped.
    /// - Replacements are capped at [`MAX_REPLACEMENTS`]; an entry is kept only
    ///   when the trimmed `from` is 1..=`REPLACEMENT_FROM_MAX` characters with
    ///   no whitespace and is unique (the first occurrence wins), and `to` is
    ///   1..=`REPLACEMENT_TO_MAX` characters.
    pub fn sanitize(&mut self) {
        let mut templates: Vec<Template> = Vec::new();
        for t in self.templates.drain(..) {
            if templates.len() >= MAX_TEMPLATES {
                break;
            }
            let name = t.name.trim().to_string();
            let name_chars = name.chars().count();
            let text_chars = t.text.chars().count();
            if !name.is_empty()
                && name_chars <= TEMPLATE_NAME_MAX
                && !t.text.is_empty()
                && text_chars <= TEMPLATE_TEXT_MAX
            {
                templates.push(Template { name, text: t.text });
            }
        }
        self.templates = templates;

        let mut replacements: Vec<Replacement> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for r in self.replacements.drain(..) {
            if replacements.len() >= MAX_REPLACEMENTS {
                break;
            }
            let from = r.from.trim().to_string();
            let from_chars = from.chars().count();
            let to_chars = r.to.chars().count();
            if !from.is_empty()
                && from_chars <= REPLACEMENT_FROM_MAX
                && !from.chars().any(|c| c.is_whitespace())
                && !r.to.is_empty()
                && to_chars <= REPLACEMENT_TO_MAX
                && seen.insert(from.clone())
            {
                replacements.push(Replacement { from, to: r.to });
            }
        }
        self.replacements = replacements;

        crate::telegram::shortcuts::sanitize_overrides(&mut self.shortcut_overrides);
        crate::telegram::message_menu::sanitize_menu(&mut self.message_menu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_24_hour() {
        let prefs = MessagePrefs::default();
        assert_eq!(prefs.time_format, TimeFormat::H24);
    }

    #[test]
    fn defaults_leave_composer_look_unchanged() {
        let prefs = MessagePrefs::default();
        assert!(!prefs.show_format_toolbar);
        assert!(prefs.replacements_enabled);
        assert!(prefs.templates.is_empty());
        assert!(prefs.replacements.is_empty());
        assert!(prefs.shortcut_overrides.is_empty());
        assert!(prefs.message_menu.is_empty());
    }

    #[test]
    fn from_json_fills_missing_fields_with_defaults() {
        let (prefs, err) = MessagePrefs::from_json("{}");
        assert!(err.is_none());
        assert_eq!(prefs, MessagePrefs::default());
    }

    #[test]
    fn from_json_round_trips() {
        let json = r#"{ "time_format": "H12" }"#;
        let (prefs, err) = MessagePrefs::from_json(json);
        assert!(err.is_none());
        assert_eq!(prefs.time_format, TimeFormat::H12);
        // The canonical JSON round-trips back to the same document.
        let (reparsed, err2) = MessagePrefs::from_json(&prefs.to_json());
        assert!(err2.is_none());
        assert_eq!(reparsed, prefs);
    }

    #[test]
    fn from_json_rejects_invalid_with_default() {
        let (prefs, err) = MessagePrefs::from_json("{ not json");
        assert!(err.is_some());
        assert_eq!(prefs, MessagePrefs::default());
    }

    #[test]
    fn from_json_rejects_bad_enum_with_default() {
        let (prefs, err) = MessagePrefs::from_json(r#"{ "time_format": "H25" }"#);
        assert!(err.is_some());
        assert_eq!(prefs, MessagePrefs::default());
    }

    fn prefs_with(json: &str) -> MessagePrefs {
        let (prefs, err) = MessagePrefs::from_json(json);
        assert!(err.is_none());
        prefs
    }

    #[test]
    fn old_json_without_new_fields_loads_with_defaults() {
        let prefs = prefs_with(r#"{ "time_format": "H24" }"#);
        assert_eq!(prefs.time_format, TimeFormat::H24);
        assert!(!prefs.show_format_toolbar);
        assert!(prefs.templates.is_empty());
        assert!(prefs.replacements.is_empty());
        assert!(prefs.replacements_enabled);
        // The new shortcut/menu fields are absent from the old document and must
        // default to empty (so the historical shortcuts and menu order apply).
        assert!(prefs.shortcut_overrides.is_empty());
        assert!(prefs.message_menu.is_empty());
    }

    #[test]
    fn sanitize_drops_invalid_templates_and_caps_count() {
        // Blank name, overlong name, empty text, overlong text are dropped.
        let json = r#"{
            "show_format_toolbar": true,
            "templates": [
                {"name": "", "text": "x"},
                {"name": "  ok  ", "text": "hello"},
                {"name": "good", "text": ""},
                {"name": "b", "text": "t"}
            ],
            "replacements": []
        }"#;
        let prefs = prefs_with(json);
        assert!(prefs.show_format_toolbar);
        assert_eq!(prefs.templates.len(), 2);
        assert_eq!(prefs.templates[0].name, "ok");
        assert_eq!(prefs.templates[0].text, "hello");
        assert_eq!(prefs.templates[1].name, "b");
        assert_eq!(prefs.templates[1].text, "t");

        // More than the cap: keep the first 50 valid entries.
        let mut many = MessagePrefs::default();
        for i in 0..60 {
            many.templates.push(Template {
                name: format!("t{i}"),
                text: "text".into(),
            });
        }
        let mut prefs = MessagePrefs {
            templates: many.templates,
            ..Default::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.templates.len(), MAX_TEMPLATES);
    }

    #[test]
    fn sanitize_norm_and_caps_replacements() {
        // Whitespace in `from` is invalid and dropped; leading/trailing
        // whitespace is trimmed; duplicates keep the first.
        let json = r#"{
            "replacements": [
                {"from": " brb ", "to": "be right back"},
                {"from": "br b", "to": "x"},
                {"from": "brb", "to": "second"},
                {"from": "", "to": "x"},
                {"from": "a", "to": ""},
                {"from": "ok", "to": "fine"}
            ]
        }"#;
        let prefs = prefs_with(json);
        assert_eq!(prefs.replacements.len(), 2);
        // First occurrence of "brb" wins.
        assert_eq!(prefs.replacements[0].from, "brb");
        assert_eq!(prefs.replacements[0].to, "be right back");
        assert_eq!(prefs.replacements[1].from, "ok");
        assert_eq!(prefs.replacements[1].to, "fine");
    }

    #[test]
    fn sanitize_replacement_from_with_internal_whitespace_is_dropped() {
        let prefs = prefs_with(
            r#"{ "replacements": [ {"from": "a b", "to": "x"}, {"from": "ab", "to": "y"} ] }"#,
        );
        assert_eq!(prefs.replacements.len(), 1);
        assert_eq!(prefs.replacements[0].from, "ab");
    }
}
