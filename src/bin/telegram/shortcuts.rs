//! Pure, rebindable keyboard-shortcut definitions for the desktop client.
//!
//! This module owns the stable action list, the string binding format, and the
//! pure helpers that resolve an action to its effective [`egui::KeyboardShortcut`]
//! given the persisted overrides in [`MessagePrefs`]. It is side-effect free: it
//! never reads input, never mutates prefs, and never logs. The session and host
//! call these helpers to drive the composer and account-switch shortcuts, and the
//! settings UI uses the same functions to show/validate rebinds.
//!
//! # Binding format
//!
//! A binding is written like `"Ctrl+Shift+X"`. "Ctrl" (also accepted as "Cmd" or
//! "Command") maps to [`egui::Modifiers::command`], so it is Cmd on macOS and Ctrl
//! on Windows/Linux. The final token is the key, parsed with [`egui::Key::from_name`].
//! A valid binding must include Ctrl or Alt (`Shift` alone is never enough), and the
//! key must be a known [`egui::Key`]. The default table reproduces the hard-coded
//! shortcuts that shipped before this module; Esc, Enter, text-editing (Ctrl+Z/C/V/X/A)
//! and the player keys stay fixed and are not rebindable.

use std::collections::HashSet;

use eframe::egui;

use crate::telegram::message_prefs::{MessagePrefs, ShortcutOverride};
use crate::telegram::rich_text::MarkupStyle;

/// A rebindable user action.
///
/// The composer styles mirror [`MarkupStyle`]; the account switches reproduce the
/// historical `Ctrl+1..3` behavior of switching to the account at that display
/// position. Esc, Enter/Shift+Enter, the AV player keys, the drawer keys and Ctrl+Z
/// are fixed and deliberately not part of this list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Link,
    SwitchAccount1,
    SwitchAccount2,
    SwitchAccount3,
}

impl ShortcutAction {
    /// All rebindable actions, in settings-display order.
    pub const ALL: [ShortcutAction; 10] = [
        ShortcutAction::Bold,
        ShortcutAction::Italic,
        ShortcutAction::Underline,
        ShortcutAction::Strikethrough,
        ShortcutAction::Spoiler,
        ShortcutAction::Code,
        ShortcutAction::Link,
        ShortcutAction::SwitchAccount1,
        ShortcutAction::SwitchAccount2,
        ShortcutAction::SwitchAccount3,
    ];

    /// The stable string id used for persistence (never changes).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            ShortcutAction::Bold => "bold",
            ShortcutAction::Italic => "italic",
            ShortcutAction::Underline => "underline",
            ShortcutAction::Strikethrough => "strikethrough",
            ShortcutAction::Spoiler => "spoiler",
            ShortcutAction::Code => "code",
            ShortcutAction::Link => "link",
            ShortcutAction::SwitchAccount1 => "switch_account_1",
            ShortcutAction::SwitchAccount2 => "switch_account_2",
            ShortcutAction::SwitchAccount3 => "switch_account_3",
        }
    }

    /// Parse a stored action id back into an action. Unknown ids return `None`.
    #[must_use]
    pub fn from_id(s: &str) -> Option<ShortcutAction> {
        Self::ALL.into_iter().find(|a| a.id() == s)
    }

    /// Human-readable label for the settings list.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            ShortcutAction::Bold => "Bold",
            ShortcutAction::Italic => "Italic",
            ShortcutAction::Underline => "Underline",
            ShortcutAction::Strikethrough => "Strikethrough",
            ShortcutAction::Spoiler => "Spoiler",
            ShortcutAction::Code => "Code",
            ShortcutAction::Link => "Link",
            ShortcutAction::SwitchAccount1 => "Switch to account 1",
            ShortcutAction::SwitchAccount2 => "Switch to account 2",
            ShortcutAction::SwitchAccount3 => "Switch to account 3",
        }
    }

    /// The composer [`MarkupStyle`] this action applies to, if any. The account
    /// switches have no markup counterpart.
    #[must_use]
    pub const fn markup_style(self) -> Option<MarkupStyle> {
        match self {
            ShortcutAction::Bold => Some(MarkupStyle::Bold),
            ShortcutAction::Italic => Some(MarkupStyle::Italic),
            ShortcutAction::Underline => Some(MarkupStyle::Underline),
            ShortcutAction::Strikethrough => Some(MarkupStyle::Strikethrough),
            ShortcutAction::Spoiler => Some(MarkupStyle::Spoiler),
            ShortcutAction::Code => Some(MarkupStyle::Code),
            ShortcutAction::Link => Some(MarkupStyle::Link),
            ShortcutAction::SwitchAccount1
            | ShortcutAction::SwitchAccount2
            | ShortcutAction::SwitchAccount3 => None,
        }
    }

    /// The [`ShortcutAction`] that applies a given composer [`MarkupStyle`].
    #[must_use]
    pub fn from_markup_style(style: MarkupStyle) -> ShortcutAction {
        match style {
            MarkupStyle::Bold => ShortcutAction::Bold,
            MarkupStyle::Italic => ShortcutAction::Italic,
            MarkupStyle::Underline => ShortcutAction::Underline,
            MarkupStyle::Strikethrough => ShortcutAction::Strikethrough,
            MarkupStyle::Spoiler => ShortcutAction::Spoiler,
            MarkupStyle::Code => ShortcutAction::Code,
            MarkupStyle::Link => ShortcutAction::Link,
        }
    }
}

