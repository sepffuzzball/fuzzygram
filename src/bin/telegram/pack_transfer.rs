//! Versioned, credential-free export/import of the account's **sticker packs** and
//! **custom-emoji packs**.
//!
//! This module is the pure model + request builders + import planner + a bounded lane
//! coordinator. It never opens dialogs, never does file I/O, never holds a renderer,
//! and never logs a pack name, title, link, path or file contents. The host (the
//! session) owns the dialogs, the worker-thread reads/writes, and the UI; it sends the
//! JSON this coordinator returns and feeds raw replies back to [`handle`].
//!
//! # Format (version 1)
//!
//! ```json
//! { "format": "fuzzygram-packs", "version": 1,
//!   "sticker_sets": [ { "name": "...", "title": "...", "archived": false } ],
//!   "emoji_sets":   [ ] }
//! ```
//!
//! The installed sets appear first (in TDLib order), then the archived sets. No set id,
//! sticker file data, account id or timestamp is ever stored. A wrong `format` or a
//! `version` other than 1 is rejected; unknown fields are ignored; each list is capped
//! at 500 entries (extras dropped and counted); invalid pack names are counted and
//! never sent; duplicates within a list are dropped (first wins).
//!
//! # Lane
//!
//! Every request is tagged with an `fzpk<n>` `@extra` and only one request is in flight
//! at a time. Each request carries a 20 s deadline (configurable). A timeout or an
//! `error` on one item marks that item failed and the lane moves on; a timeout during
//! the export listing aborts the export ("Couldn't load your packs").

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::installed_packs;

/// Monotonic `@extra` prefix dedicated to this transfer lane. Distinct from every
/// existing lane prefix and never a prefix of, nor prefixed by, any of them.
const EXTRA_PREFIX: &str = "fzpk";

/// Default time-to-live for one request before it is treated as an error.
const DEFAULT_TTL: Duration = Duration::from_secs(20);
/// Maximum entries kept per list (extras are dropped and counted).
pub const MAX_LIST_ENTRIES: usize = 500;
/// Maximum accepted file size (the session enforces the read cap; parsing is sized
/// against the list cap).
pub const MAX_FILE_SIZE: u64 = 1024 * 1024;
/// Maximum number of link tokens accepted from a pasted-links import.
const MAX_LINK_TOKENS: usize = 500;
/// The file format marker / current schema version.
pub const FORMAT: &str = "fuzzygram-packs";
pub const VERSION: u32 = 1;
/// The archived-list page size used while collecting the export lists.
const ARCHIVED_LIMIT: i64 = 100;

/// Process-global counter shared by every coordinator instance, so a new account never
/// reuses a token from an older one.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn alloc_extra() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{EXTRA_PREFIX}{n}"))
}

/// Whether an `@extra` was allocated by this pack-transfer lane.
#[must_use]
pub fn is_pack_transfer_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

// ---------------------------------------------------------------- pure model

/// The two kinds of pack this lane can export/import. Mask sets and any other sticker
/// type are never exported or imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackKind {
    Stickers,
    Emoji,
}

impl PackKind {
    /// The TDLib `StickerType` `@type` string for this kind.
    #[must_use]
    pub fn sticker_type(self) -> &'static str {
        match self {
            PackKind::Stickers => "stickerTypeRegular",
            PackKind::Emoji => "stickerTypeCustomEmoji",
        }
    }
}

/// Whether `name` is a valid pack name (`[A-Za-z0-9_]`, 1..=64 chars).
#[must_use]
pub fn is_valid_pack_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 64 && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// One pack row in the JSON transfer file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackEntry {
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub archived: bool,
}

/// The version-1 transfer file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacksFile {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub sticker_sets: Vec<PackEntry>,
    #[serde(default)]
    pub emoji_sets: Vec<PackEntry>,
}

impl PacksFile {
    /// A new empty file with the current format marker and version.
    #[must_use]
    pub fn new() -> Self {
        Self {
            format: FORMAT.to_string(),
            version: VERSION,
            sticker_sets: Vec::new(),
            emoji_sets: Vec::new(),
        }
    }
}

impl Default for PacksFile {
    fn default() -> Self {
        Self::new()
    }
}

/// Why a transfer file was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    BadJson,
    WrongFormat,
    WrongVersion,
}

/// The validated content of a transfer file, with accounting for dropped/counted rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedPacksFile {
    /// Every parsed sticker-set row, in file order (valid and invalid names), deduped,
    /// capped at [`MAX_LIST_ENTRIES`].
    pub sticker_sets: Vec<PackEntry>,
    /// Every parsed custom-emoji-set row, in file order (valid and invalid names),
    /// deduped, capped at [`MAX_LIST_ENTRIES`].
    pub emoji_sets: Vec<PackEntry>,
    /// Rows whose `name` does not match the pack-name rule.
    pub invalid_names: usize,
    /// Rows dropped because the list exceeded [`MAX_LIST_ENTRIES`].
    pub dropped_over_cap: usize,
    /// Rows dropped because a duplicate name was already seen in the same list.
    pub dropped_duplicates: usize,
}

/// Parse and validate a version-1 transfer file. Unknown fields are ignored. The
/// returned lists retain file order and may carry invalid-named rows (so the import
/// planner can classify them); a wrong `format` or a non-1 `version` is rejected.
pub fn parse_packs_file(input: &str) -> Result<ParsedPacksFile, ParseError> {
    let value: Value = serde_json::from_str(input).map_err(|_| ParseError::BadJson)?;
    if value.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(ParseError::WrongFormat);
    }
    if value.get("version").and_then(Value::as_u64) != Some(VERSION as u64) {
        return Err(ParseError::WrongVersion);
    }
    let mut out = ParsedPacksFile::default();
    let mut stats = ParsedPacksFile::default();
    let mut seen_sticker = HashSet::new();
    let mut seen_emoji = HashSet::new();
    if let Some(list) = value.get("sticker_sets") {
        collect_entries(list, &mut out.sticker_sets, &mut seen_sticker, &mut stats);
    }
    if let Some(list) = value.get("emoji_sets") {
        collect_entries(list, &mut out.emoji_sets, &mut seen_emoji, &mut stats);
    }
    out.invalid_names = stats.invalid_names;
    out.dropped_over_cap = stats.dropped_over_cap;
    out.dropped_duplicates = stats.dropped_duplicates;
    Ok(out)
}

fn collect_entries(
    list: &Value,
    out: &mut Vec<PackEntry>,
    seen: &mut HashSet<String>,
    stats: &mut ParsedPacksFile,
) {
    let Some(rows) = list.as_array() else {
        return;
    };
    stats.dropped_over_cap += rows.len().saturating_sub(MAX_LIST_ENTRIES);
    for item in rows.iter().take(MAX_LIST_ENTRIES) {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            stats.invalid_names += 1;
            continue;
        };
        if !is_valid_pack_name(name) {
            stats.invalid_names += 1;
            continue;
        }
        if !seen.insert(name.to_string()) {
            stats.dropped_duplicates += 1;
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let archived = item
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(PackEntry {
            name: name.to_string(),
            title,
            archived,
        });
    }
}

