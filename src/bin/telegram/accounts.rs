//! Multi-account registry: up to three connected TDLib accounts per process.
//!
//! The registry is a small JSON file at `<root>/accounts.json` (mode 0600) under a
//! private root directory (mode 0700). It stores no secrets — only a stable slot
//! id, a root-relative directory, the optional Telegram identity (`user_id`), an
//! optional display label, and which slot is active. Slot 0's directory is the root
//! itself, so an existing single-session install that never had a registry file is
//! treated as exactly one slot 0.
//!
//! The owning lane is responsible for calling [`AccountRegistry::save`] after a
//! mutation; the mutating methods ([`add_slot`](AccountRegistry::add_slot),
//! [`remove_slot`](AccountRegistry::remove_slot), [`set_active`],
//! [`record_identity`]) update in-memory state only.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::telegram::client::TdConfig;
use crate::telegram::notifications::SOUND_IDS;

/// Hard cap on simultaneously connected accounts.
pub const MAX_ACCOUNTS: u32 = 3;

/// Maximum length (in characters) of a custom display name.
pub const MAX_DISPLAY_NAME_CHARS: usize = 64;

const REGISTRY_FILE: &str = "accounts.json";
const ACCOUNTS_DIR: &str = "accounts";
// The permission bits are only meaningful on Unix, where `DirBuilder::mode` /
// `OpenOptions::mode` are exposed; on other targets the constants are never used so
// they are intentionally compiled out (no behavioural change on Linux).
#[cfg(unix)]
const ROOT_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const REGISTRY_MODE: u32 = 0o600;

/// One registered account slot. `dir` is root-relative and empty for slot 0.
///
/// All of the customization fields are optional and omitted from the persisted
/// file when unset, so a legacy registry written before they existed loads
/// unchanged. This struct holds no secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSlot {
    pub id: u32,
    pub dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// A user-chosen display name (overrides [`AccountSlot::label`] and the
    /// "Account N" fallback). Stored trimmed; empty is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// An accent color as `#RRGGBB`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// A theme id (validated by the caller against its allowlist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Whether this account's notifications are muted (badge still increments,
    /// but no sound is played). Not read by this module (the host consumes it);
    /// allowed to be dead until integrated.
    #[serde(default, skip_serializing_if = "is_false")]
    pub notify_muted: bool,
    /// A sound id from [`crate::telegram::notifications::SOUND_IDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
}

/// Serde helper for `#[serde(skip_serializing_if)]` on bool fields.
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize)]
struct RegistryFile {
    active: u32,
    slots: Vec<AccountSlot>,
}

/// The persisted multi-account registry. Holds no secrets.
#[derive(Debug)]
pub struct AccountRegistry {
    root: PathBuf,
    active: u32,
    slots: Vec<AccountSlot>,
    /// When true the registry is a startup fallback (no `accounts.json` could be
    /// loaded, or TDLib failed to start), so [`AccountRegistry::save`] refuses to
    /// write: the on-disk registry is preserved verbatim rather than being
    /// overwritten by a slot-0-only fallback and dropping the other accounts.
    read_only: bool,
}