/// The composer shortcut actions, used by `composer_shortcut_style`. This is a subset
/// of [`ShortcutAction::ALL`]: only the actions that apply a composer [`MarkupStyle`].
pub const COMPOSER_ACTIONS: [ShortcutAction; 7] = [
    ShortcutAction::Bold,
    ShortcutAction::Italic,
    ShortcutAction::Underline,
    ShortcutAction::Strikethrough,
    ShortcutAction::Spoiler,
    ShortcutAction::Code,
    ShortcutAction::Link,
];

/// Normalize a runtime modifier set to the canonical stored form: any Ctrl/Cmd is
/// collapsed into `command` (so the binding is platform-independent), and the
/// `ctrl`/`mac_cmd` bits are cleared. Alt and Shift are preserved.
#[must_use]
pub fn canonical_modifiers(mods: egui::Modifiers) -> egui::Modifiers {
    egui::Modifiers {
        alt: mods.alt,
        shift: mods.shift,
        command: mods.command || mods.ctrl || mods.mac_cmd,
        ctrl: false,
        mac_cmd: false,
    }
}

/// The default (shipped) binding for an action. Reproduces the historical behavior
/// exactly: Ctrl+B/I/U, Ctrl+Shift+X/P/M, Ctrl+K, and Ctrl+1/2/3 for account switch.
#[must_use]
pub fn default_binding(action: ShortcutAction) -> egui::KeyboardShortcut {
    use egui::{Key, Modifiers};
    let cmd = Modifiers::COMMAND;
    match action {
        ShortcutAction::Bold => egui::KeyboardShortcut::new(cmd, Key::B),
        ShortcutAction::Italic => egui::KeyboardShortcut::new(cmd, Key::I),
        ShortcutAction::Underline => egui::KeyboardShortcut::new(cmd, Key::U),
        ShortcutAction::Strikethrough => {
            egui::KeyboardShortcut::new(cmd | Modifiers::SHIFT, Key::X)
        }
        ShortcutAction::Spoiler => egui::KeyboardShortcut::new(cmd | Modifiers::SHIFT, Key::P),
        ShortcutAction::Code => egui::KeyboardShortcut::new(cmd | Modifiers::SHIFT, Key::M),
        ShortcutAction::Link => egui::KeyboardShortcut::new(cmd, Key::K),
        ShortcutAction::SwitchAccount1 => egui::KeyboardShortcut::new(cmd, Key::Num1),
        ShortcutAction::SwitchAccount2 => egui::KeyboardShortcut::new(cmd, Key::Num2),
        ShortcutAction::SwitchAccount3 => egui::KeyboardShortcut::new(cmd, Key::Num3),
    }
}

/// Parse a binding string into a [`egui::KeyboardShortcut`], or `None` when it is
/// malformed: an empty string, no Ctrl/Alt modifier, an unknown modifier, two keys,
/// or an unknown key name.
#[must_use]
pub fn parse_binding(s: &str) -> Option<egui::KeyboardShortcut> {
    let mut mods = egui::Modifiers::NONE;
    let mut key: Option<egui::Key> = None;
    for raw in s.split('+') {
        let part = raw.trim();
        if part.is_empty() {
            return None;
        }
        match part {
            "Ctrl" | "Cmd" | "Command" => mods.command = true,
            "Alt" => mods.alt = true,
            "Shift" => mods.shift = true,
            other => {
                if key.is_some() {
                    // More than one key token.
                    return None;
                }
                key = egui::Key::from_name(other);
                key?;
            }
        }
    }
    let key = key?;
    let mods = canonical_modifiers(mods);
    // A valid binding must include Ctrl or Alt (Shift alone is not enough).
    if !(mods.command || mods.alt) {
        return None;
    }
    Some(egui::KeyboardShortcut::new(mods, key))
}

