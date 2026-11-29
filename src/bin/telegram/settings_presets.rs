//! Settings presets + JSON import/export.
//!
//! This module is self-contained and knows nothing about how any setting is stored
//! or applied. It provides:
//!
//! * [`SettingsSnapshot`] — a serde-serializable, credential-free snapshot of the
//!   settings that can be transferred between installs. It never contains proxy
//!   server credentials, passwords, MTProto secrets, phone numbers, user ids,
//!   session paths or tokens; unknown fields are rejected on import
//!   (`#[serde(deny_unknown_fields)]`), so a future incompatible export fails
//!   closed rather than silently dropping data.
//! * Built-in [`Preset`]s ("Default", "Compact", "Large text", "Dark", "Light").
//! * [`export_json`] / [`parse_import`] for the JSON form, with strict validation
//!   (theme id allowlist, interface-scale range, `#RRGGBB` colors, name length /
//!   control chars, account count, unique slot ids, sound allowlist) and a 64 KiB
//!   size cap. Failures are human-readable and never echo raw input beyond 40
//!   chars.
//! * [`diff`] to preview the changes between two snapshots before the host applies
//!   anything, and [`PresetsUi::show`] to drive the preset/export/import flow.
//!
//! Applying is always the host's job after an explicit confirmation: nothing here
//! mutates live state.

use std::collections::HashSet;
use std::fmt;

#[cfg(test)]
use eframe::egui;
use serde::{Deserialize, Serialize};

/// The only supported snapshot schema version.
pub const SNAPSHOT_VERSION: u32 = 1;

/// Maximum accepted import payload size (64 KiB).
pub const MAX_IMPORT_BYTES: usize = 64 * 1024;

/// Minimum interface scale (percent). Matches `SCALE_RANGE` in fuzzygram.rs.
pub const SCALE_MIN: u32 = 75;
/// Maximum interface scale (percent). Matches `SCALE_RANGE` in fuzzygram.rs.
pub const SCALE_MAX: u32 = 200;

/// Maximum number of simultaneous accounts.
pub const MAX_ACCOUNT_SLOTS: usize = 3;

/// Maximum length of a per-account display name, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// Allowlisted notification sound ids. Unknown sounds are rejected on import.
pub const VALID_SOUNDS: &[&str] = &["default", "bell", "chime", "pop", "none"];

/// The interface-scale range, formatted for error messages.
const SCALE_RANGE_LABEL: &str = "75 to 200";

/// A credential-free snapshot of the settings that can be imported/exported.
///
/// Never carries a proxy password / MTProto secret, a phone number, a user id, a
/// session path or a token — only the handful of user-facing preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsSnapshot {
    /// Schema version; [`SNAPSHOT_VERSION`] is the only accepted value.
    pub version: u32,
    /// Theme id (a slug such as "system", "dark"), if overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Interface scale as a percentage (validated [`SCALE_MIN`]..=[`SCALE_MAX`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_scale: Option<u32>,
    /// Per-account preferences, keyed by stable [`AccountLook::slot_id`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountLook>,
    /// Proxy preferences (never the server credentials themselves).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyPrefs>,
}

/// Per-account settings captured in a snapshot. Never holds a user id or session
/// path — only display preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountLook {
    /// Stable slot id (0..=[`MAX_ACCOUNT_SLOTS`]), unique within a snapshot.
    pub slot_id: u32,
    /// Custom display name (≤ [`MAX_NAME_CHARS`], no control characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Account color as `#RRGGBB`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Per-account theme id slug, if overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Whether notifications are muted for this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    /// Notification sound id, from [`VALID_SOUNDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
}

/// Proxy preferences carried in a snapshot. Deliberately excludes server
/// credentials, passwords and secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyPrefs {
    /// Whether the app may auto-switch to another configured proxy on failure.
    pub auto_switch: bool,
}

/// A named, built-in settings preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    /// Stable preset id.
    pub id: &'static str,
    /// Human-readable preset name.
    pub name: &'static str,
    /// The settings the preset describes.
    pub snapshot: SettingsSnapshot,
}

