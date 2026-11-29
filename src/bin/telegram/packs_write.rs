//! Bounded, typed **write** coordinator for the account's installed regular sticker
//! packs: install / archive / uninstall / reorder, the archived-packs list, and a
//! one-off pack preview (used by a "View pack" action).
//!
//! This is the writable complement to [`super::installed_packs`]: it never renders and
//! never holds the authoritative installed order. It only *requests* TDLib mutations
//! and tracks the one in-flight mutation per pack. The authoritative installed order
//! always comes from the read-only [`super::installed_packs`] coordinator, which is
//! refreshed after `updateInstalledStickerSets` — so there is **no optimistic
//! mutation**: the UI reflects a change only after TDLib returns `Ok` *and* the
//! read-only list is re-fetched.
//!
//! # Lifecycle
//!   * [`install`](PacksWriteCoordinator::install) /
//!     [`archive`](PacksWriteCoordinator::archive) /
//!     [`uninstall`](PacksWriteCoordinator::uninstall) each emit a correlated
//!     `changeStickerSet`. One in-flight mutation per `set_id`; a second request for
//!     the same set returns `None`.
//!   * [`reorder`](PacksWriteCoordinator::reorder) emits `reorderInstalledStickerSets`
//!     with the **full current order** (the host passes every installed set id), one at
//!     a time.
//!   * [`load_archived`](PacksWriteCoordinator::load_archived) issues a paged
//!     `getArchivedStickerSets`. The host continues paging by passing the last set id
//!     as the next `offset_sticker_set_id` (0 for the first page).
//!   * [`preview`](PacksWriteCoordinator::preview) / [`search_preview`](PacksWriteCoordinator::search_preview)
//!     issue `getStickerSet` / `searchStickerSet` for a "View pack" preview.
//!
//! Replies are correlated by a globally unique monotonic `fzx:` `@extra` token. An `ok`
//! frees the slot; an `error` or deadline pass frees it too and records a generic note.
//! Nothing here mutates the cached list; the `updateInstalledStickerSets` push makes the
//! read-only list stale and the host re-fetches.
//!
//! Pinned schema (see `td_api.tl`):
//!   * `changeStickerSet set_id:int64 is_installed:Bool is_archived:Bool = Ok;`
//!   * `reorderInstalledStickerSets sticker_type:StickerType sticker_set_ids:vector<int64> = Ok;`
//!   * `getArchivedStickerSets sticker_type:StickerType offset_sticker_set_id:int64 limit:int32 = StickerSets;`
//!   * `getStickerSet set_id:int64 = StickerSet;`
//!   * `searchStickerSet name:string ignore_cache:Bool = StickerSet;`

// Standalone deliverable: most host-facing mutators are not consumed until the session
// lane is fully wired. Keep the build warning-free in the meantime.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::installed_packs::{
    self, InstalledPack, InstalledPackDetail, build_pack_row, sticker_set_is_regular,
};

/// Monotonic `@extra` prefix dedicated to this write coordinator. Kept distinct from
/// every existing lane prefix and never a prefix of, nor prefixed by, any of them.
const EXTRA_PREFIX: &str = "fzx";

/// Default TTL for one mutation before it is treated as denied/expired.
const DEFAULT_TTL: Duration = Duration::from_secs(30);
const DEFAULT_ARCHIVED_LIMIT: usize = 32;
const MAX_ARCHIVED: usize = 512;

/// Process-global counter shared by every instance, so a new account never reuses a
/// token from an older one.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this installed-packs write coordinator.
#[must_use]
pub fn is_packs_write_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        let suffix = suffix.strip_prefix(':').unwrap_or(suffix);
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// Lifecycle of the archived-packs list fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchivedStatus {
    /// No fetch issued yet.
    Idle,
    /// A `getArchivedStickerSets` request is in flight.
    Loading,
    /// The last fetch succeeded (`archived()` holds the validated rows).
    Ready,
    /// The last fetch failed or timed out; prior rows are retained.
    Error,
}

/// The direction of a `changeStickerSet` mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeAction {
    Install,
    Archive,
    Uninstall,
}