/// Format a shortcut into the canonical binding string (for storage and display).
/// Modifiers are ordered Ctrl, Alt, Shift, then the key name.
#[must_use]
pub fn format_binding(sc: &egui::KeyboardShortcut) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mods = canonical_modifiers(sc.modifiers);
    if mods.command || mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    let mut out = parts.join("+");
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(sc.logical_key.name());
    out
}

/// The [`key_press`](egui::InputState::key_pressed) detection helper: whether a
/// given (modifiers, key) press matches the effective binding of `action`. Matches
/// logically, so an extra held Shift/Alt does not disqualify a default command-only
/// binding, exactly as the historical hard-coded shortcuts behaved.
#[must_use]
pub fn matches(
    prefs: &MessagePrefs,
    action: ShortcutAction,
    mods: egui::Modifiers,
    key: egui::Key,
) -> bool {
    let sc = effective(prefs, action);
    key == sc.logical_key && mods.matches_logically(sc.modifiers)
}

/// The effective binding for `action`, applying any stored override first and
/// falling back to the default. An override whose binding fails to parse (which
/// sanitize should have dropped) is ignored.
#[must_use]
pub fn effective(prefs: &MessagePrefs, action: ShortcutAction) -> egui::KeyboardShortcut {
    for ov in &prefs.shortcut_overrides {
        if ShortcutAction::from_id(&ov.action) == Some(action)
            && let Some(sc) = parse_binding(&ov.binding)
        {
            return sc;
        }
    }
    default_binding(action)
}

/// The formatted effective binding text for `action` (for display in the Aa menu,
/// toolbar hints and settings).
#[must_use]
pub fn effective_text(prefs: &MessagePrefs, action: ShortcutAction) -> String {
    format_binding(&effective(prefs, action))
}

/// Whether the user has stored an override for `action`.
#[must_use]
pub fn has_override(prefs: &MessagePrefs, action: ShortcutAction) -> bool {
    prefs
        .shortcut_overrides
        .iter()
        .any(|o| ShortcutAction::from_id(&o.action) == Some(action))
}

/// The shortcuts that are hard-wired and may not be rebound. A binding colliding with
/// any of these is rejected: Ctrl+Z, Ctrl+C, Ctrl+V, Ctrl+X, Ctrl+A (text editing)
/// and bare Enter / Esc.
#[must_use]
pub fn is_reserved(sc: &egui::KeyboardShortcut) -> bool {
    use egui::Key;
    let m = sc.modifiers;
    let cmd_only = m.command && !m.alt && !m.shift;
    let plain = !m.command && !m.alt && !m.shift;
    (cmd_only && matches!(sc.logical_key, Key::Z | Key::C | Key::V | Key::X | Key::A))
        || (plain && matches!(sc.logical_key, Key::Enter | Key::Escape))
}

/// The reason a candidate binding is invalid for `action`, or `None` when it is
/// acceptable. Used by the settings UI to show an inline error.
#[must_use]
pub fn binding_error(
    prefs: &MessagePrefs,
    action: ShortcutAction,
    binding: &str,
) -> Option<String> {
    let Some(sc) = parse_binding(binding) else {
        return Some("Use Ctrl or Alt with a key".to_string());
    };
    if is_reserved(&sc) {
        return Some("This key is reserved".to_string());
    }
    for other in ShortcutAction::ALL {
        if other != action && effective(prefs, other) == sc {
            return Some(format!("Already used by {}", other.label()));
        }
    }
    None
}

