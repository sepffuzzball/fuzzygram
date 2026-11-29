//! Bounded, read-only coordinator for the account's **installed regular sticker
//! packs** (the "main installed sticker packs" a user has), for the media drawer.
//!
//! This is distinct from [`super::favorites`] (saved animations + favorite stickers):
//! it lists the sticker *sets* the account has installed, and lets the host fetch an
//! individual set's stickers on demand. It never mutates the server — no install,
//! no uninstall, no reorder. It only requests, validates against the pinned
//! `td_api.tl` schema, and exposes safe display metadata.
//!
//! # Flow
//!
//!   1. [`InstalledPacksCoordinator::refresh`] issues `getInstalledStickerSets` with
//!      `sticker_type = stickerTypeRegular` (correlated by a unique `fzip:` `@extra`).
//!   2. The `stickerSets` reply is filtered to **regular, installed, non-archived**
//!      packs and ordered as returned (deterministic). Archived packs, masks and
//!      custom-emoji sets are skipped.
//!   3. The host calls [`InstalledPacksCoordinator::select_pack`] to fetch
//!      `getStickerSet` for a chosen pack id; the `stickerSet` detail is mapped to
//!      ordered [`favorites::FavoritesEntry`] rows.
//!   4. `updateInstalledStickerSets` for the regular type marks the list dirty, so the
//!      next [`InstalledPacksCoordinator::poll`] re-issues a refresh.
//!
//! # Fail-closed / bounded
//!
//! * One in-flight list request and one in-flight detail request at most; each is
//!   correlated by a globally unique, monotonic `fzip:` token and carries a bounded
//!   time-to-live. A deadline pass or a TDLib `error` leaves the corresponding state
//!   `Error` while retaining any last successful data.
//! * A malformed `sticker` row is dropped (it never poisons the list). Unsupported /
//!   non-regular / archived sets are skipped. Nothing is mutated.
//! * Sticker metadata is produced by the shared [`favorites::parse_sticker`] mapper:
//!   a static WebP sticker's **original file id** is the primary display id, while an
//!   animated (TGS/WEBM) sticker falls back to its **static thumbnail** file id. File
//!   ids are exact TDLib numeric ids — never URLs or paths.
//!
//! The coordinator owns no connection and no renderer; the caller sends the JSON it
//! returns and feeds raw replies back to [`InstalledPacksCoordinator::handle`].

// Standalone deliverable: most host-facing accessors are not consumed until the lead
// wires the session lane. Keep the build warning-free in the meantime.
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::favorites::{self, FavoritesEntry, StickerFormat};

/// Monotonic `@extra` prefix dedicated to this coordinator. Distinct from `fz` /
/// `fzg` (filing) / `fzr` (resend) / `fzdt` (document transfer) / `fzpin` (pinned) /
/// `fzds` (drawer source) / `fzdp` (drawer autoplay) / `fzpreview`.
const EXTRA_PREFIX: &str = "fzip:";

/// Default time-to-live for one request before it is treated as an error.
const DEFAULT_TTL: Duration = Duration::from_secs(20);
const MAX_PACKS: usize = 512;
const MAX_STICKERS: usize = 512;
/// Upper bound on alternate emoji aliases kept per sticker (from `stickerSet.emojis`).
const MAX_EMOJI_ALIASES: usize = 8;

/// Process-global counter shared by every coordinator instance, so a new account
/// instance never reuses a token from an older one.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this installed-packs coordinator.
#[must_use]
pub fn is_installed_packs_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// The sticker-set child-type. Only `Regular` is shown; masks and custom-emoji sets
/// are skipped unless explicitly requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickerType {
    Regular,
    Mask,
    CustomEmoji,
    /// A future/unknown `StickerType` (kept for completeness; not listed).
    Other,
}

impl StickerType {
    /// Whether this is `stickerTypeRegular`.
    #[must_use]
    pub fn is_regular(self) -> bool {
        self == StickerType::Regular
    }

    /// Parse a TDLib `StickerType` `@type` string.
    fn from_type(value: &Value) -> StickerType {
        match value.get("@type").and_then(Value::as_str) {
            Some("stickerTypeRegular") => StickerType::Regular,
            Some("stickerTypeMask") => StickerType::Mask,
            Some("stickerTypeCustomEmoji") => StickerType::CustomEmoji,
            _ => StickerType::Other,
        }
    }
}

/// Lifecycle of the installed-list request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListStatus {
    /// No request issued yet.
    Idle,
    /// A `getInstalledStickerSets` request is in flight.
    Loading,
    /// The last request succeeded (`packs()` holds the validated, ordered list; it may
    /// be empty for an account with no installed regular packs).
    Ready,
    /// The last request failed or timed out; `packs()` still holds prior data.
    Error,
}

/// Lifecycle of the selected-pack detail request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailStatus {
    Idle,
    Loading,
    Ready,
    Error,
}