/// A correlated mutation or fetch in flight.
#[derive(Debug, Clone)]
enum Pending {
    Change { set_id: i64 },
    Reorder,
    Archived { offset: i64 },
    Preview,
}

#[derive(Debug, Clone)]
struct PendingSlot {
    extra: String,
    deadline: Instant,
    kind: Pending,
}

/// The outcome of feeding one raw reply to [`PacksWriteCoordinator::handle_reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacksWriteReply {
    /// A `changeStickerSet` mutation completed (`ok`).
    Changed { set_id: i64 },
    /// A `reorderInstalledStickerSets` completed (`ok`).
    Reordered,
    /// An archived-list reply was applied (state is published).
    Archived,
    /// A preview (`getStickerSet` / `searchStickerSet`) reply was applied.
    Preview,
    /// A mutation/fetch failed (an `error`, an unexpected reply, or a deadline pass).
    /// `set_id` is `Some` only for a `changeStickerSet` failure. `note` is generic.
    Denied { set_id: Option<i64>, note: String },
    /// The reply did not match any pending request (stale/foreign/duplicate).
    Ignored,
}

/// A pure, typed write coordinator for the account's installed regular sticker packs.
pub struct PacksWriteCoordinator {
    change: HashMap<i64, PendingSlot>,
    reorder: Option<PendingSlot>,
    archived_pending: Option<PendingSlot>,
    preview: Option<PendingSlot>,
    archived_status: ArchivedStatus,
    archived_packs: Vec<InstalledPack>,
    archived_error: Option<String>,
    archived_next_offset: Option<i64>,
    archived_has_more: bool,
    preview_detail: Option<InstalledPackDetail>,
    preview_error: Option<String>,
    ttl: Duration,
}