/// The built-in presets. Snapshot values are validated by the same rules as an
/// import, so every preset round-trips through [`export_json`]/[`parse_import`].
#[must_use]
pub fn builtin_presets() -> Vec<Preset> {
    vec![
        Preset {
            id: "default",
            name: "Default",
            snapshot: SettingsSnapshot {
                version: SNAPSHOT_VERSION,
                theme: None,
                ui_scale: None,
                accounts: Vec::new(),
                proxy: None,
            },
        },
        Preset {
            id: "compact",
            name: "Compact",
            snapshot: SettingsSnapshot {
                version: SNAPSHOT_VERSION,
                theme: None,
                ui_scale: Some(90),
                accounts: Vec::new(),
                proxy: None,
            },
        },
        Preset {
            id: "large-text",
            name: "Large text",
            snapshot: SettingsSnapshot {
                version: SNAPSHOT_VERSION,
                theme: None,
                ui_scale: Some(125),
                accounts: Vec::new(),
                proxy: None,
            },
        },
        Preset {
            id: "dark",
            name: "Dark",
            snapshot: SettingsSnapshot {
                version: SNAPSHOT_VERSION,
                theme: Some("dark".to_string()),
                ui_scale: None,
                accounts: Vec::new(),
                proxy: None,
            },
        },
        Preset {
            id: "light",
            name: "Light",
            snapshot: SettingsSnapshot {
                version: SNAPSHOT_VERSION,
                theme: Some("light".to_string()),
                ui_scale: None,
                accounts: Vec::new(),
                proxy: None,
            },
        },
    ]
}

/// Serialize a snapshot to pretty-printed JSON for export/copy.
#[must_use]
pub fn export_json(snapshot: &SettingsSnapshot) -> String {
    serde_json::to_string_pretty(snapshot).unwrap_or_default()
}

/// Parse and validate imported settings JSON.
///
/// Fails closed: the payload is capped at [`MAX_IMPORT_BYTES`], the version must
/// be [`SNAPSHOT_VERSION`], every field is validated against `theme_ids` and the
/// other hard limits, and malformed/unknown data produces a human-readable
/// [`ImportError`] that never echoes raw input beyond 40 chars.
pub fn parse_import(input: &str, theme_ids: &[&str]) -> Result<SettingsSnapshot, ImportError> {
    if input.len() > MAX_IMPORT_BYTES {
        return Err(ImportError::TooLarge);
    }
    let snapshot: SettingsSnapshot =
        serde_json::from_str(input).map_err(|e| classify_json_error(&e))?;
    validate_snapshot(&snapshot, theme_ids)?;
    Ok(snapshot)
}

/// Why an imported settings document was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// The payload exceeded [`MAX_IMPORT_BYTES`].
    TooLarge,
    /// The payload was not valid JSON.
    InvalidJson,
    /// The payload contained a field this version does not understand.
    UnknownField(String),
    /// The schema version was not [`SNAPSHOT_VERSION`].
    Version(u32),
    /// The top-level theme id was not in the allowlist.
    Theme(String),
    /// An account theme id was not in the allowlist.
    AccountTheme(u32, String),
    /// The interface scale was outside [`SCALE_MIN`]..=[`SCALE_MAX`].
    Scale(u32),
    /// An account color was not a valid `#RRGGBB`.
    Color(u32, String),
    /// An account name exceeded [`MAX_NAME_CHARS`].
    NameTooLong(u32),
    /// An account name contained a control character.
    NameControl(u32),
    /// The snapshot listed more than [`MAX_ACCOUNT_SLOTS`] accounts.
    TooManyAccounts(u32),
    /// Two accounts shared a slot id.
    DuplicateSlot(u32),
    /// A notification sound was not in [`VALID_SOUNDS`].
    Sound(String),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::TooLarge => {
                write!(f, "settings file is larger than 64 KiB")
            }
            ImportError::InvalidJson => write!(f, "settings file is not valid JSON"),
            ImportError::UnknownField(name) if name.is_empty() => {
                write!(f, "unknown setting field")
            }
            ImportError::UnknownField(name) => {
                write!(f, "unknown setting field `{}`", clip(name))
            }
            ImportError::Version(v) => {
                write!(f, "unsupported settings version {v} (expected 1)")
            }
            ImportError::Theme(t) => write!(f, "unknown theme id `{}`", clip(t)),
            ImportError::AccountTheme(slot, t) => {
                write!(f, "account slot {slot}: unknown theme id `{}`", clip(t))
            }
            ImportError::Scale(s) => write!(
                f,
                "interface scale {s}% must be between {SCALE_RANGE_LABEL}"
            ),
            ImportError::Color(slot, c) => {
                write!(f, "account slot {slot}: invalid color `{}`", clip(c))
            }
            ImportError::NameTooLong(slot) => {
                write!(f, "account slot {slot}: name is longer than 64 characters")
            }
            ImportError::NameControl(slot) => {
                write!(f, "account slot {slot}: name contains a control character")
            }
            ImportError::TooManyAccounts(n) => write!(
                f,
                "settings lists {n} accounts, but at most 3 are supported"
            ),
            ImportError::DuplicateSlot(id) => write!(f, "duplicate account slot id {id}"),
            ImportError::Sound(s) => write!(f, "unknown notification sound `{}`", clip(s)),
        }
    }
}