/// A single installed regular sticker pack (list-row view, from `stickerSetInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPack {
    /// The pack's numeric id (`stickerSetInfo.id`, int64).
    pub id: i64,
    pub title: String,
    /// The short set name (`stickerSetInfo.name`).
    pub name: String,
    /// Sticker format, inferred from the first cover sticker (a pack is normally
    /// uniform). `Other` when unknown.
    pub format: StickerFormat,
    pub is_official: bool,
    /// Number of stickers (`stickerSetInfo.size`).
    pub sticker_count: usize,
    /// Display metadata for the first cover sticker (static WebP original file id or
    /// animated thumbnail). `None` for an empty pack with no cover.
    pub cover: Option<FavoritesEntry>,
    /// A safe static raster file id from the pack's own `thumbnail` photo, used only
    /// when `cover` is absent. Exact numeric id, non-positive => `None`.
    pub thumbnail_file_id: Option<i64>,
}

/// The full sticker list of one installed pack (from `getStickerSet`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPackDetail {
    pub id: i64,
    pub title: String,
    pub name: String,
    pub is_official: bool,
    pub is_installed: bool,
    pub is_archived: bool,
    pub format: StickerFormat,
    /// Ordered sticker display metadata; malformed rows are dropped.
    pub stickers: Vec<FavoritesEntry>,
    /// Parallel to `stickers`: every positively-parsed, bounded alternate emoji alias for
    /// the sticker at the same index, from the pinned `stickerSet.emojis` vector. The
    /// sticker's own emoji (entry.emoji) is preserved for display/send; these aliases are
    /// used **only** for matching, so a primary emoji never hides a matching alias and the
    /// original emoji is never replaced. Kept length always equals `stickers.len()` (built
    /// in the same loop, so a skipped/malformed sticker never mis-aligns an alias).
    pub sticker_emoji_aliases: Vec<Vec<String>>,
}

/// Configuration for an [`InstalledPacksCoordinator`].
#[derive(Debug, Clone)]
pub struct InstalledPacksConfig {
    /// Time-to-live for one request before it is treated as an error.
    pub ttl: Duration,
}

impl Default for InstalledPacksConfig {
    fn default() -> Self {
        Self { ttl: DEFAULT_TTL }
    }
}

/// One correlated request in flight.
#[derive(Debug)]
struct Pending {
    extra: String,
    deadline: Instant,
}

impl Pending {
    fn expired(&self, now: Instant) -> bool {
        self.deadline <= now
    }
}

/// The account's installed sticker-pack view (read-only, no mutation).
pub struct InstalledPacksCoordinator {
    ttl: Duration,
    list_status: ListStatus,
    list_packs: Vec<InstalledPack>,
    list_error: Option<String>,
    list_pending: Option<Pending>,
    detail_status: DetailStatus,
    detail: Option<InstalledPackDetail>,
    detail_pack_id: Option<i64>,
    detail_error: Option<String>,
    detail_pending: Option<Pending>,
    /// A regular `updateInstalledStickerSets` arrived since the last list refresh.
    dirty: bool,
}

