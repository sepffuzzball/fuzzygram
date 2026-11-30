//! Own-profile editor: pure protocol/state core (no UI).
//!
//! This module holds the coordinator for editing one's own Telegram profile: first name,
//! last name, username, bio and profile photo, plus username availability checking and a
//! pure square-crop JPEG helper for a chosen photo. It never talks to TDLib directly; it
//! returns request JSON strings for the session to send and consumes correlated replies in
//! [`ProfileEditor::apply`]. The session owns the gate (opening/closing), and step B adds
//! the window, file picker and entry points.
//!
//! Correlated requests use a `fzpe:<epoch>:<seq>` `@extra`, so a reply from a previous
//! auth/account epoch is never applied.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::telegram::compose_media::input_file_local;
use crate::telegram::model::UserInfo;

/// Maximum first-name length (in chars, after trimming).
#[allow(dead_code)] // consumed by step B's own-profile window.
pub const FIRST_NAME_MAX: usize = 64;
/// Maximum last-name length (in chars, after trimming).
#[allow(dead_code)] // consumed by step B's own-profile window.
pub const LAST_NAME_MAX: usize = 64;
/// Maximum bio length (in chars).
#[allow(dead_code)] // consumed by step B's own-profile window.
pub const BIO_MAX: usize = 70;
/// Minimum username length (in chars).
#[allow(dead_code)] // consumed by step B's own-profile window.
pub const USERNAME_MIN: usize = 5;
/// Maximum username length (in chars).
#[allow(dead_code)] // consumed by step B's own-profile window.
pub const USERNAME_MAX: usize = 32;
/// How long to wait after the last username edit before checking availability.
const USERNAME_DEBOUNCE: Duration = Duration::from_millis(500);
/// Maximum error message length retained for display.
const MAX_ERROR_LEN: usize = 200;

/// Whether an `@extra` belongs to the own-profile editor lane (`fzpe:<epoch>:<seq>`).
pub(super) fn owns_extra(extra: &str) -> bool {
    extra
        .strip_prefix("fzpe:")
        .and_then(|suffix| suffix.split_once(':'))
        .is_some_and(|(epoch, seq)| {
            !epoch.is_empty()
                && !seq.is_empty()
                && epoch.bytes().all(|b| b.is_ascii_digit())
                && seq.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Validate a first name: 1..=64 chars after trimming. Unicode chars are counted as chars,
/// never as bytes.
#[allow(dead_code)] // consumed by step B's own-profile window.
pub fn validate_first_name(s: &str) -> Result<(), &'static str> {
    let chars = s.trim().chars().count();
    if chars == 0 {
        Err("First name can't be empty.")
    } else if chars > FIRST_NAME_MAX {
        Err("First name must be 64 characters or fewer.")
    } else {
        Ok(())
    }
}

/// Validate a last name: 0..=64 chars after trimming. An empty last name is allowed.
#[allow(dead_code)] // consumed by step B's own-profile window.
pub fn validate_last_name(s: &str) -> Result<(), &'static str> {
    let chars = s.trim().chars().count();
    if chars > LAST_NAME_MAX {
        Err("Last name must be 64 characters or fewer.")
    } else {
        Ok(())
    }
}

/// Validate a bio: 0..=70 chars. An empty bio is allowed.
#[allow(dead_code)] // consumed by step B's own-profile window.
pub fn validate_bio(s: &str) -> Result<(), &'static str> {
    if s.chars().count() > BIO_MAX {
        Err("Bio must be 70 characters or fewer.")
    } else {
        Ok(())
    }
}

/// Validate a username.
///
/// An empty username is allowed (it means "remove the current username"). Otherwise the
/// username must be 5..=32 chars of `[A-Za-z0-9_]`, start with a letter, not end with `_`,
/// and contain no `__`.
#[allow(dead_code)] // consumed by step B's own-profile window.
pub fn validate_username(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Ok(());
    }
    let chars = s.chars().count();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&chars) {
        return Err("Username must be 5 to 32 characters.");
    }
    let mut chars = s.chars();
    let first = chars.next().expect("non-empty checked above");
    if !first.is_ascii_alphabetic() {
        return Err("Username must start with a letter.");
    }
    if s.ends_with('_') {
        return Err("Username can't end with an underscore.");
    }
    if s.contains("__") {
        return Err("Username can't contain two underscores in a row.");
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("Username can only contain letters, numbers and underscores.");
    }
    Ok(())
}

/// The editable own-profile fields. `username` is stored without the leading `@`; an empty
/// string means "remove the current username".
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ProfileDraft {
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub bio: String,
}

/// The current state of a username-availability check.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // some variants are only reachable from step B's UI or tests.
pub enum UsernameCheck {
    /// No check is needed (username unchanged or not yet edited).
    Idle,
    /// The user edited the username but the debounce window has not elapsed.
    Pending,
    /// A `checkChatUsername` request is in flight.
    Checking,
    /// The username is available.
    Available,
    /// The username fails local validation.
    Invalid,
    /// The username is already taken.
    Occupied,
    /// TDLib reported the username is not usable (e.g. purchasable, too many public
    /// chats), with a short user-facing message.
    Unavailable(String),
}