impl std::error::Error for ImportError {}

/// A single field-level change between two snapshots, for a preview before apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Human-readable path to the changed field (e.g. "account 1 color").
    pub field: String,
    /// The previous value (or a placeholder such as "(not set)").
    pub from: String,
    /// The incoming value (or a placeholder such as "(not set)").
    pub to: String,
}

/// A validated, applier-agnostic description of what a snapshot would actually
/// change against a current one. Fields the import leaves omitted (i.e. `None`)
/// are treated as "leave unchanged" and dropped, so a partial preset never resets
/// an untouched preference. It is built once and consumed by both the preview
/// ([`diff`]) and the host's Apply, so the preview can never disagree with what
/// Apply does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Patch {
    /// Theme to apply, when the import explicitly sets one that differs.
    pub theme: Option<String>,
    /// Interface scale to apply, when the import explicitly sets one that differs.
    pub ui_scale: Option<u32>,
    /// Proxy auto-switch to apply, when the import explicitly sets one that differs.
    pub proxy_auto_switch: Option<bool>,
    /// Per-account changes for slots this install actually has.
    pub accounts: Vec<AccountPatch>,
    /// Incoming slots that do not exist on this install (shown as skipped, never
    /// applied).
    pub skipped_slots: Vec<u32>,
}

/// A single account's validated change set. Only fields the import explicitly
/// sets (and that differ) are present; omitted fields are left unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountPatch {
    pub slot_id: u32,
    pub name: Option<String>,
    pub color: Option<String>,
    pub theme: Option<String>,
    pub muted: Option<bool>,
    pub sound: Option<String>,
}

impl AccountPatch {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.color.is_none()
            && self.theme.is_none()
            && self.muted.is_none()
            && self.sound.is_none()
    }
}

/// Compute the validated change set `incoming` describes against `current`.
/// This is the single source of truth: both the preview ([`diff`]) and the
/// host's Apply consume it, so they can never diverge.
#[must_use]
pub fn plan_patch(current: &SettingsSnapshot, incoming: &SettingsSnapshot) -> Patch {
    let mut patch = Patch::default();

    // Global fields: only an explicitly-set, differing value is a change. An
    // omitted (None) field is left alone rather than reset to default.
    if let Some(theme) = incoming.theme.as_deref()
        && current.theme.as_deref() != Some(theme)
    {
        patch.theme = Some(theme.to_string());
    }
    if let Some(scale) = incoming.ui_scale
        && current.ui_scale != Some(scale)
    {
        patch.ui_scale = Some(scale);
    }
    if let Some(proxy) = &incoming.proxy {
        let current_auto = current.proxy.as_ref().map(|p| p.auto_switch);
        if current_auto != Some(proxy.auto_switch) {
            patch.proxy_auto_switch = Some(proxy.auto_switch);
        }
    }

    let current_slots: HashSet<u32> = current.accounts.iter().map(|a| a.slot_id).collect();
    for incoming_account in &incoming.accounts {
        if !current_slots.contains(&incoming_account.slot_id) {
            patch.skipped_slots.push(incoming_account.slot_id);
            continue;
        }
        let Some(current_account) = current
            .accounts
            .iter()
            .find(|a| a.slot_id == incoming_account.slot_id)
        else {
            continue;
        };
        let mut account = AccountPatch {
            slot_id: incoming_account.slot_id,
            ..Default::default()
        };
        if incoming_account.name.is_some() && current_account.name != incoming_account.name {
            account.name.clone_from(&incoming_account.name);
        }
        if incoming_account.color.is_some() && current_account.color != incoming_account.color {
            account.color.clone_from(&incoming_account.color);
        }
        if incoming_account.theme.is_some() && current_account.theme != incoming_account.theme {
            account.theme.clone_from(&incoming_account.theme);
        }
        if incoming_account.muted.is_some() && current_account.muted != incoming_account.muted {
            account.muted = incoming_account.muted;
        }
        if incoming_account.sound.is_some() && current_account.sound != incoming_account.sound {
            account.sound.clone_from(&incoming_account.sound);
        }
        if !account.is_empty() {
            patch.accounts.push(account);
        }
    }

    patch
}