/// Pretty-print a transfer file.
#[must_use]
pub fn encode_packs_file(file: &PacksFile) -> String {
    serde_json::to_string_pretty(file).expect("transfer file is always serializable")
}

/// The four lists collected for an export, in TDLib order (installed first per kind,
/// then archived).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectedSets {
    pub installed_regular: Vec<PackEntry>,
    pub archived_regular: Vec<PackEntry>,
    pub installed_emoji: Vec<PackEntry>,
    pub archived_emoji: Vec<PackEntry>,
}

impl CollectedSets {
    /// Number of sticker packs (installed + archived).
    #[must_use]
    pub fn sticker_count(&self) -> usize {
        self.installed_regular.len() + self.archived_regular.len()
    }

    /// Number of custom-emoji packs (installed + archived).
    #[must_use]
    pub fn emoji_count(&self) -> usize {
        self.installed_emoji.len() + self.archived_emoji.len()
    }

    /// The ordered links text: one line per set, installed first then archived per kind.
    #[must_use]
    pub fn links_text(&self) -> String {
        let mut lines = Vec::new();
        for e in self
            .installed_regular
            .iter()
            .chain(self.archived_regular.iter())
        {
            lines.push(format!("https://t.me/addstickers/{}", e.name));
        }
        for e in self
            .installed_emoji
            .iter()
            .chain(self.archived_emoji.iter())
        {
            lines.push(format!("https://t.me/addemoji/{}", e.name));
        }
        lines.join("\n")
    }

    /// The ordered transfer file (installed first, then archived, per kind).
    #[must_use]
    pub fn to_packs_file(&self) -> PacksFile {
        let mut sticker = self.installed_regular.clone();
        sticker.extend(self.archived_regular.clone());
        let mut emoji = self.installed_emoji.clone();
        emoji.extend(self.archived_emoji.clone());
        PacksFile {
            format: FORMAT.to_string(),
            version: VERSION,
            sticker_sets: sticker,
            emoji_sets: emoji,
        }
    }

    /// The ordered import entries for copying to another account: installed first, then
    /// archived, per kind (matching the JSON export order), each keeping its archived flag.
    #[must_use]
    pub fn to_import_entries(&self) -> Vec<ImportEntry> {
        let mut entries = Vec::new();
        for e in self.installed_regular.iter().chain(&self.archived_regular) {
            entries.push(ImportEntry {
                kind: PackKind::Stickers,
                name: e.name.clone(),
                archived: e.archived,
            });
        }
        for e in self.installed_emoji.iter().chain(&self.archived_emoji) {
            entries.push(ImportEntry {
                kind: PackKind::Emoji,
                name: e.name.clone(),
                archived: e.archived,
            });
        }
        entries
    }
}

/// One import item derived from a transfer file or a pasted-links string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEntry {
    pub kind: PackKind,
    pub name: String,
    /// The archived flag a JSON transfer row carries; a links import always uses `false`.
    pub archived: bool,
}

/// Parse pasted link text into import entries. Splits on whitespace/newlines, parses each
/// token via [`super::tg_links::parse_pack_link`], caps at [`MAX_LINK_TOKENS`] tokens, and
/// counts invalid tokens. Entries are deduped by `(kind, name)` (first wins).
#[must_use]
pub fn parse_link_import(text: &str) -> (Vec<ImportEntry>, usize) {
    let mut entries = Vec::new();
    let mut invalid = 0;
    let mut seen = HashSet::new();
    for (processed, token) in text.split_whitespace().enumerate() {
        if processed >= MAX_LINK_TOKENS {
            break;
        }
        let Some(reference) = super::tg_links::parse_pack_link(token) else {
            invalid += 1;
            continue;
        };
        let (kind, name) = match reference.kind {
            super::tg_links::PackLinkKind::Stickers => (PackKind::Stickers, reference.name),
            super::tg_links::PackLinkKind::Emoji => (PackKind::Emoji, reference.name),
        };
        if seen.insert((kind, name.clone())) {
            entries.push(ImportEntry {
                kind,
                name,
                archived: false,
            });
        }
    }
    (entries, invalid)
}

// ---------------------------------------------------------------- planning

/// The resolved sticker type of a `stickerSet` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    Regular,
    CustomEmoji,
    Mask,
    Other,
}

/// A successful `searchStickerSet` resolution read from a `stickerSet` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundSet {
    pub set_id: i64,
    pub set_kind: SetKind,
    pub is_installed: bool,
    pub is_archived: bool,
    pub title: String,
}

/// The outcome of resolving one import name via `searchStickerSet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSet {
    Found(FoundSet),
    NotFound,
    Failed,
}

/// A pack to install, with the target archived flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallTarget {
    pub set_id: i64,
    pub title: String,
    pub is_archived: bool,
}

/// The result of planning an import: each entry lands in exactly one bucket.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportPlan {
    pub to_install: Vec<InstallTarget>,
    pub already_installed: usize,
    pub not_found: usize,
    pub wrong_type: usize,
    pub invalid: usize,
    pub failed: usize,
}

/// Route every entry into exactly one bucket. `resolved` is keyed by `(PackKind, name)`.
/// The planner never reorders: to-install entries appear in input order.
#[must_use]
pub fn plan_import(
    entries: &[ImportEntry],
    resolved: &HashMap<(PackKind, String), ResolvedSet>,
    base_invalid: usize,
) -> ImportPlan {
    let mut plan = ImportPlan {
        invalid: base_invalid,
        ..ImportPlan::default()
    };
    for entry in entries {
        if !is_valid_pack_name(&entry.name) {
            plan.invalid += 1;
            continue;
        }
        let key = (entry.kind, entry.name.clone());
        match resolved.get(&key) {
            Some(ResolvedSet::Found(found)) => {
                if found.is_installed {
                    // Already installed (active or archived): leave untouched.
                    plan.already_installed += 1;
                } else if kind_matches(entry.kind, found.set_kind) {
                    plan.to_install.push(InstallTarget {
                        set_id: found.set_id,
                        title: found.title.clone(),
                        is_archived: entry.archived,
                    });
                } else {
                    plan.wrong_type += 1;
                }
            }
            Some(ResolvedSet::NotFound) => plan.not_found += 1,
            Some(ResolvedSet::Failed) => plan.failed += 1,
            None => plan.failed += 1,
        }
    }
    plan
}

fn kind_matches(entry: PackKind, set: SetKind) -> bool {
    matches!(
        (entry, set),
        (PackKind::Stickers, SetKind::Regular) | (PackKind::Emoji, SetKind::CustomEmoji)
    )
}

/// The final import summary after an apply run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportSummary {
    pub installed: usize,
    pub already_installed: usize,
    pub not_found: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cancelled: bool,
}

// ---------------------------------------------------------------- request builders

