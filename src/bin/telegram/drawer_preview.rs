//! Bounded, credential-free inline autoplay for the account favorites drawer tiles.
//!
//! This is a **display/activation** controller, deliberately separate from the
//! favorites list coordinator ([`super::favorites`]) and the timeline autoplay. It
//! owns no network connection and holds only what one open drawer needs: a bounded
//! set of per-tile playback/download states. The host feeds it the current tile
//! activation (a tile is active only while it is both *visible* and *hovered or
//! keyboard-focused*), and it in turn emits `downloadFile` commands and decoded
//! frames for the host to paint.
#![allow(dead_code)] // public API for the session lane; wired once the favorites drawer integrates autoplay.
//!
//! # Still-poster fallback
//!
//! Alongside the streaming autoplay controller is [`DrawerPosters`], a bounded, reusable
//! **still-poster** fallback for a visible drawer tile that is FFmpeg-playable and for which
//! the host wants a still (no supplied thumbnail, or a supplied thumbnail that failed to
//! decode). Where autoplay streams frames, the poster controller extracts exactly **one**
//! decoded frame (a poster) from the downloaded GIF/MP4/WebM file and retains it in memory
//! only — no disk cache I/O. See the [`DrawerPosters`] docs for the integration contract; the
//! two controllers are independent and the host routes their `downloadFile` replies/updates
//! separately.
//!
//! # Scope
//!
//! * **Media.** Muted GIF / MP4 (saved animations) and WebM (animated stickers). The
//!   container is sniffed from the file bytes (never guessed), so a saved animation
//!   that is actually a GIF or an M4V mixed into the list still decodes correctly.
//! * **No crawling.** Only the tile that is actually being looked at is downloaded;
//!   there is no eager pre-fetch of the whole list, so nothing extra is pulled over
//!   the network. The static thumbnails stay served by the existing raster path.
//! * **Stable tile identity.** Tiles are keyed by the durable remote `unique_id`, not
//!   by the transient TDLib `file.id`, so a refreshed list never resets a playing
//!   tile or its GPU texture.
//! * **Bounded.** Concurrent players+downloads are capped ([`DrawerPreviewConfig::max_players`]
//!   default 2) and the retained tile set is capped ([`DrawerPreviewConfig::max_entries`]
//!   default 32); only inactive entries are evicted beyond the cap.
//! * **Muted.** FFmpeg runs `-an` (no audio) — the shared [`super::playback`] decoder
//!   already silences audio for every container.
//!
//! # TGS note
//!
//! Telegram animated stickers in **TGS** (Lottie/vector) are *not* decodable by the
//! trusted FFmpeg path, so [`DrawerPreview::playable`] returns `false` for a TGS
//! sticker: the host falls back to the static JPEG/PNG/WebP thumbnail
//! ([`FavoritesEntry::display_file_id`]). A viable non-FFmpeg path exists (the
//! [`lottie`](https://crates.io/crates/lottie) crate renders TGS to a raster after
//! translating the TGS `$VERSION`/`$LOTTIE` JSON), but it is out of scope here; see
//! the module report.
//!
//! # Integration contract
//!
//! The host drives one frame at a time, strictly in this order:
//! ```text
//! preview.begin_frame(now);
//! // ... render the drawer, and for each visible tile call:
//! let action = preview.on_tile(&entry, /* active = */ hovered || focused);
//! // paint `action` (a frame) or fall back to the static thumbnail;
//! let sends = preview.end_frame();
//! for s in sends { client.send(s); }
//! ```
//! The host must also route correlated `downloadFile` replies and `updateFile`
//! updates to [`DrawerPreview::handle_reply`] / [`DrawerPreview::handle_update`],
//! and call [`DrawerPreview::set_epoch`] / [`DrawerPreview::clear`] on auth/account
//! change (like the favorites list itself). Flow:
//! * [`DrawerPreview::begin_frame`] resets the per-frame active set and command queue.
//! * [`DrawerPreview::on_tile`] is called only for **visible** tiles. It marks the
//!   tile active (or stops it), issues a download only when the tile is active and a
//!   slot is free, opens a player when the file completes, and returns a frame to
//!   paint when one is ready.
//! * [`DrawerPreview::end_frame`] stops players whose tile was not seen active this
//!   frame (leaving the drawer close, scrolled off, or hovered-away), reaps
//!   finished/looping players, expires stalled downloads, and evicts beyond the entry
//!   cap. It returns any `downloadFile` JSON the host must send.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use super::favorites::{FavoritesEntry, StickerFormat};
use super::media_prefs::AutoplayKind;
use super::playback::{self, Frame, PlaybackConfig, PlaybackError, Player, SourceSize};
use super::playback_source::{AUTOPLAY_MAX_BYTES, InlineFormat, InlineSource, TransferState};
use super::preview::TdFile;

/// Default concurrent players+downloads budget.
const DEFAULT_MAX_PLAYERS: usize = 2;
/// Default retained-tile cap. Offscreen/inactive entries are only evicted past this.
const DEFAULT_MAX_ENTRIES: usize = 32;
/// How long a `downloadFile` may stay in flight before it is treated as failed.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
/// `@extra` prefix that marks a `downloadFile` as belonging to this controller. Only
/// an exact match of `<prefix><unsigned decimal>` is ever treated as ours, so a
/// malformed or foreign `@extra` is ignored rather than misrouted.
const EXTRA_PREFIX: &str = "fzdp:";

/// Parse an `@extra` value that is expected to be one of ours.
///
/// Returns `None` for anything that is not exactly `<EXTRA_PREFIX><u64>` (a foreign
/// token, a truncated token, or a non-numeric tail). This is the error-handling gate
/// for `handle_reply`: the host may see many `@extra` values it does not own.
fn parse_extra(extra: &str) -> Option<u64> {
    extra.strip_prefix(EXTRA_PREFIX)?.parse::<u64>().ok()
}

/// Configuration for a [`DrawerPreview`] controller.
#[derive(Clone, Debug)]
pub struct DrawerPreviewConfig {
    /// Trusted canonical files root, used to reject a symlink escape on decode.
    pub files_root: PathBuf,
    /// Concurrent players+downloads cap (must be >= 1).
    pub max_players: usize,
    /// Retained tile-state cap (must be >= 1).
    pub max_entries: usize,
    /// Maximum source file size we are willing to decode.
    pub max_file_bytes: u64,
}

impl Default for DrawerPreviewConfig {
    fn default() -> Self {
        Self {
            files_root: PathBuf::new(),
            max_players: DEFAULT_MAX_PLAYERS,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_file_bytes: AUTOPLAY_MAX_BYTES as u64,
        }
    }
}

/// A stable identity for a favorites tile. Use this as the key for any per-tile GPU
/// texture or other persistent host state.
pub fn tile_key(entry: &FavoritesEntry) -> String {
    entry.unique_id.clone()
}

/// Whether an entry is playable by the trusted FFmpeg path.
///
/// * Animations (GIF/MP4; the favorites list deliberately omits `format`) are playable.
/// * A WebM animated sticker is playable.
/// * A static WebP sticker, a TGS (vector/Lottie) sticker, and an unknown format are
///   **not** playable here — the host should show the static thumbnail instead
///   (see the module TGS note).
pub fn playable(entry: &FavoritesEntry) -> bool {
    match entry.format {
        None => true,
        Some(StickerFormat::Webm) => true,
        Some(StickerFormat::Webp | StickerFormat::Tgs | StickerFormat::Other) => false,
    }
}

/// The media `file` id to download for playback (the animation/sticker file id).
/// `None` when the entry is not playable or the id is not a positive `i32`.
pub fn media_file_id(entry: &FavoritesEntry) -> Option<i32> {
    playable(entry)
        .then(|| i32::try_from(entry.file_id).ok())
        .flatten()
        .filter(|id| *id > 0)
}