impl PacksWriteCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self {
            change: HashMap::new(),
            reorder: None,
            archived_pending: None,
            preview: None,
            archived_status: ArchivedStatus::Idle,
            archived_packs: Vec::new(),
            archived_error: None,
            archived_next_offset: None,
            archived_has_more: false,
            preview_detail: None,
            preview_error: None,
            ttl: DEFAULT_TTL,
        }
    }

    /// Clears all in-flight state for a fresh account (auth reset).
    pub fn reset(&mut self) {
        self.change.clear();
        self.reorder = None;
        self.archived_pending = None;
        self.preview = None;
        self.archived_status = ArchivedStatus::Idle;
        self.archived_packs = Vec::new();
        self.archived_error = None;
        self.archived_next_offset = None;
        self.archived_has_more = false;
        self.preview_detail = None;
        self.preview_error = None;
    }

    /// Installs a pack (`is_installed=true`, `is_archived=false`). Returns the JSON to
    /// send, or `None` when that set already has a mutation in flight.
    pub fn install(&mut self, set_id: i64, now: Instant) -> Option<String> {
        self.change(set_id, ChangeAction::Install, now)
    }

    /// Archives an installed pack (`is_installed=false`, `is_archived=true`).
    pub fn archive(&mut self, set_id: i64, now: Instant) -> Option<String> {
        self.change(set_id, ChangeAction::Archive, now)
    }

    /// Uninstalls a pack (`is_installed=false`, `is_archived=false`).
    pub fn uninstall(&mut self, set_id: i64, now: Instant) -> Option<String> {
        self.change(set_id, ChangeAction::Uninstall, now)
    }

    /// Reorders the installed sets. `set_ids` must be the **full current order** (every
    /// installed regular set id, in the desired order). One reorder at a time.
    pub fn reorder(&mut self, set_ids: &[i64], now: Instant) -> Option<String> {
        if self.reorder.is_some() {
            return None;
        }
        if set_ids.is_empty() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        self.reorder = Some(PendingSlot {
            extra: extra.clone(),
            deadline: now + self.ttl,
            kind: Pending::Reorder,
        });
        Some(reorder_json(&extra, set_ids))
    }

    /// Fetches the archived regular sticker sets. `offset_set_id` is 0 for the first page;
    /// pass the last set id from the previous page to continue. Returns the JSON to send,
    /// or `None` when an archived fetch is already in flight.
    pub fn load_archived(&mut self, offset_set_id: i64, now: Instant) -> Option<String> {
        if self.archived_pending.is_some() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        self.archived_status = ArchivedStatus::Loading;
        self.archived_error = None;
        self.archived_pending = Some(PendingSlot {
            extra: extra.clone(),
            deadline: now + self.ttl,
            kind: Pending::Archived {
                offset: offset_set_id,
            },
        });
        Some(archived_json(&extra, offset_set_id, DEFAULT_ARCHIVED_LIMIT))
    }

    /// Fetches a pack preview with `getStickerSet`.
    pub fn preview(&mut self, set_id: i64, now: Instant) -> Option<String> {
        self.start_preview(PreviewKind::Preview, now, set_id)
    }

    /// Fetches a pack preview by name via `searchStickerSet`.
    pub fn search_preview(&mut self, name: &str, now: Instant) -> Option<String> {
        self.start_preview(PreviewKind::Search(name.to_string()), now, 0)
    }

    /// Whether a `changeStickerSet` mutation is in flight for a specific set.
    #[must_use]
    pub fn is_change_busy(&self, set_id: i64) -> bool {
        self.change.contains_key(&set_id)
    }

    /// Whether any pack mutation is in flight.
    #[must_use]
    pub fn is_any_busy(&self) -> bool {
        !self.change.is_empty() || self.reorder.is_some()
    }

    /// Whether a reorder is in flight.
    #[must_use]
    pub fn is_reorder_busy(&self) -> bool {
        self.reorder.is_some()
    }

    /// Whether an archived-list fetch is in flight.
    #[must_use]
    pub fn is_archived_busy(&self) -> bool {
        self.archived_pending.is_some()
    }

    /// Whether a preview fetch is in flight.
    #[must_use]
    pub fn is_preview_busy(&self) -> bool {
        self.preview.is_some()
    }

    /// The archived rows, in server order (may be stale across a transient error).
    #[must_use]
    pub fn archived(&self) -> &[InstalledPack] {
        &self.archived_packs
    }

    /// The archived-list lifecycle status.
    #[must_use]
    pub fn archived_status(&self) -> ArchivedStatus {
        self.archived_status
    }

    /// The last archived-list error note, if any.
    #[must_use]
    pub fn archived_error(&self) -> Option<&str> {
        self.archived_error.as_deref()
    }

    /// Whether more archived pages may remain to fetch.
    #[must_use]
    pub fn archived_has_more(&self) -> bool {
        self.archived_has_more
    }

    /// The set id to use as the next `offset_sticker_set_id`, when more pages remain.
    #[must_use]
    pub fn archived_next_offset(&self) -> Option<i64> {
        self.archived_next_offset
    }

    /// The last validated pack preview, if any.
    #[must_use]
    pub fn preview_detail(&self) -> Option<&InstalledPackDetail> {
        self.preview_detail.as_ref()
    }

    /// The last preview error note, if any.
    #[must_use]
    pub fn preview_error(&self) -> Option<&str> {
        self.preview_error.as_deref()
    }

    /// Feeds one raw reply. Only an exact pending `@extra` is accepted; a stale/foreign
    /// reply is `Ignored`. An `ok` (or a `stickerSet`/`stickerSets` payload) frees the
    /// slot and publishes state; an `error`, deadline pass, or unexpected reply frees it
    /// too (`Denied`) with a generic note.
    pub fn handle_reply(&mut self, value: &Value, now: Instant) -> PacksWriteReply {
        let Some(extra) = value.get("@extra").and_then(Value::as_str) else {
            return PacksWriteReply::Ignored;
        };
        let ty = value.get("@type").and_then(Value::as_str);
        if let Some(slot) = self.change.values_mut().find(|s| s.extra == extra) {
            let set_id = match slot.kind {
                Pending::Change { set_id } => set_id,
                _ => 0,
            };
            if slot.deadline <= now {
                self.change.retain(|_, s| s.extra != extra);
                return PacksWriteReply::Denied {
                    set_id: Some(set_id),
                    note: "Sticker pack update timed out.".into(),
                };
            }
            self.change.retain(|_, s| s.extra != extra);
            return match ty {
                Some("ok") => PacksWriteReply::Changed { set_id },
                Some("error") => PacksWriteReply::Denied {
                    set_id: Some(set_id),
                    note: generic_note(value, "Couldn’t update the sticker pack."),
                },
                _ => PacksWriteReply::Denied {
                    set_id: Some(set_id),
                    note: "Sticker pack update was not understood.".into(),
                },
            };
        }
        if let Some(slot) = self.reorder.as_ref().filter(|s| s.extra == extra) {
            let expired = slot.deadline <= now;
            self.reorder = None;
            return match (expired, ty) {
                (true, _) => PacksWriteReply::Denied {
                    set_id: None,
                    note: "Reordering timed out.".into(),
                },
                (_, Some("ok")) => PacksWriteReply::Reordered,
                (_, Some("error")) => PacksWriteReply::Denied {
                    set_id: None,
                    note: generic_note(value, "Couldn’t reorder the sticker packs."),
                },
                _ => PacksWriteReply::Denied {
                    set_id: None,
                    note: "Reordering was not understood.".into(),
                },
            };
        }
        if let Some(slot) = self.archived_pending.as_ref().filter(|s| s.extra == extra) {
            let expired = slot.deadline <= now;
            let offset = match slot.kind {
                Pending::Archived { offset } => offset,
                _ => 0,
            };
            self.archived_pending = None;
            return if expired {
                self.archived_status = ArchivedStatus::Error;
                self.archived_error = Some("Archived packs request timed out.".into());
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Archived packs request timed out.".into(),
                }
            } else {
                self.apply_archived_reply(value, offset)
            };
        }
        if let Some(slot) = self.preview.as_ref().filter(|s| s.extra == extra) {
            let expired = slot.deadline <= now;
            self.preview = None;
            return if expired {
                self.preview_error = Some("Sticker pack preview timed out.".into());
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Sticker pack preview timed out.".into(),
                }
            } else {
                self.apply_preview_reply(value)
            };
        }
        PacksWriteReply::Ignored
    }

    /// Drops any in-flight request whose deadline passed, freeing its slot and marking
    /// the corresponding state `Error`. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        if let Some(id) = self
            .change
            .iter()
            .find(|(_, s)| s.deadline <= now)
            .map(|(id, _)| *id)
        {
            self.change.remove(&id);
            expired = true;
        }
        if self.reorder.as_ref().is_some_and(|s| s.deadline <= now) {
            self.reorder = None;
            expired = true;
        }
        if self
            .archived_pending
            .as_ref()
            .is_some_and(|s| s.deadline <= now)
        {
            self.archived_pending = None;
            self.archived_status = ArchivedStatus::Error;
            self.archived_error = Some("Archived packs request timed out.".into());
            expired = true;
        }
        if self.preview.as_ref().is_some_and(|s| s.deadline <= now) {
            self.preview = None;
            self.preview_error = Some("Sticker pack preview timed out.".into());
            expired = true;
        }
        expired
    }

    /// The earliest pending deadline, if any, for scheduling a repaint/expire.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut best: Option<Instant> = None;
        for s in self
            .change
            .values()
            .chain(self.reorder.iter())
            .chain(self.archived_pending.iter())
            .chain(self.preview.iter())
        {
            best = Some(match best {
                Some(b) => b.min(s.deadline),
                None => s.deadline,
            });
        }
        best
    }

    // ----------------------------------------------------------------- internals

    fn start_preview(&mut self, kind: PreviewKind, now: Instant, set_id: i64) -> Option<String> {
        if self.preview.is_some() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        // Starting a new preview invalidates any previous detail: it was for an earlier
        // search/pack and is stale for the request that is about to begin. Failing closed
        // here (rather than showing an actionable but wrong pack) is what the host wants.
        self.preview_detail = None;
        self.preview_error = None;
        self.preview = Some(PendingSlot {
            extra: extra.clone(),
            deadline: now + self.ttl,
            kind: Pending::Preview,
        });
        Some(match kind {
            PreviewKind::Preview => get_sticker_set_json(&extra, set_id),
            PreviewKind::Search(name) => search_sticker_set_json(&extra, &name),
        })
    }

    fn change(&mut self, set_id: i64, action: ChangeAction, now: Instant) -> Option<String> {
        if set_id == 0 {
            return None;
        }
        if self.change.contains_key(&set_id) {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        self.change.insert(
            set_id,
            PendingSlot {
                extra: extra.clone(),
                deadline: now + self.ttl,
                kind: Pending::Change { set_id },
            },
        );
        Some(change_sticker_set_json(&extra, set_id, action))
    }

    fn apply_archived_reply(&mut self, value: &Value, offset: i64) -> PacksWriteReply {
        let ty = value.get("@type").and_then(Value::as_str);
        match ty {
            Some("stickerSets") => match parse_archived_sets(value) {
                Some(rows) => {
                    if offset == 0 {
                        self.archived_packs = rows;
                    } else {
                        self.archived_packs.extend(rows);
                    }
                    self.archived_packs.truncate(MAX_ARCHIVED);
                    self.archived_status = ArchivedStatus::Ready;
                    self.archived_error = None;
                    let total = value.get("total_count").and_then(Value::as_i64);
                    let last_id = self.archived_packs.last().map(|p| p.id);
                    self.archived_has_more =
                        total.is_none_or(|t| (self.archived_packs.len() as i64) < t);
                    self.archived_next_offset = if self.archived_has_more {
                        last_id
                    } else {
                        None
                    };
                    PacksWriteReply::Archived
                }
                None => {
                    self.archived_status = ArchivedStatus::Error;
                    self.archived_error = Some("Unexpected archived packs reply.".into());
                    PacksWriteReply::Denied {
                        set_id: None,
                        note: "Unexpected archived packs reply.".into(),
                    }
                }
            },
            Some("error") => {
                self.archived_status = ArchivedStatus::Error;
                self.archived_error = Some(generic_note(value, "Archived packs failed."));
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Archived packs failed.".into(),
                }
            }
            _ => {
                self.archived_status = ArchivedStatus::Error;
                self.archived_error = Some("Unexpected archived packs reply.".into());
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Unexpected archived packs reply.".into(),
                }
            }
        }
    }

    fn apply_preview_reply(&mut self, value: &Value) -> PacksWriteReply {
        let ty = value.get("@type").and_then(Value::as_str);
        match ty {
            Some("stickerSet") => match installed_packs::parse_sticker_set(value) {
                Some(detail) => {
                    self.preview_detail = Some(detail);
                    self.preview_error = None;
                    PacksWriteReply::Preview
                }
                None => {
                    // The new request failed: drop the stale detail so a wrong pack is never
                    // left actionable (it would show Install/Remove for the wrong set).
                    self.preview_detail = None;
                    self.preview_error = Some("That sticker pack could not be previewed.".into());
                    PacksWriteReply::Denied {
                        set_id: None,
                        note: "That sticker pack could not be previewed.".into(),
                    }
                }
            },
            Some("error") => {
                self.preview_detail = None;
                self.preview_error = Some(generic_note(value, "Sticker pack preview failed."));
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Sticker pack preview failed.".into(),
                }
            }
            _ => {
                self.preview_detail = None;
                self.preview_error = Some("Unexpected sticker pack preview reply.".into());
                PacksWriteReply::Denied {
                    set_id: None,
                    note: "Unexpected sticker pack preview reply.".into(),
                }
            }
        }
    }
}