/// `getInstalledStickerSets` for one kind.
#[must_use]
pub fn get_installed_sticker_sets_json(extra: &str, kind: PackKind) -> String {
    serde_json::json!({
        "@type": "getInstalledStickerSets",
        "@extra": extra,
        "sticker_type": { "@type": kind.sticker_type() },
    })
    .to_string()
}

/// `getArchivedStickerSets` for one kind, paged by `offset_sticker_set_id` (string int64).
#[must_use]
pub fn get_archived_sticker_sets_json(extra: &str, kind: PackKind, offset_set_id: i64) -> String {
    serde_json::json!({
        "@type": "getArchivedStickerSets",
        "@extra": extra,
        "sticker_type": { "@type": kind.sticker_type() },
        "offset_sticker_set_id": offset_set_id.to_string(),
        "limit": ARCHIVED_LIMIT,
    })
    .to_string()
}

/// `searchStickerSet` for an import name.
#[must_use]
pub fn search_sticker_set_json(extra: &str, name: &str) -> String {
    serde_json::json!({
        "@type": "searchStickerSet",
        "@extra": extra,
        "name": name,
        "ignore_cache": false,
    })
    .to_string()
}

/// `changeStickerSet` with an explicit installed/archived pair.
#[must_use]
pub fn change_sticker_set_json(
    extra: &str,
    set_id: i64,
    is_installed: bool,
    is_archived: bool,
) -> String {
    serde_json::json!({
        "@type": "changeStickerSet",
        "@extra": extra,
        "set_id": set_id.to_string(),
        "is_installed": is_installed,
        "is_archived": is_archived,
    })
    .to_string()
}

// ---------------------------------------------------------------- atomic write

/// Write `bytes` to `path` atomically: write to a sibling temp file, `sync_all`, then
/// rename over the target. Returns a generic (path-free) message on failure.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Couldn't save the file".to_string())?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Couldn't save the file".to_string())?;
    let tmp = parent.join(format!("{file_name}.tmp"));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|_| "Couldn't save the file".to_string())?;
        file.write_all(bytes)
            .map_err(|_| "Couldn't save the file".to_string())?;
        file.sync_all()
            .map_err(|_| "Couldn't save the file".to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|_| "Couldn't save the file".to_string())
}

// ---------------------------------------------------------------- coordinator

/// The export destination for a collected listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    File,
    Links,
    /// Copy the account's packs to another signed-in account, which imports them.
    Account,
}

/// The live phase of the pack-transfer lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferPhase {
    Idle,
    Collecting,
    CollectReady,
    Resolving,
    Preview,
    Applying,
    Finished,
    Failed,
}

/// Which export list a request is collecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportTarget {
    InstalledRegular,
    InstalledEmoji,
    ArchivedRegular,
    ArchivedEmoji,
}

#[derive(Debug, Clone)]
struct Pending {
    extra: String,
    deadline: Instant,
    kind: PendingKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Export(ExportTarget),
    Search,
    Change,
}

struct ExportCollect {
    installed_regular_done: bool,
    installed_emoji_done: bool,
    archived_regular_done: bool,
    archived_emoji_done: bool,
    archived_offset_regular: i64,
    archived_offset_emoji: i64,
    sets: CollectedSets,
}

impl ExportCollect {
    fn new() -> Self {
        Self {
            installed_regular_done: false,
            installed_emoji_done: false,
            archived_regular_done: false,
            archived_emoji_done: false,
            archived_offset_regular: 0,
            archived_offset_emoji: 0,
            sets: CollectedSets::default(),
        }
    }
}

struct ImportState {
    entries: Vec<ImportEntry>,
    base_invalid: usize,
    resolved: HashMap<(PackKind, String), ResolvedSet>,
    index: usize,
    plan: Option<ImportPlan>,
    apply_index: usize,
    installed: usize,
    failed_apply: usize,
    cancelled: bool,
}

/// A bounded pack-transfer lane coordinator. The session sends the JSON returned here and
/// feeds raw replies back to [`PackTransferCoordinator::handle`], polling each frame to
/// reap expired requests.
pub struct PackTransferCoordinator {
    ttl: Duration,
    phase: TransferPhase,
    pending: Option<Pending>,
    export: Option<ExportCollect>,
    import: Option<ImportState>,
    summary: Option<ImportSummary>,
}