impl InstalledPacksCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(InstalledPacksConfig::default())
    }

    /// Builds a coordinator with an explicit configuration.
    #[must_use]
    pub fn with_config(config: InstalledPacksConfig) -> Self {
        Self {
            ttl: config.ttl,
            list_status: ListStatus::Idle,
            list_packs: Vec::new(),
            list_error: None,
            list_pending: None,
            detail_status: DetailStatus::Idle,
            detail: None,
            detail_pack_id: None,
            detail_error: None,
            detail_pending: None,
            dirty: false,
        }
    }

    // ------------------------------------------------------------- list

    /// (Re)loads the ordered installed regular sticker-pack list. Returns the
    /// `getInstalledStickerSets` JSON to send, or `None` when a list request is already
    /// in flight (no duplicate). Clears the dirty flag.
    pub fn refresh(&mut self, now: Instant) -> Option<String> {
        if self.list_pending.is_some() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        self.list_status = ListStatus::Loading;
        self.list_error = None;
        self.list_pending = Some(Pending {
            extra: extra.clone(),
            deadline: now + self.ttl,
        });
        self.dirty = false;
        Some(get_installed_sticker_sets_json(&extra))
    }

    /// Lifecycle of the installed-list state.
    #[must_use]
    pub fn list_status(&self) -> ListStatus {
        self.list_status
    }

    /// The validated, ordered installed regular packs. Empty until the first success.
    #[must_use]
    pub fn packs(&self) -> &[InstalledPack] {
        &self.list_packs
    }

    /// Whether the list is `Ready` and holds no packs (a clean "no installed packs").
    #[must_use]
    pub fn is_list_empty(&self) -> bool {
        self.list_status == ListStatus::Ready && self.list_packs.is_empty()
    }

    /// The last list error note, if any.
    #[must_use]
    pub fn list_error(&self) -> Option<&str> {
        self.list_error.as_deref()
    }

    // ------------------------------------------------------------- detail

    /// Requests the sticker detail for `pack_id`. Replaces any in-flight detail request
    /// (a new selection cancels the old lookup). Returns the `getStickerSet` JSON to
    /// send, or `None` when a token could not be allocated.
    pub fn select_pack(&mut self, pack_id: i64, now: Instant) -> Option<String> {
        // TDLib `StickerSetId` is a signed int64: only 0 is the "invalid" sentinel
        // (`is_valid() == (id != 0)`), so negative ids are legitimate pack ids.
        if pack_id == 0 {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        if self.detail_pack_id != Some(pack_id) {
            self.detail = None;
        }
        self.detail_status = DetailStatus::Loading;
        self.detail_error = None;
        self.detail_pack_id = Some(pack_id);
        self.detail_pending = Some(Pending {
            extra: extra.clone(),
            deadline: now + self.ttl,
        });
        Some(get_sticker_set_json(&extra, pack_id))
    }

    /// Lifecycle of the selected-pack detail state.
    #[must_use]
    pub fn detail_status(&self) -> DetailStatus {
        self.detail_status
    }

    /// The last validated detail for the selected pack, if any.
    #[must_use]
    pub fn detail(&self) -> Option<&InstalledPackDetail> {
        self.detail.as_ref()
    }

    /// The currently selected pack id, if any.
    #[must_use]
    pub fn selected_pack_id(&self) -> Option<i64> {
        self.detail_pack_id
    }

    /// The last detail error note, if any.
    #[must_use]
    pub fn detail_error(&self) -> Option<&str> {
        self.detail_error.as_deref()
    }

    // ------------------------------------------------------------- updates / lifecycle

    /// Handles an `updateInstalledStickerSets` push. Returns `true` when it concerns
    /// **regular** packs (so the cached list is now stale and should be refreshed).
    pub fn on_update(&mut self, sticker_type: &str, _set_ids: &[i64]) -> bool {
        let regular = sticker_type == "stickerTypeRegular";
        if regular {
            self.dirty = true;
        }
        regular
    }

    /// Routes a parsed installed-set update or a correlated request response.
    /// Updates invalidate the list; the next visible poll asks TDLib for the
    /// ordered list rather than trusting an uncorrelated ID snapshot.
    pub fn handle_event(&mut self, value: &Value, now: Instant) -> Vec<String> {
        if value.get("@type").and_then(Value::as_str) == Some("updateInstalledStickerSets") {
            if let Some(kind) = value.pointer("/sticker_type/@type").and_then(Value::as_str) {
                self.on_update(kind, &[]);
            }
            return Vec::new();
        }
        self.handle(value, now)
    }

    /// Whether a regular-type update has made the cached list stale.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Processes one reply. Only correlates to an exact pending `fzip:` `@extra`; a
    /// foreign/stale reply is ignored. Returns any follow-up JSON to send (normally
    /// none).
    pub fn handle(&mut self, value: &Value, now: Instant) -> Vec<String> {
        let Some(extra) = value
            .get("@extra")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Vec::new();
        };
        if let Some(pending) = self.list_pending.as_ref()
            && pending.extra == extra
        {
            let pending = self.list_pending.take().expect("checked above");
            return self.on_list_reply(value, now, pending);
        }
        if let Some(pending) = self.detail_pending.as_ref()
            && pending.extra == extra
        {
            let pending = self.detail_pending.take().expect("checked above");
            return self.on_detail_reply(value, now, pending);
        }
        Vec::new()
    }

    /// Called each frame. Reaps any request whose deadline passed (leaving the
    /// corresponding state `Error`, retaining last data) and, if a regular-type update
    /// made the list stale while no list request is in flight, issues a refresh.
    /// Returns any JSON to send.
    pub fn poll(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        self.expire(now);
        if self.dirty
            && self.list_pending.is_none()
            && let Some(json) = self.refresh(now)
        {
            out.push(json);
        }
        out
    }

    /// Reaps any in-flight request whose deadline passed, leaving the corresponding
    /// state `Error` (prior data is retained). Returns whether anything was reaped.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut reaped = false;
        if self.list_pending.as_ref().is_some_and(|p| p.expired(now)) {
            self.list_pending = None;
            self.list_status = ListStatus::Error;
            self.list_error = Some("Installed sticker packs request timed out.".into());
            reaped = true;
        }
        if self.detail_pending.as_ref().is_some_and(|p| p.expired(now)) {
            self.detail_pending = None;
            self.detail_status = DetailStatus::Error;
            self.detail_error = Some("Sticker pack detail request timed out.".into());
            reaped = true;
        }
        reaped
    }

    /// Clears all state and resets the coordinator (account/auth change). The global
    /// `@extra` counter is preserved.
    pub fn reset(&mut self) {
        self.list_status = ListStatus::Idle;
        self.list_packs = Vec::new();
        self.list_error = None;
        self.list_pending = None;
        self.detail_status = DetailStatus::Idle;
        self.detail = None;
        self.detail_pack_id = None;
        self.detail_error = None;
        self.detail_pending = None;
        self.dirty = false;
    }

    /// Earliest outstanding deadline, for scheduling a repaint/expire.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.list_pending.as_ref().map(|p| p.deadline),
            self.detail_pending.as_ref().map(|p| p.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether any request is in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.list_pending.is_some() || self.detail_pending.is_some()
    }

    // -------------------------------------------------------------- internals

    fn on_list_reply(&mut self, value: &Value, now: Instant, pending: Pending) -> Vec<String> {
        if pending.expired(now) {
            self.list_status = ListStatus::Error;
            self.list_error = Some("Installed sticker packs request timed out.".into());
            return Vec::new();
        }
        match value.get("@type").and_then(Value::as_str) {
            Some("stickerSets") => match parse_installed_sets(value) {
                Some(packs) => {
                    if self
                        .detail_pack_id
                        .is_some_and(|id| !packs.iter().any(|p| p.id == id))
                    {
                        self.detail_pending = None;
                        self.detail_pack_id = None;
                        self.detail = None;
                        self.detail_status = DetailStatus::Idle;
                        self.detail_error = None;
                    }
                    self.list_status = ListStatus::Ready;
                    self.list_packs = packs;
                    self.list_error = None;
                }
                None => {
                    self.list_status = ListStatus::Error;
                    self.list_error = Some("Unexpected installed-sticker-packs reply.".into());
                }
            },
            Some("error") => {
                self.list_status = ListStatus::Error;
                self.list_error = Some(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Installed sticker packs failed.")
                        .to_string(),
                );
            }
            _ => {
                self.list_status = ListStatus::Error;
                self.list_error = Some("Unexpected installed-sticker-packs reply.".into());
            }
        }
        Vec::new()
    }

    fn on_detail_reply(&mut self, value: &Value, now: Instant, pending: Pending) -> Vec<String> {
        if pending.expired(now) {
            self.detail_status = DetailStatus::Error;
            self.detail_error = Some("Sticker pack detail request timed out.".into());
            return Vec::new();
        }
        let wanted = self.detail_pack_id.unwrap_or_default();
        match value.get("@type").and_then(Value::as_str) {
            Some("stickerSet") => match build_detail(value) {
                Some(detail) if detail.id == wanted => {
                    self.detail_status = DetailStatus::Ready;
                    self.detail = Some(detail);
                    self.detail_error = None;
                }
                _ => {
                    self.detail_status = DetailStatus::Error;
                    self.detail_error = Some("Sticker pack detail did not match.".into());
                }
            },
            Some("error") => {
                self.detail_status = DetailStatus::Error;
                self.detail_error = Some(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Sticker pack detail failed.")
                        .to_string(),
                );
            }
            _ => {
                self.detail_status = DetailStatus::Error;
                self.detail_error = Some("Unexpected sticker-pack detail reply.".into());
            }
        }
        Vec::new()
    }
}