/// A single saveable profile field. Used to track in-flight state and per-field errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveField {
    /// The first and last name (sent together via `setName`).
    Name,
    Username,
    Bio,
    Photo,
    DeletePhoto,
}

/// The per-field correlation/error state.
#[derive(Debug, Clone, Default)]
struct FieldState {
    in_flight: bool,
    extra: Option<String>,
    error: Option<String>,
}

impl FieldState {
    #[allow(dead_code)] // used only by step B's save/photo entry points (and tests).
    fn begin(&mut self, extra: String) {
        self.in_flight = true;
        self.extra = Some(extra);
        self.error = None;
    }
    fn finish_ok(&mut self) {
        self.in_flight = false;
        self.extra = None;
        self.error = None;
    }
    fn finish_error(&mut self, message: String) {
        self.in_flight = false;
        self.extra = None;
        self.error = Some(message);
    }
}

/// The own-profile editor coordinator. Pure: never calls `Instant::now()` and never logs
/// field values.
pub struct ProfileEditor {
    self_user_id: i64,
    epoch: u64,
    seq: u64,
    draft: ProfileDraft,
    original: ProfileDraft,
    /// The draft bio value considered "not user-edited", used to avoid clobbering a typed
    /// bio when the server bio arrives.
    bio_seed: String,
    bio_loaded: bool,
    bio_load_extra: Option<String>,
    check: UsernameCheck,
    check_last_edit: Option<Instant>,
    check_extra: Option<String>,
    check_username: Option<String>,
    fields: [FieldState; 5],
    /// The trimmed first name sent by the in-flight `setName`, if any.
    sent_name_first: Option<String>,
    /// The trimmed last name sent by the in-flight `setName`, if any.
    sent_name_last: Option<String>,
    /// The username sent by the in-flight `setUsername`, if any.
    sent_username: Option<String>,
    /// The bio sent by the in-flight `setBio`, if any.
    sent_bio: Option<String>,
    /// How many field-save requests are still outstanding.
    pending_saves: u32,
    save_failed: bool,
    last_saved: bool,
}

fn field_index(field: SaveField) -> usize {
    match field {
        SaveField::Name => 0,
        SaveField::Username => 1,
        SaveField::Bio => 2,
        SaveField::Photo => 3,
        SaveField::DeletePhoto => 4,
    }
}

/// Strip control characters (except newline) from a bio, mirroring the contact-profile
/// display sanitizer. Never truncates here; validation enforces the length limit.
fn clean_bio(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}

#[allow(dead_code)] // most methods are only reached from step B's UI (or tests).
impl ProfileEditor {
    /// Open an editor for the account's own profile, seeded from `me`. The bio is not yet
    /// loaded, so the returned commands include a single `getUserFullInfo` request (which
    /// also carries the bio along with the full profile). The `epoch` is the session's
    /// auth/account epoch, used to ignore replies from a previous epoch.
    pub fn open(
        self_user_id: i64,
        me: &UserInfo,
        epoch: u64,
        _now: Instant,
    ) -> (Self, Vec<String>) {
        let draft = ProfileDraft {
            first_name: me.first_name.clone(),
            last_name: me.last_name.clone(),
            username: me.username.clone().unwrap_or_default(),
            bio: String::new(),
        };
        let original = draft.clone();
        let bio_seed = draft.bio.clone();
        let mut editor = Self {
            self_user_id,
            epoch,
            seq: 0,
            draft,
            original,
            bio_seed,
            bio_loaded: false,
            bio_load_extra: None,
            check: UsernameCheck::Idle,
            check_last_edit: None,
            check_extra: None,
            check_username: None,
            fields: Default::default(),
            sent_name_first: None,
            sent_name_last: None,
            sent_username: None,
            sent_bio: None,
            pending_saves: 0,
            save_failed: false,
            last_saved: false,
        };
        let bio_extra = editor.next_extra();
        editor.bio_load_extra = Some(bio_extra.clone());
        (
            editor,
            vec![
                json!({
                    "@type": "getUserFullInfo",
                    "user_id": self_user_id,
                    "@extra": bio_extra,
                })
                .to_string(),
            ],
        )
    }

    /// The next correlated `@extra` token for this editor (`fzpe:<epoch>:<seq>`).
    fn next_extra(&mut self) -> String {
        let extra = format!("fzpe:{}:{}", self.epoch, self.seq);
        self.seq = self.seq.wrapping_add(1);
        extra
    }

    /// Mutable access to the editable draft.
    pub fn draft_mut(&mut self) -> &mut ProfileDraft {
        &mut self.draft
    }

    /// The editable draft.
    pub fn draft(&self) -> &ProfileDraft {
        &self.draft
    }

    /// The last known server values for the editable fields.
    pub fn original(&self) -> &ProfileDraft {
        &self.original
    }

    /// Whether the bio has been loaded from `getUserFullInfo`.
    pub fn bio_loaded(&self) -> bool {
        self.bio_loaded
    }