impl PackTransferCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_TTL)
    }

    /// Builds a coordinator with an explicit time-to-live.
    #[must_use]
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            phase: TransferPhase::Idle,
            pending: None,
            export: None,
            import: None,
            summary: None,
        }
    }

    /// Clears all state (auth/account change). The global token counter is preserved.
    pub fn reset(&mut self) {
        self.phase = TransferPhase::Idle;
        self.pending = None;
        self.export = None;
        self.import = None;
        self.summary = None;
    }

    /// The live phase.
    #[must_use]
    pub fn phase(&self) -> TransferPhase {
        self.phase
    }

    /// Whether a transfer is active (not idle and not terminal).
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(
            self.phase,
            TransferPhase::Idle | TransferPhase::Finished | TransferPhase::Failed
        )
    }

    /// The collected sets, once the export listing is complete (phase [`TransferPhase::CollectReady`] or later).
    #[must_use]
    pub fn collected(&self) -> Option<&CollectedSets> {
        self.export.as_ref().map(|e| &e.sets)
    }

    /// The import plan, once resolution completes (phase [`TransferPhase::Preview`] or later).
    #[must_use]
    pub fn plan(&self) -> Option<&ImportPlan> {
        self.import.as_ref().and_then(|i| i.plan.as_ref())
    }

    /// The import summary, once an apply run finishes.
    #[must_use]
    pub fn summary(&self) -> Option<&ImportSummary> {
        self.summary.as_ref()
    }

    /// The apply progress `(done, total)`, during the apply phase.
    #[must_use]
    pub fn apply_progress(&self) -> Option<(usize, usize)> {
        let import = self.import.as_ref()?;
        let plan = import.plan.as_ref()?;
        Some((import.apply_index, plan.to_install.len()))
    }

    /// Begins an export (collecting the four lists) and returns the first request, if any.
    pub fn start_export(&mut self, _mode: ExportMode, now: Instant) -> Option<String> {
        self.reset_inflight();
        self.phase = TransferPhase::Collecting;
        self.export = Some(ExportCollect::new());
        self.drive(now)
    }

    /// Begins an import (resolving each entry via `searchStickerSet`). Returns the first
    /// request, or `None` when nothing needs resolving (the lane advances to the preview).
    pub fn start_import(
        &mut self,
        entries: Vec<ImportEntry>,
        base_invalid: usize,
        now: Instant,
    ) -> Option<String> {
        self.reset_inflight();
        self.phase = TransferPhase::Resolving;
        self.import = Some(ImportState {
            entries,
            base_invalid,
            resolved: HashMap::new(),
            index: 0,
            plan: None,
            apply_index: 0,
            installed: 0,
            failed_apply: 0,
            cancelled: false,
        });
        self.drive(now)
    }

    /// Starts applying the plan (after the user confirms the preview). Returns the first
    /// `changeStickerSet`, or `None` when there is nothing to install.
    pub fn begin_apply(&mut self, now: Instant) -> Option<String> {
        if self.phase != TransferPhase::Preview {
            return None;
        }
        self.phase = TransferPhase::Applying;
        self.drive(now)
    }

    /// Dismisses a preview without making any changes (the lane returns to idle).
    pub fn cancel_preview(&mut self) {
        if self.phase == TransferPhase::Preview {
            self.phase = TransferPhase::Idle;
            self.import = None;
            self.summary = None;
        }
    }

    /// Requests cancellation of an in-flight apply: the in-flight request completes, then
    /// no further `changeStickerSet` is sent.
    pub fn cancel_apply(&mut self) {
        if let Some(import) = self.import.as_mut() {
            import.cancelled = true;
        }
    }

    /// Feeds one raw reply. Only an exact pending `@extra` is correlated; a foreign/stale
    /// reply is ignored. Returns any follow-up JSON to send.
    pub fn handle(&mut self, value: &Value, now: Instant) -> Vec<String> {
        let Some(extra) = value.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        if pending.extra != extra {
            self.pending = Some(pending);
            return Vec::new();
        }
        if pending.deadline <= now {
            return self.on_expired(pending, now);
        }
        match pending.kind {
            PendingKind::Export(target) => self.on_export_reply(value, target, now),
            PendingKind::Search => self.on_search_reply(value, now),
            PendingKind::Change => self.on_change_reply(value, now),
        }
    }

    /// Called each frame: reaps an expired request and advances the lane. Returns any JSON
    /// to send.
    pub fn poll(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(pending) = self.pending.take() {
            if pending.deadline <= now {
                out.extend(self.on_expired(pending, now));
            } else {
                self.pending = Some(pending);
            }
        } else if let Some(json) = self.drive(now) {
            out.push(json);
        }
        out
    }

    // ------------------------------------------------------------- internals

    fn reset_inflight(&mut self) {
        self.pending = None;
        self.phase = TransferPhase::Idle;
        self.export = None;
        self.import = None;
        self.summary = None;
    }

    /// Issue the next request according to the current phase (guarded by no pending).
    fn drive(&mut self, now: Instant) -> Option<String> {
        if self.pending.is_some() {
            return None;
        }
        match self.phase {
            TransferPhase::Collecting => self.drive_export(now),
            TransferPhase::Resolving => self.drive_resolve(now),
            TransferPhase::Applying => self.drive_apply(now),
            _ => None,
        }
    }

    fn on_expired(&mut self, pending: Pending, now: Instant) -> Vec<String> {
        match pending.kind {
            PendingKind::Export(_) => {
                self.phase = TransferPhase::Failed;
                Vec::new()
            }
            PendingKind::Search => {
                if let Some(import) = self.import.as_mut()
                    && import.index < import.entries.len()
                {
                    let entry = &import.entries[import.index];
                    import
                        .resolved
                        .insert((entry.kind, entry.name.clone()), ResolvedSet::Failed);
                    import.index += 1;
                }
                self.drive(now).into_iter().collect()
            }
            PendingKind::Change => {
                if let Some(import) = self.import.as_mut() {
                    import.failed_apply += 1;
                    import.apply_index += 1;
                }
                self.drive(now).into_iter().collect()
            }
        }
    }

    fn drive_export(&mut self, now: Instant) -> Option<String> {
        let export = self.export.as_mut()?;
        let (target, offset) = if !export.installed_regular_done {
            (ExportTarget::InstalledRegular, 0)
        } else if !export.installed_emoji_done {
            (ExportTarget::InstalledEmoji, 0)
        } else if !export.archived_regular_done {
            (
                ExportTarget::ArchivedRegular,
                export.archived_offset_regular,
            )
        } else if !export.archived_emoji_done {
            (ExportTarget::ArchivedEmoji, export.archived_offset_emoji)
        } else {
            self.phase = TransferPhase::CollectReady;
            return None;
        };
        let (kind, extra) = match target {
            ExportTarget::InstalledRegular => (PackKind::Stickers, alloc_extra()?),
            ExportTarget::InstalledEmoji => (PackKind::Emoji, alloc_extra()?),
            ExportTarget::ArchivedRegular => (PackKind::Stickers, alloc_extra()?),
            ExportTarget::ArchivedEmoji => (PackKind::Emoji, alloc_extra()?),
        };
        let json = match target {
            ExportTarget::InstalledRegular | ExportTarget::InstalledEmoji => {
                get_installed_sticker_sets_json(&extra, kind)
            }
            ExportTarget::ArchivedRegular | ExportTarget::ArchivedEmoji => {
                get_archived_sticker_sets_json(&extra, kind, offset)
            }
        };
        self.pending = Some(Pending {
            extra,
            deadline: now + self.ttl,
            kind: PendingKind::Export(target),
        });
        Some(json)
    }

    fn on_export_reply(
        &mut self,
        value: &Value,
        target: ExportTarget,
        now: Instant,
    ) -> Vec<String> {
        if value.get("@type").and_then(Value::as_str) != Some("stickerSets") {
            self.phase = TransferPhase::Failed;
            return Vec::new();
        }
        let export = self.export.as_mut().expect("export state while collecting");
        match target {
            ExportTarget::InstalledRegular => {
                export.sets.installed_regular = parse_installed_reply(value, PackKind::Stickers);
                export.installed_regular_done = true;
            }
            ExportTarget::InstalledEmoji => {
                export.sets.installed_emoji = parse_installed_reply(value, PackKind::Emoji);
                export.installed_emoji_done = true;
            }
            ExportTarget::ArchivedRegular => {
                let parsed = parse_archived_reply(value, PackKind::Stickers);
                export.sets.archived_regular.extend(parsed);
                export.archived_regular_done = !should_continue_archived(
                    value.get("sets"),
                    export.sets.archived_regular.len(),
                );
                if !export.archived_regular_done {
                    export.archived_offset_regular = last_id_from_sets(value.get("sets"))
                        .unwrap_or(export.archived_offset_regular);
                }
            }
            ExportTarget::ArchivedEmoji => {
                let parsed = parse_archived_reply(value, PackKind::Emoji);
                export.sets.archived_emoji.extend(parsed);
                export.archived_emoji_done =
                    !should_continue_archived(value.get("sets"), export.sets.archived_emoji.len());
                if !export.archived_emoji_done {
                    export.archived_offset_emoji = last_id_from_sets(value.get("sets"))
                        .unwrap_or(export.archived_offset_emoji);
                }
            }
        }
        self.drive(now).into_iter().collect()
    }

    fn on_search_reply(&mut self, value: &Value, now: Instant) -> Vec<String> {
        let import = self.import.as_mut().expect("import state while resolving");
        if import.index < import.entries.len() {
            let entry = &import.entries[import.index];
            let mutation = (entry.kind, entry.name.clone());
            import
                .resolved
                .insert(mutation, resolve_search_reply(value));
            import.index += 1;
        }
        self.drive(now).into_iter().collect()
    }

    fn on_change_reply(&mut self, value: &Value, now: Instant) -> Vec<String> {
        let import = self.import.as_mut().expect("import state while applying");
        if value.get("@type").and_then(Value::as_str) == Some("ok") {
            import.installed += 1;
        } else {
            import.failed_apply += 1;
        }
        import.apply_index += 1;
        self.drive(now).into_iter().collect()
    }

    fn drive_resolve(&mut self, now: Instant) -> Option<String> {
        loop {
            let import = self.import.as_ref()?;
            if import.index >= import.entries.len() {
                let plan = plan_import(&import.entries, &import.resolved, import.base_invalid);
                self.import.as_mut().expect("import").plan = Some(plan);
                self.phase = TransferPhase::Preview;
                return None;
            }
            let entry = &import.entries[import.index];
            if !is_valid_pack_name(&entry.name) {
                self.import.as_mut().expect("import").index += 1;
                continue;
            }
            break;
        }
        let import = self.import.as_ref().expect("import");
        let name = import.entries[import.index].name.clone();
        let extra = alloc_extra()?;
        let json = search_sticker_set_json(&extra, &name);
        self.pending = Some(Pending {
            extra,
            deadline: now + self.ttl,
            kind: PendingKind::Search,
        });
        Some(json)
    }

    fn drive_apply(&mut self, now: Instant) -> Option<String> {
        let import = self.import.as_ref()?;
        let plan = import.plan.as_ref()?;
        if import.cancelled {
            self.finalize_import();
            return None;
        }
        if import.apply_index >= plan.to_install.len() {
            self.finalize_import();
            return None;
        }
        let target = plan.to_install[import.apply_index].clone();
        let extra = alloc_extra()?;
        let json = change_sticker_set_json(&extra, target.set_id, true, target.is_archived);
        self.pending = Some(Pending {
            extra,
            deadline: now + self.ttl,
            kind: PendingKind::Change,
        });
        Some(json)
    }

    fn finalize_import(&mut self) {
        let import = self.import.as_ref().expect("import");
        let plan = import.plan.as_ref().expect("plan");
        let summary = ImportSummary {
            installed: import.installed,
            already_installed: plan.already_installed,
            not_found: plan.not_found,
            failed: plan.failed + import.failed_apply,
            skipped: plan.wrong_type + plan.invalid,
            cancelled: import.cancelled,
        };
        self.summary = Some(summary);
        self.phase = TransferPhase::Finished;
    }
}