impl Default for InstalledPacksCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- parsing helpers

/// Build and order the installed regular packs from a `stickerSets` reply, skipping
/// non-regular, non-installed, and archived sets. Returns `None` when the envelope is
/// unusable; an empty (but valid) set returns `Some(vec![])`.
fn parse_installed_sets(value: &Value) -> Option<Vec<InstalledPack>> {
    if value.get("@type").and_then(Value::as_str) != Some("stickerSets") {
        return None;
    }
    let sets = value.get("sets")?.as_array()?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for set in sets.iter().take(MAX_PACKS) {
        if is_installed_regular(set)
            && let Some(pack) = build_pack(set)
            && seen.insert(pack.id)
        {
            out.push(pack);
        }
    }
    Some(out)
}

/// Whether a `stickerSetInfo` / `stickerSet` object is a regular sticker set.
fn is_regular(set: &Value) -> bool {
    set.pointer("/sticker_type/@type").and_then(Value::as_str) == Some("stickerTypeRegular")
}

/// Whether a set is a regular sticker set (used by the writable packs lane, which
/// reason about archived/non-installed regular packs too).
#[allow(dead_code)]
pub(crate) fn sticker_set_is_regular(set: &Value) -> bool {
    is_regular(set)
}

fn is_installed_regular(set: &Value) -> bool {
    is_regular(set)
        && bool_field(set, "is_installed")
        && set.get("is_archived").and_then(Value::as_bool) == Some(false)
}

/// Build a list-row pack from a `stickerSetInfo`, or `None` when the identity is
/// unusable. Only called after regular/installed/not-archived filtering.
fn build_pack(set: &Value) -> Option<InstalledPack> {
    build_pack_row_inner(set)
}

/// Public (crate-internal) list-row builder for the writable packs lane: reuses
/// [`build_pack`] semantics for any `stickerSetInfo` (archived / non-installed rows too).
#[allow(dead_code)]
pub(crate) fn build_pack_row(set: &Value) -> Option<InstalledPack> {
    build_pack_row_inner(set)
}

fn build_pack_row_inner(set: &Value) -> Option<InstalledPack> {
    let id = as_i64(set, "id")?;
    // TDLib `StickerSetId` is a signed int64: only the 0 sentinel is invalid, so a
    // negative id is a legitimate pack and must be kept.
    if id == 0 {
        return None;
    }
    let title = set
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = set
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_official = bool_field(set, "is_official");
    let size = set.get("size").and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
    let cover = first_cover(set);
    let format = cover
        .as_ref()
        .and_then(|c| c.format)
        .unwrap_or(StickerFormat::Other);
    let thumbnail_file_id = static_raster_thumbnail(set.get("thumbnail"));
    Some(InstalledPack {
        id,
        title,
        name,
        format,
        is_official,
        sticker_count: size,
        cover,
        thumbnail_file_id,
    })
}