impl Default for PacksWriteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// The kind of preview request.
enum PreviewKind {
    Preview,
    Search(String),
}

// ---------------------------------------------------------------- request builders

/// Builds a `changeStickerSet` request. `set_id` is serialized as a decimal JSON string
/// (int64 must be sent as strings).
fn change_sticker_set_json(extra: &str, set_id: i64, action: ChangeAction) -> String {
    let (is_installed, is_archived) = match action {
        ChangeAction::Install => (true, false),
        ChangeAction::Archive => (false, true),
        ChangeAction::Uninstall => (false, false),
    };
    json!({
        "@type": "changeStickerSet",
        "@extra": extra,
        "set_id": set_id.to_string(),
        "is_installed": is_installed,
        "is_archived": is_archived,
    })
    .to_string()
}

/// Builds a `reorderInstalledStickerSets` request with the full current order.
fn reorder_json(extra: &str, set_ids: &[i64]) -> String {
    let ids: Vec<String> = set_ids.iter().map(|id| id.to_string()).collect();
    json!({
        "@type": "reorderInstalledStickerSets",
        "@extra": extra,
        "sticker_type": { "@type": "stickerTypeRegular" },
        "sticker_set_ids": ids,
    })
    .to_string()
}

/// Builds a `getArchivedStickerSets` request.
fn archived_json(extra: &str, offset_set_id: i64, limit: usize) -> String {
    json!({
        "@type": "getArchivedStickerSets",
        "@extra": extra,
        "sticker_type": { "@type": "stickerTypeRegular" },
        "offset_sticker_set_id": offset_set_id.to_string(),
        "limit": limit as i64,
    })
    .to_string()
}