impl Default for PackTransferCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- parsing helpers

/// Whether the `stickerSetInfo`/`stickerSet` object is of `kind`.
fn set_has_type(set: &Value, kind: PackKind) -> bool {
    set.pointer("/sticker_type/@type").and_then(Value::as_str) == Some(kind.sticker_type())
}

/// Installed rows of `kind` from a `stickerSets` reply (installed sets only).
fn parse_installed_reply(value: &Value, kind: PackKind) -> Vec<PackEntry> {
    let Some(sets) = value.get("sets").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for set in sets.iter() {
        if set_has_type(set, kind)
            && bool_field(set, "is_installed")
            && let Some(entry) = entry_from_set_info(set, bool_field(set, "is_archived"))
        {
            out.push(entry);
        }
    }
    out
}

/// Archived rows of `kind` from a `stickerSets` reply (archived sets only).
fn parse_archived_reply(value: &Value, kind: PackKind) -> Vec<PackEntry> {
    let Some(sets) = value.get("sets").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for set in sets.iter() {
        if set_has_type(set, kind)
            && bool_field(set, "is_archived")
            && let Some(entry) = entry_from_set_info(set, true)
        {
            out.push(entry);
        }
    }
    out
}

fn entry_from_set_info(set: &Value, archived: bool) -> Option<PackEntry> {
    let row = installed_packs::build_pack_row(set)?;
    Some(PackEntry {
        name: row.name,
        title: row.title,
        archived,
    })
}

/// The id of the last set in a `stickerSets` reply, for paging.
fn last_id_from_sets(sets: Option<&Value>) -> Option<i64> {
    as_i64(sets?.as_array()?.last()?, "id")
}

/// Whether an archived page should be followed by another: the page was full and the
/// per-kind cap has not been reached.
fn should_continue_archived(sets: Option<&Value>, collected: usize) -> bool {
    let page_count = sets.and_then(Value::as_array).map_or(0, |a| a.len());
    page_count >= ARCHIVED_LIMIT as usize && collected < MAX_LIST_ENTRIES
}

/// Read a `searchStickerSet`/`getStickerSet` reply into a resolution verdict.
fn resolve_search_reply(value: &Value) -> ResolvedSet {
    match value.get("@type").and_then(Value::as_str) {
        Some("stickerSet") => found_from_set(value),
        Some("error") => match value.get("code").and_then(Value::as_i64) {
            Some(400) => ResolvedSet::NotFound,
            _ => ResolvedSet::Failed,
        },
        _ => ResolvedSet::Failed,
    }
}