impl AccountRegistry {
    /// Load the registry from `<root>/accounts.json`. A missing file (a legacy
    /// single-session install) yields exactly one slot 0 rooted at `root`. Corrupt,
    /// duplicate, or path-invalid entries are rejected.
    pub fn load(root: &Path) -> Result<Self, String> {
        let root = root.to_path_buf();
        ensure_private_dir(&root)?;
        let path = root.join(REGISTRY_FILE);
        if !path.exists() {
            return Ok(Self {
                root,
                active: 0,
                slots: vec![AccountSlot {
                    id: 0,
                    dir: String::new(),
                    user_id: None,
                    label: None,
                    display_name: None,
                    color: None,
                    theme: None,
                    notify_muted: false,
                    sound: None,
                }],
                read_only: false,
            });
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        let file: RegistryFile = serde_json::from_str(&text)
            .map_err(|e| format!("Corrupt account registry {}: {e}", path.display()))?;
        Self::from_file(root, file)
    }

    /// Build a registry holding exactly the legacy slot 0 rooted at `root`,
    /// without reading any registry file. Used as a safe fallback when no registry
    /// can be loaded (e.g. the fatal hub-start error path), so account management
    /// still has a valid slot 0 to operate on. The fallback is read-only so it can
    /// never overwrite (and thereby truncate) the real `accounts.json`.
    pub fn anchored(root: &Path) -> Self {
        let root = root.to_path_buf();
        let _ = ensure_private_dir(&root);
        Self {
            root,
            active: 0,
            slots: vec![AccountSlot {
                id: 0,
                dir: String::new(),
                user_id: None,
                label: None,
                display_name: None,
                color: None,
                theme: None,
                notify_muted: false,
                sound: None,
            }],
            read_only: true,
        }
    }

    fn from_file(root: PathBuf, file: RegistryFile) -> Result<Self, String> {
        if file.slots.is_empty() {
            return Err("The account registry has no slots.".into());
        }
        if file.slots.len() as u32 > MAX_ACCOUNTS {
            return Err(format!(
                "At most {MAX_ACCOUNTS} accounts are supported; found {}.",
                file.slots.len()
            ));
        }
        let mut seen = HashSet::new();
        let mut slots = Vec::with_capacity(file.slots.len());
        for slot in file.slots {
            // Duplicate ids are the more fundamental problem and must be reported
            // even when the second occurrence would also fail directory validation
            // (e.g. a slot 0 duplicate whose directory is not a root alias).
            if !seen.insert(slot.id) {
                return Err(format!("Duplicate account slot id {}.", slot.id));
            }
            validate_slot_dir(&slot)?;
            validate_slot_customization(&slot)?;
            slots.push(slot);
        }
        if !seen.contains(&file.active) {
            return Err(format!(
                "The active slot {} is not a registered slot.",
                file.active
            ));
        }
        Ok(Self {
            root,
            active: file.active,
            slots,
            read_only: false,
        })
    }

    /// The registered slots, in registry order. Slot 0 is always present.
    pub fn slots(&self) -> &[AccountSlot] {
        &self.slots
    }

    /// The currently active slot id.
    pub fn active(&self) -> u32 {
        self.active
    }

    /// The root directory the registry lives under (slot 0's own directory).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Build a [`TdConfig`] for `id` from `base`, pointing `session_dir` at the
    /// slot's directory. All other fields (keys, library path, api credentials)
    /// are copied unchanged, as they are shared across accounts. Refuses to use a
    /// slot whose directory lies behind a symlink under the root (a symlinked
    /// ancestor could redirect the account's database elsewhere).
    pub fn config_for(&self, id: u32, base: &TdConfig) -> Result<TdConfig, String> {
        let slot = self.slot(id)?;
        ensure_under_root_not_symlink(&self.root, &slot.dir)?;
        let mut config = base.clone();
        config.session_dir = self.root.join(&slot.dir);
        Ok(config)
    }

    /// Register a new slot. Fails at [`MAX_ACCOUNTS`] and creates the backing
    /// directory `<root>/accounts/<n>` (mode 0700) even if the caller never saves.
    pub fn add_slot(&mut self) -> Result<AccountSlot, String> {
        if self.slots.len() as u32 >= MAX_ACCOUNTS {
            return Err(format!("At most {MAX_ACCOUNTS} accounts are supported."));
        }
        let id = self.slots.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let dir = format!("{ACCOUNTS_DIR}/{id}");
        let slot_dir = self.root.join(&dir);
        ensure_private_dir(&self.root.join(ACCOUNTS_DIR))?;
        ensure_private_dir(&slot_dir)?;
        let slot = AccountSlot {
            id,
            dir,
            user_id: None,
            label: None,
            display_name: None,
            color: None,
            theme: None,
            notify_muted: false,
            sound: None,
        };
        self.slots.push(slot.clone());
        Ok(slot)
    }

    /// Remove a slot's registry entry (not its directory). Slot 0 cannot be
    /// removed; if the active slot is removed, slot 0 becomes active.
    pub fn remove_slot(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("Slot 0 is the root account and cannot be removed.".into());
        }
        let index = self
            .slots
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))?;
        self.slots.remove(index);
        if self.active == id {
            self.active = 0;
        }
        Ok(())
    }

    /// Mark `id` as the active slot.
    pub fn set_active(&mut self, id: u32) -> Result<(), String> {
        self.slot(id)?;
        self.active = id;
        Ok(())
    }

    /// Record the Telegram identity (the discovered `user_id`) and an optional
    /// display label for `id`. The label is only replaced when `Some`.
    pub fn record_identity(
        &mut self,
        id: u32,
        user_id: i64,
        label: Option<String>,
    ) -> Result<(), String> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))?;
        slot.user_id = Some(user_id);
        if let Some(label) = label {
            slot.label = Some(label);
        }
        Ok(())
    }

    /// Clear a slot's recorded identity (`user_id` and `label`) after a server-side
    /// log-out, so the slot no longer claims a known account until the next sign-in.
    pub fn clear_identity(&mut self, id: u32) -> Result<(), String> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))?;
        slot.user_id = None;
        slot.label = None;
        Ok(())
    }

    /// Set (or, with `None`, clear) a slot's custom display name. The name is
    /// trimmed and must be at most [`MAX_DISPLAY_NAME_CHARS`] characters with no
    /// control characters; an empty name clears the field (`None`).
    pub fn set_display_name(&mut self, id: u32, name: Option<&str>) -> Result<(), String> {
        let slot = self.slot_mut(id)?;
        let name = match name {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    validate_display_name(trimmed)?;
                    Some(trimmed.to_string())
                }
            }
            None => None,
        };
        slot.display_name = name;
        Ok(())
    }

    /// Set (or, with `None`, clear) a slot's accent color. The value must be
    /// `#RRGGBB` (case-insensitive hex digits).
    pub fn set_color(&mut self, id: u32, color: Option<&str>) -> Result<(), String> {
        let slot = self.slot_mut(id)?;
        let color = match color {
            Some(raw) => {
                let trimmed = raw.trim();
                validate_color(trimmed)?;
                Some(trimmed.to_string())
            }
            None => None,
        };
        slot.color = color;
        Ok(())
    }

    /// Set (or, with `None`, clear) a slot's theme id. The id must appear in
    /// `allowed` (the caller's theme allowlist, e.g. the ids in `Theme::ALL`).
    pub fn set_theme(
        &mut self,
        id: u32,
        theme: Option<&str>,
        allowed: &[&str],
    ) -> Result<(), String> {
        let slot = self.slot_mut(id)?;
        let theme = match theme {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("The theme id cannot be empty.".into());
                }
                if !allowed.contains(&trimmed) {
                    return Err(format!("Unknown theme id '{trimmed}'."));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        slot.theme = theme;
        Ok(())
    }

    /// Mute (or unmute) a slot's notifications. Muting only suppresses the sound;
    /// the notification badge still increments.
    pub fn set_notify_muted(&mut self, id: u32, muted: bool) -> Result<(), String> {
        self.slot_mut(id)?.notify_muted = muted;
        Ok(())
    }

    /// Set (or, with `None`, clear) a slot's notification sound id, which must be a
    /// member of [`crate::telegram::notifications::SOUND_IDS`].
    pub fn set_sound(&mut self, id: u32, sound: Option<&str>) -> Result<(), String> {
        let slot = self.slot_mut(id)?;
        let sound = match sound {
            Some(raw) => {
                let trimmed = raw.trim();
                validate_sound(trimmed)?;
                Some(trimmed.to_string())
            }
            None => None,
        };
        slot.sound = sound;
        Ok(())
    }

    /// Reorder the registered slots so that `id` moves to `new_index`. Only the
    /// display order of `slots` changes; ids, directories and identities are
    /// untouched. Slot 0 may move as well (the order is purely presentational).
    /// `new_index` is clamped to the valid range. The new order is persisted by
    /// [`AccountRegistry::save`].
    pub fn move_slot(&mut self, id: u32, new_index: usize) -> Result<(), String> {
        let len = self.slots.len();
        let from = self
            .slots
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))?;
        let to = new_index.min(len.saturating_sub(1));
        if from == to {
            return Ok(());
        }
        let slot = self.slots.remove(from);
        self.slots.insert(to, slot);
        Ok(())
    }

    /// The slot at 0-based `position` in the display order. This maps directly to
    /// the `Ctrl+1..=3` account-switching shortcuts (position 0 is `Ctrl+1`).
    pub fn slot_at_position(&self, position: usize) -> Option<&AccountSlot> {
        self.slots.get(position)
    }

    /// The display name for a slot: its custom display name, else its recorded
    /// identity label, else a fallback of "Account N".
    pub fn display_label(&self, id: u32) -> String {
        self.slots
            .iter()
            .find(|s| s.id == id)
            .map(slot_display_label)
            .unwrap_or_else(|| format!("Account {id}"))
    }

    /// The slot's accent color as `[r, g, b]` bytes, if it is set and valid.
    pub fn color_rgb(&self, id: u32) -> Option<[u8; 3]> {
        self.slots
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.color.as_deref())
            .and_then(parse_rgb)
    }

    fn slot_mut(&mut self, id: u32) -> Result<&mut AccountSlot, String> {
        self.slots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))
    }

    /// Delete a slot's backing directory. Refuses slot 0 (whose directory is the
    /// root itself) and any path that would escape the root, or that lies behind a
    /// symlink under the root (so a symlinked ancestor is never deleted through).
    pub fn delete_slot_dir(&self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("Slot 0's directory is the root and cannot be deleted.".into());
        }
        let slot = self.slot(id)?;
        let dir = self.root.join(&slot.dir);
        if !dir.starts_with(&self.root) {
            return Err(format!(
                "Slot directory {} is outside the root.",
                dir.display()
            ));
        }
        ensure_under_root_not_symlink(&self.root, &slot.dir)?;
        fs::remove_dir_all(&dir).map_err(|e| format!("Cannot delete {}: {e}", dir.display()))
    }

    /// Persist the registry atomically (temp file + rename, mode 0600) at
    /// `<root>/accounts.json`.
    ///
    /// A read-only (startup-fallback) registry refuses to write, so the on-disk
    /// `accounts.json` is preserved verbatim instead of being replaced by the
    /// slot-0-only fallback.
    pub fn save(&self) -> Result<(), String> {
        if self.read_only {
            return Err(
                "Account settings are read-only because the connection is unavailable; \
                 your changes are kept for this session but not saved."
                    .to_string(),
            );
        }
        let file = RegistryFile {
            active: self.active,
            slots: self.slots.clone(),
        };
        let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        write_atomic(&self.root.join(REGISTRY_FILE), json.as_bytes())
    }

    fn slot(&self, id: u32) -> Result<&AccountSlot, String> {
        self.slots
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Unknown account slot {id}."))
    }
}