    /// The user edited the username field. Marks the check `Pending` (or `Idle`/`Invalid`
    /// when the draft equals the original or fails validation); nothing is sent here.
    pub fn on_username_edited(&mut self, now: Instant) {
        self.check_last_edit = Some(now);
        if self.draft.username == self.original.username {
            self.check = UsernameCheck::Idle;
        } else if validate_username(&self.draft.username).is_err() {
            self.check = UsernameCheck::Invalid;
        } else {
            self.check = UsernameCheck::Pending;
        }
    }

    /// Advance the username debounce. After 500 ms from the last edit, sends exactly one
    /// `checkChatUsername` and moves to `Checking`. Returns the request JSON. A reply for an
    /// older username is ignored by `apply` (it never matches the current token), and no
    /// duplicate check is issued while one for the same username is still in flight.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        if self.check != UsernameCheck::Pending {
            return Vec::new();
        }
        let Some(last_edit) = self.check_last_edit else {
            return Vec::new();
        };
        if now.saturating_duration_since(last_edit) < USERNAME_DEBOUNCE {
            return Vec::new();
        }
        // Already checking this exact username: just reflect the in-flight state.
        if self.check_extra.is_some()
            && self.check_username.as_deref() == Some(self.draft.username.as_str())
        {
            self.check = UsernameCheck::Checking;
            return Vec::new();
        }
        let extra = self.next_extra();
        let username = self.draft.username.clone();
        self.check_extra = Some(extra.clone());
        self.check_username = Some(username.clone());
        self.check = UsernameCheck::Checking;
        vec![
            json!({
                "@type": "checkChatUsername",
                "chat_id": self.self_user_id,
                "username": username,
                "@extra": extra,
            })
            .to_string(),
        ]
    }

    /// Whether the profile can be saved now: something changed, every field validates, no
    /// save is in flight, and the username check is not blocking.
    pub fn can_save(&self) -> bool {
        let changed = self.draft != self.original;
        let fields_ok = validate_first_name(&self.draft.first_name).is_ok()
            && validate_last_name(&self.draft.last_name).is_ok()
            && validate_bio(&self.draft.bio).is_ok()
            && validate_username(&self.draft.username).is_ok();
        let no_in_flight = !self.fields.iter().any(|f| f.in_flight);
        let check_ok = !matches!(
            self.check,
            UsernameCheck::Occupied | UsernameCheck::Invalid | UsernameCheck::Unavailable(_)
        );
        changed && fields_ok && no_in_flight && check_ok
    }

    /// Send changes for the fields that differ from `original`: `setName` (trimmed) when the
    /// first or last name changed, `setUsername` when the username changed, and `setBio`
    /// when the bio changed. Marks each field in flight and returns the request JSON. Does
    /// nothing when nothing changed.
    pub fn save(&mut self, _now: Instant) -> Vec<String> {
        let mut cmds = Vec::new();
        let first = self.draft.first_name.trim().to_string();
        let last = self.draft.last_name.trim().to_string();
        if first != self.original.first_name || last != self.original.last_name {
            let extra = self.next_extra();
            self.sent_name_first = Some(first.clone());
            self.sent_name_last = Some(last.clone());
            self.fields[field_index(SaveField::Name)].begin(extra.clone());
            self.begin_save();
            cmds.push(
                json!({
                    "@type": "setName",
                    "first_name": first,
                    "last_name": last,
                    "@extra": extra,
                })
                .to_string(),
            );
        }
        if self.draft.username != self.original.username {
            let extra = self.next_extra();
            self.sent_username = Some(self.draft.username.clone());
            self.fields[field_index(SaveField::Username)].begin(extra.clone());
            self.begin_save();
            cmds.push(
                json!({
                    "@type": "setUsername",
                    "username": self.draft.username,
                    "@extra": extra,
                })
                .to_string(),
            );
        }
        if self.draft.bio != self.original.bio {
            let extra = self.next_extra();
            self.sent_bio = Some(self.draft.bio.clone());
            self.fields[field_index(SaveField::Bio)].begin(extra.clone());
            self.begin_save();
            cmds.push(
                json!({
                    "@type": "setBio",
                    "bio": self.draft.bio,
                    "@extra": extra,
                })
                .to_string(),
            );
        }
        if !cmds.is_empty() {
            self.last_saved = false;
            self.save_failed = false;
        }
        cmds
    }

    /// Queue a profile-photo upload. Returns the `setProfilePhoto` request, or `None` when a
    /// photo request is already in flight. `path` is used verbatim as the local file path.
    pub fn set_photo(&mut self, path: &str, _now: Instant) -> Option<String> {
        if self.fields[field_index(SaveField::Photo)].in_flight
            || self.fields[field_index(SaveField::DeletePhoto)].in_flight
        {
            return None;
        }
        let extra = self.next_extra();
        self.fields[field_index(SaveField::Photo)].begin(extra.clone());
        self.begin_save();
        self.last_saved = false;
        self.save_failed = false;
        Some(
            json!({
                "@type": "setProfilePhoto",
                "photo": {
                    "@type": "inputChatPhotoStatic",
                    "photo": input_file_local(Path::new(path)),
                },
                "is_public": false,
                "@extra": extra,
            })
            .to_string(),
        )
    }

    /// Delete the current profile photo by `profile_photo_id`. Returns the
    /// `deleteProfilePhoto` request, or `None` when a photo request is already in flight.
    pub fn delete_photo(&mut self, photo_id: i64, _now: Instant) -> Option<String> {
        if self.fields[field_index(SaveField::DeletePhoto)].in_flight
            || self.fields[field_index(SaveField::Photo)].in_flight
        {
            return None;
        }
        let extra = self.next_extra();
        self.fields[field_index(SaveField::DeletePhoto)].begin(extra.clone());
        self.begin_save();
        self.last_saved = false;
        self.save_failed = false;
        Some(
            json!({
                "@type": "deleteProfilePhoto",
                "profile_photo_id": photo_id,
                "@extra": extra,
            })
            .to_string(),
        )
    }

    fn begin_save(&mut self) {
        self.pending_saves = self.pending_saves.saturating_add(1);
    }

    fn finish_ok(&mut self, field: SaveField) {
        let idx = field_index(field);
        self.fields[idx].finish_ok();
        self.pending_saves = self.pending_saves.saturating_sub(1);
        if self.pending_saves == 0 {
            self.last_saved = !self.save_failed;
        }
    }

    fn finish_error(&mut self, field: SaveField, message: String) {
        let idx = field_index(field);
        self.fields[idx].finish_error(message);
        self.save_failed = true;
        self.pending_saves = self.pending_saves.saturating_sub(1);
        if self.pending_saves == 0 {
            self.last_saved = false;
        }
    }

    fn field_for_extra(&self, extra: &str) -> Option<SaveField> {
        [
            SaveField::Name,
            SaveField::Username,
            SaveField::Bio,
            SaveField::Photo,
            SaveField::DeletePhoto,
        ]
        .into_iter()
        .find(|&field| self.fields[field_index(field)].extra.as_deref() == Some(extra))
    }

    /// Handle a correlated reply. Returns `false` for anything that is not this editor's
    /// reply (a non-`fzpe:` `@extra`, or an `@extra` from a different epoch). The reply's
    /// `@type` and, for save fields, `ok`/`error` drive the state transition.
    pub fn apply(&mut self, extra: &str, reply: &Value) -> bool {
        let Some(suffix) = extra.strip_prefix("fzpe:") else {
            return false;
        };
        let Some((epoch_str, _)) = suffix.split_once(':') else {
            return false;
        };
        let Ok(epoch) = epoch_str.parse::<u64>() else {
            return false;
        };
        if epoch != self.epoch {
            return false;
        }
        let kind = reply.get("@type").and_then(Value::as_str).unwrap_or("");
        // The bio load (`getUserFullInfo`): never overwrite a bio the user already typed.
        if self.bio_load_extra.as_deref() == Some(extra) && kind == "userFullInfo" {
            self.bio_load_extra = None;
            self.bio_loaded = true;
            let bio = reply
                .get("bio")
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let bio = clean_bio(bio);
            self.original.bio = bio.clone();
            if self.draft.bio == self.bio_seed {
                self.draft.bio = bio.clone();
                self.bio_seed = bio;
            }
            return true;
        }
        // A save-field `ok`/`error` reply.
        if matches!(kind, "ok" | "error")
            && let Some(field) = self.field_for_extra(extra)
        {
            if kind == "ok" {
                self.apply_save_ok(field);
            } else {
                let message = reply
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Telegram did not confirm the change.")
                    .trim()
                    .chars()
                    .take(MAX_ERROR_LEN)
                    .collect();
                self.apply_save_error(field, message);
            }
            return true;
        }
        // A username-availability result.
        if self.check_extra.as_deref() == Some(extra) && kind.starts_with("checkChatUsernameResult")
        {
            // Ignore a reply for a username that is no longer the draft (the user edited
            // after this check was sent).
            if self.check_username.as_deref() == Some(self.draft.username.as_str()) {
                self.check_extra = None;
                self.check_username = None;
                self.check = match kind {
                    "checkChatUsernameResultOk" | "checkChatUsernameResultUsernameNotModified" => {
                        UsernameCheck::Available
                    }
                    "checkChatUsernameResultUsernameOccupied" => UsernameCheck::Occupied,
                    "checkChatUsernameResultUsernameInvalid" => UsernameCheck::Invalid,
                    _ => UsernameCheck::Unavailable("This username is not available.".to_string()),
                };
            }
            return true;
        }
        true
    }

    fn apply_save_ok(&mut self, field: SaveField) {
        match field {
            SaveField::Name => {
                // Reflect the saved (trimmed) name; never clobber a newer edit.
                if let (Some(first), Some(last)) =
                    (self.sent_name_first.clone(), self.sent_name_last.clone())
                {
                    if self.draft.first_name.trim() == first && self.draft.last_name.trim() == last
                    {
                        self.draft.first_name = first.clone();
                        self.draft.last_name = last.clone();
                    }
                    self.original.first_name = first;
                    self.original.last_name = last;
                }
                self.sent_name_first = None;
                self.sent_name_last = None;
            }
            SaveField::Username => {
                if let Some(username) = self.sent_username.clone() {
                    // Only normalize the draft if the user has not edited further.
                    if self.draft.username == username {
                        self.draft.username = username.clone();
                    }
                    self.original.username = username;
                }
                self.sent_username = None;
            }
            SaveField::Bio => {
                if let Some(bio) = self.sent_bio.clone() {
                    self.original.bio = bio;
                    self.bio_seed = self.original.bio.clone();
                }
                self.sent_bio = None;
            }
            SaveField::Photo | SaveField::DeletePhoto => {
                // No `original` field to update; a later `updateUser` carries the result.
            }
        }
        self.finish_ok(field);
    }

    fn apply_save_error(&mut self, field: SaveField, message: String) {
        if matches!(field, SaveField::Name) {
            self.sent_name_first = None;
            self.sent_name_last = None;
        } else if field == SaveField::Username {
            self.sent_username = None;
        } else if field == SaveField::Bio {
            self.sent_bio = None;
        }
        self.finish_error(field, message);
    }

    /// Whether a save for `field` is currently in flight.
    pub fn in_flight(&self, field: SaveField) -> bool {
        self.fields[field_index(field)].in_flight
    }

    /// The per-field error message, if the last save for `field` failed.
    pub fn error(&self, field: SaveField) -> Option<&str> {
        self.fields[field_index(field)].error.as_deref()
    }

    /// The current username-availability check state.
    pub fn username_check(&self) -> &UsernameCheck {
        &self.check
    }

    /// Whether the last save finished with no error (for a transient "Saved" note).
    pub fn last_saved(&self) -> bool {
        self.last_saved
    }

    /// Refresh from a fresh `updateUser` for the own account. Updates `original` for the
    /// name/username, and updates the corresponding draft fields only when the user has not
    /// edited them. The bio is not carried by `user`, so it is left untouched here.
    pub fn sync_from_user(&mut self, me: &UserInfo) {
        let name_edited = self.draft.first_name != self.original.first_name
            || self.draft.last_name != self.original.last_name;
        let username_edited = self.draft.username != self.original.username;
        self.original.first_name = me.first_name.clone();
        self.original.last_name = me.last_name.clone();
        self.original.username = me.username.clone().unwrap_or_default();
        if !name_edited {
            self.draft.first_name = me.first_name.clone();
            self.draft.last_name = me.last_name.clone();
        }
        if !username_edited {
            self.draft.username = me.username.clone().unwrap_or_default();
        }
    }
}