/// A per-frame decision returned by [`DrawerPreview::on_tile`] so the host can render.
#[derive(Debug)]
pub enum TileAction {
    /// No live frame: the host should paint the static thumbnail / fallback glyph.
    None,
    /// A decoded frame to paint (fixed-size RGBA8).
    Frame {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

/// The media source for one tile (copy of the playable fields we need).
#[derive(Debug, Clone, Copy)]
struct TileSource {
    file_id: i32,
    width: u32,
    height: u32,
}

enum TileState {
    /// Eligible but not yet requested.
    Idle,
    /// A `downloadFile` is outstanding.
    Downloading,
    /// File complete; no player started yet.
    Ready,
    /// A player is streaming frames.
    Playing(Player),
    /// Stopped because the tile was not active this frame. The path is kept, so
    /// re-activating resumes without re-downloading.
    Stopped,
    /// Decode/transfer failed; keep the static thumbnail.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileStateKind {
    Idle,
    Downloading,
    Ready,
    Playing,
    Stopped,
    Failed,
}

fn tile_state_kind(state: &TileState) -> TileStateKind {
    match state {
        TileState::Idle => TileStateKind::Idle,
        TileState::Downloading => TileStateKind::Downloading,
        TileState::Ready => TileStateKind::Ready,
        TileState::Playing(_) => TileStateKind::Playing,
        TileState::Stopped => TileStateKind::Stopped,
        TileState::Failed => TileStateKind::Failed,
    }
}

struct Tile {
    source: TileSource,
    path: Option<PathBuf>,
    state: TileState,
    download_started: Option<Instant>,
}

/// A bounded, credential-free drawer-tile autoplay controller.
pub struct DrawerPreview {
    files_root: Option<PathBuf>,
    limit: usize,
    max_entries: usize,
    max_file_bytes: u64,
    next_extra: Option<u64>,
    /// Auth/account epoch under which the retained tiles live. A change drops every
    /// tile and pending download (see [`DrawerPreview::set_epoch`]); the same epoch
    /// is a no-op so a redundant call never kills live playback.
    epoch: u64,
    /// Whether the drawer is currently shown. When `false`, no *new* downloads are
    /// issued (an in-flight or completed download still advances); setting it back to
    /// `true` resumes and re-requests anything that was deferred.
    visible: bool,
    now: Instant,
    active_this_frame: HashSet<String>,
    commands: Vec<String>,
    tiles: HashMap<String, Tile>,
    extras: HashMap<String, String>,
}

impl DrawerPreview {
    /// Build a controller with the default budget and the given trusted files root.
    pub fn new(files_root: PathBuf) -> Self {
        Self::with_config(DrawerPreviewConfig {
            files_root,
            ..Default::default()
        })
    }

    /// Build a controller with an explicit configuration.
    pub fn with_config(config: DrawerPreviewConfig) -> Self {
        let limit = config.max_players.max(1);
        let max_entries = config.max_entries.max(1);
        let files_root = if config.files_root.as_os_str().is_empty() {
            None
        } else {
            Some(config.files_root)
        };
        Self {
            files_root,
            limit,
            max_entries,
            max_file_bytes: config.max_file_bytes,
            next_extra: Some(0),
            epoch: 0,
            visible: true,
            now: Instant::now(),
            active_this_frame: HashSet::new(),
            commands: Vec::new(),
            tiles: HashMap::new(),
            extras: HashMap::new(),
        }
    }

    /// Drop every tile (auth/account change). Any in-flight player is dropped (its
    /// FFmpeg child is killed) and the next open starts fresh. Pending download
    /// lifetimes (`extras`, in-flight `Downloading` slots) are cleared so a stale
    /// result from a previous epoch can no longer match.
    pub fn clear(&mut self) {
        self.tiles.clear();
        self.extras.clear();
        self.commands.clear();
        self.active_this_frame.clear();
    }

    /// Alias for [`DrawerPreview::clear`], matching the favorites coordinator verb.
    pub fn reset(&mut self) {
        self.clear();
    }

    /// Set the auth/account epoch.
    ///
    /// * Same epoch: **no-op** — a redundant call (e.g. on an unrelated repaint) never
    ///   drops a live player or an in-flight download.
    /// * Changed epoch: every retained tile and every pending download lifetime is
    ///   dropped, and any result that arrives for the old epoch is rejected (its
    ///   `@extra` was removed from [`Self::extras`], so a late `downloadFile` reply
    ///   finds no matching tile and is ignored).
    pub fn set_epoch(&mut self, epoch: u64) {
        if epoch == self.epoch {
            return;
        }
        self.epoch = epoch;
        self.clear();
    }

    /// Set whether the drawer is currently shown. When hidden, no *new* downloads are
    /// issued, but an in-flight download or a completed file still advances; on
    /// re-showing, any tile that was deferred (or failed) is re-requested as it is
    /// looked at again.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.active_this_frame.clear();
            for tile in self.tiles.values_mut() {
                if matches!(tile.state, TileState::Playing(_)) {
                    tile.state = TileState::Stopped;
                }
            }
        }
    }

    /// Pause the controller for a hidden/closed drawer: mark it not visible and stop
    /// every player (paths are kept for resume) so no FFmpeg child keeps streaming while
    /// nothing is shown. Any `downloadFile` JSON queued but not yet sent is dropped
    /// because the drawer is hidden.
    pub fn settle(&mut self) {
        self.set_visible(false);
        self.commands.clear();
    }

    fn cfg(&self) -> PlaybackConfig {
        PlaybackConfig {
            files_root: self.files_root.clone(),
            max_file_bytes: self.max_file_bytes,
            ..Default::default()
        }
    }

    fn active_count(&self) -> usize {
        self.tiles
            .values()
            .filter(|t| matches!(t.state, TileState::Downloading | TileState::Playing(_)))
            .count()
    }

    /// Begin one UI frame. Resets the per-frame active set and the command queue.
    pub fn begin_frame(&mut self, now: Instant) {
        self.now = now;
        self.active_this_frame.clear();
        self.commands.clear();
    }

    /// Drive one visible tile. `active` must be `true` only when the tile is both
    /// visible and hovered/keyboard-focused. Returns a frame to paint or `None`.
    pub fn on_tile(&mut self, entry: &FavoritesEntry, active: bool) -> TileAction {
        if !self.visible {
            return TileAction::None;
        }
        let Some(file_id) = media_file_id(entry) else {
            return TileAction::None;
        };
        let key = tile_key(entry);
        let source = TileSource {
            file_id,
            width: u32::try_from(entry.width.max(1)).unwrap_or(1),
            height: u32::try_from(entry.height.max(1)).unwrap_or(1),
        };

        // Current-file-id validation: a stable `unique_id` must keep the same media
        // file id. If a refreshed list re-points the identity to a new file id, drop
        // the stale path/download/player and treat the tile as brand new, otherwise a
        // download/update meant for the previous file id could be mistaken for this one.
        let mut reset = false;
        {
            let tile = self.tiles.entry(key.clone()).or_insert(Tile {
                source,
                path: None,
                state: TileState::Idle,
                download_started: None,
            });
            if tile.source.file_id != source.file_id {
                tile.source = source;
                tile.path = None;
                tile.download_started = None;
                tile.state = TileState::Idle;
                reset = true;
            }
        }
        if reset {
            // A stale download token for the old file id must never match a tile that
            // has since moved on.
            self.extras.retain(|_, k| k != &key);
        }

        if !active {
            // Not being looked at: stop any live player but keep the path to resume.
            if let Some(tile) = self.tiles.get_mut(&key)
                && matches!(tile.state, TileState::Playing(_))
            {
                tile.state = TileState::Stopped;
            }
            return TileAction::None;
        }

        self.active_this_frame.insert(key.clone());
        let kind = match self.tiles.get(&key) {
            Some(tile) => tile_state_kind(&tile.state),
            None => TileStateKind::Idle,
        };
        let can_transition = self.visible && self.active_count() < self.limit;
        match kind {
            TileStateKind::Idle if can_transition => self.issue_download(&key),
            TileStateKind::Ready | TileStateKind::Stopped if can_transition => {
                self.open_for(&key);
            }
            _ => {}
        }

        if let Some(TileState::Playing(player)) = self.tiles.get_mut(&key).map(|t| &mut t.state)
            && let Some(frame) = player.try_next()
        {
            return TileAction::Frame {
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba,
            };
        }
        TileAction::None
    }

    /// End one UI frame: stop players that were not active, reap finished/looping
    /// players, expire stalled downloads, evict beyond the entry cap, and return the
    /// any `downloadFile` JSON the host should send.
    pub fn end_frame(&mut self) -> Vec<String> {
        let cfg = self.cfg();
        let mut to_fail: Vec<String> = Vec::new();
        let mut to_reopen: Vec<String> = Vec::new();
        for (key, tile) in self.tiles.iter_mut() {
            if !self.active_this_frame.contains(key) {
                match tile.state {
                    TileState::Playing(_) => tile.state = TileState::Stopped,
                    // Retry only after hover/focus has left, not on every
                    // repaint while an unsupported or failed tile stays active.
                    TileState::Failed => tile.state = TileState::Idle,
                    _ => {}
                }
            }
            if let TileState::Downloading = tile.state
                && tile.download_started.is_some_and(|started| {
                    self.now.saturating_duration_since(started) >= DOWNLOAD_TIMEOUT
                })
            {
                to_fail.push(key.clone());
            }
            if let TileState::Playing(player) = &mut tile.state
                && player.is_finished()
            {
                if player.take_error().is_some() {
                    to_fail.push(key.clone());
                } else {
                    to_reopen.push(key.clone());
                }
            }
        }
        for key in to_fail {
            self.mark_failed(&key);
        }
        for key in to_reopen {
            self.reopen(&key, &cfg);
        }
        self.bound_entries();
        self.extras.retain(|_, key| self.tiles.contains_key(key));
        std::mem::take(&mut self.commands)
    }

    /// Handle a correlated `downloadFile` reply (`@extra` match).
    ///
    /// Only exact `fzdp:<u64>` tokens that are still outstanding are routed. A
    /// malformed/foreign token, or a stale token from a cleared epoch, is rejected
    /// here rather than advancing a tile that no longer matches.
    pub fn handle_reply(&mut self, extra: &str, file: &TdFile) {
        if parse_extra(extra).is_none() {
            return;
        }
        let Some(key) = self.extras.get(extra).cloned() else {
            return;
        };
        self.handle_transfer(&key, file);
    }