/// Validate a stored slot directory: it must be root-relative and must not climb
/// out of the root via `..`.
fn validate_dir(dir: &str) -> Result<(), String> {
    // Reject any directory that is not a purely root-relative chain of normal
    // components: it must not carry a root, a drive prefix, or a `..` climb.
    // This is a lexical check over the components, not `Path::is_absolute`,
    // which is platform-dependent (on Windows a path like "/abs/path" has a
    // root component but is not "absolute"). Checking the components directly
    // rejects "/abs/path" and "C:\\x" on every platform, so the registry stays
    // portable.
    for component in Path::new(dir).components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "Account slot directory '{dir}' must not contain '..'."
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Account slot directory '{dir}' must be root-relative."
                ));
            }
        }
    }
    Ok(())
}

/// The canonical root-relative directory for a non-zero slot: `accounts/<id>`.
fn expected_dir(id: u32) -> String {
    format!("{ACCOUNTS_DIR}/{id}")
}

/// Whether `dir` is a benign alias for the root itself ("", ".", "./").
fn is_root_alias(dir: &str) -> bool {
    dir.is_empty()
        || Path::new(dir)
            .components()
            .all(|c| matches!(c, Component::CurDir))
}

/// Validate a single slot entry against the registry's strict layout:
/// slot 0 must alias the root, every other slot must be exactly `accounts/<id>`.
fn validate_slot_dir(slot: &AccountSlot) -> Result<(), String> {
    validate_dir(&slot.dir)?;
    if slot.id == 0 {
        if !is_root_alias(&slot.dir) {
            return Err(format!(
                "Slot 0's directory must be the root (empty or '.'); got '{}'.",
                slot.dir
            ));
        }
    } else {
        let expected = expected_dir(slot.id);
        if slot.dir != expected {
            return Err(format!(
                "Account slot {}'s directory must be '{expected}'; got '{}'.",
                slot.id, slot.dir
            ));
        }
    }
    Ok(())
}