/// Compute a field-level diff from `current` to `incoming`, aligned by account
/// slot id. Built from the same [`Patch`] as the host's Apply, so the preview
/// always matches what is actually changed. Omitted (None) fields are not listed
/// and left unchanged; unknown slots are reported as skipped.
#[must_use]
pub fn diff(current: &SettingsSnapshot, incoming: &SettingsSnapshot) -> Vec<Change> {
    let patch = plan_patch(current, incoming);
    let mut changes = Vec::new();

    if let Some(theme) = &patch.theme {
        changes.push(Change {
            field: "theme".to_string(),
            from: display_theme(current.theme.as_deref()),
            to: display_theme(Some(theme.as_str())),
        });
    }
    if let Some(scale) = patch.ui_scale {
        changes.push(Change {
            field: "interface scale".to_string(),
            from: display_scale(current.ui_scale),
            to: display_scale(Some(scale)),
        });
    }
    if let Some(auto_switch) = patch.proxy_auto_switch {
        changes.push(Change {
            field: "proxy auto-switch".to_string(),
            from: display_bool(current.proxy.as_ref().map(|p| p.auto_switch)),
            to: display_bool(Some(auto_switch)),
        });
    }

    for account in &patch.accounts {
        if let Some(current_account) = current
            .accounts
            .iter()
            .find(|a| a.slot_id == account.slot_id)
        {
            push_account_fields(&mut changes, current_account, account);
        }
    }

    for slot in &patch.skipped_slots {
        changes.push(Change {
            field: format!("account {slot} (skipped)"),
            from: "no such account on this install".to_string(),
            to: "not applied".to_string(),
        });
    }

    changes
}

fn push_account_fields(changes: &mut Vec<Change>, current: &AccountLook, patch: &AccountPatch) {
    let slot = patch.slot_id;
    if let Some(name) = &patch.name {
        changes.push(Change {
            field: format!("account {slot} name"),
            from: display_opt(current.name.as_deref()),
            to: display_opt(Some(name.as_str())),
        });
    }
    if let Some(color) = &patch.color {
        changes.push(Change {
            field: format!("account {slot} color"),
            from: display_opt(current.color.as_deref()),
            to: display_opt(Some(color.as_str())),
        });
    }
    if let Some(theme) = &patch.theme {
        changes.push(Change {
            field: format!("account {slot} theme"),
            from: display_opt(current.theme.as_deref()),
            to: display_opt(Some(theme.as_str())),
        });
    }
    if let Some(muted) = patch.muted {
        changes.push(Change {
            field: format!("account {slot} mute"),
            from: display_opt_bool(current.muted),
            to: display_opt_bool(Some(muted)),
        });
    }
    if let Some(sound) = &patch.sound {
        changes.push(Change {
            field: format!("account {slot} sound"),
            from: display_opt(current.sound.as_deref()),
            to: display_opt(Some(sound.as_str())),
        });
    }
}

fn display_theme(theme: Option<&str>) -> String {
    theme
        .map(str::to_string)
        .unwrap_or_else(|| "(default)".to_string())
}

fn display_scale(scale: Option<u32>) -> String {
    scale
        .map(|s| format!("{s}%"))
        .unwrap_or_else(|| "(default)".to_string())
}

fn display_bool(b: Option<bool>) -> String {
    match b {
        Some(true) => "on".to_string(),
        Some(false) => "off".to_string(),
        None => "(default)".to_string(),
    }
}

fn display_opt(value: Option<&str>) -> String {
    value
        .map(str::to_string)
        .unwrap_or_else(|| "(not set)".to_string())
}

fn display_opt_bool(value: Option<bool>) -> String {
    match value {
        Some(true) => "on".to_string(),
        Some(false) => "off".to_string(),
        None => "(not set)".to_string(),
    }
}

// --------------------------------------------------------------- validation

fn classify_json_error(err: &serde_json::Error) -> ImportError {
    let message = err.to_string();
    if message.starts_with("unknown field") {
        ImportError::UnknownField(extract_unknown_field(&message))
    } else {
        ImportError::InvalidJson
    }
}

fn extract_unknown_field(message: &str) -> String {
    // serde produces `unknown field `NAME`, expected one of ...`.
    message
        .split('`')
        .nth(1)
        .map(str::to_string)
        .unwrap_or_default()
}