fn found_from_set(value: &Value) -> ResolvedSet {
    // Reuse the installed-packs detail parser when it fits (regular sticker sets); read the
    // identity fields directly otherwise (custom-emoji / mask / unknown sets).
    if let Some(detail) = installed_packs::parse_sticker_set(value) {
        return ResolvedSet::Found(FoundSet {
            set_id: detail.id,
            set_kind: SetKind::Regular,
            is_installed: detail.is_installed,
            is_archived: detail.is_archived,
            title: detail.title,
        });
    }
    let Some(set_id) = as_i64(value, "id") else {
        return ResolvedSet::Failed;
    };
    let set_kind = match value.pointer("/sticker_type/@type").and_then(Value::as_str) {
        Some("stickerTypeRegular") => SetKind::Regular,
        Some("stickerTypeCustomEmoji") => SetKind::CustomEmoji,
        Some("stickerTypeMask") => SetKind::Mask,
        _ => SetKind::Other,
    };
    ResolvedSet::Found(FoundSet {
        set_id,
        set_kind,
        is_installed: bool_field(value, "is_installed"),
        is_archived: bool_field(value, "is_archived"),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn as_i64(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> Instant {
        Instant::now()
    }

    /// Feed `coord` a pending-target reply generated by the next issued request's `@extra`.
    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn set_row(id: i64, name: &str, installed: bool, archived: bool, ty: &str) -> Value {
        json!({
            "@type":"stickerSetInfo","id":id,"title":"Title","name":name,
            "is_installed":installed,"is_archived":archived,"is_official":false,
            "sticker_type":{"@type":ty},"size":1,"covers":[],
        })
    }

    fn list_reply(extra: &str, sets: Vec<Value>) -> Value {
        json!({"@type":"stickerSets","@extra":extra,"total_count":sets.len(),"sets":sets})
    }

    #[test]
    fn extra_prefix_is_exact_and_numeric() {
        assert!(is_pack_transfer_extra("fzpk0"));
        assert!(is_pack_transfer_extra("fzpk123"));
        assert!(!is_pack_transfer_extra("fzpk"));
        assert!(!is_pack_transfer_extra("fzpk:a"));
        assert!(!is_pack_transfer_extra("fzpkx"));
        // Neighboring prefixes never match.
        assert!(!is_pack_transfer_extra("fzip:0"));
        assert!(!is_pack_transfer_extra("fzx1"));
    }

    #[test]
    fn json_round_trip_is_exact() {
        let file = PacksFile {
            format: FORMAT.to_string(),
            version: VERSION,
            sticker_sets: vec![
                PackEntry {
                    name: "pack_a".into(),
                    title: "A".into(),
                    archived: false,
                },
                PackEntry {
                    name: "pack_b".into(),
                    title: "B".into(),
                    archived: true,
                },
            ],
            emoji_sets: vec![PackEntry {
                name: "emo_a".into(),
                title: "EA".into(),
                archived: false,
            }],
        };
        let encoded = encode_packs_file(&file);
        let parsed = parse_packs_file(&encoded).expect("round trip parse");
        assert_eq!(parsed.sticker_sets, file.sticker_sets);
        assert_eq!(parsed.emoji_sets, file.emoji_sets);
        assert_eq!(parsed.invalid_names, 0);
        assert_eq!(parsed.dropped_over_cap, 0);
        assert_eq!(parsed.dropped_duplicates, 0);
    }

    #[test]
    fn wrong_format_or_version_is_rejected() {
        let good = json!({
            "format": FORMAT, "version": 1,
            "sticker_sets": [], "emoji_sets": [],
        });
        let mut wrong_fmt = good.clone();
        wrong_fmt["format"] = json!("something-else");
        assert_eq!(
            parse_packs_file(&wrong_fmt.to_string()),
            Err(ParseError::WrongFormat)
        );

        let mut wrong_ver = good.clone();
        wrong_ver["version"] = json!(2);
        assert_eq!(
            parse_packs_file(&wrong_ver.to_string()),
            Err(ParseError::WrongVersion)
        );

        assert_eq!(parse_packs_file("not json"), Err(ParseError::BadJson));
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let input = json!({
            "format": FORMAT, "version": 1, "future_field": {"x": 1},
            "sticker_sets": [{"name":"ok","title":"T","archived":false,"extra":"ignored"}],
            "emoji_sets": [],
        });
        let parsed = parse_packs_file(&input.to_string()).expect("unknown fields ignored");
        assert_eq!(parsed.sticker_sets.len(), 1);
        assert_eq!(parsed.sticker_sets[0].name, "ok");
    }

    #[test]
    fn list_cap_counts_extras() {
        let mut rows = Vec::new();
        for i in 0..520 {
            rows.push(json!({"name": format!("pack_{i}"), "title":"T", "archived":false}));
        }
        let input = json!({
            "format": FORMAT, "version": 1,
            "sticker_sets": rows, "emoji_sets": [],
        });
        let parsed = parse_packs_file(&input.to_string()).unwrap();
        assert_eq!(parsed.sticker_sets.len(), MAX_LIST_ENTRIES);
        assert_eq!(parsed.dropped_over_cap, 20);
    }

    #[test]
    fn invalid_names_are_counted() {
        let input = json!({
            "format": FORMAT, "version": 1,
            "sticker_sets": [
                {"name":"ok","title":"T","archived":false},
                {"name":"bad name","title":"T","archived":false},
                {"name":"","title":"T","archived":false},
                {"name": 42, "title":"T","archived":false},
                {"name":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","title":"T","archived":false},
            ],
            "emoji_sets": [],
        });
        let parsed = parse_packs_file(&input.to_string()).unwrap();
        assert_eq!(parsed.invalid_names, 4);
        assert_eq!(parsed.sticker_sets.len(), 1);
    }

    #[test]
    fn duplicates_are_dropped_first_wins_and_order_preserved() {
        let input = json!({
            "format": FORMAT, "version": 1,
            "sticker_sets": [
                {"name":"a","title":"first","archived":false},
                {"name":"b","title":"second","archived":false},
                {"name":"a","title":"dup","archived":true},
            ],
            "emoji_sets": [],
        });
        let parsed = parse_packs_file(&input.to_string()).unwrap();
        assert_eq!(parsed.dropped_duplicates, 1);
        assert_eq!(parsed.sticker_sets.len(), 2);
        assert_eq!(parsed.sticker_sets[0].title, "first");
        assert_eq!(parsed.sticker_sets[1].name, "b");
    }

    #[test]
    fn links_export_text_is_exact() {
        let sets = CollectedSets {
            installed_regular: vec![PackEntry {
                name: "aa".into(),
                title: "".into(),
                archived: false,
            }],
            archived_regular: vec![PackEntry {
                name: "bb".into(),
                title: "".into(),
                archived: true,
            }],
            installed_emoji: vec![PackEntry {
                name: "cc".into(),
                title: "".into(),
                archived: false,
            }],
            archived_emoji: vec![PackEntry {
                name: "dd".into(),
                title: "".into(),
                archived: true,
            }],
        };
        assert_eq!(
            sets.links_text(),
            "https://t.me/addstickers/aa\nhttps://t.me/addstickers/bb\nhttps://t.me/addemoji/cc\nhttps://t.me/addemoji/dd"
        );
    }

    #[test]
    fn to_import_entries_keeps_order_and_archived_flags() {
        let sets = CollectedSets {
            installed_regular: vec![PackEntry {
                name: "aa".into(),
                title: "A".into(),
                archived: false,
            }],
            archived_regular: vec![PackEntry {
                name: "bb".into(),
                title: "B".into(),
                archived: true,
            }],
            installed_emoji: vec![PackEntry {
                name: "cc".into(),
                title: "C".into(),
                archived: false,
            }],
            archived_emoji: vec![PackEntry {
                name: "dd".into(),
                title: "D".into(),
                archived: true,
            }],
        };
        let entries = sets.to_import_entries();
        assert_eq!(
            entries,
            vec![
                ImportEntry {
                    kind: PackKind::Stickers,
                    name: "aa".into(),
                    archived: false,
                },
                ImportEntry {
                    kind: PackKind::Stickers,
                    name: "bb".into(),
                    archived: true,
                },
                ImportEntry {
                    kind: PackKind::Emoji,
                    name: "cc".into(),
                    archived: false,
                },
                ImportEntry {
                    kind: PackKind::Emoji,
                    name: "dd".into(),
                    archived: true,
                },
            ]
        );
    }

    #[test]
    fn to_import_entries_empty_collection_is_empty() {
        let entries = CollectedSets::default().to_import_entries();
        assert!(entries.is_empty());
    }

    #[test]
    fn to_import_entries_order_matches_json_export() {
        let sets = CollectedSets {
            installed_regular: vec![PackEntry {
                name: "a".into(),
                title: "".into(),
                archived: false,
            }],
            archived_regular: vec![PackEntry {
                name: "b".into(),
                title: "".into(),
                archived: true,
            }],
            installed_emoji: vec![PackEntry {
                name: "c".into(),
                title: "".into(),
                archived: false,
            }],
            archived_emoji: vec![PackEntry {
                name: "d".into(),
                title: "".into(),
                archived: true,
            }],
        };
        let file = sets.to_packs_file();
        let entries = sets.to_import_entries();
        let mut expected = Vec::new();
        for e in &file.sticker_sets {
            expected.push(ImportEntry {
                kind: PackKind::Stickers,
                name: e.name.clone(),
                archived: e.archived,
            });
        }
        for e in &file.emoji_sets {
            expected.push(ImportEntry {
                kind: PackKind::Emoji,
                name: e.name.clone(),
                archived: e.archived,
            });
        }
        assert_eq!(entries, expected);
    }

    #[test]
    fn link_import_parses_caps_and_counts() {
        let text = "https://t.me/addstickers/one https://t.me/addemoji/two\nnotalink three";
        let (entries, invalid) = parse_link_import(text);
        assert_eq!(invalid, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, PackKind::Stickers);
        assert_eq!(entries[0].name, "one");
        assert!(!entries[0].archived);
        assert_eq!(entries[1].kind, PackKind::Emoji);
        assert_eq!(entries[1].name, "two");
    }

    #[test]
    fn planner_buckets_already_installed_including_archived() {
        let mut resolved = HashMap::new();
        resolved.insert(
            (PackKind::Stickers, "a".to_string()),
            ResolvedSet::Found(FoundSet {
                set_id: 1,
                set_kind: SetKind::Regular,
                is_installed: true,
                is_archived: true,
                title: "A".into(),
            }),
        );
        let entries = vec![ImportEntry {
            kind: PackKind::Stickers,
            name: "a".into(),
            archived: false,
        }];
        let plan = plan_import(&entries, &resolved, 0);
        assert_eq!(plan.already_installed, 1);
        assert!(plan.to_install.is_empty());
    }

    #[test]
    fn planner_wrong_type_on_kind_mismatch_and_mask() {
        let mut resolved = HashMap::new();
        resolved.insert(
            (PackKind::Stickers, "emo".to_string()),
            ResolvedSet::Found(FoundSet {
                set_id: 2,
                set_kind: SetKind::CustomEmoji,
                is_installed: false,
                is_archived: false,
                title: "".into(),
            }),
        );
        resolved.insert(
            (PackKind::Stickers, "mask".to_string()),
            ResolvedSet::Found(FoundSet {
                set_id: 3,
                set_kind: SetKind::Mask,
                is_installed: false,
                is_archived: false,
                title: "".into(),
            }),
        );
        let entries = vec![
            ImportEntry {
                kind: PackKind::Stickers,
                name: "emo".into(),
                archived: false,
            },
            ImportEntry {
                kind: PackKind::Stickers,
                name: "mask".into(),
                archived: false,
            },
        ];
        let plan = plan_import(&entries, &resolved, 0);
        assert_eq!(plan.wrong_type, 2);
        assert!(plan.to_install.is_empty());
    }

    #[test]
    fn planner_respects_archived_flag_for_json_and_links() {
        let mut resolved = HashMap::new();
        resolved.insert(
            (PackKind::Stickers, "x".to_string()),
            ResolvedSet::Found(FoundSet {
                set_id: 4,
                set_kind: SetKind::Regular,
                is_installed: false,
                is_archived: false,
                title: "".into(),
            }),
        );
        // A JSON row keeps its archived flag.
        let json_entries = vec![ImportEntry {
            kind: PackKind::Stickers,
            name: "x".into(),
            archived: true,
        }];
        let plan_json = plan_import(&json_entries, &resolved, 0);
        assert!(plan_json.to_install[0].is_archived);
        // A links import always uses is_archived: false.
        let link_entries = vec![ImportEntry {
            kind: PackKind::Stickers,
            name: "x".into(),
            archived: false,
        }];
        let plan_link = plan_import(&link_entries, &resolved, 0);
        assert!(!plan_link.to_install[0].is_archived);
    }

    #[test]
    fn planner_buckets_not_found_failed_and_invalid() {
        let mut resolved = HashMap::new();
        resolved.insert(
            (PackKind::Stickers, "nf".to_string()),
            ResolvedSet::NotFound,
        );
        resolved.insert((PackKind::Stickers, "fl".to_string()), ResolvedSet::Failed);
        let entries = vec![
            ImportEntry {
                kind: PackKind::Stickers,
                name: "nf".into(),
                archived: false,
            },
            ImportEntry {
                kind: PackKind::Stickers,
                name: "fl".into(),
                archived: false,
            },
            ImportEntry {
                kind: PackKind::Stickers,
                name: "bad name".into(),
                archived: false,
            },
        ];
        let plan = plan_import(&entries, &resolved, 2);
        assert_eq!(plan.not_found, 1);
        assert_eq!(plan.failed, 1);
        assert_eq!(plan.invalid, 3); // 1 bad-name entry + 2 base-invalid tokens
        assert!(plan.to_install.is_empty());
    }

    #[test]
    fn request_builders_produce_exact_json() {
        let v: Value =
            serde_json::from_str(&get_installed_sticker_sets_json("fzpk1", PackKind::Emoji))
                .unwrap();
        assert_eq!(v["@type"], "getInstalledStickerSets");
        assert_eq!(v["@extra"], "fzpk1");
        assert_eq!(v["sticker_type"]["@type"], "stickerTypeCustomEmoji");

        let v: Value = serde_json::from_str(&get_archived_sticker_sets_json(
            "fzpk2",
            PackKind::Stickers,
            -5,
        ))
        .unwrap();
        assert_eq!(v["@type"], "getArchivedStickerSets");
        assert_eq!(v["sticker_type"]["@type"], "stickerTypeRegular");
        assert_eq!(v["offset_sticker_set_id"], "-5");
        assert!(v["offset_sticker_set_id"].is_string());
        assert_eq!(v["limit"], 100);

        let v: Value =
            serde_json::from_str(&search_sticker_set_json("fzpk3", "name_here")).unwrap();
        assert_eq!(v["@type"], "searchStickerSet");
        assert_eq!(v["name"], "name_here");
        assert_eq!(v["ignore_cache"], false);

        let v: Value =
            serde_json::from_str(&change_sticker_set_json("fzpk4", 12, true, true)).unwrap();
        assert_eq!(v["@type"], "changeStickerSet");
        assert_eq!(v["set_id"], "12");
        assert!(v["set_id"].is_string());
        assert_eq!(v["is_installed"], true);
        assert_eq!(v["is_archived"], true);
    }

    #[test]
    fn archived_paging_stops_on_short_page() {
        let mut coord = PackTransferCoordinator::new();
        let req = coord
            .start_export(ExportMode::File, now())
            .expect("first request");
        assert!(req.contains("getInstalledStickerSets"));

        // Each reply drives the lane and returns the next request as a follow-up.
        let e = extra_of(&req);
        let follow = coord.handle(
            &list_reply(&e, vec![set_row(1, "a", true, false, "stickerTypeRegular")]),
            now(),
        );
        // Installed emoji.
        let req2 = follow.into_iter().next().expect("next request");
        assert!(req2.contains("getInstalledStickerSets"));
        let e2 = extra_of(&req2);
        let follow = coord.handle(
            &list_reply(
                &e2,
                vec![set_row(2, "e", true, false, "stickerTypeCustomEmoji")],
            ),
            now(),
        );
        // Archived regular: a single short page stops the paging.
        let req3 = follow.into_iter().next().expect("archived request");
        assert!(req3.contains("getArchivedStickerSets"));
        let e3 = extra_of(&req3);
        let follow = coord.handle(
            &list_reply(
                &e3,
                vec![set_row(3, "z", false, true, "stickerTypeRegular")],
            ),
            now(),
        );
        // Archived emoji: also a short page.
        let req4 = follow.into_iter().next().expect("archived emoji request");
        assert!(req4.contains("getArchivedStickerSets"));
        let e4 = extra_of(&req4);
        let follow = coord.handle(
            &list_reply(
                &e4,
                vec![set_row(4, "w", false, true, "stickerTypeCustomEmoji")],
            ),
            now(),
        );
        assert!(follow.is_empty(), "collection done: no follow-up request");
        assert_eq!(coord.phase(), TransferPhase::CollectReady);
        let collected = coord.collected().unwrap();
        assert_eq!(collected.installed_regular.len(), 1);
        assert_eq!(collected.installed_emoji.len(), 1);
        assert_eq!(collected.archived_regular.len(), 1);
        assert_eq!(collected.archived_emoji.len(), 1);
    }

    #[test]
    fn archived_paging_continues_on_full_page() {
        let mut coord = PackTransferCoordinator::new();
        let req = coord.start_export(ExportMode::File, now()).unwrap();
        let e = extra_of(&req);
        let follow = coord.handle(&list_reply(&e, vec![]), now());
        let req2 = follow.into_iter().next().unwrap();
        let e2 = extra_of(&req2);
        let follow = coord.handle(&list_reply(&e2, vec![]), now());
        let req3 = follow.into_iter().next().unwrap();
        let e3 = extra_of(&req3);

        // First archived page is FULL (100 rows) -> the lane must page again.
        let full: Vec<Value> = (0..100)
            .map(|i| set_row(i + 10, &format!("p{i}"), false, true, "stickerTypeRegular"))
            .collect();
        let follow = coord.handle(&list_reply(&e3, full), now());
        // The next issued request must be another archived page (offset advanced past 109).
        assert_eq!(follow.len(), 1, "a full page must page again");
        let v: Value = serde_json::from_str(&follow[0]).unwrap();
        assert_eq!(v["@type"], "getArchivedStickerSets");
        assert_eq!(v["offset_sticker_set_id"], "109");
    }

    #[test]
    fn import_resolves_and_applies_with_cancel_stop() {
        let mut coord = PackTransferCoordinator::new();
        let entries = vec![
            ImportEntry {
                kind: PackKind::Stickers,
                name: "alpha".into(),
                archived: false,
            },
            ImportEntry {
                kind: PackKind::Stickers,
                name: "beta".into(),
                archived: false,
            },
        ];
        let req = coord.start_import(entries, 0, now()).expect("first search");
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "searchStickerSet");
        assert_eq!(v["name"], "alpha");
        let e = extra_of(&req);
        let follow = coord.handle(
            &json!({
                "@type":"stickerSet","@extra":e,"id":5,"title":"Alpha","name":"alpha",
                "is_installed":false,"is_archived":false,"is_official":false,
                "sticker_type":{"@type":"stickerTypeRegular"},"stickers":[],"emojis":[],
            }),
            now(),
        );
        // Second search.
        let req2 = follow.into_iter().next().expect("second search request");
        let e2 = extra_of(&req2);
        coord.handle(
            &json!({
                "@type":"stickerSet","@extra":e2,"id":6,"title":"Beta","name":"beta",
                "is_installed":false,"is_archived":false,"is_official":false,
                "sticker_type":{"@type":"stickerTypeRegular"},"stickers":[],"emojis":[],
            }),
            now(),
        );
        assert_eq!(coord.phase(), TransferPhase::Preview);
        let plan = coord.plan().unwrap();
        assert_eq!(plan.to_install.len(), 2);
        assert_eq!(plan.to_install[0].set_id, 5);
        assert_eq!(plan.to_install[1].set_id, 6);

        // Begin apply, then cancel while the first change is in flight. Once it completes,
        // no second `changeStickerSet` is emitted.
        let req3 = coord.begin_apply(now()).expect("first change");
        let e3 = extra_of(&req3);
        coord.cancel_apply();
        let follow = coord.handle(&json!({"@type":"ok","@extra":e3}), now());
        assert!(follow.is_empty(), "no second change after a cancel");
        assert_eq!(coord.phase(), TransferPhase::Finished);
        let summary = coord.summary().unwrap();
        assert_eq!(summary.installed, 1);
        assert!(summary.cancelled);
    }

    #[test]
    fn apply_marks_error_item_failed_and_moves_on() {
        let mut coord = PackTransferCoordinator::new();
        let entries = vec![
            ImportEntry {
                kind: PackKind::Stickers,
                name: "alpha".into(),
                archived: false,
            },
            ImportEntry {
                kind: PackKind::Stickers,
                name: "beta".into(),
                archived: false,
            },
        ];
        let req = coord.start_import(entries, 0, now()).unwrap();
        let e = extra_of(&req);
        let follow = coord.handle(&json!({
            "@type":"stickerSet","@extra":e,"id":5,"title":"A","name":"alpha",
            "is_installed":false,"is_archived":false,"sticker_type":{"@type":"stickerTypeRegular"},
            "stickers":[],"emojis":[],"is_official":false,
        }), now());
        let req2 = follow.into_iter().next().expect("second search");
        let e2 = extra_of(&req2);
        coord.handle(&json!({
            "@type":"stickerSet","@extra":e2,"id":6,"title":"B","name":"beta",
            "is_installed":false,"is_archived":false,"sticker_type":{"@type":"stickerTypeRegular"},
            "stickers":[],"emojis":[],"is_official":false,
        }), now());
        let req3 = coord.begin_apply(now()).expect("first change");
        // First change errors; the lane must mark it failed and move to the second.
        let e3 = extra_of(&req3);
        let follow = coord.handle(
            &json!({"@type":"error","@extra":e3,"code":400,"message":"boom"}),
            now(),
        );
        let req4 = follow.into_iter().next().expect("second change");
        let e4 = extra_of(&req4);
        coord.handle(&json!({"@type":"ok","@extra":e4}), now());
        let summary = coord.summary().unwrap();
        assert_eq!(summary.installed, 1);
        assert_eq!(summary.failed, 1);
    }
}