/// Validate the per-account customization fields on a strict load: an invalid
/// display name, color or sound id is rejected (fail closed) rather than silently
/// accepting a malformed registry. `theme` is only checked for being non-empty
/// here; membership in a caller allowlist is enforced by
/// [`AccountRegistry::set_theme`].
fn validate_slot_customization(slot: &AccountSlot) -> Result<(), String> {
    if let Some(name) = &slot.display_name {
        validate_display_name(name)?;
    }
    if let Some(color) = &slot.color {
        validate_color(color)?;
    }
    if let Some(theme) = &slot.theme {
        validate_theme(theme)?;
    }
    if let Some(sound) = &slot.sound {
        validate_sound(sound)?;
    }
    Ok(())
}

/// Validate a display name: non-empty, at most [`MAX_DISPLAY_NAME_CHARS`]
/// characters, and no control characters.
fn validate_display_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("The display name cannot be empty.".into());
    }
    if name.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(format!(
            "The display name must be at most {MAX_DISPLAY_NAME_CHARS} characters."
        ));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("The display name cannot contain control characters.".into());
    }
    Ok(())
}

/// Parse a `#RRGGBB` string (case-insensitive) into RGB bytes.
fn parse_rgb(color: &str) -> Option<[u8; 3]> {
    let hex = color.strip_prefix('#')?;
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Validate a `#RRGGBB` color string.
fn validate_color(color: &str) -> Result<(), String> {
    if parse_rgb(color).is_none() {
        return Err(format!("Color '{color}' must be #RRGGBB."));
    }
    Ok(())
}

/// Validate a stored theme id is present (non-empty). Membership in a caller
/// allowlist is enforced separately by [`AccountRegistry::set_theme`].
fn validate_theme(theme: &str) -> Result<(), String> {
    if theme.trim().is_empty() {
        return Err("The theme id cannot be empty.".into());
    }
    Ok(())
}

/// Validate a sound id is a member of [`crate::telegram::notifications::SOUND_IDS`].
fn validate_sound(sound: &str) -> Result<(), String> {
    if !SOUND_IDS.contains(&sound) {
        return Err(format!("Unknown sound id '{sound}'."));
    }
    Ok(())
}

/// The presentational display label for a slot: custom display name, else the
/// recorded identity label, else "Account N".
fn slot_display_label(slot: &AccountSlot) -> String {
    if let Some(name) = &slot.display_name {
        return name.clone();
    }
    if let Some(label) = &slot.label {
        return label.clone();
    }
    format!("Account {}", slot.id)
}

/// Refuse to use a slot directory when any path component under `root` is a
/// symbolic link (a symlinked ancestor could redirect the account's database
/// elsewhere, so never delete/trust through it). Missing components are not
/// symlinks and are tolerated.
fn ensure_under_root_not_symlink(root: &Path, rel: &str) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for component in Path::new(rel).components() {
        if let Component::Normal(name) = component {
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(format!(
                        "{} is a symbolic link; resolve it before using this account.",
                        current.display()
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Cannot stat {}: {e}", current.display())),
            }
        }
    }
    Ok(())
}

/// Create `path` with mode 0700 iff it does not already exist.
fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(ROOT_DIR_MODE);
    }
    builder
        .create(path)
        .map_err(|e| format!("Cannot create {}: {e}", path.display()))
}