fn validate_snapshot(snapshot: &SettingsSnapshot, theme_ids: &[&str]) -> Result<(), ImportError> {
    if snapshot.version != SNAPSHOT_VERSION {
        return Err(ImportError::Version(snapshot.version));
    }
    if let Some(theme) = &snapshot.theme
        && !theme_ids.contains(&theme.as_str())
    {
        return Err(ImportError::Theme(theme.clone()));
    }
    if let Some(scale) = snapshot.ui_scale
        && !(SCALE_MIN..=SCALE_MAX).contains(&scale)
    {
        return Err(ImportError::Scale(scale));
    }
    if snapshot.accounts.len() > MAX_ACCOUNT_SLOTS {
        return Err(ImportError::TooManyAccounts(snapshot.accounts.len() as u32));
    }

    let mut seen = HashSet::new();
    for account in &snapshot.accounts {
        if !seen.insert(account.slot_id) {
            return Err(ImportError::DuplicateSlot(account.slot_id));
        }
        if let Some(name) = &account.name {
            if name.chars().count() > MAX_NAME_CHARS {
                return Err(ImportError::NameTooLong(account.slot_id));
            }
            if name.chars().any(|c| c.is_control()) {
                return Err(ImportError::NameControl(account.slot_id));
            }
        }
        if let Some(color) = &account.color
            && !is_valid_color(color)
        {
            return Err(ImportError::Color(account.slot_id, color.clone()));
        }
        if let Some(theme) = &account.theme
            && !theme_ids.contains(&theme.as_str())
        {
            return Err(ImportError::AccountTheme(account.slot_id, theme.clone()));
        }
        if let Some(sound) = &account.sound
            && !VALID_SOUNDS.contains(&sound.as_str())
        {
            return Err(ImportError::Sound(sound.clone()));
        }
    }
    Ok(())
}

/// Validate a `#RRGGBB` color string.
fn is_valid_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.len() == 7 && value.starts_with('#') && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