/// Crop `src` to a centered square, downscale it to at most 1024x1024, and write it as a
/// quality-90 JPEG to `dst`. Returns the final output dimensions.
///
/// Rejects files over 20 MiB and images whose header dimensions exceed 10000 on a side
/// (probed before a full decode). Only the first frame is decoded (a multi-frame source such
/// as a GIF yields its first frame). Delegates to the `image` crate's JPEG encoder, which is
/// already available via the `desktop` feature.
#[allow(dead_code)] // used by step B's photo picker (and tests).
pub fn square_crop_to_jpeg(src: &Path, dst: &Path) -> Result<(u32, u32), String> {
    const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
    const MAX_SIDE: u32 = 10_000;
    const MAX_OUT: u32 = 1024;

    let meta = std::fs::metadata(src).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("The image is larger than 20 MB.".to_string());
    }
    // Probe the header dimensions before a full decode, so an oversized image is rejected
    // cheaply rather than after allocating its pixels.
    let (width, height) = image::ImageReader::open(src)
        .map_err(|e| e.to_string())?
        .into_dimensions()
        .map_err(|e| e.to_string())?;
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err("The image is larger than 10000 pixels on a side.".to_string());
    }
    let img = image::ImageReader::open(src)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    let side = w.min(h);
    let left = (w - side) / 2;
    let top = (h - side) / 2;
    let cropped = image::imageops::crop_imm(&rgba, left, top, side, side).to_image();
    let resized = if side > MAX_OUT {
        image::imageops::resize(
            &cropped,
            MAX_OUT,
            MAX_OUT,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        cropped
    };
    let rgb = image::DynamicImage::ImageRgba8(resized).into_rgb8();
    let (out_w, out_h) = (rgb.width(), rgb.height());
    let mut file = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 90);
    encoder.encode_image(&rgb).map_err(|e| e.to_string())?;
    Ok((out_w, out_h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn user(first: &str, last: &str, username: Option<&str>) -> UserInfo {
        UserInfo {
            kind: crate::telegram::model::UserKind::Regular,
            name: format!("{first} {last}").trim().to_string(),
            avatar: None,
            username: username.map(str::to_string),
            first_name: first.to_string(),
            last_name: last.to_string(),
            profile_photo_id: None,
        }
    }

    fn open_editor(me: &UserInfo) -> ProfileEditor {
        let (editor, commands) = ProfileEditor::open(7, me, 1, Instant::now());
        assert_eq!(commands.len(), 1);
        editor
    }

    #[test]
    fn first_name_validates_boundaries_and_unicode() {
        assert!(validate_first_name("Ada").is_ok());
        // 64 ASCII chars is the maximum.
        let max = "a".repeat(64);
        assert!(validate_first_name(&max).is_ok());
        assert!(validate_first_name(&format!("{max}a")).is_err());
        assert!(validate_first_name("").is_err());
        assert!(validate_first_name("   ").is_err());
        // Unicode counts as chars, not bytes.
        let unicode = "é".repeat(64);
        assert!(validate_first_name(&unicode).is_ok());
        assert!(validate_first_name(&format!("{unicode}é")).is_err());
    }

    #[test]
    fn last_name_and_bio_validate_boundaries() {
        assert!(validate_last_name("").is_ok());
        assert!(validate_last_name("Lovelace").is_ok());
        let max = "a".repeat(64);
        assert!(validate_last_name(&max).is_ok());
        assert!(validate_last_name(&format!("{max}a")).is_err());
        assert!(validate_bio("").is_ok());
        let bio = "x".repeat(70);
        assert!(validate_bio(&bio).is_ok());
        assert!(validate_bio(&format!("{bio}x")).is_err());
        // Unicode bio counts chars.
        assert!(validate_bio(&"é".repeat(70)).is_ok());
    }

    #[test]
    fn username_validates_rules_and_allows_empty() {
        assert!(validate_username("").is_ok());
        assert!(validate_username("ada_love").is_ok());
        assert!(validate_username("AdaLove").is_ok());
        assert!(validate_username("ada_l").is_ok());
        // Too short / too long.
        assert!(validate_username("abcd").is_err());
        let too_long = format!("abcd_{}", "x".repeat(31));
        assert!(validate_username(&too_long).is_err());
        // Must start with a letter.
        assert!(validate_username("_ada_").is_err());
        assert!(validate_username("1ada_").is_err());
        // Must not end with `_`.
        assert!(validate_username("ada_").is_err());
        // Must not contain `__`.
        assert!(validate_username("ad__a").is_err());
        // Only [A-Za-z0-9_].
        assert!(validate_username("ad-a").is_err());
        assert!(validate_username("adá").is_err());
    }

    #[test]
    fn save_sends_only_changed_fields_and_nothing_when_unchanged() {
        let mut e = open_editor(&user("Ada", "Lovelace", Some("ada")));
        assert!(e.save(Instant::now()).is_empty());
        e.draft_mut().first_name = "Grace".to_string();
        let cmds = e.save(Instant::now());
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&cmds[0]).unwrap();
        assert_eq!(v["@type"], "setName");
        assert_eq!(v["first_name"], "Grace");
        assert_eq!(v["last_name"], "Lovelace");
        // Second save with no further change must send nothing (the in-flight guard is the
        // only thing blocking re-send; simulate the ok reply first, with the exact save
        // token rather than the bio-load token that `open` allocated at seq 0).
        let extra: String = v["@extra"].as_str().unwrap().to_string();
        e.apply(&extra, &json!({"@type":"ok","@extra":extra.clone()}));
        assert!(e.save(Instant::now()).is_empty());
    }

    #[test]
    fn save_trims_names() {
        let mut e = open_editor(&user("Ada", "Lovelace", Some("ada")));
        e.draft_mut().first_name = "  Grace  ".to_string();
        e.draft_mut().last_name = "  Hopper  ".to_string();
        let cmds = e.save(Instant::now());
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&cmds[0]).unwrap();
        assert_eq!(v["first_name"], "Grace");
        assert_eq!(v["last_name"], "Hopper");
    }

    #[test]
    fn save_sends_only_changed_username_and_bio() {
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        e.draft_mut().username = "grace".to_string();
        let cmds = e.save(Instant::now());
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("\"@type\":\"setUsername\""));
        let v: Value = serde_json::from_str(&cmds[0]).unwrap();
        let extra: String = v["@extra"].as_str().unwrap().to_string();
        e.apply(&extra, &json!({"@type":"ok","@extra":extra.clone()}));
        e.draft_mut().bio = "hello".to_string();
        let cmds = e.save(Instant::now());
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("\"@type\":\"setBio\""));
    }

    #[test]
    fn user_full_info_fills_bio_but_not_over_a_typed_bio() {
        let mut e = open_editor(&user("Ada", "", None));
        assert!(!e.bio_loaded());
        // User already typed a bio before the load arrives.
        e.draft_mut().bio = "my bio".to_string();
        e.apply(
            "fzpe:1:0",
            &json!({"@type":"userFullInfo","@extra":"fzpe:1:0","bio":{"text":"server bio"}}),
        );
        assert!(e.bio_loaded());
        assert_eq!(e.draft().bio, "my bio");
        assert_eq!(e.original().bio, "server bio");
    }

    #[test]
    fn user_full_info_fills_bio_when_not_typed() {
        let mut e = open_editor(&user("Ada", "", None));
        e.apply(
            "fzpe:1:0",
            &json!({"@type":"userFullInfo","@extra":"fzpe:1:0","bio":{"text":"server bio"}}),
        );
        assert!(e.bio_loaded());
        assert_eq!(e.draft().bio, "server bio");
        assert_eq!(e.original().bio, "server bio");
    }

    #[test]
    fn ok_and_error_replies_update_state_and_clear_in_flight() {
        let mut e = open_editor(&user("Ada", "", None));
        e.draft_mut().first_name = "Grace".to_string();
        let cmds = e.save(Instant::now());
        let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(e.in_flight(SaveField::Name));
        // ok updates original, clears in-flight, and clears any prior error.
        e.apply(&extra, &json!({"@type":"ok","@extra":extra.clone()}));
        assert!(!e.in_flight(SaveField::Name));
        assert_eq!(e.original().first_name, "Grace");
        assert_eq!(e.error(SaveField::Name), None);
        // error records a trimmed, bounded message and clears in-flight.
        e.draft_mut().first_name = "Hopper".to_string();
        let cmds = e.save(Instant::now());
        let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        e.apply(
            &extra,
            &json!({"@type":"error","@extra":extra.clone(),"message":"  first name too long  "}),
        );
        assert!(!e.in_flight(SaveField::Name));
        assert_eq!(e.error(SaveField::Name), Some("first name too long"));
    }

    #[test]
    fn stale_epoch_reply_is_ignored() {
        let mut e = open_editor(&user("Ada", "", None));
        e.draft_mut().first_name = "Grace".to_string();
        // Initiate a name save so the field is in flight.
        let cmds = e.save(Instant::now());
        assert_eq!(cmds.len(), 1);
        assert!(e.in_flight(SaveField::Name));
        // A reply from a different epoch with an identical token shape is ignored (returns
        // false: it is not this editor's reply), and the in-flight state is untouched.
        assert!(!e.apply("fzpe:0:0", &json!({"@type":"ok","@extra":"fzpe:0:0"})));
        assert!(e.in_flight(SaveField::Name));
        assert_eq!(e.original().first_name, "Ada");
        // A non-fzpe extra is not ours.
        assert!(!e.apply("fzcp:1:0", &json!({"@type":"ok"})));
    }

    #[test]
    fn username_debounce_sends_exactly_one_check_and_none_for_unchanged_or_invalid() {
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        let t0 = Instant::now();
        // Unchanged -> no check even after debounce.
        e.on_username_edited(t0);
        assert_eq!(e.tick(t0 + USERNAME_DEBOUNCE), Vec::<String>::new());
        // Invalid -> no check.
        e.draft_mut().username = "1bad".to_string();
        e.on_username_edited(t0);
        assert_eq!(e.tick(t0 + USERNAME_DEBOUNCE), Vec::<String>::new());
        // A valid changed username -> exactly one check after debounce.
        e.draft_mut().username = "grace".to_string();
        e.on_username_edited(t0);
        assert!(
            e.tick(t0 + USERNAME_DEBOUNCE - Duration::from_millis(1))
                .is_empty()
        );
        let cmds = e.tick(t0 + USERNAME_DEBOUNCE);
        assert_eq!(cmds.len(), 1);
        let v: Value = serde_json::from_str(&cmds[0]).unwrap();
        assert_eq!(v["@type"], "checkChatUsername");
        assert_eq!(v["username"], "grace");
        assert_eq!(v["chat_id"], 7);
        // No duplicate while Checking.
        assert!(e.tick(t0 + USERNAME_DEBOUNCE * 2).is_empty());
    }

    #[test]
    fn check_results_map_to_states() {
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        e.draft_mut().username = "grace".to_string();
        e.on_username_edited(Instant::now());
        let cmds = e.tick(Instant::now() + USERNAME_DEBOUNCE);
        let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        e.apply(
            &extra,
            &json!({"@type":"checkChatUsernameResultOk","@extra":extra}),
        );
        assert_eq!(e.username_check(), &UsernameCheck::Available);
    }

    #[test]
    fn each_check_result_variant_maps() {
        let cases = [
            ("checkChatUsernameResultOk", UsernameCheck::Available),
            (
                "checkChatUsernameResultUsernameNotModified",
                UsernameCheck::Available,
            ),
            (
                "checkChatUsernameResultUsernameOccupied",
                UsernameCheck::Occupied,
            ),
            (
                "checkChatUsernameResultUsernameInvalid",
                UsernameCheck::Invalid,
            ),
        ];
        for (kind, expected) in cases {
            let mut e = open_editor(&user("Ada", "", Some("ada")));
            e.draft_mut().username = "grace".to_string();
            e.on_username_edited(Instant::now());
            let cmds = e.tick(Instant::now() + USERNAME_DEBOUNCE);
            let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
                .as_str()
                .unwrap()
                .to_string();
            e.apply(&extra, &json!({"@type":kind, "@extra":extra}));
            assert_eq!(e.username_check(), &expected, "variant {kind}");
        }
        // A purchaser/unavailable variant maps to Unavailable.
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        e.draft_mut().username = "grace".to_string();
        e.on_username_edited(Instant::now());
        let cmds = e.tick(Instant::now() + USERNAME_DEBOUNCE);
        let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        e.apply(
            &extra,
            &json!({"@type":"checkChatUsernameResultPublicChatsTooMany","@extra":extra}),
        );
        assert!(matches!(e.username_check(), UsernameCheck::Unavailable(_)));
    }

    #[test]
    fn reply_for_outdated_username_is_ignored() {
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        e.draft_mut().username = "grace".to_string();
        e.on_username_edited(Instant::now());
        let cmds = e.tick(Instant::now() + USERNAME_DEBOUNCE);
        let extra: String = serde_json::from_str::<Value>(&cmds[0]).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        // The user edits again while the check is in flight; the reply for the old
        // username must be ignored (the check stays pending on a stale token).
        e.draft_mut().username = "hopper".to_string();
        e.apply(
            &extra,
            &json!({"@type":"checkChatUsernameResultOk","@extra":extra}),
        );
        // Because the checked username no longer matches, the check is left unreported.
        // The UI would call on_username_edited again; simulate it.
        e.on_username_edited(Instant::now());
        assert_eq!(e.username_check(), &UsernameCheck::Pending);
    }

    #[test]
    fn set_photo_builds_expected_shape() {
        let mut e = open_editor(&user("Ada", "", None));
        let req = e.set_photo("/tmp/photo.jpg", Instant::now());
        let req = req.expect("photo not in flight");
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "setProfilePhoto");
        assert_eq!(v["is_public"], false);
        assert_eq!(v["photo"]["@type"], "inputChatPhotoStatic");
        assert_eq!(v["photo"]["photo"]["@type"], "inputFileLocal");
        assert_eq!(v["photo"]["photo"]["path"], "/tmp/photo.jpg");
        // A second set_photo while in flight returns None.
        assert!(e.set_photo("/tmp/other.jpg", Instant::now()).is_none());
    }

    #[test]
    fn delete_photo_builds_expected_shape() {
        let mut e = open_editor(&user("Ada", "", None));
        let req = e.delete_photo(42, Instant::now());
        let req = req.expect("photo not in flight");
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "deleteProfilePhoto");
        assert_eq!(v["profile_photo_id"], 42);
    }

    #[test]
    fn can_save_requires_change_valid_fields_and_no_blocking_check() {
        // `ada_l` is a valid 5-char username; the short `ada` would fail validation purely
        // because it is under the 5-char minimum, which would muddy this test's intent.
        let mut e = open_editor(&user("Ada", "", Some("ada_l")));
        // No change -> cannot save.
        assert!(!e.can_save());
        e.draft_mut().first_name = "Grace".to_string();
        assert!(e.can_save());
        // Blocking username check prevents save.
        e.check = UsernameCheck::Occupied;
        assert!(!e.can_save());
        e.check = UsernameCheck::Available;
        assert!(e.can_save());
        // Invalid field prevents save.
        e.draft_mut().username = "1bad".to_string();
        assert!(!e.can_save());
    }

    #[test]
    fn sync_from_user_refreshes_original_and_unedited_draft() {
        let mut e = open_editor(&user("Ada", "", Some("ada")));
        // The user edits the username; name/bio remain unedited.
        e.draft_mut().username = "grace".to_string();
        e.sync_from_user(&user("Ada", "Lovelace", Some("grace")));
        assert_eq!(e.original().first_name, "Ada");
        assert_eq!(e.original().last_name, "Lovelace");
        assert_eq!(e.original().username, "grace");
        // The unedited name got refreshed; the edited username is preserved.
        assert_eq!(e.draft().first_name, "Ada");
        assert_eq!(e.draft().username, "grace");
    }

    fn temp_dir() -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("fz-profile-{n}"))
    }

    #[test]
    fn square_crop_crops_to_square_and_encodes_jpeg() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.png");
        let dst = dir.join("out.jpg");
        // 300x200 RGB PNG.
        let img = image::RgbaImage::from_fn(300, 200, |_x, _y| image::Rgba([10u8, 20, 30, 255]));
        img.save(&src).unwrap();
        let (w, h) = square_crop_to_jpeg(&src, &dst).unwrap();
        assert_eq!((w, h), (200, 200));
        let decoded = image::open(&dst).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (200, 200));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn square_crop_downscales_to_at_most_1024() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.png");
        let dst = dir.join("out.jpg");
        // 2000x1500 -> square 1500x1500 -> downscale to 1024.
        let img = image::RgbaImage::from_fn(2000, 1500, |_x, _y| image::Rgba([1u8, 2, 3, 255]));
        img.save(&src).unwrap();
        let (w, h) = square_crop_to_jpeg(&src, &dst).unwrap();
        assert_eq!((w, h), (1024, 1024));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn square_crop_rejects_oversized_header() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("huge.png");
        let dst = dir.join("out.jpg");
        // A 12000x8 header is rejected before a full decode.
        let img = image::RgbaImage::from_fn(12000, 8, |_x, _y| image::Rgba([0u8, 0, 0, 255]));
        img.save(&src).unwrap();
        assert!(square_crop_to_jpeg(&src, &dst).is_err());
        assert!(!dst.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn square_crop_rejects_garbage() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("garbage.jpg");
        let dst = dir.join("out.jpg");
        std::fs::write(&src, b"not an image at all").unwrap();
        assert!(square_crop_to_jpeg(&src, &dst).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