/// Sanitize the stored overrides list in place. Idempotent.
///
/// Drops, in order: overrides whose action id is unknown, duplicate actions (the
/// first occurrence wins), unparseable bindings, bindings that are reserved, and
/// bindings that collide with another action's effective binding. Binding strings
/// are normalized to the canonical form.
pub fn sanitize_overrides(overrides: &mut Vec<ShortcutOverride>) {
    let mut claims: Vec<(ShortcutAction, egui::KeyboardShortcut)> = ShortcutAction::ALL
        .iter()
        .map(|a| (*a, default_binding(*a)))
        .collect();
    let mut accepted: HashSet<ShortcutAction> = HashSet::new();
    let mut result: Vec<ShortcutOverride> = Vec::new();
    for ov in overrides.drain(..) {
        let Some(action) = ShortcutAction::from_id(&ov.action) else {
            continue;
        };
        if accepted.contains(&action) {
            continue;
        }
        let Some(sc) = parse_binding(&ov.binding) else {
            continue;
        };
        if is_reserved(&sc) {
            continue;
        }
        if claims.iter().any(|(a, c)| *a != action && *c == sc) {
            continue;
        }
        accepted.insert(action);
        for (a, c) in claims.iter_mut() {
            if *a == action {
                *c = sc;
            }
        }
        result.push(ShortcutOverride {
            action: action.id().to_string(),
            binding: format_binding(&sc),
        });
    }
    *overrides = result;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::message_prefs::{MessagePrefs, ShortcutOverride};

    fn prefs_with_overrides(overrides: Vec<ShortcutOverride>) -> MessagePrefs {
        MessagePrefs {
            shortcut_overrides: overrides,
            ..Default::default()
        }
    }

    fn sc(mods: egui::Modifiers, key: egui::Key) -> egui::KeyboardShortcut {
        egui::KeyboardShortcut::new(mods, key)
    }

    #[test]
    fn default_binding_reproduces_historical_shortcuts() {
        assert_eq!(
            default_binding(ShortcutAction::Bold),
            sc(egui::Modifiers::COMMAND, egui::Key::B)
        );
        assert_eq!(
            default_binding(ShortcutAction::Italic),
            sc(egui::Modifiers::COMMAND, egui::Key::I)
        );
        assert_eq!(
            default_binding(ShortcutAction::Underline),
            sc(egui::Modifiers::COMMAND, egui::Key::U)
        );
        assert_eq!(
            default_binding(ShortcutAction::Strikethrough),
            sc(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::X
            )
        );
        assert_eq!(
            default_binding(ShortcutAction::Spoiler),
            sc(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::P
            )
        );
        assert_eq!(
            default_binding(ShortcutAction::Code),
            sc(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::M
            )
        );
        assert_eq!(
            default_binding(ShortcutAction::Link),
            sc(egui::Modifiers::COMMAND, egui::Key::K)
        );
        assert_eq!(
            default_binding(ShortcutAction::SwitchAccount1),
            sc(egui::Modifiers::COMMAND, egui::Key::Num1)
        );
        assert_eq!(
            default_binding(ShortcutAction::SwitchAccount2),
            sc(egui::Modifiers::COMMAND, egui::Key::Num2)
        );
        assert_eq!(
            default_binding(ShortcutAction::SwitchAccount3),
            sc(egui::Modifiers::COMMAND, egui::Key::Num3)
        );
    }

    #[test]
    fn parse_format_round_trips_ctrl_shift_and_alt() {
        for text in ["Ctrl+B", "Ctrl+Shift+X", "Alt+B", "Alt+Shift+1", "Cmd+I"] {
            let parsed = parse_binding(text).expect("must parse");
            assert_eq!(
                format_binding(&parsed),
                if text == "Cmd+I" { "Ctrl+I" } else { text }
            );
        }
        // Alt is preserved and exact.
        let alt_b = parse_binding("Alt+B").unwrap();
        assert!(alt_b.modifiers.alt);
        assert!(!alt_b.modifiers.command);
        assert_eq!(alt_b.logical_key, egui::Key::B);
        let sx = parse_binding("Ctrl+Shift+X").unwrap();
        assert!(sx.modifiers.shift);
        assert!(sx.modifiers.command);
        assert_eq!(sx.logical_key, egui::Key::X);
    }

    #[test]
    fn parse_formats_account_switch_digits() {
        let parsed = parse_binding("Ctrl+1").unwrap();
        assert_eq!(parsed.logical_key, egui::Key::Num1);
        assert_eq!(format_binding(&parsed), "Ctrl+1");
    }

    #[test]
    fn parse_rejects_no_modifier_shift_only_and_bad_key() {
        assert!(parse_binding("B").is_none(), "no modifier is invalid");
        assert!(parse_binding("Shift+B").is_none(), "shift alone is invalid");
        assert!(
            parse_binding("Ctrl+Qux").is_none(),
            "unknown key is invalid"
        );
        assert!(parse_binding("Ctrl+").is_none(), "missing key is invalid");
        assert!(parse_binding("").is_none());
    }

    #[test]
    fn reserved_shortcuts_are_detected() {
        use egui::Key;
        assert!(is_reserved(&sc(egui::Modifiers::COMMAND, Key::Z)));
        assert!(is_reserved(&sc(egui::Modifiers::COMMAND, Key::C)));
        assert!(is_reserved(&sc(egui::Modifiers::COMMAND, Key::V)));
        assert!(is_reserved(&sc(egui::Modifiers::COMMAND, Key::X)));
        assert!(is_reserved(&sc(egui::Modifiers::COMMAND, Key::A)));
        assert!(is_reserved(&sc(egui::Modifiers::NONE, Key::Enter)));
        assert!(is_reserved(&sc(egui::Modifiers::NONE, Key::Escape)));
        // Shift or Alt distinguishes from the reserved Ctrl+X.
        assert!(!is_reserved(&sc(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            Key::X
        )));
        assert!(!is_reserved(&sc(
            egui::Modifiers::COMMAND | egui::Modifiers::ALT,
            Key::Z
        )));
        // Ctrl+D is not reserved (it is not in the list).
        assert!(!is_reserved(&sc(egui::Modifiers::COMMAND, Key::D)));
    }

    #[test]
    fn conflict_detection_finds_an_occupied_binding() {
        let prefs = prefs_with_overrides(vec![ShortcutOverride {
            action: "bold".to_string(),
            binding: "Ctrl+Shift+B".to_string(),
        }]);
        // Bold is now Ctrl+Shift+B; nothing collides.
        assert_eq!(
            binding_error(&prefs, ShortcutAction::Bold, "Ctrl+Shift+B"),
            None
        );
        // Another action trying to take Ctrl+K collides with Link's default.
        let err = binding_error(&prefs, ShortcutAction::Bold, "Ctrl+K").expect("conflict");
        assert!(err.contains("Link"));
        // Reserved.
        assert!(binding_error(&prefs, ShortcutAction::Bold, "Ctrl+Z").is_some());
    }

    #[test]
    fn sanitize_drops_bad_overrides_and_keeps_valid() {
        let mut prefs = prefs_with_overrides(vec![
            // Unknown action.
            ShortcutOverride {
                action: "bogus".to_string(),
                binding: "Ctrl+B".to_string(),
            },
            // Duplicate action (second dropped, first kept).
            ShortcutOverride {
                action: "bold".to_string(),
                binding: "Alt+B".to_string(),
            },
            ShortcutOverride {
                action: "bold".to_string(),
                binding: "Ctrl+M".to_string(),
            },
            // No-modifier binding dropped.
            ShortcutOverride {
                action: "italic".to_string(),
                binding: "B".to_string(),
            },
            // Reserved dropped.
            ShortcutOverride {
                action: "underline".to_string(),
                binding: "Ctrl+Z".to_string(),
            },
            // Collides with Link's default Ctrl+K -> dropped.
            ShortcutOverride {
                action: "code".to_string(),
                binding: "Ctrl+K".to_string(),
            },
            // Valid.
            ShortcutOverride {
                action: "strikethrough".to_string(),
                binding: "Ctrl+Shift+B".to_string(),
            },
        ]);
        prefs.sanitize();
        assert_eq!(
            prefs.shortcut_overrides,
            vec![
                ShortcutOverride {
                    action: "bold".to_string(),
                    binding: "Alt+B".to_string(),
                },
                ShortcutOverride {
                    action: "strikethrough".to_string(),
                    binding: "Ctrl+Shift+B".to_string(),
                },
            ]
        );
    }

    #[test]
    fn override_changes_effective_and_default_no_longer_matches() {
        let mut prefs = prefs_with_overrides(vec![ShortcutOverride {
            action: "bold".to_string(),
            binding: "Ctrl+Shift+B".to_string(),
        }]);
        prefs.sanitize();
        let eff = effective(&prefs, ShortcutAction::Bold);
        assert_eq!(
            eff,
            sc(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::B
            )
        );
        // The new binding matches; the default Ctrl+B no longer does.
        assert!(matches(
            &prefs,
            ShortcutAction::Bold,
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::B
        ));
        assert!(!matches(
            &prefs,
            ShortcutAction::Bold,
            egui::Modifiers::COMMAND,
            egui::Key::B
        ));
        // Default prefs still match the historical Ctrl+B, and an extra held Shift is
        // tolerated (the historical hard-coded handler only required the command bit).
        let defaults = MessagePrefs::default();
        assert!(matches(
            &defaults,
            ShortcutAction::Bold,
            egui::Modifiers::COMMAND,
            egui::Key::B
        ));
        assert!(matches(
            &defaults,
            ShortcutAction::Bold,
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::B
        ));
    }

    #[test]
    fn composer_actions_match_markup_styles() {
        for style in MarkupStyle::ALL {
            let action = ShortcutAction::from_markup_style(style);
            assert_eq!(action.markup_style(), Some(style));
        }
        for action in ShortcutAction::ALL {
            if let Some(style) = action.markup_style() {
                assert_eq!(ShortcutAction::from_markup_style(style), action);
            }
        }
    }

    /// The composer style the new rebindable path would pick for a press, mirroring
    /// `composer_shortcut_style`: the first composer action whose effective binding
    /// matches. With default prefs this must agree with the historical
    /// [`rich_text::apply_shortcut`] for every key and command/shift/alt combination.
    fn composer_style_picked(
        prefs: &MessagePrefs,
        mods: egui::Modifiers,
        key: egui::Key,
    ) -> Option<MarkupStyle> {
        for action in COMPOSER_ACTIONS {
            if matches(prefs, action, mods, key) {
                return action.markup_style();
            }
        }
        None
    }

    /// With default prefs the new composer matcher accepts exactly what the historical
    /// hard-coded `apply_shortcut` accepted, for every relevant key and every
    /// command/shift/alt combination.
    #[test]
    fn default_bindings_match_historical_apply_shortcut_exactly() {
        use crate::telegram::rich_text::apply_shortcut;
        let prefs = MessagePrefs::default();
        let keys = [
            egui::Key::B,
            egui::Key::I,
            egui::Key::U,
            egui::Key::K,
            egui::Key::X,
            egui::Key::P,
            egui::Key::M,
            egui::Key::Num1,
            egui::Key::A,
        ];
        for key in keys {
            for cmd in [false, true] {
                for shift in [false, true] {
                    for alt in [false, true] {
                        let mods = egui::Modifiers {
                            command: cmd,
                            shift,
                            alt,
                            ..Default::default()
                        };
                        let old = apply_shortcut(mods, key);
                        let new = composer_style_picked(&prefs, mods, key);
                        assert_eq!(new, old, "key={key:?} mods={mods:?}");
                    }
                }
            }
        }
    }

    /// With default prefs the account-switch actions fire exactly when the historical
    /// rule allowed them: the command bit held plus the matching Num1/2/3 digit, with
    /// any Shift/Alt tolerated. The new effective-binding matcher must agree.
    #[test]
    fn default_account_switch_matches_historical_command_rule() {
        let prefs = MessagePrefs::default();
        let cases = [
            (egui::Key::Num1, ShortcutAction::SwitchAccount1),
            (egui::Key::Num2, ShortcutAction::SwitchAccount2),
            (egui::Key::Num3, ShortcutAction::SwitchAccount3),
        ];
        for (key, action) in cases {
            for cmd in [false, true] {
                for shift in [false, true] {
                    for alt in [false, true] {
                        let mods = egui::Modifiers {
                            command: cmd,
                            shift,
                            alt,
                            ..Default::default()
                        };
                        // The historical rule fired on the command bit alone, whatever
                        // else was held, for the matching digit.
                        let old = mods.command;
                        let new = matches(&prefs, action, mods, key);
                        assert_eq!(new, old, "key={key:?} mods={mods:?}");
                    }
                }
            }
        }
    }

    /// The settings UI surfaces these exact validation strings; assert they never drift.
    #[test]
    fn binding_error_reports_exact_reserved_unbound_and_conflict_strings() {
        let prefs = MessagePrefs::default();
        assert_eq!(
            binding_error(&prefs, ShortcutAction::Bold, "Ctrl+Z"),
            Some("This key is reserved".to_string())
        );
        assert_eq!(
            binding_error(&prefs, ShortcutAction::Bold, "B"),
            Some("Use Ctrl or Alt with a key".to_string())
        );
        assert_eq!(
            binding_error(&prefs, ShortcutAction::Bold, "Ctrl+I"),
            Some("Already used by Italic".to_string())
        );
    }
}