/// Clip a value echoed in an error message to 40 characters, so raw input is
/// never dumped into the UI.
fn clip(value: &str) -> String {
    let mut chars = value.chars();
    let head: String = chars.by_ref().take(40).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

// ------------------------------------------------------------- egui presets

/// Host-owned ephemeral state for the presets/import/export UI.
#[derive(Debug, Default)]
pub struct PresetsUi {
    /// The pending import JSON paste box.
    pub import_text: String,
    /// A parsed preset/import awaiting an explicit Apply/Cancel.
    pub staged: Option<SettingsSnapshot>,
    /// The last user-visible import error, if any.
    pub error: Option<String>,
}

impl PresetsUi {
    /// Build an empty presets-UI state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// The output of the presets UI: an action the host must perform.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetsAction {
    /// The user confirmed a snapshot; the host should apply it and persist.
    ApplyConfirmed(SettingsSnapshot),
    /// The user asked to export; the host copies/offers the JSON.
    Export(String),
}

/// Render the presets UI.
///
/// * `ui`       — the panel to render into.
/// * `state`    — host-owned ephemeral state.
/// * `current`  — the live snapshot, used for the diff preview and export.
/// * `theme_ids`— the allowed theme id slugs (used for import validation).
///
/// Nothing applies without an explicit Apply click on the preview. Returns
/// `Some(PresetsAction::Export(...))` when the user clicks Export,
/// `Some(PresetsAction::ApplyConfirmed(...))` when the user confirms a previewed
/// preset/import, and `None` otherwise (including Cancel).
#[cfg(test)]
pub fn show(
    ui: &mut egui::Ui,
    state: &mut PresetsUi,
    current: &SettingsSnapshot,
    theme_ids: &[&str],
) -> Option<PresetsAction> {
    let mut action: Option<PresetsAction> = None;

    ui.label(egui::RichText::new("Presets").strong());
    for preset in builtin_presets() {
        if ui.button(preset.name).clicked() {
            state.staged = Some(preset.snapshot.clone());
            state.error = None;
        }
    }

    ui.separator();

    if ui.button("Export settings").clicked() {
        action = Some(PresetsAction::Export(export_json(current)));
    }

    ui.label("Import from JSON:");
    ui.add(
        egui::TextEdit::multiline(&mut state.import_text)
            .desired_width(ui.available_width())
            .desired_rows(4)
            .hint_text("Paste exported settings JSON…"),
    );
    if ui.button("Preview import").clicked() {
        match parse_import(state.import_text.trim(), theme_ids) {
            Ok(snapshot) => {
                state.staged = Some(snapshot);
                state.error = None;
            }
            Err(err) => {
                state.staged = None;
                state.error = Some(err.to_string());
            }
        }
    }
    if let Some(error) = &state.error {
        ui.colored_label(egui::Color32::from_rgb(220, 90, 90), error);
    }

    if let Some(incoming) = &state.staged {
        ui.separator();
        ui.label(egui::RichText::new("Changes").strong());
        let changes = diff(current, incoming);
        if changes.is_empty() {
            ui.weak("No changes.");
        } else {
            for change in &changes {
                ui.label(format!("{}: {} → {}", change.field, change.from, change.to));
            }
        }
        // Owned clone so the apply/cancel closure can mutate `state` while still
        // carrying the incoming snapshot out of the borrow on `state.staged`.
        let snapshot_to_apply = incoming.clone();
        ui.horizontal(|ui| {
            if ui.button(egui::RichText::new("Apply").strong()).clicked() {
                action = Some(PresetsAction::ApplyConfirmed(snapshot_to_apply.clone()));
                state.staged = None;
            }
            if ui.button("Cancel").clicked() {
                state.staged = None;
            }
        });
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEME_IDS: &[&str] = &[
        "system",
        "light",
        "dark",
        "monokai",
        "tokyo-night",
        "catppuccin-latte",
        "catppuccin-mocha",
    ];

    fn populated_snapshot() -> SettingsSnapshot {
        SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: Some("dark".to_string()),
            ui_scale: Some(110),
            accounts: vec![
                AccountLook {
                    slot_id: 0,
                    name: Some("Primary".to_string()),
                    color: Some("#AABBCC".to_string()),
                    theme: Some("monokai".to_string()),
                    muted: Some(true),
                    sound: Some("bell".to_string()),
                },
                AccountLook {
                    slot_id: 1,
                    name: None,
                    color: None,
                    theme: None,
                    muted: Some(false),
                    sound: Some("default".to_string()),
                },
            ],
            proxy: Some(ProxyPrefs { auto_switch: true }),
        }
    }

    #[test]
    fn export_parse_round_trips() {
        let snapshot = populated_snapshot();
        let json = export_json(&snapshot);
        let parsed = parse_import(&json, THEME_IDS).expect("valid snapshot round-trips");
        assert_eq!(parsed, snapshot);
    }

    #[test]
    fn export_never_contains_secret_field_names() {
        let json = export_json(&populated_snapshot());
        for banned in [
            "password",
            "secret",
            "phone",
            "user_id",
            "userid",
            "token",
            "api_hash",
            "api_id",
            "session_dir",
            "session_path",
            "mtproto",
            "proxy_server",
            "port",
        ] {
            assert!(
                !json.contains(banned),
                "export leaked sensitive field `{banned}`: {json}"
            );
        }
    }

    #[test]
    fn import_rejects_invalid_json() {
        let err = parse_import("not json", THEME_IDS).unwrap_err();
        assert!(matches!(err, ImportError::InvalidJson));
    }

    #[test]
    fn import_rejects_unknown_field() {
        let json = r#"{"version":1,"foo":true}"#;
        let err = parse_import(json, THEME_IDS).unwrap_err();
        match err {
            ImportError::UnknownField(_) => {}
            other => panic!("expected UnknownField, got {other:?}"),
        }
    }

    #[test]
    fn import_rejects_unknown_secret_field() {
        // A leaked secret field must be rejected, not silently dropped.
        let json = r#"{"version":1,"password":"hunter2"}"#;
        assert!(matches!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::UnknownField(_)
        ));
    }

    #[test]
    fn import_rejects_wrong_version() {
        let json = r#"{"version":2}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::Version(2)
        );
    }

    #[test]
    fn import_rejects_unknown_theme() {
        let json = r#"{"version":1,"theme":"solarized"}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::Theme("solarized".to_string())
        );
    }

    #[test]
    fn import_accepts_known_theme() {
        for theme in ["system", "dark", "catppuccin-mocha"] {
            let json = format!(r#"{{"version":1,"theme":"{theme}"}}"#);
            let snapshot = parse_import(&json, THEME_IDS).expect("known theme accepted");
            assert_eq!(snapshot.theme.as_deref(), Some(theme));
        }
    }

    #[test]
    fn import_enforces_scale_range() {
        for bad in [50u32, 74, 201, 300] {
            let json = format!(r#"{{"version":1,"ui_scale":{bad}}}"#);
            assert_eq!(
                parse_import(&json, THEME_IDS).unwrap_err(),
                ImportError::Scale(bad)
            );
        }
        for good in [75u32, 90, 100, 125, 200] {
            let json = format!(r#"{{"version":1,"ui_scale":{good}}}"#);
            assert_eq!(parse_import(&json, THEME_IDS).unwrap().ui_scale, Some(good));
        }
    }

    #[test]
    fn import_rejects_bad_color() {
        let json = r##"{"version":1,"accounts":[{"slot_id":0,"color":"#GGHHZZ"}]}"##;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::Color(0, "#GGHHZZ".to_string())
        );
    }

    #[test]
    fn import_accepts_valid_color() {
        let json = r##"{"version":1,"accounts":[{"slot_id":0,"color":"#AABBCC"}]}"##;
        let snapshot = parse_import(json, THEME_IDS).expect("valid color accepted");
        assert_eq!(snapshot.accounts[0].color.as_deref(), Some("#AABBCC"));
    }

    #[test]
    fn import_rejects_name_too_long() {
        let long = "x".repeat(65);
        let json = format!(r#"{{"version":1,"accounts":[{{"slot_id":0,"name":"{long}"}}]}}"#);
        assert_eq!(
            parse_import(&json, THEME_IDS).unwrap_err(),
            ImportError::NameTooLong(0)
        );
    }

    #[test]
    fn import_rejects_name_control_character() {
        let json = r#"{"version":1,"accounts":[{"slot_id":0,"name":"line\nbreak"}]}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::NameControl(0)
        );
    }

    #[test]
    fn import_rejects_too_many_accounts() {
        let json = r#"{"version":1,"accounts":[
            {"slot_id":0},{"slot_id":1},{"slot_id":2},{"slot_id":3}
        ]}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::TooManyAccounts(4)
        );
    }

    #[test]
    fn import_rejects_duplicate_slots() {
        let json = r#"{"version":1,"accounts":[{"slot_id":1},{"slot_id":1}]}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::DuplicateSlot(1)
        );
    }

    #[test]
    fn import_rejects_unknown_sound() {
        let json = r#"{"version":1,"accounts":[{"slot_id":0,"sound":"cowbell"}]}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::Sound("cowbell".to_string())
        );
    }

    #[test]
    fn import_rejects_account_theme() {
        let json = r#"{"version":1,"accounts":[{"slot_id":0,"theme":"solarized"}]}"#;
        assert_eq!(
            parse_import(json, THEME_IDS).unwrap_err(),
            ImportError::AccountTheme(0, "solarized".to_string())
        );
    }

    #[test]
    fn import_rejects_payload_over_size_cap() {
        let mut json = String::from(r#"{"version":1}"#);
        // Pad well past 64 KiB.
        let padding = " ".repeat(MAX_IMPORT_BYTES + 16);
        json.push_str(&padding);
        assert_eq!(
            parse_import(&json, THEME_IDS).unwrap_err(),
            ImportError::TooLarge
        );
    }

    #[test]
    fn import_errors_never_echo_raw_input_beyond_40_chars() {
        let long = "x".repeat(100);
        let json = format!(r#"{{"version":1,"theme":"{long}"}}"#);
        let err = parse_import(&json, THEME_IDS).unwrap_err().to_string();
        assert!(!err.contains(&long), "full raw value leaked: {err}");
        // The clipped value ends with an ellipsis and stays well under the cap.
        assert!(err.contains('…'));
        assert!(err.len() < 100, "message too long: {err}");
    }

    #[test]
    fn diff_reports_field_changes() {
        let current = populated_snapshot();
        let mut incoming = populated_snapshot();
        incoming.theme = Some("light".to_string());
        incoming.ui_scale = Some(90);
        incoming.proxy = Some(ProxyPrefs { auto_switch: false });
        incoming.accounts[0].color = Some("#112233".to_string());
        incoming.accounts[0].sound = Some("chime".to_string());

        let changes = diff(&current, &incoming);
        let fields: Vec<&str> = changes.iter().map(|c| c.field.as_str()).collect();
        assert!(fields.contains(&"theme"));
        assert!(fields.contains(&"interface scale"));
        assert!(fields.contains(&"proxy auto-switch"));
        assert!(fields.contains(&"account 0 color"));
        assert!(fields.contains(&"account 0 sound"));
        assert_eq!(
            changes.iter().find(|c| c.field == "theme").unwrap().from,
            "dark"
        );
        assert_eq!(
            changes.iter().find(|c| c.field == "theme").unwrap().to,
            "light"
        );
    }

    #[test]
    fn diff_is_empty_for_identical_snapshots() {
        let current = populated_snapshot();
        assert!(diff(&current, &populated_snapshot()).is_empty());
    }

    #[test]
    fn diff_does_not_list_omitted_accounts_and_flags_unknown_slots_as_skipped() {
        // A partial import that only touches slot 2 must not report slot 1 (which
        // stays on this install) as removed, and the unknown slot 2 is shown as
        // skipped rather than silently applied.
        let current = SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: vec![AccountLook {
                slot_id: 1,
                name: Some("B".to_string()),
                color: None,
                theme: None,
                muted: None,
                sound: None,
            }],
            proxy: None,
        };
        let incoming = SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: vec![AccountLook {
                slot_id: 2,
                name: Some("C".to_string()),
                color: None,
                theme: None,
                muted: None,
                sound: None,
            }],
            proxy: None,
        };
        let changes = diff(&current, &incoming);
        let fields: Vec<&str> = changes.iter().map(|c| c.field.as_str()).collect();
        assert!(
            !fields.iter().any(|f| f.contains("(removed)")),
            "an account absent from the import must be left unchanged, not removed"
        );
        assert!(
            fields.iter().any(|f| f.contains("account 2 (skipped)")),
            "an unknown slot must be shown as skipped: {fields:?}"
        );
    }

    #[test]
    fn plan_patch_keeps_omitted_global_values_unchanged() {
        // A partial import that omits theme/scale/proxy must not reset any of them.
        let current = populated_snapshot(); // theme dark, scale 110, proxy on
        let incoming = SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: Vec::new(),
            proxy: None,
        };
        let patch = plan_patch(&current, &incoming);
        assert_eq!(patch.theme, None, "omitted theme must not reset");
        assert_eq!(patch.ui_scale, None, "omitted scale must not reset");
        assert_eq!(
            patch.proxy_auto_switch, None,
            "omitted proxy must not reset"
        );
        assert!(diff(&current, &incoming).is_empty());
    }

    #[test]
    fn plan_patch_flags_unknown_slot_and_keeps_omitted_account_fields() {
        let current = SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: Some("dark".to_string()),
            ui_scale: Some(110),
            accounts: vec![AccountLook {
                slot_id: 0,
                name: Some("A".to_string()),
                color: Some("#112233".to_string()),
                theme: None,
                muted: Some(false),
                sound: Some("default".to_string()),
            }],
            proxy: Some(ProxyPrefs { auto_switch: true }),
        };
        // Only slot 0's name changes; every other field (and global) is omitted,
        // and slot 9 does not exist on this install.
        let incoming = SettingsSnapshot {
            version: SNAPSHOT_VERSION,
            theme: None,
            ui_scale: None,
            accounts: vec![
                AccountLook {
                    slot_id: 0,
                    name: Some("B".to_string()),
                    color: None,
                    theme: None,
                    muted: None,
                    sound: None,
                },
                AccountLook {
                    slot_id: 9,
                    name: Some("Z".to_string()),
                    color: None,
                    theme: None,
                    muted: None,
                    sound: None,
                },
            ],
            proxy: None,
        };
        let patch = plan_patch(&current, &incoming);
        assert_eq!(
            patch.accounts.len(),
            1,
            "only the changed account is a patch"
        );
        let acc = &patch.accounts[0];
        assert_eq!(acc.slot_id, 0);
        assert_eq!(acc.name.as_deref(), Some("B"));
        assert_eq!(acc.color, None, "omitted color must stay untouched");
        assert_eq!(acc.muted, None, "omitted mute must stay untouched");
        assert_eq!(acc.sound, None, "omitted sound must stay untouched");
        assert_eq!(patch.skipped_slots, vec![9], "unknown slot is skipped");
    }

    #[test]
    fn every_builtin_preset_validates_and_round_trips() {
        for preset in builtin_presets() {
            let json = export_json(&preset.snapshot);
            let parsed = parse_import(&json, THEME_IDS)
                .unwrap_or_else(|e| panic!("preset {} failed to re-import: {e}", preset.id));
            assert_eq!(parsed, preset.snapshot, "preset {} changed", preset.id);
        }
    }

    #[test]
    fn buildin_presets_cover_expected_scale_themes() {
        let presets = builtin_presets();
        let by_id: std::collections::HashMap<_, _> = presets.iter().map(|p| (p.id, p)).collect();
        assert_eq!(by_id["compact"].snapshot.ui_scale, Some(90));
        assert_eq!(by_id["large-text"].snapshot.ui_scale, Some(125));
        assert_eq!(by_id["dark"].snapshot.theme.as_deref(), Some("dark"));
        assert_eq!(by_id["light"].snapshot.theme.as_deref(), Some("light"));
    }

    #[test]
    fn presets_ui_new_and_default_are_empty() {
        let state = PresetsUi::new();
        assert!(state.import_text.is_empty());
        assert!(state.staged.is_none());
        assert!(state.error.is_none());
        assert_eq!(PresetsUi::default().import_text, "");
    }

    #[test]
    fn show_smoke_runs_without_panicking() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut state = PresetsUi::new();
                let current = populated_snapshot();
                let action = show(ui, &mut state, &current, THEME_IDS);
                assert!(action.is_none(), "no clicks -> no action");
            });
        });
    }
}