fn get_sticker_set_json(extra: &str, set_id: i64) -> String {
    json!({
        "@type": "getStickerSet",
        "@extra": extra,
        "set_id": set_id.to_string(),
    })
    .to_string()
}

fn search_sticker_set_json(extra: &str, name: &str) -> String {
    json!({
        "@type": "searchStickerSet",
        "@extra": extra,
        "name": name,
        "ignore_cache": false,
    })
    .to_string()
}

// ---------------------------------------------------------------- parsing helpers

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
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

/// Parses the archived regular packs from a `stickerSets` reply (archived, non-installed
/// rows kept as-is; the read-only coordinator deliberately filters these out).
fn parse_archived_sets(value: &Value) -> Option<Vec<InstalledPack>> {
    let sets = value.get("sets")?.as_array()?;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for set in sets.iter().take(MAX_ARCHIVED) {
        if sticker_set_is_regular(set)
            && bool_field(set, "is_archived")
            && !bool_field(set, "is_installed")
            && let Some(pack) = build_pack_row(set)
            && seen.insert(pack.id)
        {
            out.push(pack);
        }
    }
    Some(out)
}

/// A generic, human-readable note for a TDLib `error` reply. Never leaks the raw RPC
/// message (which can carry account/channel identifiers).
fn generic_note(value: &Value, fallback: &str) -> String {
    match value.get("code").and_then(Value::as_i64) {
        Some(400 | 429) => "That update failed — retry.".to_string(),
        Some(500) => "Telegram is temporarily unavailable.".to_string(),
        _ => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn sticker(uid: &str, file_id: i64) -> Value {
        json!({
            "@type": "sticker",
            "width": 512, "height": 512, "emoji": "😀",
            "format": { "@type": "stickerFormatWebp" },
            "sticker": {
                "@type": "file", "id": file_id,
                "remote": { "@type": "remoteFile", "id": format!("r-{uid}"), "unique_id": uid },
            },
        })
    }

    fn list_reply(extra: &str, sets: Vec<Value>, total: i64) -> Value {
        json!({"@type":"stickerSets","@extra":extra,"total_count":total,"sets":sets})
    }

    fn set_row(id: i64, installed: bool, archived: bool) -> Value {
        json!({
            "@type":"stickerSetInfo","id":id,"title":"Pack","name":"pack",
            "is_installed":installed,"is_archived":archived,"is_official":false,
            "sticker_type":{"@type":"stickerTypeRegular"},"size":1,
            "covers":[sticker("c", 1)],
        })
    }

    #[test]
    fn prefix_is_exact_and_numeric() {
        assert!(is_packs_write_extra("fzx0"));
        assert!(is_packs_write_extra("fzx:0"));
        assert!(is_packs_write_extra("fzx:123"));
        assert!(!is_packs_write_extra("fzx:"));
        assert!(!is_packs_write_extra("fzx:a"));
        assert!(!is_packs_write_extra("fzx"));
        // Neighboring prefixes never match.
        assert!(!is_packs_write_extra("fzip:0"));
        assert!(!is_packs_write_extra("fzf0"));
    }

    #[test]
    fn change_serializes_set_id_as_string_with_flags() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        // Install
        let v: Value = serde_json::from_str(&c.install(-5, now).unwrap()).unwrap();
        assert_eq!(v["@type"], "changeStickerSet");
        assert_eq!(v["set_id"], "-5");
        assert!(
            v["set_id"].is_string(),
            "int64 set_id must be a JSON string"
        );
        assert_eq!(v["is_installed"], true);
        assert_eq!(v["is_archived"], false);
        // Archive (different set id so it is not considered in flight).
        let v: Value = serde_json::from_str(&c.archive(6, now).unwrap()).unwrap();
        assert_eq!(v["is_installed"], false);
        assert_eq!(v["is_archived"], true);
        // Uninstall
        let v: Value = serde_json::from_str(&c.uninstall(7, now).unwrap()).unwrap();
        assert_eq!(v["is_installed"], false);
        assert_eq!(v["is_archived"], false);
    }

    #[test]
    fn zero_set_id_issues_nothing() {
        let mut c = PacksWriteCoordinator::new();
        assert_eq!(c.install(0, Instant::now()), None);
    }

    #[test]
    fn reorder_sends_full_order_as_string_ids() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let v: Value = serde_json::from_str(&c.reorder(&[-5, 3, 100], now).unwrap()).unwrap();
        assert_eq!(v["@type"], "reorderInstalledStickerSets");
        assert_eq!(v["sticker_type"]["@type"], "stickerTypeRegular");
        assert_eq!(v["sticker_set_ids"], json!(["-5", "3", "100"]));
        // Empty order issues nothing.
        assert_eq!(c.reorder(&[], now), None);
    }

    #[test]
    fn archived_request_uses_string_offset_and_limit() {
        let mut c = PacksWriteCoordinator::new();
        let v: Value = serde_json::from_str(&c.load_archived(0, Instant::now()).unwrap()).unwrap();
        assert_eq!(v["@type"], "getArchivedStickerSets");
        assert_eq!(v["offset_sticker_set_id"], "0");
        assert!(v["offset_sticker_set_id"].is_string());
        assert!(v["limit"].is_number());
    }

    #[test]
    fn one_in_flight_mutation_per_set() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        assert!(c.install(5, now).is_some());
        assert!(c.archive(5, now).is_none(), "same set busy");
        assert!(c.install(6, now).is_some(), "different set allowed");
        assert!(c.is_change_busy(5));
        assert!(c.is_change_busy(6));
        assert!(!c.is_change_busy(7));
    }

    #[test]
    fn change_ok_fulfills_and_frees_slot() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.install(5, now).unwrap();
        let extra = extra_of(&json);
        // Foreign extra ignored.
        assert_eq!(
            c.handle_reply(&json!({"@type":"ok","@extra":"fzx999"}), now),
            PacksWriteReply::Ignored
        );
        assert!(c.is_change_busy(5));
        assert_eq!(
            c.handle_reply(&json!({"@type":"ok","@extra":extra}), now),
            PacksWriteReply::Changed { set_id: 5 }
        );
        assert!(!c.is_change_busy(5));
    }

    #[test]
    fn change_error_frees_slot_and_is_generic() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.uninstall(5, now).unwrap();
        let extra = extra_of(&json);
        let reply = c.handle_reply(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"secret-chat-id"}),
            now,
        );
        let PacksWriteReply::Denied { set_id, note } = reply else {
            panic!("expected Denied");
        };
        assert_eq!(set_id, Some(5));
        assert!(!note.contains("secret-chat-id"));
        assert!(!c.is_change_busy(5));
    }

    #[test]
    fn reorder_ok_returns_reordered() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.reorder(&[1, 2], now).unwrap();
        let extra = extra_of(&json);
        assert_eq!(
            c.handle_reply(&json!({"@type":"ok","@extra":extra}), now),
            PacksWriteReply::Reordered
        );
        assert!(!c.is_reorder_busy());
    }

    #[test]
    fn archived_reply_parses_only_archived_non_installed_rows() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.load_archived(0, now).unwrap();
        let extra = extra_of(&json);
        // 5 archived, 9 installed/archived, 3 installed-only; only 5 should be kept.
        let sets = vec![
            set_row(5, false, true),
            set_row(9, true, true),
            set_row(3, true, false),
        ];
        let reply = c.handle_reply(&list_reply(&extra, sets, 3), now);
        assert_eq!(reply, PacksWriteReply::Archived);
        let ids: Vec<i64> = c.archived().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![5]);
        assert_eq!(c.archived_status(), ArchivedStatus::Ready);
    }

    #[test]
    fn preview_parses_a_sticker_set() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.preview(77, now).unwrap();
        let extra = extra_of(&json);
        let set = json!({
            "@type":"stickerSet","@extra":extra,"id":77,"title":"T","name":"t",
            "is_installed":false,"is_archived":true,"is_official":false,
            "sticker_type":{"@type":"stickerTypeRegular"},
            "stickers":[sticker("a", 1)],
            "emojis":[{"@type":"emojis","emojis":["👍"]}],
        });
        let reply = c.handle_reply(&set, now);
        assert_eq!(reply, PacksWriteReply::Preview);
        let d = c.preview_detail().expect("preview");
        assert_eq!(d.id, 77);
        assert!(!d.is_installed, "a non-installed pack must still preview");
        assert!(d.is_archived);
        assert_eq!(d.stickers.len(), 1);
        assert_eq!(d.sticker_emoji_aliases.len(), 1);
    }

    #[test]
    fn new_search_and_failure_clear_stale_preview_detail() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();

        // First search succeeds: a detail for set 5 is published.
        let j = c.search_preview("first", now).unwrap();
        let extra = extra_of(&j);
        let set = json!({
            "@type":"stickerSet","@extra":extra,"id":5,"title":"T","name":"t",
            "is_installed":false,"is_archived":false,"is_official":false,
            "sticker_type":{"@type":"stickerTypeRegular"},
            "stickers":[sticker("a", 1)],
            "emojis":[{"@type":"emojis","emojis":["👍"]}],
        });
        c.handle_reply(&set, now);
        assert_eq!(c.preview_detail().map(|d| d.id), Some(5));

        // Starting a *new* search drops the stale detail while the new request is in flight,
        // so a wrong pack is never left actionable.
        let j2 = c.search_preview("second", now).unwrap();
        assert!(
            c.preview_detail().is_none(),
            "starting a new preview must clear the previous pack detail"
        );

        // A failing reply keeps the detail cleared and surfaces only the generic error.
        let extra2 = extra_of(&j2);
        c.handle_reply(
            &json!({"@type":"error","@extra":extra2,"code":500,"message":"boom"}),
            now,
        );
        assert!(
            c.preview_detail().is_none(),
            "a failed preview must not leave a stale (actionable) pack detail"
        );
        assert!(c.preview_error().is_some());
    }

    #[test]
    fn preview_error_is_generic() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let json = c.search_preview("packname", now).unwrap();
        let extra = extra_of(&json);
        c.handle_reply(
            &json!({"@type":"error","@extra":extra,"code":500,"message":"boom: secret"}),
            now,
        );
        // The note is generic and never leaks the raw "secret" payload.
        let note = c.preview_error().expect("preview error set");
        assert!(
            !note.contains("secret") && !note.contains("boom"),
            "note must be generic, got {note:?}"
        );
    }

    #[test]
    fn search_preview_uses_name() {
        let mut c = PacksWriteCoordinator::new();
        let v: Value =
            serde_json::from_str(&c.search_preview("my_pack", Instant::now()).unwrap()).unwrap();
        assert_eq!(v["@type"], "searchStickerSet");
        assert_eq!(v["name"], "my_pack");
        assert_eq!(v["ignore_cache"], false);
    }

    #[test]
    fn expire_reaps_and_frees_slots() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let _ = c.install(5, now);
        let _ = c.reorder(&[1, 2], now);
        let _ = c.load_archived(0, now);
        let _ = c.preview(3, now);
        let after = now + Duration::from_secs(60);
        assert!(c.expire(after));
        assert!(!c.is_change_busy(5));
        assert!(!c.is_reorder_busy());
        assert!(!c.is_archived_busy());
        assert!(!c.is_preview_busy());
        assert_eq!(c.archived_status(), ArchivedStatus::Error);
        assert_eq!(c.next_deadline(), None);
    }

    #[test]
    fn reset_clears_everything() {
        let mut c = PacksWriteCoordinator::new();
        let now = Instant::now();
        let _ = c.install(5, now);
        let _ = c.load_archived(0, now);
        c.reset();
        assert!(c.archived().is_empty());
        assert_eq!(c.archived_status(), ArchivedStatus::Idle);
        assert!(!c.is_any_busy());
    }
}