    /// Retire a single exact request on a TDLib error.
    pub fn handle_error(&mut self, extra: &str) -> bool {
        let Some(key) = self.extras.get(extra).cloned() else {
            return false;
        };
        self.mark_failed(&key);
        true
    }

    /// Handle an `updateFile` update. Only a tile awaiting a download for the same
    /// file id is advanced.
    pub fn handle_update(&mut self, file: &TdFile) {
        let keys: Vec<String> = self
            .tiles
            .iter()
            .filter(|(_, t)| {
                t.source.file_id == file.id && matches!(t.state, TileState::Downloading)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.handle_transfer(&key, file);
        }
    }

    /// Whether any tile is currently streaming frames (used to schedule repaints).
    pub fn has_active_playback(&self) -> bool {
        self.tiles
            .values()
            .any(|t| matches!(t.state, TileState::Playing(_)))
    }

    /// Time until the next outstanding download times out, for a bounded repaint.
    pub fn next_download_timeout(&self) -> Option<Duration> {
        self.tiles
            .values()
            .filter_map(|t| t.download_started)
            .map(|started| DOWNLOAD_TIMEOUT.saturating_sub(started.elapsed()))
            .min()
    }

    fn issue_download(&mut self, key: &str) {
        let Some(file_id) = self.tiles.get(key).map(|t| t.source.file_id) else {
            return;
        };
        let Some(extra) = self.allocate_extra() else {
            self.mark_failed(key);
            return;
        };
        self.extras.insert(extra.clone(), key.to_string());
        let json = download_json(file_id, &extra);
        self.commands.push(json);
        if let Some(tile) = self.tiles.get_mut(key) {
            tile.state = TileState::Downloading;
            tile.download_started = Some(self.now);
        }
    }

    /// Never reuse a token, even after retiring it; TDLib may still reply.
    fn allocate_extra(&mut self) -> Option<String> {
        let token = self.next_extra?;
        self.next_extra = token.checked_add(1);
        Some(format!("{EXTRA_PREFIX}{token}"))
    }

    fn open_for(&mut self, key: &str) {
        let cfg = self.cfg();
        let path = self.tiles.get(key).and_then(|t| t.path.clone());
        let source = self.tiles.get(key).map(|t| t.source);
        if let (Some(path), Some(source)) = (path, source)
            && let Some(player) = Self::open_player_cfg(&cfg, &path, source)
        {
            if let Some(tile) = self.tiles.get_mut(key) {
                tile.state = TileState::Playing(player);
            }
        } else {
            self.mark_failed(key);
        }
    }

    fn reopen(&mut self, key: &str, cfg: &PlaybackConfig) {
        let path = self.tiles.get(key).and_then(|t| t.path.clone());
        let source = self.tiles.get(key).map(|t| t.source);
        if let (Some(path), Some(source)) = (path, source)
            && let Some(player) = Self::open_player_cfg(cfg, &path, source)
        {
            if let Some(tile) = self.tiles.get_mut(key) {
                tile.state = TileState::Playing(player);
            }
        } else {
            self.mark_failed(key);
        }
    }

    fn open_player_cfg(cfg: &PlaybackConfig, path: &Path, source: TileSource) -> Option<Player> {
        Player::open_auto(
            cfg,
            path,
            SourceSize {
                width: source.width,
                height: source.height,
            },
        )
        .ok()
    }

    fn mark_failed(&mut self, key: &str) {
        if let Some(tile) = self.tiles.get_mut(key) {
            tile.state = TileState::Failed;
            tile.download_started = None;
        }
        self.extras.retain(|_, k| k != key);
    }

    fn handle_transfer(&mut self, key: &str, file: &TdFile) {
        let Some(source) = self.tiles.get(key).map(|t| t.source) else {
            return;
        };
        // Reuse the shared transfer gate. `format`/`looping` are not used by the gate;
        // they only carry the source metadata.
        let inline = InlineSource {
            file_id: source.file_id,
            format: InlineFormat::Mp4,
            width: source.width,
            height: source.height,
            looping: true,
            kind: AutoplayKind::Video,
            size: None,
        };
        match inline.transfer(file) {
            TransferState::Waiting => {}
            TransferState::Unavailable => self.mark_failed(key),
            TransferState::Complete(path) => {
                if let Some(tile) = self.tiles.get_mut(key) {
                    tile.path = Some(path);
                    tile.state = TileState::Ready;
                    tile.download_started = None;
                }
                self.extras.retain(|_, k| k != key);
            }
        }
    }

    fn bound_entries(&mut self) {
        while self.tiles.len() > self.max_entries {
            let victim = self
                .tiles
                .iter()
                .find(|(key, tile)| {
                    !self.active_this_frame.contains(*key)
                        && !matches!(tile.state, TileState::Downloading | TileState::Playing(_))
                })
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else { break };
            self.tiles.remove(&victim);
            self.extras.retain(|_, key| key != &victim);
        }
    }
}

/// Build the `downloadFile` JSON for one tile.
fn download_json(file_id: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "downloadFile", "file_id": file_id,
        "priority": 1, "offset": 0, "limit": AUTOPLAY_MAX_BYTES,
        "synchronous": false, "@extra": extra,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Still poster fallback
// ---------------------------------------------------------------------------
//
// Reusable, bounded GIF/MP4-backed **still poster** fallback for drawer tiles the host wants
// a poster for: no usable *supplied* thumbnail (`FavoritesEntry::display_file_id` is `None`)
// OR a supplied thumbnail that failed to decode (`thumbnail_failed`). Where the inline
// autoplay controller streams frames, this controller produces exactly **one** decoded frame
// (a poster) per eligible tile, so a visible tile without a real thumbnail can show
// something instead of a glyph.
//
// # Contract
// * **Bounded.** At most one FFmpeg still-extraction worker runs at a time, downloads are
//   capped ([`DrawerPostersConfig::max_downloads`]), the retained tile state is capped
//   ([`DrawerPostersConfig::max_entries`]), and a single frame is held per tile in memory.
//   Both the download and the extraction have deadlines; on a timeout, cancel, or offscreen
//   eviction the live FFmpeg child is **killed** (never merely dropped via a receiver), so
//   no subprocess lingers and the worker slot is genuinely freed.
// * **Memory only.** The still is retained in memory; there is no disk cache I/O, so nothing
//   grows across processes and an account/epoch change simply drops the in-memory state.
// * **Negative cache.** A failed tile (missing/corrupt/oversized/unknown source, a deadline
//   pass) is remembered and not retried every frame.
// * **Shared transfer / no autoplay.** The request is the ordinary `downloadFile` for the
//   media file id; TDLib shares the same-file transfer with hover playback (same-file
//   limits supersede). The controller never autoplays — it extracts one still and stops.
// * **Prefer live reuse.** When the host already has a decoded first frame for a tile
//   (e.g. from inline autoplay), pass it as `on_tile`'s `playback_frame`; it is used
//   instead of a fresh extraction, and any pending download/extraction is cancelled.
//
// The host drives it like the autoplay controller but per *visible* tile (regardless of
// hover/focus), routing `fzpg:`-owned `downloadFile` replies/updates and calling `end_frame`
// each frame to reap and to return any queued commands.
//
/// `@extra` prefix for still-poster `downloadFile` requests. Deliberately `fzpg:`, an unused
/// exact token: the poll handler already owns `fzpo:`, so a poster reply must never collide
/// with it, and the autoplay controller owns `fzdp:`. A poster reply is never misrouted.
const POSTER_EXTRA_PREFIX: &str = "fzpg:";
/// Default retained-tile cap for the poster cache.
const DEFAULT_MAX_POSTER_ENTRIES: usize = 32;
/// Default concurrent poster downloads cap.
const DEFAULT_MAX_POSTER_DOWNLOADS: usize = 4;
/// How long a poster `downloadFile` may stay in flight before it is treated as failed.
const POSTER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a single still extraction may run before the worker is abandoned.
const POSTER_EXTRACT_TIMEOUT: Duration = Duration::from_secs(20);
/// Default still seek: the first frame (fastest, most robust for GIF sources).
const POSTER_AT_SECS: f64 = 0.0;

/// Parse an `@extra` value that is expected to be a poster token.
fn parse_poster_extra(extra: &str) -> Option<u64> {
    extra.strip_prefix(POSTER_EXTRA_PREFIX)?.parse::<u64>().ok()
}

/// Configuration for a [`DrawerPosters`] controller.
#[derive(Clone, Debug)]
pub struct DrawerPostersConfig {
    /// Trusted canonical files root, used for source validation and the FFmpeg child's path
    /// allow-list. (The poster cache itself is memory-only — no disk cache I/O.)
    pub files_root: PathBuf,
    /// Retained tile-state cap (must be >= 1).
    pub max_entries: usize,
    /// Concurrent poster downloads cap (must be >= 1). TDLib still shares the transfer.
    pub max_downloads: usize,
    /// How long a `downloadFile` may stay in flight before it is treated as failed.
    pub download_timeout: Duration,
    /// How long a single still extraction may run before the worker is abandoned.
    pub extract_timeout: Duration,
    /// Seek time for the extracted still (seconds); 0.0 is the first frame.
    pub poster_at_secs: f64,
}

impl Default for DrawerPostersConfig {
    fn default() -> Self {
        Self {
            files_root: PathBuf::new(),
            max_entries: DEFAULT_MAX_POSTER_ENTRIES,
            max_downloads: DEFAULT_MAX_POSTER_DOWNLOADS,
            download_timeout: POSTER_DOWNLOAD_TIMEOUT,
            extract_timeout: POSTER_EXTRACT_TIMEOUT,
            poster_at_secs: POSTER_AT_SECS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PosterStateKind {
    Eligible,
    Downloading,
    Extracting,
    Ready,
    Failed,
}

fn poster_state_kind(state: &PosterState) -> PosterStateKind {
    match state {
        PosterState::Eligible => PosterStateKind::Eligible,
        PosterState::Downloading => PosterStateKind::Downloading,
        PosterState::Extracting => PosterStateKind::Extracting,
        PosterState::Ready { .. } => PosterStateKind::Ready,
        PosterState::Failed => PosterStateKind::Failed,
    }
}

enum PosterState {
    /// Eligible: visible, playable, no supplied thumbnail; not yet requested.
    Eligible,
    /// A `downloadFile` is outstanding.
    Downloading,
    /// File complete; a still extraction is queued or running.
    Extracting,
    /// A still frame is available (extracted or reused from playback).
    Ready { still: Frame },
    /// The tile cannot produce a poster (negative cache: do not retry).
    Failed,
}

struct PosterTile {
    source: TileSource,
    path: Option<PathBuf>,
    state: PosterState,
    download_started: Option<Instant>,
}

struct ExtractJob {
    key: String,
    path: PathBuf,
    source: TileSource,
}

struct ExtractWorker {
    key: String,
    rx: mpsc::Receiver<Result<Frame, PlaybackError>>,
    handle: playback::StillHandle,
    started: Instant,
    cancelled: bool,
}

/// A bounded still-poster controller: extracts exactly one frame per eligible tile and holds
/// it in memory. See the module-level contract above.
pub struct DrawerPosters {
    files_root: Option<PathBuf>,
    max_entries: usize,
    max_downloads: usize,
    download_timeout: Duration,
    extract_timeout: Duration,
    poster_at_secs: f64,
    epoch: u64,
    visible: bool,
    now: Instant,
    active_visible: HashSet<String>,
    commands: Vec<String>,
    tiles: HashMap<String, PosterTile>,
    extras: HashMap<String, String>,
    next_extra: Option<u64>,
    extract_queue: VecDeque<ExtractJob>,
    worker: Option<ExtractWorker>,
}

impl Drop for DrawerPosters {
    fn drop(&mut self) {
        self.kill_worker();
    }
}

impl DrawerPosters {
    /// Build a controller with the default budget and the given trusted files root.
    pub fn new(files_root: PathBuf) -> Self {
        Self::with_config(DrawerPostersConfig {
            files_root,
            ..Default::default()
        })
    }

    /// Build a controller with an explicit configuration.
    pub fn with_config(config: DrawerPostersConfig) -> Self {
        let files_root = if config.files_root.as_os_str().is_empty() {
            None
        } else {
            Some(config.files_root)
        };
        Self {
            files_root,
            max_entries: config.max_entries.max(1),
            max_downloads: config.max_downloads.max(1),
            download_timeout: config.download_timeout,
            extract_timeout: config.extract_timeout,
            poster_at_secs: config.poster_at_secs,
            epoch: 0,
            visible: true,
            now: Instant::now(),
            active_visible: HashSet::new(),
            commands: Vec::new(),
            tiles: HashMap::new(),
            extras: HashMap::new(),
            next_extra: Some(0),
            extract_queue: VecDeque::new(),
            worker: None,
        }
    }

    /// Drop every tile and pending download/extraction (auth/account change). Any live
    /// extraction child is killed so no subprocess lingers across the reset.
    pub fn clear(&mut self) {
        self.kill_worker();
        self.tiles.clear();
        self.extras.clear();
        self.commands.clear();
        self.active_visible.clear();
        self.extract_queue.clear();
    }

    /// Alias for [`DrawerPosters::clear`].
    pub fn reset(&mut self) {
        self.clear();
    }

    /// Set the auth/account epoch. A same-epoch call is a no-op; a changed epoch drops all
    /// in-memory poster/down-load state (memory only — nothing persists across processes).
    pub fn set_epoch(&mut self, epoch: u64) {
        if epoch == self.epoch {
            return;
        }
        self.epoch = epoch;
        self.clear();
    }

    /// Set whether the drawer is shown. When hidden, no new downloads are issued
    /// (`on_tile` returns `None`), but in-flight downloads/extractions still advance.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.active_visible.clear();
        }
    }

    /// Begin one UI frame: advance the controller's clock and reset the per-frame visible
    /// set and command queue. Call once per frame before [`DrawerPosters::on_tile`].
    pub fn begin_frame(&mut self, now: Instant) {
        self.now = now;
        self.active_visible.clear();
        self.commands.clear();
    }

    /// Drive one visible tile for which the host wants a still poster. A poster is produced
    /// when `thumbnail_failed` is `true` (the host knows the supplied thumbnail could not be
    /// decoded) OR the entry has no supplied thumbnail at all. This lets a caller request a
    /// poster for a *failed* supplied thumbnail, not just an absent one. `playback_frame`,
    /// when provided (e.g. a decoded first frame from inline autoplay), is preferred over a
    /// fresh extraction and cancels any pending download/extraction.
    pub fn on_tile(
        &mut self,
        entry: &FavoritesEntry,
        thumbnail_failed: bool,
        playback_frame: Option<Frame>,
    ) -> TileAction {
        if !self.visible {
            return TileAction::None;
        }
        // Poster only for FFmpeg-playable media, and only when there is no usable supplied
        // thumbnail (`display_file_id` absent) or the caller explicitly reports a failure.
        if !playable(entry) || (entry.display_file_id.is_some() && !thumbnail_failed) {
            return TileAction::None;
        }
        let Some(file_id) = media_file_id(entry) else {
            return TileAction::None;
        };
        let key = tile_key(entry);
        let source = TileSource {
            file_id,
            width: u32::try_from(entry.width.max(1)).unwrap_or(1),
            height: u32::try_from(entry.height.max(1)).unwrap_or(1),
        };
        if !self.tiles.contains_key(&key) && self.tiles.len() >= self.max_entries {
            let victim = self
                .tiles
                .iter()
                .find(|(k, t)| {
                    !self.active_visible.contains(*k)
                        && !matches!(t.state, PosterState::Downloading | PosterState::Extracting)
                })
                .map(|(k, _)| k.clone());
            if let Some(victim) = victim {
                self.tiles.remove(&victim);
            } else {
                return TileAction::None;
            }
        }
        self.active_visible.insert(key.clone());

        if let Some(frame) = playback_frame {
            self.stash_playback_frame(&key, source, frame.clone());
            return TileAction::Frame {
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba,
            };
        }

        let reset = {
            let tile = self.tiles.entry(key.clone()).or_insert(PosterTile {
                source,
                path: None,
                state: PosterState::Eligible,
                download_started: None,
            });
            if tile.source.file_id != source.file_id {
                tile.source = source;
                tile.path = None;
                tile.download_started = None;
                tile.state = PosterState::Eligible;
                true
            } else {
                false
            }
        };
        if reset {
            self.cancel_tile_work(&key);
        }

        let kind = self
            .tiles
            .get(&key)
            .map(|t| poster_state_kind(&t.state))
            .unwrap_or(PosterStateKind::Eligible);
        if kind == PosterStateKind::Eligible && self.download_count() < self.max_downloads {
            self.issue_download(&key);
        }

        if let Some(PosterState::Ready { still }) = &self.tiles.get(&key).map(|t| &t.state) {
            return TileAction::Frame {
                width: still.width,
                height: still.height,
                rgba: still.rgba.clone(),
            };
        }
        TileAction::None
    }

    /// End one frame: reap a finished extraction, expire stalled downloads, evict beyond the
    /// cap, and return any queued `downloadFile` JSON.
    pub fn end_frame(&mut self) -> Vec<String> {
        self.drain_worker();
        self.pump_extract();
        let mut to_fail = Vec::new();
        for (key, tile) in &self.tiles {
            if matches!(tile.state, PosterState::Downloading)
                && tile.download_started.is_some_and(|started| {
                    self.now.saturating_duration_since(started) >= self.download_timeout
                })
            {
                to_fail.push(key.clone());
            }
        }
        for key in to_fail {
            self.mark_failed(&key);
        }
        self.bound_entries();
        self.extras.retain(|_, key| self.tiles.contains_key(key));
        std::mem::take(&mut self.commands)
    }

    /// Handle a correlated `downloadFile` reply (`fzpg:`-owned exact token).
    pub fn handle_reply(&mut self, extra: &str, file: &TdFile) {
        if parse_poster_extra(extra).is_none() {
            return;
        }
        let Some(key) = self.extras.get(extra).cloned() else {
            return;
        };
        self.route_transfer(&key, file);
    }

    /// Retire a single exact poster request on a TDLib error.
    pub fn handle_error(&mut self, extra: &str) -> bool {
        let Some(key) = self.extras.get(extra).cloned() else {
            return false;
        };
        self.mark_failed(&key);
        true
    }

    /// Handle an `updateFile` update for a poster-downloading tile of the same file id.
    pub fn handle_update(&mut self, file: &TdFile) {
        let keys: Vec<String> = self
            .tiles
            .iter()
            .filter(|(_, t)| {
                t.source.file_id == file.id && matches!(t.state, PosterState::Downloading)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.route_transfer(&key, file);
        }
    }

    /// Whether any tile is currently downloading or extracting a poster (used to schedule
    /// repaints so a completed still surfaces promptly even without further input).
    pub fn is_busy(&self) -> bool {
        self.worker.is_some()
            || self
                .tiles
                .values()
                .any(|t| matches!(t.state, PosterState::Downloading | PosterState::Extracting))
    }

    /// Time until the earliest in-flight download or extraction deadline, for a bounded
    /// repaint while a poster is still being produced.
    pub fn next_deadline(&self) -> Option<Duration> {
        let mut best: Option<Duration> = None;
        for tile in self.tiles.values() {
            if matches!(tile.state, PosterState::Downloading)
                && let Some(started) = tile.download_started
            {
                let remaining = self.download_timeout.saturating_sub(started.elapsed());
                best = Some(best.map_or(remaining, |b: Duration| b.min(remaining)));
            }
        }
        if let Some(worker) = &self.worker {
            let remaining = self
                .extract_timeout
                .saturating_sub(worker.started.elapsed());
            best = Some(best.map_or(remaining, |b: Duration| b.min(remaining)));
        }
        best
    }

    fn cfg(&self) -> PlaybackConfig {
        PlaybackConfig {
            files_root: self.files_root.clone(),
            max_file_bytes: AUTOPLAY_MAX_BYTES as u64,
            max_output_dim: 160,
            ..Default::default()
        }
    }

    fn download_count(&self) -> usize {
        self.tiles
            .values()
            .filter(|t| matches!(t.state, PosterState::Downloading))
            .count()
    }

    fn issue_download(&mut self, key: &str) {
        let Some(file_id) = self.tiles.get(key).map(|t| t.source.file_id) else {
            return;
        };
        let Some(extra) = self.allocate_poster_extra() else {
            self.mark_failed(key);
            return;
        };
        self.extras.insert(extra.clone(), key.to_string());
        self.commands.push(download_json(file_id, &extra));
        if let Some(tile) = self.tiles.get_mut(key) {
            tile.state = PosterState::Downloading;
            tile.download_started = Some(self.now);
        }
    }

    fn allocate_poster_extra(&mut self) -> Option<String> {
        let token = self.next_extra?;
        self.next_extra = token.checked_add(1);
        Some(format!("{POSTER_EXTRA_PREFIX}{token}"))
    }

    fn route_transfer(&mut self, key: &str, file: &TdFile) {
        let Some(source) = self.tiles.get(key).map(|t| t.source) else {
            return;
        };
        // Reuse the shared transfer gate so a poster honours the exact same limits as
        // hover playback; `format`/`looping` are only source metadata.
        let inline = InlineSource {
            file_id: source.file_id,
            format: InlineFormat::Mp4,
            width: source.width,
            height: source.height,
            looping: true,
            kind: AutoplayKind::Video,
            size: None,
        };
        match inline.transfer(file) {
            TransferState::Waiting => {}
            TransferState::Unavailable => self.mark_failed(key),
            TransferState::Complete(path) => {
                if let Some(tile) = self.tiles.get_mut(key) {
                    tile.path = Some(path.clone());
                    tile.state = PosterState::Extracting;
                    tile.download_started = None;
                }
                self.extras.retain(|_, k| k != key);
                self.extract_queue.push_back(ExtractJob {
                    key: key.to_string(),
                    path,
                    source,
                });
                self.pump_extract();
            }
        }
    }

    fn mark_failed(&mut self, key: &str) {
        if let Some(tile) = self.tiles.get_mut(key) {
            tile.state = PosterState::Failed;
            tile.download_started = None;
        }
        self.extras.retain(|_, k| k != key);
        self.extract_queue.retain(|job| job.key != key);
    }

    fn stash_playback_frame(&mut self, key: &str, source: TileSource, frame: Frame) {
        self.cancel_tile_work(key);
        let tile = self.tiles.entry(key.to_string()).or_insert(PosterTile {
            source,
            path: None,
            state: PosterState::Eligible,
            download_started: None,
        });
        if tile.source.file_id != source.file_id {
            tile.source = source;
            tile.path = None;
            tile.download_started = None;
        }
        tile.state = PosterState::Ready {
            still: frame.clone(),
        };
    }

    fn cancel_tile_work(&mut self, key: &str) {
        self.extras.retain(|_, k| k != key);
        self.extract_queue.retain(|job| job.key != key);
        if self.worker.as_ref().is_some_and(|w| w.key == key) {
            // Kill the live child so the slot is genuinely free and no subprocess lingers.
            self.kill_worker();
        }
    }

    fn pump_extract(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some(job) = self.extract_queue.pop_front() else {
            return;
        };
        let cfg = self.cfg();
        let at_secs = self.poster_at_secs;
        let path = job.path.clone();
        let source = job.source;
        let (rx, handle) = playback::spawn_still(
            cfg,
            path,
            SourceSize {
                width: source.width,
                height: source.height,
            },
            at_secs,
        );
        self.worker = Some(ExtractWorker {
            key: job.key,
            rx,
            handle,
            started: self.now,
            cancelled: false,
        });
    }

    /// Cancel the extraction. Keep its slot until the worker has reaped the child.
    fn kill_worker(&mut self) {
        if let Some(worker) = &mut self.worker
            && !worker.cancelled
        {
            worker.cancelled = true;
            playback::kill_still(&worker.handle);
        }
    }

    fn drain_worker(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            return;
        };
        match worker.rx.try_recv() {
            Err(TryRecvError::Empty) if worker.cancelled => {
                self.worker = Some(worker);
            }
            _ if worker.cancelled => {}
            Ok(Ok(frame)) => {
                let key = worker.key.clone();
                if let Some(tile) = self.tiles.get_mut(&key) {
                    tile.state = PosterState::Ready { still: frame };
                    tile.download_started = None;
                }
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                let key = worker.key.clone();
                self.mark_failed(&key);
            }
            Err(TryRecvError::Empty) => {
                if self.now.saturating_duration_since(worker.started) >= self.extract_timeout {
                    // The worker is still running (or blocked): kill its child so the slot is
                    // freed and the subprocess is bounded by a real kill/wait, not by dropping
                    // the receiver. The detached worker reaps it and exits.
                    playback::kill_still(&worker.handle);
                    worker.cancelled = true;
                    let key = worker.key.clone();
                    self.mark_failed(&key);
                    self.worker = Some(worker);
                } else {
                    self.worker = Some(worker);
                }
            }
        }
        self.pump_extract();
    }

    fn bound_entries(&mut self) {
        while self.tiles.len() > self.max_entries {
            let victim = self
                .tiles
                .iter()
                .find(|(key, tile)| {
                    !self.active_visible.contains(*key)
                        && !matches!(
                            tile.state,
                            PosterState::Downloading | PosterState::Extracting
                        )
                })
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else { break };
            self.tiles.remove(&victim);
            self.extras.retain(|_, k| k != &victim);
            self.extract_queue.retain(|job| job.key != victim);
            if self.worker.as_ref().is_some_and(|w| w.key == victim) {
                // Kill the live child before freeing the slot (no lingering subprocess).
                self.kill_worker();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::favorites::{FavoritesEntry, StickerFormat};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    fn have_ffmpeg() -> bool {
        Player::available(Path::new("/usr/bin/ffmpeg"))
    }

    /// Panic (never skip) when a drawer playback test cannot find the FFmpeg binary the
    /// decode worker will use, naming the resolved path and the `FUZZYGRAM_FFMPEG`
    /// override. The worker resolves it through `PlaybackConfig::default()` (env override
    /// else platform default), so this must match that resolution, not the `/usr/bin`-only
    /// [`have_ffmpeg`] gate used by the non-playback tests.
    fn require_ffmpeg() {
        let cfg = PlaybackConfig::default();
        if !Player::available(&cfg.ffmpeg) {
            let override_hint = match std::env::var_os("FUZZYGRAM_FFMPEG") {
                Some(v) => format!(" (FUZZYGRAM_FFMPEG={v:?})"),
                None => String::new(),
            };
            panic!(
                "drawer playback tests need an ffmpeg binary at {:?}{override_hint}; \
                 set FUZZYGRAM_FFMPEG to that binary",
                cfg.ffmpeg
            );
        }
    }

    /// A real, valid fixture directory containing a decodable 1x1 GIF. The async decode
    /// worker canonicalizes the source path; a nonexistent `/fixture/dance.mp4` returns
    /// `MissingFile`, whose error races the `Playing`/`Stopped` assertions under load.
    /// Pointing the playback tests at a real file that actually decodes makes them
    /// deterministic on every platform and drops the POSIX `/fixture` literal.
    fn fixture_root() -> PathBuf {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        ROOT.get_or_init(|| {
            let dir =
                std::env::temp_dir().join(format!("fz-drawer-fixture-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // Minimal valid 1x1 transparent GIF (decoded by FFmpeg on every CI platform).
            std::fs::write(
                dir.join("dance.gif"),
                [
                    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00,
                    0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00,
                    0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02,
                    0x44, 0x01, 0x00, 0x3b,
                ],
            )
            .unwrap();
            dir
        })
        .clone()
    }

    fn animation() -> FavoritesEntry {
        FavoritesEntry {
            unique_id: "u-anim".to_string(),
            file_id: 7,
            width: 100,
            height: 100,
            duration: 5,
            format: None,
            emoji: None,
            name: Some("dance.mp4".to_string()),
            display_file_id: Some(99),
        }
    }

    fn webm_sticker() -> FavoritesEntry {
        FavoritesEntry {
            unique_id: "u-webm".to_string(),
            file_id: 22,
            width: 64,
            height: 64,
            duration: 0,
            format: Some(StickerFormat::Webm),
            emoji: Some("👍".to_string()),
            name: None,
            display_file_id: Some(88),
        }
    }

    fn tgs_sticker() -> FavoritesEntry {
        FavoritesEntry {
            unique_id: "u-tgs".to_string(),
            file_id: 33,
            width: 64,
            height: 64,
            duration: 0,
            format: Some(StickerFormat::Tgs),
            emoji: Some("😀".to_string()),
            name: None,
            display_file_id: Some(77),
        }
    }

    /// A fully-completed transfer for `id` that passes the shared transfer gate.
    fn complete_file(id: i32) -> TdFile {
        TdFile {
            id,
            size: 1024,
            local_path: Some(
                fixture_root()
                    .join("dance.gif")
                    .to_string_lossy()
                    .into_owned(),
            ),
            download_completed: true,
            downloaded_prefix_size: 1024,
            download_offset: 0,
        }
    }

    /// A transfer that reaches "complete" but fails the gate (offset != 0), so the
    /// tile is marked Failed rather than Ready.
    fn offset_file(id: i32) -> TdFile {
        TdFile {
            id,
            size: 1024,
            local_path: Some(
                fixture_root()
                    .join("dance.gif")
                    .to_string_lossy()
                    .into_owned(),
            ),
            download_completed: true,
            downloaded_prefix_size: 1024,
            download_offset: 1,
        }
    }

    #[test]
    fn inactive_completed_downloads_are_evictable() {
        let now = Instant::now();
        let mut preview = DrawerPreview::new(fixture_root());
        preview.max_entries = 1;
        let entry = animation();
        preview.begin_frame(now);
        preview.on_tile(&entry, true);
        let commands = preview.end_frame();
        let command: serde_json::Value = serde_json::from_str(&commands[0]).unwrap();
        preview.handle_reply(
            command["@extra"].as_str().unwrap(),
            &complete_file(media_file_id(&entry).unwrap()),
        );
        let next = webm_sticker();
        preview.begin_frame(now);
        preview.on_tile(&next, true);
        preview.end_frame();
        assert_eq!(preview.tiles.len(), 1);
        assert!(preview.tiles.contains_key(&tile_key(&next)));
    }

    #[test]
    fn playable_and_media_id_vec() {
        assert!(playable(&animation()));
        assert_eq!(media_file_id(&animation()), Some(7));
        assert!(playable(&webm_sticker()));
        assert_eq!(media_file_id(&webm_sticker()), Some(22));
        // Static WebP, TGS and unknown formats are not ffmpeg-playable: only the
        // static thumbnail is shown.
        assert!(!playable(&tgs_sticker()));
        let static_webp = FavoritesEntry {
            format: Some(StickerFormat::Webp),
            ..tgs_sticker()
        };
        assert!(!playable(&static_webp));
        assert_eq!(media_file_id(&static_webp), None);
        // A non-positive id yields no media download.
        let bad = FavoritesEntry {
            file_id: 0,
            ..animation()
        };
        assert_eq!(media_file_id(&bad), None);
    }

    #[test]
    fn tile_key_is_stable_and_not_file_id() {
        assert_eq!(tile_key(&animation()), "u-anim");
        assert_ne!(tile_key(&animation()), "7");
    }

    #[test]
    fn exhausted_preview_tokens_are_never_reused() {
        let mut dp = DrawerPreview::new(PathBuf::from("/unused"));
        dp.next_extra = Some(u64::MAX);
        assert_eq!(dp.allocate_extra(), Some(format!("fzdp:{}", u64::MAX)));
        assert_eq!(dp.allocate_extra(), None);
        dp.begin_frame(Instant::now());
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        assert!(dp.end_frame().is_empty());
    }

    #[test]
    fn active_tile_issues_one_download_and_inactive_does_not() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();

        // A hidden tile issues nothing.
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&animation(), false), TileAction::None));
        assert!(dp.end_frame().is_empty());

        // An active tile issues exactly one bounded download.
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["@type"], "downloadFile");
        assert_eq!(value["file_id"], 7);
        assert_eq!(value["limit"], AUTOPLAY_MAX_BYTES);
        assert_eq!(dp.tiles["u-anim"].source.file_id, 7);

        // A second active tile fits within the 2-slot budget (only one download is in
        // flight), so it also starts downloading.
        dp.begin_frame(now);
        assert!(matches!(
            dp.on_tile(&webm_sticker(), true),
            TileAction::None
        ));
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["file_id"], 22);

        // A third animation tile is now blocked: both slots are used (7 and 22 are
        // downloading), so no new download is issued.
        let third = FavoritesEntry {
            unique_id: "u-third".to_string(),
            file_id: 55,
            ..animation()
        };
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&third, true), TileAction::None));
        assert!(dp.end_frame().is_empty(), "cap must hold");
    }

    #[test]
    fn transfer_completion_moves_to_ready_and_then_opens_a_player() {
        require_ffmpeg();
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        let _ = dp.end_frame();

        // A partial update stays awaiting.
        dp.handle_update(&TdFile {
            id: 7,
            size: 100,
            local_path: Some(
                fixture_root()
                    .join("dance.gif")
                    .to_string_lossy()
                    .into_owned(),
            ),
            download_completed: false,
            downloaded_prefix_size: 50,
            download_offset: 0,
        });
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Downloading
        );

        // A complete transfer moves to Ready.
        dp.handle_update(&TdFile {
            id: 7,
            size: 100,
            local_path: Some(
                fixture_root()
                    .join("dance.gif")
                    .to_string_lossy()
                    .into_owned(),
            ),
            download_completed: true,
            downloaded_prefix_size: 100,
            download_offset: 0,
        });
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Ready
        );
        assert!(dp.tiles["u-anim"].path.is_some());

        // The next active frame opens a player: the player handle exists synchronously and
        // the decodable fixture yields no asynchronous error.
        dp.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Playing
        );
        assert!(dp.has_active_playback());
    }

    #[test]
    fn end_frame_stops_a_tile_that_was_not_active() {
        require_ffmpeg();
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        // Drive it to Ready, then open a player on the next active frame.
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        dp.handle_update(&TdFile {
            id: 7,
            size: 1024,
            local_path: Some(
                fixture_root()
                    .join("dance.gif")
                    .to_string_lossy()
                    .into_owned(),
            ),
            download_completed: true,
            downloaded_prefix_size: 1024,
            download_offset: 0,
        });
        dp.begin_frame(now + Duration::from_millis(16));
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Playing
        );

        // If the tile is no longer looked at this frame, end_frame parks the player.
        dp.begin_frame(now + Duration::from_millis(32));
        dp.on_tile(&animation(), false);
        let _ = dp.end_frame();
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Stopped
        );
        assert!(dp.tiles["u-anim"].path.is_some(), "path is kept for resume");
        assert!(!dp.has_active_playback());
    }

    #[test]
    fn clear_resets_everything() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        assert_eq!(dp.tiles.len(), 1);
        dp.clear();
        assert!(dp.tiles.is_empty());
        assert!(dp.extras.is_empty());
    }

    #[test]
    fn set_epoch_same_epoch_is_a_noop() {
        require_ffmpeg();
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        dp.handle_update(&complete_file(7));
        dp.begin_frame(now + Duration::from_millis(16));
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Playing
        );

        // Redundant same-epoch call must not kill the live player.
        dp.set_epoch(0);
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Playing
        );
        assert!(dp.has_active_playback());
    }

    #[test]
    fn set_epoch_changed_epoch_clears_pending_and_rejects_stale() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        assert_eq!(dp.tiles.len(), 1);
        assert_eq!(dp.extras.len(), 1);

        // Changed epoch drops every tile and the pending download lifetime.
        dp.set_epoch(2);
        assert!(dp.tiles.is_empty());
        assert!(dp.extras.is_empty());

        // A late reply for the cleared epoch token is rejected: nothing to advance.
        dp.handle_reply("fzdp:0", &complete_file(7));
        assert!(dp.tiles.is_empty());

        // A live tile is never dropped by a same-epoch call after a re-open.
        dp.begin_frame(now + Duration::from_millis(16));
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        assert_eq!(dp.tiles.len(), 1);
        dp.set_epoch(2);
        assert_eq!(dp.tiles.len(), 1, "same epoch must not clear a live tile");
    }

    #[test]
    fn file_id_change_for_a_stable_identity_resets_the_tile() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true); // file_id 7, token fzdp:0
        let _ = dp.end_frame();
        assert_eq!(dp.tiles["u-anim"].source.file_id, 7);

        // The list refreshed and re-pointed the same unique_id to file id 9.
        let mut moved = animation();
        moved.file_id = 9;
        dp.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(dp.on_tile(&moved, true), TileAction::None));
        assert_eq!(dp.tiles["u-anim"].source.file_id, 9);
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(
            value["file_id"], 9,
            "a fresh download must use the new file id"
        );

        // The stale token for the old file id no longer matches; only a reply for the
        // current outstanding token advances the tile.
        dp.handle_reply("fzdp:0", &complete_file(7));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Downloading
        );
        dp.handle_update(&complete_file(9));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Ready
        );
    }

    #[test]
    fn a_failed_tile_is_retried_only_after_deactivation() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();
        // A "complete" transfer that fails the gate marks the tile Failed.
        dp.handle_update(&offset_file(7));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Failed
        );

        // Remaining active cannot cause an automatic retry loop.
        dp.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        assert!(dp.end_frame().is_empty());

        dp.begin_frame(now + Duration::from_millis(32));
        dp.on_tile(&animation(), false);
        assert!(dp.end_frame().is_empty());

        dp.begin_frame(now + Duration::from_millis(48));
        dp.on_tile(&animation(), true);
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["file_id"], 7);
    }

    #[test]
    fn error_only_retires_the_matching_download() {
        let mut dp = DrawerPreview::new(fixture_root());
        dp.begin_frame(Instant::now());
        dp.on_tile(&animation(), true);
        assert_eq!(dp.end_frame().len(), 1);
        assert!(!dp.handle_error("fzdp:1"));
        assert!(dp.handle_error("fzdp:0"));
        assert!(!dp.handle_error("fzdp:0"));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Failed
        );
    }

    #[test]
    fn hidden_drawer_does_not_issue_new_downloads() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.set_visible(false);
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&animation(), true), TileAction::None));
        assert!(
            dp.end_frame().is_empty(),
            "hidden drawer must not request downloads"
        );

        // Showing the drawer again issues the deferred request.
        dp.set_visible(true);
        dp.begin_frame(now + Duration::from_millis(16));
        dp.on_tile(&animation(), true);
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["file_id"], 7);
    }

    #[test]
    fn extra_tokens_are_never_reused_while_pending() {
        let mut dp = DrawerPreview::new(fixture_root());
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let extra = dp.allocate_extra().unwrap();
            assert!(seen.insert(extra.clone()), "token {extra} was reused");
            // Mark it pending so the allocator must skip it.
            dp.extras.insert(extra, String::new());
        }
        assert_eq!(seen.len(), 1000);
    }

    #[test]
    fn parse_extra_rejects_foreign_and_malformed() {
        assert_eq!(parse_extra("fzdp:0"), Some(0));
        assert_eq!(parse_extra("fzdp:123"), Some(123));
        assert_eq!(parse_extra("fzm:4"), None, "another subsystem's token");
        assert_eq!(parse_extra("fzdp:"), None);
        assert_eq!(parse_extra("fzdp:abc"), None);
        assert_eq!(parse_extra("fzdp:-1"), None);
        assert_eq!(parse_extra(""), None);
    }

    #[test]
    fn handle_reply_ignores_foreign_or_malformed_extra() {
        let mut dp = DrawerPreview::new(fixture_root());
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&animation(), true);
        let _ = dp.end_frame();

        // A foreign and a malformed token must not advance the pending tile.
        dp.handle_reply("another:0", &complete_file(7));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Downloading
        );
        dp.handle_reply("fzdp:", &complete_file(7));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Downloading
        );

        // The exact outstanding token advances it.
        dp.handle_reply("fzdp:0", &complete_file(7));
        assert_eq!(
            tile_state_kind(&dp.tiles["u-anim"].state),
            TileStateKind::Ready
        );
    }

    /// Real decode path: a GIF fixture downloads, completes, opens, and yields frames.
    #[test]
    fn real_gif_tile_produces_frames() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("fz-drawer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gif = dir.join("s.gif");
        let mut cmd = std::process::Command::new("/usr/bin/ffmpeg");
        cmd.arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg("testsrc=size=32x32:rate=5")
            .arg("-t")
            .arg("1")
            .arg("-pix_fmt")
            .arg("rgba")
            .arg("-f")
            .arg("gif")
            .arg(&gif)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("ffmpeg fixture");
        assert!(gif.exists());

        let mut dp = DrawerPreview::new(dir.clone());
        let mut anim = animation();
        anim.file_id = 42;
        anim.unique_id = "u-real".to_string();
        anim.width = 32;
        anim.height = 32;
        dp.begin_frame(Instant::now());
        assert!(matches!(dp.on_tile(&anim, true), TileAction::None));
        let _ = dp.end_frame();

        dp.handle_update(&TdFile {
            id: 42,
            size: 1,
            local_path: Some(gif.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 1,
            download_offset: 0,
        });

        // Poll for a frame: open a player then pull until one arrives.
        let mut got = false;
        for _ in 0..200 {
            dp.begin_frame(Instant::now());
            let action = dp.on_tile(&anim, true);
            let _ = dp.end_frame();
            if let TileAction::Frame {
                width,
                height,
                rgba,
            } = action
            {
                assert_eq!((width, height), (32, 32));
                assert_eq!(rgba.len(), (32 * 32 * 4) as usize);
                got = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got, "expected at least one real decoded frame");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn poster_entry() -> FavoritesEntry {
        FavoritesEntry {
            unique_id: "u-post".to_string(),
            file_id: 77,
            width: 32,
            height: 32,
            duration: 5,
            format: None,
            emoji: None,
            name: Some("dance.mp4".to_string()),
            // No supplied static thumbnail -> a poster fallback is needed.
            display_file_id: None,
        }
    }

    /// Generate a real 32x32 GIF fixture (only when FFmpeg is available).
    fn make_gif_fixture(dir: &Path) -> PathBuf {
        let gif = dir.join("s.gif");
        let mut cmd = std::process::Command::new("/usr/bin/ffmpeg");
        cmd.arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg("testsrc=size=32x32:rate=5")
            .arg("-t")
            .arg("1")
            .arg("-pix_fmt")
            .arg("rgba")
            .arg("-f")
            .arg("gif")
            .arg(&gif)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("ffmpeg fixture");
        gif
    }

    #[test]
    fn poster_requests_download_only_when_no_supplied_thumbnail() {
        // Case 1: no supplied thumbnail -> a poster download is issued with the fzpg: token.
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        dp.begin_frame(Instant::now());
        assert!(matches!(
            dp.on_tile(&poster_entry(), false, None),
            TileAction::None
        ));
        let sends = dp.end_frame();
        assert_eq!(sends.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["@type"], "downloadFile");
        assert_eq!(value["file_id"], 77);
        assert!(
            value["@extra"].as_str().unwrap().starts_with("fzpg:"),
            "poster downloads must use the fzpg: token prefix"
        );

        // Case 2: a usable supplied static thumbnail needs no poster at all.
        let mut with_thumb = poster_entry();
        with_thumb.display_file_id = Some(99);
        let mut dp2 = DrawerPosters::new(PathBuf::from("/fixture"));
        dp2.begin_frame(Instant::now());
        assert!(matches!(
            dp2.on_tile(&with_thumb, false, None),
            TileAction::None
        ));
        assert!(
            dp2.end_frame().is_empty(),
            "a usable thumbnail needs no poster"
        );

        // Case 3: but if the host reports that supplied thumbnail failed to decode, it may
        // request a poster for it (thumbnail_failed = true), and one is issued.
        let mut failed_thumb = poster_entry();
        failed_thumb.display_file_id = Some(99);
        let mut dp3 = DrawerPosters::new(PathBuf::from("/fixture"));
        dp3.begin_frame(Instant::now());
        assert!(matches!(
            dp3.on_tile(&failed_thumb, true, None),
            TileAction::None
        ));
        let sends = dp3.end_frame();
        assert_eq!(
            sends.len(),
            1,
            "a failed supplied thumbnail may request a poster"
        );
        let value: serde_json::Value = serde_json::from_str(&sends[0]).unwrap();
        assert_eq!(value["file_id"], 77);
        assert!(value["@extra"].as_str().unwrap().starts_with("fzpg:"));
    }

    #[test]
    fn poster_reuses_playback_frame_without_extracting() {
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        let now = Instant::now();
        dp.begin_frame(now);
        let frame = Frame {
            width: 8,
            height: 8,
            rgba: vec![0; 8 * 8 * 4],
        };
        if let TileAction::Frame { width, height, .. } =
            dp.on_tile(&poster_entry(), false, Some(frame.clone()))
        {
            assert_eq!((width, height), (8, 8));
        } else {
            panic!("expected a frame from playback reuse");
        }
        assert!(
            dp.end_frame().is_empty(),
            "a reused playback frame needs no download"
        );

        // The tile is Ready; re-sighting returns the retained still without downloading.
        dp.begin_frame(now + Duration::from_millis(16));
        if let TileAction::Frame { width, height, .. } = dp.on_tile(&poster_entry(), false, None) {
            assert_eq!((width, height), (8, 8));
        } else {
            panic!("expected the reused still");
        }
        assert!(dp.end_frame().is_empty());
    }

    #[test]
    fn poster_negative_cache_does_not_retry() {
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&poster_entry(), false, None);
        let _ = dp.end_frame();
        // A "complete" transfer that fails the shared gate -> Failed (negative cache).
        dp.handle_update(&TdFile {
            id: 77,
            size: 1024,
            local_path: Some("/fixture/dance.mp4".into()),
            download_completed: true,
            downloaded_prefix_size: 100,
            download_offset: 1,
        });
        assert_eq!(
            poster_state_kind(&dp.tiles["u-post"].state),
            PosterStateKind::Failed
        );
        // Re-sighting the tile must not re-request.
        dp.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(
            dp.on_tile(&poster_entry(), false, None),
            TileAction::None
        ));
        assert!(dp.end_frame().is_empty());
    }

    #[test]
    fn poster_state_is_memory_only_and_not_persisted_across_instances() {
        let frame = Frame {
            width: 8,
            height: 8,
            rgba: vec![0; 8 * 8 * 4],
        };
        // There is no disk cache: a completed, Ready poster is retained in memory only.
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        let now = Instant::now();
        dp.begin_frame(now);
        assert!(matches!(
            dp.on_tile(&poster_entry(), false, Some(frame.clone())),
            TileAction::Frame { .. }
        ));
        assert!(dp.end_frame().is_empty());
        assert_eq!(
            poster_state_kind(&dp.tiles["u-post"].state),
            PosterStateKind::Ready
        );

        // A fresh instance at the same epoch knows nothing: it issues a fresh download,
        // never a stale hit. This proves the poster is memory-only, not disk-persisted.
        let mut dp2 = DrawerPosters::new(PathBuf::from("/fixture"));
        dp2.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(
            dp2.on_tile(&poster_entry(), false, None),
            TileAction::None
        ));
        assert_eq!(
            dp2.end_frame().len(),
            1,
            "memory-only: a fresh controller re-downloads instead of loading from disk"
        );
    }

    #[test]
    fn poster_download_timeout_marks_failed() {
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&poster_entry(), false, None);
        assert_eq!(dp.end_frame().len(), 1);
        // Advance well past the download deadline and re-sight.
        dp.begin_frame(now + Duration::from_secs(60));
        dp.on_tile(&poster_entry(), false, None);
        let _ = dp.end_frame();
        assert_eq!(
            poster_state_kind(&dp.tiles["u-post"].state),
            PosterStateKind::Failed
        );
    }

    #[test]
    fn poster_epoch_change_clears_state() {
        let mut dp = DrawerPosters::new(PathBuf::from("/fixture"));
        let now = Instant::now();
        dp.begin_frame(now);
        dp.on_tile(&poster_entry(), false, None);
        let _ = dp.end_frame();
        assert_eq!(dp.tiles.len(), 1);
        dp.set_epoch(2);
        assert!(dp.tiles.is_empty());
        // Same-epoch call is a no-op.
        dp.set_epoch(2);
        assert!(dp.tiles.is_empty());
    }

    /// Real decode path: a playable GIF with no supplied thumbnail yields exactly one
    /// bounded still held in memory and returned once; re-sighting the same tile returns
    /// the retained still without re-downloading or re-extracting.
    #[test]
    fn poster_extracts_single_still_and_retains_it_in_memory() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("fz-poster-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gif = make_gif_fixture(&dir);
        assert!(gif.exists());

        let mut entry = poster_entry();
        entry.file_id = 41;
        entry.unique_id = "u-pot".to_string();
        let mut dp = DrawerPosters::new(dir.clone());
        let now = Instant::now();
        dp.begin_frame(now);
        assert!(matches!(dp.on_tile(&entry, false, None), TileAction::None));
        let _ = dp.end_frame();

        dp.handle_update(&TdFile {
            id: 41,
            size: 1,
            local_path: Some(gif.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 1,
            download_offset: 0,
        });

        let mut got = false;
        for _ in 0..200 {
            dp.begin_frame(Instant::now());
            let action = dp.on_tile(&entry, false, None);
            let _ = dp.end_frame();
            if let TileAction::Frame {
                width,
                height,
                rgba,
            } = action
            {
                assert_eq!((width, height), (32, 32));
                assert_eq!(rgba.len(), (32 * 32 * 4) as usize);
                got = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got, "expected a real extracted still poster");

        // Re-sighting the same tile returns the retained still and issues no download.
        dp.begin_frame(now + Duration::from_secs(1));
        if let TileAction::Frame { width, height, .. } = dp.on_tile(&entry, false, None) {
            assert_eq!((width, height), (32, 32));
        } else {
            panic!("expected the retained still on re-sight");
        }
        assert!(
            dp.end_frame().is_empty(),
            "a retained still must not request a download"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancelling a tile that is currently extracting (by stashing a decoded playback frame)
    /// must kill the live FFmpeg child and genuinely free the single extractor slot, so a
    /// later tile can immediately start its own extraction — never leave a stalled slot.
    #[test]
    fn poster_cancel_while_extracting_frees_slot_and_kills_worker() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("fz-poster-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gif = make_gif_fixture(&dir);
        let gif_path = gif.to_string_lossy().into_owned();

        let mut entry = poster_entry();
        entry.file_id = 50;
        entry.unique_id = "u-kill".to_string();
        let mut dp = DrawerPosters::new(dir.clone());
        let now = Instant::now();

        // Hand a completed real file to the stripping worker.
        dp.begin_frame(now);
        dp.on_tile(&entry, false, None);
        let _ = dp.end_frame();
        dp.handle_update(&TdFile {
            id: 50,
            size: 1,
            local_path: Some(gif_path.clone()),
            download_completed: true,
            downloaded_prefix_size: 1,
            download_offset: 0,
        });
        assert!(
            dp.worker.is_some(),
            "an extraction worker should be running after a completed transfer"
        );

        // Cancel by reusing a decoded playback frame: slot freed + child killed, no download.
        let frame = Frame {
            width: 4,
            height: 4,
            rgba: vec![0; 4 * 4 * 4],
        };
        dp.begin_frame(now + Duration::from_millis(16));
        assert!(matches!(
            dp.on_tile(&entry, false, Some(frame.clone())),
            TileAction::Frame { .. }
        ));
        assert!(dp.worker.as_ref().is_some_and(|w| w.cancelled));
        assert!(dp.end_frame().is_empty());
        assert_eq!(
            poster_state_kind(&dp.tiles["u-kill"].state),
            PosterStateKind::Ready
        );

        wait_for_still_worker(&mut dp);
        // The reaped slot can now be used by another tile.
        let mut other = poster_entry();
        other.file_id = 51;
        other.unique_id = "u-kill2".to_string();
        dp.begin_frame(now + Duration::from_millis(32));
        assert!(matches!(dp.on_tile(&other, false, None), TileAction::None));
        let _ = dp.end_frame();
        dp.handle_update(&TdFile {
            id: 51,
            size: 1,
            local_path: Some(gif_path),
            download_completed: true,
            downloaded_prefix_size: 1,
            download_offset: 0,
        });
        assert!(
            dp.worker.is_some(),
            "a freed extractor slot must allow a new extraction to start"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real FFmpeg child must never outlive its bounded lifetime: giving an extraction an
    /// effectively-zero timeout forces the controller to kill the child and free the slot in
    /// the same frame, never leaving a subprocess or a stuck worker running.
    #[test]
    fn poster_extraction_timeout_kills_child_and_frees_slot() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("fz-poster-to-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gif = make_gif_fixture(&dir);

        let mut entry = poster_entry();
        entry.file_id = 60;
        entry.unique_id = "u-to".to_string();
        let mut dp = DrawerPosters::with_config(DrawerPostersConfig {
            files_root: dir.clone(),
            extract_timeout: Duration::from_nanos(1),
            ..Default::default()
        });
        dp.begin_frame(Instant::now());
        dp.on_tile(&entry, false, None);
        let _ = dp.end_frame();
        dp.handle_update(&TdFile {
            id: 60,
            size: 1,
            local_path: Some(gif.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 1,
            download_offset: 0,
        });

        // A second frame re-sights the tile and runs the worker drain; the ~0 timeout must
        // terminate any still-running child and free the slot (no stuck worker/slot).
        dp.begin_frame(Instant::now());
        let _ = dp.on_tile(&entry, false, None);
        let _ = dp.end_frame();
        wait_for_still_worker(&mut dp);
        assert!(
            matches!(
                dp.tiles
                    .get("u-to")
                    .map(|t| poster_state_kind(&t.state))
                    .unwrap(),
                PosterStateKind::Ready | PosterStateKind::Failed
            ),
            "a timed-out extraction must be terminal, never left in Extracting"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_still_worker(dp: &mut DrawerPosters) {
        let until = Instant::now() + Duration::from_secs(3);
        while dp.worker.is_some() && Instant::now() < until {
            dp.begin_frame(Instant::now());
            dp.end_frame();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dp.worker.is_none(), "cancelled child must be reaped");
    }
}