/// The first cover sticker that maps to valid display metadata, in pack order.
fn first_cover(set: &Value) -> Option<FavoritesEntry> {
    let covers = set.get("covers")?.as_array()?;
    covers
        .iter()
        .take(MAX_STICKERS)
        .find_map(favorites::parse_sticker)
}

/// Build the full detail for a `stickerSet` reply (regular set of stickers), or `None`
/// when the identity is unusable. Unlike the list filter, this accepts non-installed /
/// archived **regular** packs too (so a "View pack" preview can show an uninstalled
/// pack and offer Install). Stickers that fail to map are dropped.
fn build_detail(set: &Value) -> Option<InstalledPackDetail> {
    // A regular sticker set only; `is_installed` / `is_archived` are read from the
    // object so a non-installed or archived pack still previews correctly.
    if !is_regular(set) {
        return None;
    }
    let id = as_i64(set, "id")?;
    let title = set
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = set
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_official = bool_field(set, "is_official");
    let is_installed = bool_field(set, "is_installed");
    let is_archived = bool_field(set, "is_archived");
    // TDLib exposes a parallel `emojis:vector<emojis>` alongside `stickers`. We keep the
    // *original* sticker index so skipping a malformed sticker never mis-aligns an
    // alternate emoji (never zip against a prefiltered list). The sticker's own emoji is
    // preserved verbatim for display/send; the parallel aliases are collected separately
    // and used only for matching, so a primary emoji never hides a matching alias.
    let stickers_val = set.get("stickers")?.as_array()?;
    let emojis_val = set.get("emojis").and_then(Value::as_array);
    let mut stickers = Vec::with_capacity(stickers_val.len().min(MAX_STICKERS));
    let mut sticker_emoji_aliases = Vec::with_capacity(stickers_val.len().min(MAX_STICKERS));
    for (i, item) in stickers_val.iter().take(MAX_STICKERS).enumerate() {
        // The sticker's own emoji is preserved verbatim (display/send); the parallel
        // aliases are only for matching.
        let Some(entry) = favorites::parse_sticker(item) else {
            continue;
        };
        sticker_emoji_aliases.push(parallel_emoji_aliases(emojis_val, i));
        stickers.push(entry);
    }
    let format = stickers
        .first()
        .and_then(|s| s.format)
        .unwrap_or(StickerFormat::Other);
    Some(InstalledPackDetail {
        id,
        title,
        name,
        is_official,
        is_installed,
        is_archived,
        format,
        stickers,
        sticker_emoji_aliases,
    })
}

/// Public (crate-internal) `stickerSet` detail parser for the writable packs lane: builds
/// a full [`InstalledPackDetail`] from a `getStickerSet` / `searchStickerSet` reply,
/// including non-installed / archived regular packs.
#[allow(dead_code)]
pub(crate) fn parse_sticker_set(value: &Value) -> Option<InstalledPackDetail> {
    build_detail(value)
}

/// A trusted static raster thumbnail file id from a TDLib `thumbnail` object
/// (JPEG/PNG/WebP only, positive id), mirroring the favorites policy.
fn static_raster_thumbnail(thumb: Option<&Value>) -> Option<i64> {
    let thumb = thumb?;
    if thumb.get("@type").and_then(Value::as_str) != Some("thumbnail") {
        return None;
    }
    let fmt = thumb.get("format")?;
    if !matches!(
        fmt.get("@type").and_then(Value::as_str),
        Some("thumbnailFormatJpeg" | "thumbnailFormatPng" | "thumbnailFormatWebp")
    ) {
        return None;
    }
    let width = thumb.get("width")?.as_i64()?;
    let height = thumb.get("height")?.as_i64()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let id = thumb.pointer("/file/id")?.as_i64()?;
    (id > 0).then_some(id)
}