/// Write `bytes` to `path` atomically: write to a sibling temp file, sync, then
/// rename over the target. The temp file is created with mode 0600.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("The registry has no parent directory.")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("The registry filename is not valid Unicode.")?;
    let tmp = parent.join(format!("{file_name}.tmp"));
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(REGISTRY_MODE);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("Cannot write {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("Cannot write {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("Cannot sync {}: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("Cannot replace {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    fn base_config() -> TdConfig {
        TdConfig {
            tdlib_path: PathBuf::from("/tmp/libtdjson.so"),
            session_dir: PathBuf::from("/tmp/session"),
            api_id: 2040,
            api_hash: "0123456789abcdef0123456789abcdef".to_string(),
            db_key: "fuzzygram".to_string(),
        }
    }

    fn temp_root() -> TempDir {
        tempfile::tempdir().expect("create temp root")
    }

    /// A missing registry file is treated as exactly one slot 0 rooted at root.
    #[test]
    fn missing_file_yields_legacy_slot_zero() {
        let root = temp_root();
        let registry = AccountRegistry::load(root.path()).expect("load default");
        assert_eq!(registry.active(), 0);
        assert_eq!(registry.slots().len(), 1);
        assert_eq!(registry.slots()[0].id, 0);
        assert_eq!(registry.slots()[0].dir, "");
        let config = registry
            .config_for(0, &base_config())
            .expect("config for slot 0");
        assert_eq!(config.session_dir, root.path());
    }

    #[test]
    fn add_slot_creates_directory_and_obeys_cap() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let first = registry.add_slot().expect("add slot 1");
        assert_eq!(first.id, 1);
        assert_eq!(first.dir, "accounts/1");
        assert!(root.path().join("accounts/1").is_dir());
        let second = registry.add_slot().expect("add slot 2");
        assert_eq!(second.id, 2);
        assert_eq!(registry.slots().len(), 3);
        // The cap is reached: a fourth create fails.
        assert!(registry.add_slot().is_err());
    }

    #[test]
    fn save_then_load_round_trips_and_preserves_identity() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let slot = registry.add_slot().expect("add slot 1");
        registry
            .record_identity(slot.id, 42, Some("Work".to_string()))
            .expect("record identity");
        registry.set_active(slot.id).expect("set active");
        registry.save().expect("save");
        let loaded = AccountRegistry::load(root.path()).expect("reload");
        assert_eq!(loaded.active(), slot.id);
        assert_eq!(loaded.slots().len(), 2);
        assert_eq!(loaded.slots()[1].user_id, Some(42));
        assert_eq!(loaded.slots()[1].label.as_deref(), Some("Work"));
    }

    #[test]
    fn atomic_write_produces_private_registry_file() {
        let root = temp_root();
        let registry = AccountRegistry::load(root.path()).expect("load");
        registry.save().expect("save");
        let path = root.path().join(REGISTRY_FILE);
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "registry file must be 0600");
        }
    }

    #[test]
    fn save_leaves_no_temp_file() {
        let root = temp_root();
        let registry = AccountRegistry::load(root.path()).expect("load");
        registry.save().expect("save");
        let tmp = root.path().join(format!("{REGISTRY_FILE}.tmp"));
        assert!(!tmp.exists(), "temp file must be renamed away");
    }

    #[test]
    fn corrupt_file_is_rejected() {
        let root = temp_root();
        fs::write(root.path().join(REGISTRY_FILE), "not json").expect("write");
        let err = AccountRegistry::load(root.path()).expect_err("must be rejected");
        assert!(err.contains("Corrupt"), "unexpected error: {err}");
    }

    #[test]
    fn duplicate_slot_ids_are_rejected() {
        let root = temp_root();
        let file = RegistryFile {
            active: 0,
            slots: vec![
                AccountSlot {
                    id: 0,
                    dir: String::new(),
                    user_id: None,
                    label: None,
                    display_name: None,
                    color: None,
                    theme: None,
                    notify_muted: false,
                    sound: None,
                },
                AccountSlot {
                    id: 0,
                    dir: "accounts/0".into(),
                    user_id: None,
                    label: None,
                    display_name: None,
                    color: None,
                    theme: None,
                    notify_muted: false,
                    sound: None,
                },
            ],
        };
        fs::write(
            root.path().join(REGISTRY_FILE),
            serde_json::to_string(&file).unwrap(),
        )
        .expect("write");
        let err = AccountRegistry::load(root.path()).expect_err("must be rejected");
        assert!(err.contains("Duplicate"), "unexpected error: {err}");
    }

    #[test]
    fn active_slot_must_be_registered() {
        let root = temp_root();
        let file = RegistryFile {
            active: 3,
            slots: vec![AccountSlot {
                id: 0,
                dir: String::new(),
                user_id: None,
                label: None,
                display_name: None,
                color: None,
                theme: None,
                notify_muted: false,
                sound: None,
            }],
        };
        fs::write(
            root.path().join(REGISTRY_FILE),
            serde_json::to_string(&file).unwrap(),
        )
        .expect("write");
        let err = AccountRegistry::load(root.path()).expect_err("must be rejected");
        assert!(err.contains("active slot"), "unexpected error: {err}");
    }

    #[test]
    fn traversal_and_absolute_dirs_are_rejected() {
        for (dir, needle) in [
            ("..", ".."),
            ("accounts/1/../2", ".."),
            ("/abs/path", "relative"),
        ] {
            let root = temp_root();
            let file = RegistryFile {
                active: 0,
                slots: vec![AccountSlot {
                    id: 0,
                    dir: dir.to_string(),
                    user_id: None,
                    label: None,
                    display_name: None,
                    color: None,
                    theme: None,
                    notify_muted: false,
                    sound: None,
                }],
            };
            fs::write(
                root.path().join(REGISTRY_FILE),
                serde_json::to_string(&file).unwrap(),
            )
            .expect("write");
            let err = AccountRegistry::load(root.path()).expect_err("must be rejected");
            assert!(err.contains(needle), "dir {dir:?}: unexpected error {err}");
        }
    }

    #[test]
    fn remove_slot_refuses_zero_and_reassigns_active() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        assert!(registry.remove_slot(0).is_err(), "slot 0 cannot be removed");
        let slot1 = registry.add_slot().expect("add slot 1");
        registry.set_active(slot1.id).expect("set active");
        registry.remove_slot(slot1.id).expect("remove slot 1");
        assert_eq!(registry.active(), 0, "active falls back to slot 0");
        assert_eq!(registry.slots().len(), 1);
    }

    #[test]
    fn delete_slot_dir_refuses_zero_and_unknown_slots() {
        let root = temp_root();
        let registry = AccountRegistry::load(root.path()).expect("load");
        // Slot 0's directory is the root itself and must never be deleted.
        assert!(
            registry.delete_slot_dir(0).is_err(),
            "root slot cannot be deleted"
        );
        assert!(
            registry.delete_slot_dir(99).is_err(),
            "unknown slot rejected"
        );
    }

    #[test]
    fn delete_slot_dir_removes_the_created_directory() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let slot = registry.add_slot().expect("add slot 1");
        let dir = root.path().join(&slot.dir);
        assert!(dir.is_dir());
        registry.delete_slot_dir(slot.id).expect("delete slot dir");
        assert!(!dir.exists(), "slot directory must be removed");
    }

    #[test]
    fn config_for_uses_slot_dir_and_keeps_keys() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let slot1 = registry.add_slot().expect("add slot 1");
        let base = base_config();
        let config = registry.config_for(slot1.id, &base).expect("config");
        assert_eq!(config.session_dir, root.path().join("accounts/1"));
        assert_eq!(config.api_id, base.api_id);
        assert_eq!(config.api_hash, base.api_hash);
        assert_eq!(config.db_key, base.db_key);
        assert_eq!(config.tdlib_path, base.tdlib_path);
    }

    // ------------------------------------------------- strict slot-dir layout

    fn write_registry(root: &std::path::Path, active: u32, slots: Vec<AccountSlot>) {
        let file = RegistryFile { active, slots };
        fs::write(
            root.join(REGISTRY_FILE),
            serde_json::to_string(&file).unwrap(),
        )
        .expect("write registry");
    }

    fn slot(id: u32, dir: &str) -> AccountSlot {
        AccountSlot {
            id,
            dir: dir.to_string(),
            user_id: None,
            label: None,
            display_name: None,
            color: None,
            theme: None,
            notify_muted: false,
            sound: None,
        }
    }

    #[test]
    fn slot_zero_accepts_root_aliases() {
        for dir in ["", "."] {
            let root = temp_root();
            write_registry(root.path(), 0, vec![slot(0, dir)]);
            let registry = AccountRegistry::load(root.path()).expect("must accept root alias");
            let config = registry
                .config_for(0, &base_config())
                .expect("config for slot 0");
            assert_eq!(config.session_dir, root.path());
        }
    }

    #[test]
    fn nonzero_slot_dir_must_match_id() {
        for (id, dir) in [
            (1, "accounts/2"),
            (2, "accounts/1"),
            (1, "accounts/0"),
            (1, ""),
        ] {
            let root = temp_root();
            write_registry(root.path(), 0, vec![slot(0, ""), slot(id, dir)]);
            let err =
                AccountRegistry::load(root.path()).expect_err("wrong dir for id must be rejected");
            assert!(
                err.contains(&format!("accounts/{id}")),
                "id {id} dir {dir:?}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn duplicate_dirs_are_rejected() {
        // A second slot with a different id cannot claim another slot's directory.
        let root = temp_root();
        write_registry(
            root.path(),
            0,
            vec![slot(0, ""), slot(1, "accounts/1"), slot(2, "accounts/1")],
        );
        let err = AccountRegistry::load(root.path()).expect_err("duplicate dir must be rejected");
        assert!(err.contains("accounts/2"), "unexpected error: {err}");
    }

    #[test]
    fn too_many_slots_are_rejected() {
        let root = temp_root();
        write_registry(
            root.path(),
            0,
            vec![
                slot(0, ""),
                slot(1, "accounts/1"),
                slot(2, "accounts/2"),
                slot(3, "accounts/3"),
            ],
        );
        let err = AccountRegistry::load(root.path()).expect_err("over cap must be rejected");
        assert!(
            err.contains("At most 3 accounts"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_ancestor_is_refused_in_config_and_delete() {
        let root = temp_root();
        // A real target directory, then a symlink named `accounts` pointing at it.
        let target = root.path().join("real");
        fs::create_dir_all(&target).expect("create target");
        std::os::unix::fs::symlink(&target, root.path().join("accounts")).expect("symlink");
        fs::create_dir_all(target.join("1")).expect("create account dir");
        write_registry(root.path(), 0, vec![slot(0, ""), slot(1, "accounts/1")]);
        let registry = AccountRegistry::load(root.path()).expect("load");
        let err = registry
            .config_for(1, &base_config())
            .expect_err("symlinked ancestor is refused");
        assert!(err.contains("symbolic link"), "unexpected error: {err}");
        let err = registry
            .delete_slot_dir(1)
            .expect_err("delete through a symlink is refused");
        assert!(err.contains("symbolic link"), "unexpected error: {err}");
        assert!(
            root.path().join("real/1").is_dir(),
            "the real directory must be left intact"
        );
    }

    // ------------------------------------------------ customization fields

    #[test]
    fn customization_setters_round_trip_and_fail_closed() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let slot = registry.add_slot().expect("add slot");

        // Valid customization is accepted and normalized (trimmed).
        registry
            .set_display_name(slot.id, Some("  Work  "))
            .expect("display name");
        assert_eq!(registry.slots()[1].display_name.as_deref(), Some("Work"));
        registry.set_color(slot.id, Some("#A1b2C3")).expect("color");
        assert_eq!(registry.slots()[1].color.as_deref(), Some("#A1b2C3"));
        registry
            .set_theme(slot.id, Some("dark"), &["dark", "light"])
            .expect("theme");
        assert_eq!(registry.slots()[1].theme.as_deref(), Some("dark"));
        registry.set_notify_muted(slot.id, true).expect("mute");
        assert!(registry.slots()[1].notify_muted);
        registry.set_sound(slot.id, Some("chime")).expect("sound");
        assert_eq!(registry.slots()[1].sound.as_deref(), Some("chime"));

        // Setters reject invalid values (fail closed).
        assert!(registry.set_color(slot.id, Some("red")).is_err());
        assert!(registry.set_color(slot.id, Some("#1234")).is_err());
        assert!(registry.set_color(slot.id, Some("#GGGGGG")).is_err());
        assert!(
            registry
                .set_display_name(slot.id, Some(&"a".repeat(MAX_DISPLAY_NAME_CHARS + 1)))
                .is_err(),
            "name too long must be rejected"
        );
        assert!(
            registry
                .set_display_name(slot.id, Some("bad\nname"))
                .is_err()
        );
        assert!(
            registry
                .set_theme(slot.id, Some("monokai"), &["dark", "light"])
                .is_err(),
            "theme not in allowlist must be rejected"
        );
        assert!(registry.set_theme(slot.id, Some(""), &["dark"]).is_err());
        assert!(registry.set_sound(slot.id, Some("bogus")).is_err());

        // An empty / whitespace display name clears the field (None) rather than
        // storing an empty string.
        registry
            .set_display_name(slot.id, Some("   "))
            .expect("empty name clears");
        assert_eq!(registry.slots()[1].display_name, None);
        registry
            .set_display_name(slot.id, Some("Work"))
            .expect("re-set name");

        // The identity label is never overwritten by the display name helpers.
        registry
            .record_identity(slot.id, 42, Some("Work".to_string()))
            .expect("record identity");
        assert_eq!(registry.display_label(slot.id), "Work");

        // Round trip through save/load preserves every customization field.
        registry.save().expect("save");
        let loaded = AccountRegistry::load(root.path()).expect("reload");
        assert_eq!(loaded.slots()[1].display_name.as_deref(), Some("Work"));
        assert_eq!(loaded.slots()[1].color.as_deref(), Some("#A1b2C3"));
        assert_eq!(loaded.slots()[1].theme.as_deref(), Some("dark"));
        assert!(loaded.slots()[1].notify_muted);
        assert_eq!(loaded.slots()[1].sound.as_deref(), Some("chime"));

        // Clearing with None is persisted as None.
        let mut loaded = loaded;
        loaded.set_notify_muted(slot.id, false).expect("unmute");
        loaded.set_sound(slot.id, None).expect("clear sound");
        loaded
            .set_theme(slot.id, None, &["dark"])
            .expect("clear theme");
        loaded.save().expect("save 2");
        let reloaded = AccountRegistry::load(root.path()).expect("reload 2");
        assert!(!reloaded.slots()[1].notify_muted);
        assert_eq!(reloaded.slots()[1].sound, None);
        assert_eq!(reloaded.slots()[1].theme, None);
    }

    #[test]
    fn legacy_registry_without_customization_loads() {
        let root = temp_root();
        // A registry file written before the customization keys existed.
        let json =
            r#"{"active":1,"slots":[{"id":0,"dir":"","user_id":1},{"id":1,"dir":"accounts/1"}]}"#;
        fs::write(root.path().join(REGISTRY_FILE), json).expect("write");
        let registry = AccountRegistry::load(root.path()).expect("legacy load");
        assert_eq!(registry.slots().len(), 2);
        assert_eq!(registry.slots()[1].display_name, None);
        assert_eq!(registry.slots()[1].color, None);
        assert_eq!(registry.slots()[1].theme, None);
        assert!(!registry.slots()[1].notify_muted);
        assert_eq!(registry.slots()[1].sound, None);
    }

    #[test]
    fn unset_customization_is_omitted_from_save() {
        let root = temp_root();
        let registry = AccountRegistry::load(root.path()).expect("load");
        registry.save().expect("save");
        let json = fs::read_to_string(root.path().join(REGISTRY_FILE)).expect("read");
        assert!(!json.contains("display_name"), "omit display_name: {json}");
        assert!(!json.contains("color"), "omit color: {json}");
        assert!(!json.contains("theme"), "omit theme: {json}");
        assert!(!json.contains("sound"), "omit sound: {json}");
        assert!(!json.contains("notify_muted"), "omit notify_muted: {json}");
    }

    #[test]
    fn load_rejects_invalid_customization() {
        let long_name = "a".repeat(MAX_DISPLAY_NAME_CHARS + 1);
        let cases: Vec<(String, &str)> = vec![
            (
                r#"{"id":1,"dir":"accounts/1","color":"red"}"#.to_string(),
                "#RRGGBB",
            ),
            (
                r##"{"id":1,"dir":"accounts/1","color":"#12"}"##.to_string(),
                "#RRGGBB",
            ),
            (
                r#"{"id":1,"dir":"accounts/1","display_name":""}"#.to_string(),
                "display name cannot be empty",
            ),
            (
                r#"{"id":1,"dir":"accounts/1","display_name":"a\nb"}"#.to_string(),
                "control characters",
            ),
            (
                format!(r#"{{"id":1,"dir":"accounts/1","display_name":"{long_name}"}}"#),
                "at most",
            ),
            (
                r#"{"id":1,"dir":"accounts/1","sound":"bogus"}"#.to_string(),
                "Unknown sound",
            ),
            (
                r#"{"id":1,"dir":"accounts/1","theme":""}"#.to_string(),
                "empty",
            ),
        ];
        for (slot_json, needle) in cases {
            let root = temp_root();
            let json = format!(r#"{{"active":1,"slots":[{{"id":0,"dir":""}},{slot_json}]}}"#);
            fs::write(root.path().join(REGISTRY_FILE), json).expect("write");
            let err = AccountRegistry::load(root.path()).expect_err("must be rejected");
            assert!(
                err.contains(needle),
                "{slot_json:?}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn move_slot_reorders_and_persists() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let _s1 = registry.add_slot().expect("add 1");
        let _s2 = registry.add_slot().expect("add 2");
        let order = |r: &AccountRegistry| -> Vec<u32> { r.slots().iter().map(|s| s.id).collect() };
        assert_eq!(order(&registry), vec![0, 1, 2]);
        // Move slot 0 (the root) to the end: the order is display-only and slot 0
        // may move freely.
        registry.move_slot(0, 2).expect("move root to end");
        assert_eq!(order(&registry), vec![1, 2, 0]);
        // Unknown ids are rejected; out-of-range indices clamp to the last slot.
        assert!(registry.move_slot(99, 0).is_err());
        registry.move_slot(1, 99).expect("clamp to end");
        assert_eq!(order(&registry), vec![2, 0, 1]);
        // The reorder is persisted.
        registry.save().expect("save");
        let loaded = AccountRegistry::load(root.path()).expect("reload");
        assert_eq!(order(&loaded), vec![2, 0, 1]);
        // Moving to the same position is a no-op.
        let mut loaded = loaded;
        loaded.move_slot(0, 1).expect("move to same place");
        assert_eq!(order(&loaded), vec![2, 0, 1]);
    }

    #[test]
    fn slot_at_position_and_display_helpers() {
        let root = temp_root();
        let mut registry = AccountRegistry::load(root.path()).expect("load");
        let s1 = registry.add_slot().expect("add 1");
        registry.set_color(s1.id, Some("#10FF20")).expect("color");

        // Ctrl+1..3 shortcuts map to 0-based positions.
        assert_eq!(registry.slot_at_position(0).expect("pos0").id, 0);
        assert_eq!(registry.slot_at_position(1).expect("pos1").id, s1.id);
        assert!(registry.slot_at_position(2).is_none());

        // display_label precedence: display_name, else identity label, else "Account N".
        registry
            .set_display_name(s1.id, Some("Alice"))
            .expect("name");
        assert_eq!(registry.display_label(s1.id), "Alice");
        registry.set_display_name(s1.id, None).expect("clear name");
        registry
            .record_identity(s1.id, 7, Some("Work".to_string()))
            .expect("identity");
        assert_eq!(registry.display_label(s1.id), "Work");
        registry.clear_identity(s1.id).expect("clear identity");
        assert_eq!(registry.display_label(s1.id), "Account 1");
        // Unknown slot falls back to a generic label.
        assert_eq!(registry.display_label(99), "Account 99");

        // color_rgb parses the stored #RRGGBB (case-insensitive).
        assert_eq!(registry.color_rgb(s1.id), Some([0x10, 0xFF, 0x20]));
        registry
            .set_color(s1.id, Some("#aBcDeF"))
            .expect("lowercase");
        assert_eq!(registry.color_rgb(s1.id), Some([0xAB, 0xCD, 0xEF]));
        registry.set_color(s1.id, None).expect("clear color");
        assert_eq!(registry.color_rgb(s1.id), None);
        assert_eq!(registry.color_rgb(99), None);
    }
}