/// Every positively-parsed, bounded alternate emoji alias for sticker `index`, from the
/// parallel `stickerSet.emojis` vector. TDLib models each slot as an `Emojis` object
/// (`{ "emojis": ["…"] }`), but we also accept a bare string for safety. Aliases are
/// bounded per sticker (never a giant list), keyed by the *original* sticker index so
/// they stay correct even when malformed stickers are dropped above.
fn parallel_emoji_aliases(emojis: Option<&Vec<Value>>, index: usize) -> Vec<String> {
    let Some(slot) = emojis.and_then(|e| e.get(index)) else {
        return Vec::new();
    };
    let strings: Vec<&str> = if let Some(s) = slot.as_str() {
        vec![s]
    } else if let Some(list) = slot.get("emojis").and_then(Value::as_array) {
        list.iter()
            .take(MAX_EMOJI_ALIASES)
            .filter_map(Value::as_str)
            .collect()
    } else {
        Vec::new()
    };
    strings
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Reads an int64 field that TDLib may serialize as either a JSON number or a decimal
/// string.
fn as_i64(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Reads a boolean field, defaulting to `false` on absence/mistype (fail closed).
fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

// ---------------------------------------------------------------- request builders

fn get_installed_sticker_sets_json(extra: &str) -> String {
    serde_json::json!({
        "@type": "getInstalledStickerSets",
        "@extra": extra,
        "sticker_type": { "@type": "stickerTypeRegular" },
    })
    .to_string()
}

fn get_sticker_set_json(extra: &str, set_id: i64) -> String {
    // int64 is sent as a decimal string to avoid JSON number precision loss.
    serde_json::json!({
        "@type": "getStickerSet",
        "@extra": extra,
        "set_id": set_id.to_string(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn sticker(uid: &str, format: &str, file_id: i64, thumb: bool) -> Value {
        if thumb {
            json!({
                "@type": "sticker",
                "width": 512, "height": 512, "emoji": "😀",
                "format": { "@type": format },
                "sticker": {
                    "@type": "file", "id": file_id,
                    "remote": { "@type": "remoteFile", "id": format!("r-{uid}"), "unique_id": uid },
                },
                "thumbnail": {
                    "@type": "thumbnail",
                    "format": { "@type": "thumbnailFormatWebp" },
                    "width": 128, "height": 128,
                    "file": { "@type": "file", "id": file_id + 1000, "size": 1 },
                },
            })
        } else {
            json!({
                "@type": "sticker",
                "width": 512, "height": 512, "emoji": "😀",
                "format": { "@type": format },
                "sticker": {
                    "@type": "file", "id": file_id,
                    "remote": { "@type": "remoteFile", "id": format!("r-{uid}"), "unique_id": uid },
                },
            })
        }
    }

    fn set_info(
        id: &str,
        installed: bool,
        archived: bool,
        sticker_type: &str,
        covers: Vec<Value>,
    ) -> Value {
        json!({
            "@type": "stickerSetInfo",
            "id": id, "title": "Pack", "name": "pack",
            "is_installed": installed, "is_archived": archived, "is_official": false,
            "sticker_type": { "@type": sticker_type },
            "size": covers.len(),
            "covers": covers,
        })
    }

    fn list_reply(extra: &str, sets: Vec<Value>) -> Value {
        json!({ "@type": "stickerSets", "@extra": extra, "total_count": sets.len(), "sets": sets })
    }

    fn extras_of_request(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    #[test]
    fn is_installed_packs_extra_prefix() {
        assert!(is_installed_packs_extra("fzip:0"));
        assert!(is_installed_packs_extra("fzip:123"));
        assert!(!is_installed_packs_extra("fzip:"));
        assert!(!is_installed_packs_extra("fzip:a"));
        assert!(!is_installed_packs_extra("fzg:1"));
        assert!(!is_installed_packs_extra("fzpreview:0"));
    }

    #[test]
    fn signed_pack_id_keeps_negatives_and_rejects_only_zero() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        // A negative StickerSetId is a legitimate pack id (int64 is_valid != 0).
        let json = c.refresh(now).expect("refresh request");
        let extra = extras_of_request(&json);
        let reply = list_reply(
            &extra,
            vec![
                set_info("-5", true, false, "stickerTypeRegular", vec![]),
                set_info("0", true, false, "stickerTypeRegular", vec![]),
            ],
        );
        c.handle(&reply, now);
        assert_eq!(c.list_status(), ListStatus::Ready);
        let packs = c.packs();
        assert_eq!(packs.len(), 1, "only the negative-id pack is kept");
        assert_eq!(packs[0].id, -5, "negative pack ids are preserved");
        // Selecting the negative id must issue a request (only 0 is rejected).
        let sel = c.select_pack(-5, now).expect("select negative-id pack");
        let v: Value = serde_json::from_str(&sel).unwrap();
        assert_eq!(v["set_id"], "-5");
        // Selecting the sentinel id 0 is rejected.
        assert!(c.select_pack(0, now).is_none());
    }

    #[test]
    fn refresh_emits_regular_request_and_skips_archived_nonregular() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let json = c.refresh(now).expect("refresh request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getInstalledStickerSets");
        assert_eq!(v["sticker_type"]["@type"], "stickerTypeRegular");
        assert!(is_installed_packs_extra(v["@extra"].as_str().unwrap()));
        assert_eq!(c.list_status(), ListStatus::Loading);

        let extra = extras_of_request(&json);
        let reply = list_reply(
            &extra,
            vec![
                // Regular, installed, not archived -> kept.
                set_info(
                    "1",
                    true,
                    false,
                    "stickerTypeRegular",
                    vec![
                        sticker("u1", "stickerFormatWebp", 7, false),
                        sticker("u1b", "stickerFormatWebp", 8, false),
                    ],
                ),
                // Mask -> skipped.
                set_info(
                    "2",
                    true,
                    false,
                    "stickerTypeMask",
                    vec![sticker("u2", "stickerFormatWebp", 9, false)],
                ),
                // Custom emoji -> skipped.
                set_info("3", true, false, "stickerTypeCustomEmoji", vec![]),
                // Regular but archived -> skipped.
                set_info("4", true, true, "stickerTypeRegular", vec![]),
                // Regular but not installed -> skipped.
                set_info("5", false, false, "stickerTypeRegular", vec![]),
            ],
        );
        c.handle(&reply, now);

        assert_eq!(c.list_status(), ListStatus::Ready);
        assert!(!c.is_list_empty());
        let packs = c.packs();
        assert_eq!(
            packs.len(),
            1,
            "only the regular installed non-archived pack"
        );
        assert_eq!(packs[0].id, 1);
        assert_eq!(packs[0].sticker_count, 2);
        // Static WebP cover maps to its original file id (primary).
        assert_eq!(packs[0].cover.as_ref().unwrap().file_id, 7);
        assert_eq!(packs[0].cover.as_ref().unwrap().display_file_id, Some(7));
        assert_eq!(packs[0].format, StickerFormat::Webp);
    }

    #[test]
    fn empty_list_is_ready_and_empty() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let json = c.refresh(now).unwrap();
        let extra = extras_of_request(&json);
        c.handle(&list_reply(&extra, vec![]), now);
        assert_eq!(c.list_status(), ListStatus::Ready);
        assert!(c.is_list_empty());
        assert!(c.packs().is_empty());
    }

    #[test]
    fn refreshed_list_cancels_detail_of_removed_pack() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let initial = extras_of_request(&c.refresh(now).unwrap());
        c.handle(
            &list_reply(
                &initial,
                vec![set_info("5", true, false, "stickerTypeRegular", vec![])],
            ),
            now,
        );
        let stale = extras_of_request(&c.select_pack(5, now).unwrap());
        let refreshed = extras_of_request(&c.refresh(now).unwrap());
        c.handle(&list_reply(&refreshed, vec![]), now);
        c.handle(&json!({"@type":"error","@extra":stale}), now);
        assert_eq!(c.selected_pack_id(), None);
        assert_eq!(c.detail_status(), DetailStatus::Idle);
        assert!(c.detail().is_none());
    }

    #[test]
    fn select_pack_fetches_detail_and_maps_static_webp_primary() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        let json = c.select_pack(5, now).expect("select request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getStickerSet");
        assert_eq!(v["set_id"], "5", "int64 sent as string");

        let extra = extras_of_request(&json);
        let detail = json!({
            "@type": "stickerSet", "@extra": extra,
            "id": "5", "title": "Pack A", "name": "pack_a",
            "is_installed": true, "is_archived": false, "is_official": false,
            "sticker_type": { "@type": "stickerTypeRegular" },
            "stickers": [
                sticker("s1", "stickerFormatWebp", 11, false),
                sticker("s2", "stickerFormatTgs", 22, true),
            ],
            "emojis": [],
        });
        c.handle(&detail, now);

        assert_eq!(c.detail_status(), DetailStatus::Ready);
        let d = c.detail().expect("detail");
        assert_eq!(d.id, 5);
        assert_eq!(d.stickers.len(), 2);
        // Static WebP primary: the original file id is the trusted display id.
        assert_eq!(d.stickers[0].file_id, 11);
        assert_eq!(d.stickers[0].display_file_id, Some(11));
        assert_eq!(d.stickers[0].format, Some(StickerFormat::Webp));
    }

    #[test]
    fn animated_sticker_uses_static_thumbnail_not_original() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        let json = c.select_pack(5, now).unwrap();
        let extra = extras_of_request(&json);
        let detail = json!({
            "@type": "stickerSet", "@extra": extra,
            "id": "5", "title": "P", "name": "p",
            "is_installed": true, "is_archived": false, "is_official": false,
            "sticker_type": { "@type": "stickerTypeRegular" },
            "stickers": [ sticker("a1", "stickerFormatWebm", 33, true) ],
            "emojis": [],
        });
        c.handle(&detail, now);
        let d = c.detail().expect("detail");
        // Animated WebM uses the static thumbnail id for display, not the media file id.
        assert_eq!(d.stickers[0].file_id, 33);
        assert_eq!(d.stickers[0].display_file_id, Some(33 + 1000));
        assert_eq!(d.stickers[0].format, Some(StickerFormat::Webm));
    }

    #[test]
    fn parallel_emojis_fall_back_by_sticker_index_even_when_skipping() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        let json = c.select_pack(5, now).unwrap();
        let extra = extras_of_request(&json);
        // Index 0 is malformed (no remote unique_id) and is dropped.
        let bad = json!({
            "@type":"sticker","width":10,"height":10,"emoji":"",
            "format":{"@type":"stickerFormatWebp"},
            "sticker":{"@type":"file","id":1},
        });
        // Index 1 is valid but has no own emoji; it must fall back to the parallel
        // `emojis` slot at the SAME original index (1), never the prefiltered index 0.
        let no_emoji = json!({
            "@type":"sticker","width":512,"height":512,"emoji":"",
            "format":{"@type":"stickerFormatWebp"},
            "sticker":{
                "@type":"file","id":2,
                "remote":{"@type":"remoteFile","id":"r-a","unique_id":"u-a"},
            },
        });
        let detail = json!({
            "@type":"stickerSet","@extra":extra,
            "id":"5","title":"P","name":"p",
            "is_installed":true,"is_archived":false,"is_official":false,
            "sticker_type":{"@type":"stickerTypeRegular"},
            "stickers":[bad, no_emoji],
            "emojis":[
                {"@type":"emojis","emojis":["😀"]},
                {"@type":"emojis","emojis":["👍"]},
            ],
        });
        c.handle(&detail, now);
        let d = c.detail().expect("detail");
        assert_eq!(d.stickers.len(), 1, "the malformed sticker is dropped");
        // Alignment: the alias list is parallel to the kept stickers, so index 0 in the
        // kept list corresponds to the kept sticker (original index 1), and must carry
        // emojis[1] ("👍"), never emojis[0] (which would happen if the list were zipped
        // against the prefiltered/kept list).
        assert_eq!(d.sticker_emoji_aliases.len(), d.stickers.len());
        assert_eq!(d.stickers[0].unique_id, "u-a");
        // The sticker's own emoji is preserved verbatim (None here); the alias is only
        // for matching and is never written into the display/send emoji.
        assert_eq!(d.stickers[0].emoji, None);
        assert_eq!(
            d.sticker_emoji_aliases[0].as_slice(),
            ["👍"],
            "must alias emojis[1] (original index), not emojis[0]"
        );
    }

    #[test]
    fn malformed_sticker_is_dropped_without_poisoning_list() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        // Select pack 5 before feeding its detail reply (the detail is id-matched).
        let select_json = c.select_pack(5, now).expect("select request");
        let extra = extras_of_request(&select_json);
        // A sticker with no remote unique_id is malformed and must be dropped.
        let bad = json!({
            "@type": "sticker", "width": 10, "height": 10, "emoji": "",
            "format": { "@type": "stickerFormatWebp" },
            "sticker": { "@type": "file", "id": 1 },
        });
        let detail_reply = json!({
            "@type": "stickerSet", "@extra": extra,
            "id": "5", "title": "P", "name": "p",
            "is_installed": true, "is_archived": false, "is_official": false,
            "sticker_type": { "@type": "stickerTypeRegular" },
            "stickers": [ bad, sticker("ok", "stickerFormatWebp", 2, false) ],
            "emojis": [],
        });
        c.handle(&detail_reply, now);
        assert_eq!(c.detail_status(), DetailStatus::Ready);
        assert_eq!(c.detail().unwrap().stickers.len(), 1);
    }

    #[test]
    fn update_regular_marks_dirty_and_poll_refreshes() {
        let mut c = InstalledPacksCoordinator::new();
        // Non-regular updates do not dirty the list.
        assert!(!c.on_update("stickerTypeMask", &[1, 2]));
        assert!(!c.is_dirty());
        // A regular update dirties the list.
        assert!(c.on_update("stickerTypeRegular", &[1, 2]));
        assert!(c.is_dirty());

        let now = Instant::now();
        let reqs = c.poll(now);
        assert_eq!(reqs.len(), 1, "a dirty list must be refreshed on poll");
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(v["@type"], "getInstalledStickerSets");
        assert!(!c.is_dirty(), "the refresh clears the dirty flag");
    }

    #[test]
    fn error_reply_sets_error_but_retains_last_data() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let json = c.refresh(now).unwrap();
        let extra = extras_of_request(&json);
        // First a good load.
        c.handle(
            &list_reply(
                &extra,
                vec![set_info(
                    "1",
                    true,
                    false,
                    "stickerTypeRegular",
                    vec![sticker("u1", "stickerFormatWebp", 7, false)],
                )],
            ),
            now,
        );
        assert_eq!(c.packs().len(), 1);

        // A later refresh errors; prior packs are retained.
        let json2 = c.refresh(now).unwrap();
        let extra2 = extras_of_request(&json2);
        let err = json!({"@type":"error","@extra":extra2,"code":400,"message":"boom"});
        c.handle(&err, now);
        assert_eq!(c.list_status(), ListStatus::Error);
        assert_eq!(c.list_error(), Some("boom"));
        assert_eq!(c.packs().len(), 1, "last good data retained");
    }

    #[test]
    fn deadline_expiry_sets_error() {
        let mut c = InstalledPacksCoordinator::with_config(InstalledPacksConfig {
            ttl: Duration::from_secs(1),
        });
        let now = Instant::now();
        let _ = c.refresh(now);
        assert_eq!(c.list_status(), ListStatus::Loading);
        let late = now + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(c.list_status(), ListStatus::Error);
        assert!(c.list_error().is_some());
    }

    #[test]
    fn reset_clears_state_and_dirty() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        c.on_update("stickerTypeRegular", &[]);
        c.reset();
        assert_eq!(c.list_status(), ListStatus::Idle);
        assert_eq!(c.detail_status(), DetailStatus::Idle);
        assert!(c.packs().is_empty());
        assert!(c.detail().is_none());
        assert!(!c.is_dirty());
        assert!(!c.is_busy());
        assert!(c.next_deadline().is_none());
    }

    #[test]
    fn stale_foreign_reply_is_ignored() {
        let mut c = InstalledPacksCoordinator::new();
        let now = Instant::now();
        let _ = c.refresh(now);
        assert_eq!(c.list_status(), ListStatus::Loading);
        // A reply with an unrelated extra is ignored; state stays Loading.
        let foreign = list_reply("fzip:999", vec![]);
        c.handle(&foreign, now);
        assert_eq!(c.list_status(), ListStatus::Loading);
    }
}
