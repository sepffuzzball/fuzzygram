//! Read-only account favorites controller for Telegram's saved animations and
//! favorite stickers.
//!
//! This is a *typed read-only* view of two server-side lists: `getSavedAnimations`
//! and `getFavoriteStickers`. It never mutates the server and never imports into
//! the local catalog: it only requests the lists, validates the replies against
//! the pinned `td_api.tl` schema, and exposes safe display metadata for the drawer.
//!
//! The controller owns no TDLib connection and no renderer. The caller sends the
//! JSON it returns, then feeds raw replies back via [`FavoritesCoordinator::handle_reply`]
//! and server updates via [`FavoritesCoordinator::handle_update`]. It keeps at most
//! one in-flight request per kind, each correlated by a globally unique, monotonic
//! `@extra` token with a bounded time-to-live. A stale/foreign reply is ignored; a
//! deadline pass is a terminal `Denied` for that kind (never silently blocked).
//!
//! Lifecycle for one list:
//!   1. [`FavoritesCoordinator::request_animations`] /
//!      [`FavoritesCoordinator::request_stickers`] (or
//!      [`FavoritesCoordinator::request_all`]) emit a correlated
//!      `getSavedAnimations` / `getFavoriteStickers` JSON and arm an in-flight slot
//!      with a deadline.
//!   2. The matching `animations` / `stickers` object is parsed strictly. Only
//!      entries with a durable `remote.unique_id` and a numeric `file.id` are
//!      kept; ordering is preserved, duplicates are dropped, and the list is
//!      bounded, so a hostile reply cannot grow unbounded.
//!   3. An `updateSavedAnimations` / `updateFavoriteStickers` update marks that
//!      kind stale and (if no request is already in flight) emits a refresh
//!      request; it never mutates the server.
//!
//! **Invalidation ordering.** Each kind keeps an invalidation *generation* that is
//! bumped on every update, and every request snapshots the generation it was issued
//! at. A reply is only treated as current when its generation matches. If an update
//! arrives during an in-flight refresh, the later correlated reply (which predates
//! that update) never clears the invalidation: the kind stays stale and a follow-up
//! is required ([`FavoritesCoordinator::needs_refresh`], requested via
//! [`FavoritesCoordinator::request_followup`]). A failed or timed-out request marks
//! the kind `Error` and never retries automatically (the caller re-requests).
//!
//! Outcomes are generic (never raw RPC text). Auth reset is handled by
//! [`FavoritesCoordinator::reset`], which clears in-flight state, entries, the stale
//! flags and the invalidation generation so the new account starts fresh.
//!
//! Pinned schema (see `td_api.tl`):
//!   * `getSavedAnimations = Animations`; `getFavoriteStickers = Stickers`.
//!   * The replies are `animations { animations: vector<animation> }` and
//!     `stickers { stickers: vector<sticker> }`.
//!   * The updates are `updateSavedAnimations animation_ids:vector<int32>` and
//!     `updateFavoriteStickers sticker_ids:vector<int32>` (both `= Update`).
//!
//! # Integration contract
//! * **Token prefix.** Every request/refresh uses a `fzf`-prefixed `@extra`
//!   (`EXTRA_PREFIX`); [`is_favorites_extra`] identifies them. This never collides
//!   with the session's `fz{n}` tokens, filing's `fzg` or resend's `fzr`/`fzs`.
//! * **Reply routing.** The `animations` / `stickers` / `error` replies to
//!   `getSavedAnimations` / `getFavoriteStickers` carry an `@extra` and must be
//!   routed as *raw JSON* (not the typed update stream) to
//!   [`FavoritesCoordinator::handle_reply`], exactly like the filing/resend tagged
//!   replies. The drawer should call [`FavoritesCoordinator::request_all`] on
//!   open/refresh and send any returned JSON; `FavoritesRequests` omits a kind that
//!   is already in flight, so duplicate requests are never stacked.
//! * **Update routing.** `updateSavedAnimations` / `updateFavoriteStickers` are
//!   `Update` objects with no `@extra`; route them to
//!   [`FavoritesCoordinator::handle_update`], which marks that kind stale and returns
//!   an optional refresh JSON to send. Nothing is mutated on the server and nothing
//!   is imported into the local catalog.
//! * **Follow-up after a missed update.** If an update lands while a request is in
//!   flight, the in-flight reply cannot clear the invalidation. Read
//!   [`FavoritesCoordinator::needs_refresh`] per kind and, when true, call
//!   [`FavoritesCoordinator::request_followup`] to fetch the post-update list. This is
//!   the only path that schedules the follow-up; an error/timeout never retries on its
//!   own.
//! * **Authorisation/UI.** Read [`FavoritesCoordinator::status`] /
//!   [`FavoritesCoordinator::stale`] / [`FavoritesCoordinator::entries`] per kind;
//!   [`FavoritesStatus`] gives idle/loading/ready/error, and entries() always keeps
//!   the last good list so a transient error never blanks the drawer.
//! * **Auth reset.** Call [`FavoritesCoordinator::reset`] on account/auth change so
//!   a new account never sees another account's favorites.
//! * **Expiry.** Schedule a repaint using [`FavoritesCoordinator::next_deadline`] and
//!   call [`FavoritesCoordinator::expire`] so a pending request cannot hang; expired
//!   requests mark the kind `Error` (never block a later retry).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Monotonic `@extra` prefix dedicated to this coordinator, kept distinct from the
/// session's `fz{n}`, filing's `fzg` and resend's `fzr`/`fzs` tokens.
const EXTRA_PREFIX: &str = "fzf";

/// Safety bound on the number of entries kept per list. Clearly above any real
/// server cap (the real limits are account-premium options), but never unbounded.
const MAX_ENTRIES: usize = 512;

/// Default time-to-live for a pending request before it is expired.
const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// Process-global counter shared by every `FavoritesCoordinator` instance, so a new
/// account instance never reuses an `@extra` token from an older one. Exhaustion
/// fails closed: a request simply is not issued.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocates the next globally unique monotonic token, or `None` on exhaustion.
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this favorites coordinator.
#[must_use]
pub fn is_favorites_extra(extra: &str) -> bool {
    // Tokens are `fzf` + decimal; requiring a digits-only tail keeps sibling lanes such as
    // `fzft…` (forum topics), `fzfa…` and `fzfw…` from being claimed here.
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// The two account lists this controller models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FavoritesKind {
    /// Saved animations (`getSavedAnimations` / `updateSavedAnimations`).
    Animations,
    /// Favorite stickers (`getFavoriteStickers` / `updateFavoriteStickers`).
    Stickers,
}

/// Sticker container format, mirroring `StickerFormat` in the pinned schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickerFormat {
    /// `stickerFormatWebp`: the sticker is an image in WEBP format.
    Webp,
    /// `stickerFormatTgs`: the sticker is an animation in TGS format.
    Tgs,
    /// `stickerFormatWebm`: the sticker is a video in WEBM format.
    Webm,
    /// A future/unknown format; carries no further detail.
    Other,
}

/// Safe display metadata for one favorites entry. This is deliberately minimal and
/// never carries bytes, paths or secret keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FavoritesEntry {
    /// Durable remote identity (`file.remote.unique_id`); the stable key used to
    /// de-duplicate and to look the item up. Empty entries are dropped.
    pub unique_id: String,
    /// Numeric TDLib file id (`file.id`, an int32). Stickers/animation update lists
    /// carry these identifiers, so this is the correlation handle.
    pub file_id: i64,
    pub width: i64,
    pub height: i64,
    /// Duration in seconds; always 0 for stickers.
    pub duration: i64,
    /// Sticker container format; `None` for animations.
    pub format: Option<StickerFormat>,
    /// Sticker emoji; `None` when empty/unknown or for animations.
    pub emoji: Option<String>,
    /// Display name; the animation `file_name`, `None` when empty or for stickers.
    pub name: Option<String>,
    /// A trusted **static** raster file id safe to paint in a tile: the JPEG/PNG/WebP
    /// thumbnail of an animation / animated sticker (TGS/WEBM), or the original file
    /// id for a static WebP sticker. `None` when no trusted static image exists (the
    /// caller should fall back to a glyph). Never a remote URL or a local path.
    pub display_file_id: Option<i64>,
}

/// Lifecycle status of one list. Entries may still hold the last successful load
/// while the status is `Error`/`Loading`, so the drawer keeps showing something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FavoritesStatus {
    /// No request has been issued for this kind yet.
    Idle,
    /// A request is in flight.
    Loading,
    /// A request completed, and `entries()` holds the validated list.
    Ready,
    /// The last request failed or timed out. `entries()` may still hold prior data.
    Error,
}

/// Result of feeding one reply into [`FavoritesCoordinator::handle_reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FavoritesReply {
    /// The reply matched the pending request for `kind` and the list was refreshed.
    Fulfilled(FavoritesKind),
    /// The reply matched a pending request but was an error, malformed, or a
    /// deadline pass; that kind is now `Error`.
    Denied(FavoritesKind),
    /// The reply did not match any pending request (stale/foreign/duplicate).
    Ignored,
}

/// The two JSON requests emitted by [`FavoritesCoordinator::request_all`]. A `None`
/// element means that kind was already in flight (no duplicate request was issued).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FavoritesRequests {
    pub animations: Option<String>,
    pub stickers: Option<String>,
}

/// An in-flight request for one kind. `issued_generation` snapshots the invalidation
/// generation at the moment the request was issued, so a later reply can tell whether
/// an update arrived during the flight.
#[derive(Debug, Clone)]
struct Pending {
    extra: String,
    deadline: Instant,
    issued_generation: u64,
}

/// State for one list kind.
#[derive(Debug)]
struct KindSlot {
    status: FavoritesStatus,
    entries: Vec<FavoritesEntry>,
    pending: Option<Pending>,
    /// Whether the server signaled (via an update) that the listed data may be
    /// outdated. Set on any update; cleared only when a reply that is *current*
    /// (issued after that update) completes.
    stale: bool,
    /// Bumped on every favorites update, so a reply can be compared against the
    /// generation it was issued at. A mismatch means an update arrived during the
    /// request's flight and the reply must not clear the invalidation.
    generation: u64,
    /// Set when a completed reply turned out stale because an update arrived during
    /// its flight (or a request failed after such an update). When this is set and no
    /// request is in flight, a follow-up refresh is required; the caller can request
    /// it via [`FavoritesCoordinator::request_followup`].
    needs_followup: bool,
}

impl KindSlot {
    fn new() -> Self {
        Self {
            status: FavoritesStatus::Idle,
            entries: Vec::new(),
            pending: None,
            stale: false,
            generation: 0,
            needs_followup: false,
        }
    }
}

/// A pure, typed, read-only coordinator for the two account favorites lists.
pub struct FavoritesCoordinator {
    animations: KindSlot,
    stickers: KindSlot,
    ttl: Duration,
}

impl FavoritesCoordinator {
    /// Builds a coordinator with the default time-to-live.
    pub fn new() -> Self {
        Self {
            animations: KindSlot::new(),
            stickers: KindSlot::new(),
            ttl: DEFAULT_TTL,
        }
    }

    /// Sets the time-to-live for a pending request.
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Clears all state for a fresh account (auth reset). In-flight requests, the
    /// validated entries and the stale flags are all discarded.
    pub fn reset(&mut self) {
        self.animations = KindSlot::new();
        self.stickers = KindSlot::new();
    }

    /// Requests both favorites lists on drawer open/refresh. Each kind is requested
    /// only if it is not already in flight, so this never stacks duplicate requests.
    pub fn request_all(&mut self, now: Instant) -> FavoritesRequests {
        FavoritesRequests {
            animations: self.request_animations(now),
            stickers: self.request_stickers(now),
        }
    }

    /// Requests the saved animations list. Returns the correlated JSON to send, or
    /// `None` when a request is already in flight or token allocation is exhausted.
    pub fn request_animations(&mut self, now: Instant) -> Option<String> {
        self.start_request(FavoritesKind::Animations, now)
    }

    /// Requests the favorite stickers list. Returns the correlated JSON to send, or
    /// `None` when a request is already in flight or token allocation is exhausted.
    pub fn request_stickers(&mut self, now: Instant) -> Option<String> {
        self.start_request(FavoritesKind::Stickers, now)
    }

    /// Feeds one already-parsed raw reply back. Only an exact pending `@extra` is
    /// accepted; stale/replayed replies are `Ignored`. An `error`, a deadline pass,
    /// or a malformed container is a hard terminal `Denied` for that kind.
    ///
    /// Invalidation ordering: if an update arrived during this request's flight, the
    /// reply (which predates that update) never clears `stale`; instead `needs_followup`
    /// is set so the caller can request a follow-up refresh via
    /// [`FavoritesCoordinator::request_followup`].
    pub fn handle_reply(&mut self, value: &Value, now: Instant) -> FavoritesReply {
        let Some(extra) = value.get("@extra").and_then(Value::as_str) else {
            return FavoritesReply::Ignored;
        };
        let kind = if self.animations.pending.as_ref().map(|p| p.extra.as_str()) == Some(extra) {
            FavoritesKind::Animations
        } else if self.stickers.pending.as_ref().map(|p| p.extra.as_str()) == Some(extra) {
            FavoritesKind::Stickers
        } else {
            return FavoritesReply::Ignored;
        };
        let slot = self.slot_mut(kind);
        let Some(pending) = slot.pending.take() else {
            return FavoritesReply::Ignored;
        };
        // A deadline pass is a terminal `Denied`; it never retries automatically.
        if pending.deadline <= now {
            if slot.generation != pending.issued_generation {
                slot.needs_followup = true;
            }
            slot.status = FavoritesStatus::Error;
            return FavoritesReply::Denied(kind);
        }
        // An update landed during the flight means this reply is not current: the
        // invalidation must survive it.
        let changed_during_flight = slot.generation != pending.issued_generation;
        match type_str(value) {
            Some("error") => {
                if changed_during_flight {
                    slot.needs_followup = true;
                }
                slot.status = FavoritesStatus::Error;
                FavoritesReply::Denied(kind)
            }
            Some(expected) if expected == kind_expected_type(kind) => {
                match parse_entries(kind, value) {
                    Some(entries) => {
                        slot.entries = entries;
                        slot.status = FavoritesStatus::Ready;
                        if changed_during_flight {
                            // The reply predates an update; keep the data marked
                            // stale and require a follow-up refresh.
                            slot.needs_followup = true;
                        } else {
                            slot.stale = false;
                            slot.needs_followup = false;
                        }
                        FavoritesReply::Fulfilled(kind)
                    }
                    None => {
                        if changed_during_flight {
                            slot.needs_followup = true;
                        }
                        slot.status = FavoritesStatus::Error;
                        FavoritesReply::Denied(kind)
                    }
                }
            }
            _ => {
                if changed_during_flight {
                    slot.needs_followup = true;
                }
                slot.status = FavoritesStatus::Error;
                FavoritesReply::Denied(kind)
            }
        }
    }

    /// Feeds a server update (`updateSavedAnimations` / `updateFavoriteStickers`).
    /// Marks that kind stale and, if no request is already in flight, returns the
    /// correlated refresh JSON to send. If a request *is* already in flight, the
    /// invalidation generation is bumped and no request is stacked: the later reply
    /// cannot clear this invalidation, and a follow-up is required. The server is
    /// never mutated; only a refresh is requested. Returns `None` when the update is
    /// not ours or a refresh is already on the wire.
    pub fn handle_update(&mut self, value: &Value, now: Instant) -> Option<String> {
        let kind = match type_str(value) {
            Some("updateFavoriteStickers") => FavoritesKind::Stickers,
            Some("updateSavedAnimations") => FavoritesKind::Animations,
            _ => return None,
        };
        let ttl = self.ttl;
        let slot = self.slot_mut(kind);
        slot.generation = slot.generation.wrapping_add(1);
        slot.stale = true;
        if slot.pending.is_some() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        slot.pending = Some(Pending {
            extra: extra.clone(),
            deadline: now + ttl,
            // Issued after the update, so a successful reply is current.
            issued_generation: slot.generation,
        });
        slot.status = FavoritesStatus::Loading;
        Some(build_request_json(kind, &extra))
    }

    /// The lifecycle status of a kind.
    #[must_use]
    pub fn status(&self, kind: FavoritesKind) -> FavoritesStatus {
        self.slot_ref(kind).status.clone()
    }

    /// The last validated entries for a kind, in server order. May be non-empty
    /// even while `status()` is `Loading` or `Error`.
    #[must_use]
    pub fn entries(&self, kind: FavoritesKind) -> &[FavoritesEntry] {
        &self.slot_ref(kind).entries
    }

    /// Whether the server signaled (via an update) that the data for a kind may be
    /// outdated and a refresh is pending or recommended.
    #[must_use]
    pub fn stale(&self, kind: FavoritesKind) -> bool {
        self.slot_ref(kind).stale
    }

    /// Whether a follow-up refresh is still required because an update was received
    /// during an in-flight request, so the last reply could not clear that
    /// invalidation. Only true when no request is currently in flight, i.e. it is
    /// exactly the moment a caller may issue the follow-up.
    #[must_use]
    pub fn needs_refresh(&self, kind: FavoritesKind) -> bool {
        let slot = self.slot_ref(kind);
        slot.needs_followup && slot.pending.is_none()
    }

    /// Issues the follow-up refresh for a kind when [`FavoritesCoordinator::needs_refresh`]
    /// is true. Returns the correlated JSON to send, or `None` when nothing is pending
    /// for follow-up or a request is already in flight.
    pub fn request_followup(&mut self, kind: FavoritesKind, now: Instant) -> Option<String> {
        if !self.needs_refresh(kind) {
            return None;
        }
        self.start_request(kind, now)
    }

    /// The earliest pending request deadline, if any, for the caller to schedule a
    /// repaint before an in-flight request expires.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for kind in [FavoritesKind::Animations, FavoritesKind::Stickers] {
            if let Some(p) = &self.slot_ref(kind).pending {
                earliest = Some(match earliest {
                    Some(e) => e.min(p.deadline),
                    None => p.deadline,
                });
            }
        }
        earliest
    }

    /// Drops any pending request for a kind whose deadline has passed, marking that
    /// kind `Error`. Returns whether anything was expired. Entries (if any) are kept
    /// so the drawer still shows last-known data. If an update landed during the
    /// expired request, a follow-up is still required. Never retries automatically.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        for kind in [FavoritesKind::Animations, FavoritesKind::Stickers] {
            let slot = self.slot_mut(kind);
            if let Some(p) = &slot.pending
                && p.deadline <= now
            {
                if slot.generation != p.issued_generation {
                    slot.needs_followup = true;
                }
                slot.pending = None;
                slot.status = FavoritesStatus::Error;
                expired = true;
            }
        }
        expired
    }

    fn start_request(&mut self, kind: FavoritesKind, now: Instant) -> Option<String> {
        let ttl = self.ttl;
        let slot = self.slot_mut(kind);
        if slot.pending.is_some() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        slot.pending = Some(Pending {
            extra: extra.clone(),
            deadline: now + ttl,
            // Snapshot the current invalidation generation: a reply is only "current"
            // if no update landed between now and its arrival.
            issued_generation: slot.generation,
        });
        slot.status = FavoritesStatus::Loading;
        Some(build_request_json(kind, &extra))
    }

    fn slot_mut(&mut self, kind: FavoritesKind) -> &mut KindSlot {
        match kind {
            FavoritesKind::Animations => &mut self.animations,
            FavoritesKind::Stickers => &mut self.stickers,
        }
    }

    fn slot_ref(&self, kind: FavoritesKind) -> &KindSlot {
        match kind {
            FavoritesKind::Animations => &self.animations,
            FavoritesKind::Stickers => &self.stickers,
        }
    }
}

impl Default for FavoritesCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// The `@type` the reply for a kind must carry.
fn kind_expected_type(kind: FavoritesKind) -> &'static str {
    match kind {
        FavoritesKind::Animations => "animations",
        FavoritesKind::Stickers => "stickers",
    }
}

/// Builds the correlated request JSON for a kind.
fn build_request_json(kind: FavoritesKind, extra: &str) -> String {
    let ty = match kind {
        FavoritesKind::Animations => "getSavedAnimations",
        FavoritesKind::Stickers => "getFavoriteStickers",
    };
    json!({ "@type": ty, "@extra": extra }).to_string()
}

/// Strictly parses a validated `stickers` / `animations` container into typed
/// entries, preserving server order, dropping duplicates by durable identity and
/// bounding the result. Returns `None` when the container itself is malformed.
fn parse_entries(kind: FavoritesKind, value: &Value) -> Option<Vec<FavoritesEntry>> {
    let expected = kind_expected_type(kind);
    if type_str(value) != Some(expected) {
        return None;
    }
    let items = value.get(expected)?.as_array()?;
    let mut out: Vec<FavoritesEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in items {
        let entry = match kind {
            FavoritesKind::Stickers => parse_sticker(item),
            FavoritesKind::Animations => parse_animation(item),
        };
        if let Some(entry) = entry
            && seen.insert(entry.unique_id.clone())
        {
            out.push(entry);
            if out.len() >= MAX_ENTRIES {
                break;
            }
        }
    }
    Some(out)
}

/// Parses one `sticker` object (fail-closed). Returns `None` when the durable remote
/// identity or the numeric file id is missing, so a bad row never poisons the list.
pub(super) fn parse_sticker(item: &Value) -> Option<FavoritesEntry> {
    if type_str(item) != Some("sticker") {
        return None;
    }
    let width = i32_field(item, "width")?;
    let height = i32_field(item, "height")?;
    let emoji = item
        .get("emoji")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let format = parse_sticker_format(item.get("format"));
    let file = item.get("sticker")?;
    let file_id = file.get("id")?.as_i64()?;
    let unique_id = file.get("remote")?.get("unique_id")?.as_str()?.to_string();
    if unique_id.is_empty() {
        return None;
    }
    let thumb_id = static_thumbnail_file_id(item.get("thumbnail"));
    // A static WebP sticker is already a static raster: its original file id is safe
    // to paint. An animated sticker (TGS/WEBM) needs a trusted static thumbnail.
    let display_file_id = match format {
        Some(StickerFormat::Webp) => Some(file_id),
        _ => thumb_id,
    };
    Some(FavoritesEntry {
        unique_id,
        file_id,
        width,
        height,
        duration: 0,
        format,
        emoji,
        name: None,
        display_file_id,
    })
}

/// Parses one `animation` object (fail-closed). Returns `None` when the durable
/// remote identity or the numeric file id is missing.
fn parse_animation(item: &Value) -> Option<FavoritesEntry> {
    if type_str(item) != Some("animation") {
        return None;
    }
    let width = i32_field(item, "width")?;
    let height = i32_field(item, "height")?;
    let duration = i32_field(item, "duration")?;
    let name = item
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let file = item.get("animation")?;
    let file_id = file.get("id")?.as_i64()?;
    let unique_id = file.get("remote")?.get("unique_id")?.as_str()?.to_string();
    if unique_id.is_empty() {
        return None;
    }
    let display_file_id = static_thumbnail_file_id(item.get("thumbnail"));
    Some(FavoritesEntry {
        unique_id,
        file_id,
        width,
        height,
        duration,
        format: None,
        emoji: None,
        name,
        display_file_id,
    })
}

fn parse_sticker_format(v: Option<&Value>) -> Option<StickerFormat> {
    let ty = type_str(v?)?;
    Some(match ty {
        "stickerFormatWebp" => StickerFormat::Webp,
        "stickerFormatTgs" => StickerFormat::Tgs,
        "stickerFormatWebm" => StickerFormat::Webm,
        _ => StickerFormat::Other,
    })
}

/// Returns the numeric file id of a trusted **static** JPEG/PNG/WebP thumbnail from a
/// TDLib `thumbnail` object, or `None` when it is not trusted for tile display.
///
/// Static raster formats are `thumbnailFormatJpeg`, `thumbnailFormatPng` and
/// `thumbnailFormatWebp` only; animated/non-raster thumbnails (GIF, MPEG4, TGS, WEBM)
/// are rejected. Both declared axes must be positive and the file id must be a
/// positive int32. This never holds a remote URL or a local path — only the numeric
/// file id, which the caller can paint/request by.
fn static_thumbnail_file_id(v: Option<&Value>) -> Option<i64> {
    let thumb = v?;
    if type_str(thumb) != Some("thumbnail") {
        return None;
    }
    let fmt = thumb.get("format")?;
    if !matches!(
        type_str(fmt),
        Some("thumbnailFormatJpeg" | "thumbnailFormatPng" | "thumbnailFormatWebp")
    ) {
        return None;
    }
    let width = thumb.get("width")?.as_i64()?;
    let height = thumb.get("height")?.as_i64()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let file = thumb.get("file")?;
    let id = file.get("id")?.as_i64()?;
    (id > 0).then_some(id)
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

/// Reads a required int32 field as `i64`; fails closed (returns `None`) when the
/// field is absent or not a JSON number.
fn i32_field(value: &Value, key: &str) -> Option<i64> {
    value.get(key)?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn anim(uid: &str, file_id: i64, name: &str) -> Value {
        json!({
            "@type": "animation",
            "duration": 5, "width": 256, "height": 128,
            "file_name": name, "mime_type": "video/mp4", "has_stickers": false,
            "animation": {
                "@type": "file", "id": file_id, "size": 1,
                "local": {"@type": "localFile", "path": "/tmp/a"},
                "remote": {"@type": "remoteFile", "id": "r", "unique_id": uid},
            },
        })
    }

    fn sticker(uid: &str, file_id: i64, emoji: &str, fmt: &str) -> Value {
        json!({
            "@type": "sticker", "id": "1", "set_id": "1",
            "width": 512, "height": 512, "emoji": emoji,
            "format": {"@type": fmt},
            "sticker": {
                "@type": "file", "id": file_id, "size": 1,
                "local": {"@type": "localFile", "path": "/tmp/s"},
                "remote": {"@type": "remoteFile", "id": "r7", "unique_id": uid},
            },
        })
    }

    fn animations_reply(extra: &str, items: Vec<Value>) -> Value {
        json!({ "@type": "animations", "@extra": extra, "animations": items })
    }

    fn stickers_reply(extra: &str, items: Vec<Value>) -> Value {
        json!({ "@type": "stickers", "@extra": extra, "stickers": items })
    }

    fn error_reply(extra: &str) -> Value {
        json!({ "@type": "error", "@extra": extra, "code": 500, "message": "boom" })
    }

    #[test]
    fn request_all_issues_two_unique_correlated_jsons() {
        let mut c = FavoritesCoordinator::new();
        let reqs = c.request_all(Instant::now());
        let (a, s) = (
            reqs.animations.expect("animations request"),
            reqs.stickers.expect("stickers request"),
        );
        let av: Value = serde_json::from_str(&a).unwrap();
        let sv: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(av["@type"], "getSavedAnimations");
        assert_eq!(sv["@type"], "getFavoriteStickers");
        let ae = av["@extra"].as_str().unwrap();
        let se = sv["@extra"].as_str().unwrap();
        assert!(ae.starts_with(EXTRA_PREFIX));
        assert!(se.starts_with(EXTRA_PREFIX));
        assert_ne!(ae, se, "the two requests must use distinct tokens");
    }

    #[test]
    fn request_while_in_flight_returns_none() {
        let mut c = FavoritesCoordinator::new();
        assert!(c.request_animations(Instant::now()).is_some());
        assert!(c.request_animations(Instant::now()).is_none());
        // The other kind is independent.
        assert!(c.request_stickers(Instant::now()).is_some());
    }

    #[test]
    fn stickers_reply_parses_order_format_emoji_and_ids() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_stickers(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = stickers_reply(
            &extra,
            vec![
                sticker("s1", 11, "😀", "stickerFormatWebp"),
                sticker("s2", 22, "", "stickerFormatTgs"),
                sticker("s3", 33, "👍", "stickerFormatWebm"),
            ],
        );
        match c.handle_reply(&reply, Instant::now()) {
            FavoritesReply::Fulfilled(FavoritesKind::Stickers) => {}
            other => panic!("expected Fulfilled(Stickers), got {other:?}"),
        }
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Ready);
        assert!(!c.stale(FavoritesKind::Stickers));
        let entries = c.entries(FavoritesKind::Stickers);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].unique_id, "s1");
        assert_eq!(entries[0].file_id, 11);
        assert_eq!(entries[0].emoji.as_deref(), Some("😀"));
        assert_eq!(entries[0].format, Some(StickerFormat::Webp));
        assert_eq!(entries[1].emoji, None, "empty emoji must be None");
        assert_eq!(entries[1].format, Some(StickerFormat::Tgs));
        assert_eq!(entries[2].format, Some(StickerFormat::Webm));
        assert_eq!(entries[2].duration, 0);
    }

    #[test]
    fn animations_reply_parses_name_dimensions_and_duration() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_animations(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = animations_reply(&extra, vec![anim("a1", 7, "dance.mp4")]);
        match c.handle_reply(&reply, Instant::now()) {
            FavoritesReply::Fulfilled(FavoritesKind::Animations) => {}
            other => panic!("expected Fulfilled(Animations), got {other:?}"),
        }
        let entries = c.entries(FavoritesKind::Animations);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].unique_id, "a1");
        assert_eq!(entries[0].file_id, 7);
        assert_eq!(entries[0].name.as_deref(), Some("dance.mp4"));
        assert_eq!(entries[0].duration, 5);
        assert_eq!(entries[0].width, 256);
        assert_eq!(entries[0].height, 128);
        assert_eq!(entries[0].format, None);
        assert_eq!(entries[0].emoji, None);
    }

    #[test]
    fn duplicate_and_bound_are_enforced() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_stickers(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let mut items = vec![sticker("dup", 1, "a", "stickerFormatWebp")];
        // Add a duplicate unique_id; it must be dropped.
        items.push(sticker("dup", 999, "b", "stickerFormatWebp"));
        // Then push a large tail to test the cap is respected.
        for i in 0..(MAX_ENTRIES + 5) {
            items.push(sticker(
                &format!("u{i}"),
                (i + 100) as i64,
                "x",
                "stickerFormatTgs",
            ));
        }
        let reply = stickers_reply(&extra, items);
        match c.handle_reply(&reply, Instant::now()) {
            FavoritesReply::Fulfilled(_) => {}
            other => panic!("expected Fulfilled, got {other:?}"),
        }
        let entries = c.entries(FavoritesKind::Stickers);
        assert_eq!(
            entries.len(),
            MAX_ENTRIES,
            "the list must be bounded to MAX_ENTRIES"
        );
        assert_eq!(entries[0].unique_id, "dup");
        assert_eq!(
            entries.iter().filter(|e| e.unique_id == "dup").count(),
            1,
            "duplicates must be de-duplicated by durable identity"
        );
    }

    #[test]
    fn malformed_container_is_denied() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_stickers(Instant::now()).unwrap();
        let extra = extra_of(&json);
        // Wrong @type for the pending stickers request.
        let wrong = json!({ "@type": "animations", "@extra": extra, "animations": [] });
        assert_eq!(
            c.handle_reply(&wrong, Instant::now()),
            FavoritesReply::Denied(FavoritesKind::Stickers)
        );
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Error);
    }

    #[test]
    fn error_reply_is_denied() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_animations(Instant::now()).unwrap();
        let extra = extra_of(&json);
        assert_eq!(
            c.handle_reply(&error_reply(&extra), Instant::now()),
            FavoritesReply::Denied(FavoritesKind::Animations)
        );
        assert_eq!(c.status(FavoritesKind::Animations), FavoritesStatus::Error);
    }

    #[test]
    fn stale_extra_is_ignored() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_animations(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let foreign = json!({ "@type": "animations", "@extra": "fzf-unknown", "animations": [] });
        assert_eq!(
            c.handle_reply(&foreign, Instant::now()),
            FavoritesReply::Ignored
        );
        assert_eq!(
            c.status(FavoritesKind::Animations),
            FavoritesStatus::Loading
        );
        // The correct reply still works after the stale one.
        let reply = animations_reply(&extra, vec![anim("a1", 1, "x")]);
        assert_eq!(
            c.handle_reply(&reply, Instant::now()),
            FavoritesReply::Fulfilled(FavoritesKind::Animations)
        );
    }

    #[test]
    fn update_marks_stale_and_requests_refresh_without_mutating() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_stickers(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = stickers_reply(&extra, vec![sticker("s1", 1, "a", "stickerFormatWebp")]);
        assert_eq!(
            c.handle_reply(&reply, Instant::now()),
            FavoritesReply::Fulfilled(FavoritesKind::Stickers)
        );
        assert!(!c.stale(FavoritesKind::Stickers));

        // A server update marks it stale and emits a refresh request (getFavoriteStickers).
        let update = json!({ "@type": "updateFavoriteStickers", "sticker_ids": [1, 2] });
        let refresh = c
            .handle_update(&update, Instant::now())
            .expect("an update must request a refresh");
        let v: Value = serde_json::from_str(&refresh).unwrap();
        assert_eq!(v["@type"], "getFavoriteStickers");
        assert!(c.stale(FavoritesKind::Stickers));
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Loading);

        // While the refresh is in flight, a second identical update requests nothing.
        assert!(c.handle_update(&update, Instant::now()).is_none());
    }

    #[test]
    fn update_for_animations_base() {
        let mut c = FavoritesCoordinator::new();
        let update = json!({ "@type": "updateSavedAnimations", "animation_ids": [3, 4] });
        let refresh = c
            .handle_update(&update, Instant::now())
            .expect("saved animations update must request refresh");
        let v: Value = serde_json::from_str(&refresh).unwrap();
        assert_eq!(v["@type"], "getSavedAnimations");
        assert!(c.stale(FavoritesKind::Animations));
    }

    #[test]
    fn update_during_flight_reply_does_not_clear_invalidation() {
        let mut c = FavoritesCoordinator::new();
        let now = Instant::now();
        let json = c.request_stickers(now).unwrap();
        let extra = extra_of(&json);

        // An update lands while the request is still in flight.
        let update = json!({ "@type": "updateFavoriteStickers", "sticker_ids": [9] });
        assert!(
            c.handle_update(&update, now).is_none(),
            "an update during flight must not stack a second request"
        );
        assert!(c.stale(FavoritesKind::Stickers));
        assert!(
            !c.needs_refresh(FavoritesKind::Stickers),
            "a request is in flight, so no follow-up is due yet"
        );

        // The late correlated reply predates the update and must NOT clear it.
        let reply = stickers_reply(&extra, vec![sticker("s1", 1, "a", "stickerFormatWebp")]);
        match c.handle_reply(&reply, now) {
            FavoritesReply::Fulfilled(FavoritesKind::Stickers) => {}
            other => panic!("expected Fulfilled, got {other:?}"),
        }
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Ready);
        assert!(
            c.stale(FavoritesKind::Stickers),
            "a pre-update reply must not clear the invalidation"
        );
        assert!(
            c.needs_refresh(FavoritesKind::Stickers),
            "a follow-up must be required after a missed update during flight"
        );
        // Last good entries are still kept, never blanked.
        assert_eq!(c.entries(FavoritesKind::Stickers).len(), 1);
    }

    #[test]
    fn followup_after_missed_update_refreshes_and_clears_stale() {
        let mut c = FavoritesCoordinator::new();
        let now = Instant::now();
        let json = c.request_stickers(now).unwrap();
        let extra0 = extra_of(&json);
        let update = json!({ "@type": "updateFavoriteStickers", "sticker_ids": [1, 2] });
        c.handle_update(&update, now);

        // The pre-update reply leaves the data stale and requires a follow-up.
        let reply0 = stickers_reply(&extra0, vec![sticker("old", 1, "a", "stickerFormatWebp")]);
        assert!(matches!(
            c.handle_reply(&reply0, now),
            FavoritesReply::Fulfilled(FavoritesKind::Stickers)
        ));
        assert!(c.needs_refresh(FavoritesKind::Stickers));
        assert!(c.stale(FavoritesKind::Stickers));

        // The caller requests the follow-up (issued after the update).
        let follow = c
            .request_followup(FavoritesKind::Stickers, now)
            .expect("a follow-up is required after a missed update");
        let v: Value = serde_json::from_str(&follow).unwrap();
        assert_eq!(v["@type"], "getFavoriteStickers");
        let extra1 = extra_of(&follow);
        assert_ne!(extra0, extra1, "the follow-up must use a distinct token");

        // The follow-up reply is current, so the invalidation is cleared.
        let reply1 = stickers_reply(&extra1, vec![sticker("new", 2, "b", "stickerFormatTgs")]);
        assert!(matches!(
            c.handle_reply(&reply1, now),
            FavoritesReply::Fulfilled(FavoritesKind::Stickers)
        ));
        assert!(!c.stale(FavoritesKind::Stickers));
        assert!(!c.needs_refresh(FavoritesKind::Stickers));
        assert_eq!(c.entries(FavoritesKind::Stickers)[0].unique_id, "new");
    }

    #[test]
    fn request_followup_is_noop_when_not_needed() {
        let mut c = FavoritesCoordinator::new();
        let now = Instant::now();
        // No missed update -> nothing to follow up.
        assert!(c.request_followup(FavoritesKind::Animations, now).is_none());
        // While a normal request is in flight, follow-up is not due.
        c.request_stickers(now);
        assert!(c.request_followup(FavoritesKind::Stickers, now).is_none());
    }

    #[test]
    fn error_does_not_auto_retry_and_explicit_retry_works() {
        let mut c = FavoritesCoordinator::new();
        let now = Instant::now();
        let json = c.request_stickers(now).unwrap();
        let extra = extra_of(&json);
        assert_eq!(
            c.handle_reply(&error_reply(&extra), now),
            FavoritesReply::Denied(FavoritesKind::Stickers)
        );
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Error);
        assert!(
            c.next_deadline().is_none(),
            "an error leaves no pending request to auto-retry"
        );
        // Nothing re-issues automatically; the caller must request again.
        assert!(c.request_stickers(now).is_some());
    }

    #[test]
    fn timeout_does_not_auto_retry_and_explicit_retry_works() {
        let mut c = FavoritesCoordinator::new().with_ttl(Duration::from_secs(1));
        let now = Instant::now();
        c.request_stickers(now);
        let late = now + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Error);
        assert!(c.next_deadline().is_none());
        assert!(c.request_stickers(late).is_some());
    }

    #[test]
    fn unrecognized_update_is_ignored() {
        let mut c = FavoritesCoordinator::new();
        let unrelated = json!({ "@type": "updateChatList" });
        assert!(c.handle_update(&unrelated, Instant::now()).is_none());
        assert!(!c.stale(FavoritesKind::Animations));
        assert!(!c.stale(FavoritesKind::Stickers));
    }

    #[test]
    fn deadline_timeout_expires_and_reply_after_deadline_denies() {
        let mut c = FavoritesCoordinator::new().with_ttl(Duration::from_secs(1));
        let json = c.request_animations(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let late = Instant::now() + Duration::from_secs(2);
        let reply = animations_reply(&extra, vec![anim("a1", 1, "x")]);
        assert_eq!(
            c.handle_reply(&reply, late),
            FavoritesReply::Denied(FavoritesKind::Animations)
        );
        assert_eq!(c.status(FavoritesKind::Animations), FavoritesStatus::Error);
        assert!(c.next_deadline().is_none());
    }

    #[test]
    fn expire_clears_pending_and_marks_error() {
        let mut c = FavoritesCoordinator::new().with_ttl(Duration::from_secs(1));
        c.request_animations(Instant::now());
        let late = Instant::now() + Duration::from_secs(2);
        assert!(c.expire(late));
        assert_eq!(c.status(FavoritesKind::Animations), FavoritesStatus::Error);
        assert!(!c.expire(late), "second expire must be a no-op");
    }

    #[test]
    fn reset_clears_state() {
        let mut c = FavoritesCoordinator::new();
        let json = c.request_animations(Instant::now()).unwrap();
        let extra = extra_of(&json);
        let reply = animations_reply(&extra, vec![anim("a1", 1, "x")]);
        c.handle_reply(&reply, Instant::now());
        assert_eq!(c.status(FavoritesKind::Animations), FavoritesStatus::Ready);
        assert_eq!(c.entries(FavoritesKind::Animations).len(), 1);

        c.reset();
        assert_eq!(c.status(FavoritesKind::Animations), FavoritesStatus::Idle);
        assert_eq!(c.status(FavoritesKind::Stickers), FavoritesStatus::Idle);
        assert!(c.entries(FavoritesKind::Animations).is_empty());
        assert!(!c.stale(FavoritesKind::Animations));
        assert!(c.next_deadline().is_none());
    }

    #[test]
    fn is_favorites_extra_prefix() {
        assert!(is_favorites_extra("fzf0"));
        assert!(is_favorites_extra("fzf123"));
        assert!(!is_favorites_extra("fzg0"));
        assert!(!is_favorites_extra("fzr0"));
        assert!(!is_favorites_extra("fzs0"));
        assert!(!is_favorites_extra("fz0"));
        assert!(!is_favorites_extra("fzf"));
        assert!(!is_favorites_extra("fzft1a"));
        assert!(!is_favorites_extra("fzft01"));
        assert!(!is_favorites_extra("fzfa1"));
        assert!(!is_favorites_extra("fzfw1"));
    }

    // ---------------------------------------------------- display file id metadata

    fn thumb_obj(fmt: &str, width: i64, height: i64, file_id: i64) -> Value {
        json!({
            "@type": "thumbnail",
            "format": { "@type": fmt },
            "width": width,
            "height": height,
            "file": { "@type": "file", "id": file_id, "size": 1,
                      "local": {"@type": "localFile", "path": "/tmp/t"},
                      "remote": {"@type": "remoteFile", "id": "rt", "unique_id": "ut"} },
        })
    }

    fn animation_display(uid: &str, file_id: i64, name: &str, thumb: Option<Value>) -> Option<i64> {
        let mut a = anim(uid, file_id, name);
        if let Some(t) = thumb {
            a["thumbnail"] = t;
        }
        let reply = json!({ "@type": "animations", "@extra": "x", "animations": [a] });
        let entries = parse_entries(FavoritesKind::Animations, &reply).unwrap();
        entries[0].display_file_id
    }

    fn sticker_display(
        uid: &str,
        file_id: i64,
        emoji: &str,
        fmt: &str,
        thumb: Option<Value>,
    ) -> Option<i64> {
        let mut s = sticker(uid, file_id, emoji, fmt);
        if let Some(t) = thumb {
            s["thumbnail"] = t;
        }
        let reply = json!({ "@type": "stickers", "@extra": "x", "stickers": [s] });
        let entries = parse_entries(FavoritesKind::Stickers, &reply).unwrap();
        entries[0].display_file_id
    }

    #[test]
    fn animation_trusts_static_thumbnail_file_id() {
        // JPEG / PNG / WebP thumbnails are trusted static rasters.
        for fmt in [
            "thumbnailFormatJpeg",
            "thumbnailFormatPng",
            "thumbnailFormatWebp",
        ] {
            let id = animation_display("a1", 7, "dance.mp4", Some(thumb_obj(fmt, 100, 80, 99)));
            assert_eq!(id, Some(99), "{fmt} thumbnail must be trusted");
        }
        // No thumbnail -> no trusted static image.
        assert_eq!(animation_display("a1", 7, "dance.mp4", None), None);
    }

    #[test]
    fn animation_rejects_non_static_thumbnail_formats() {
        for fmt in [
            "thumbnailFormatGif",
            "thumbnailFormatMpeg4",
            "thumbnailFormatTgs",
            "thumbnailFormatWebm",
        ] {
            let id = animation_display("a1", 7, "dance.mp4", Some(thumb_obj(fmt, 100, 80, 99)));
            assert_eq!(id, None, "{fmt} thumbnail must be rejected");
        }
    }

    #[test]
    fn animation_rejects_invalid_thumbnail_dimensions_and_file() {
        // Zero or negative dimensions are not trusted.
        for (w, h) in [(0, 80), (100, 0), (-1, 80)] {
            let id = animation_display(
                "a1",
                7,
                "dance.mp4",
                Some(thumb_obj("thumbnailFormatJpeg", w, h, 99)),
            );
            assert_eq!(id, None, "dims {w}x{h} must be rejected");
        }
        // Non-positive file id is not trusted.
        let id = animation_display(
            "a1",
            7,
            "dance.mp4",
            Some(thumb_obj("thumbnailFormatJpeg", 100, 80, 0)),
        );
        assert_eq!(id, None);
    }

    #[test]
    fn static_webp_sticker_uses_original_file_id() {
        // A static WebP sticker is a static raster: the original file id is displayable,
        // even with no thumbnail.
        assert_eq!(
            sticker_display("s1", 11, "😀", "stickerFormatWebp", None),
            Some(11)
        );
        // Even with a (differently-id'd) thumbnail, a static WebP sticker still uses the
        // original id.
        let id = sticker_display(
            "s1",
            11,
            "😀",
            "stickerFormatWebp",
            Some(thumb_obj("thumbnailFormatJpeg", 100, 80, 99)),
        );
        assert_eq!(id, Some(11));
    }

    #[test]
    fn animated_sticker_uses_static_thumbnail_file_id() {
        // An animated sticker (TGS/WEBM) needs a trusted static thumbnail.
        for fmt in ["stickerFormatTgs", "stickerFormatWebm"] {
            let id = sticker_display(
                "s2",
                22,
                "👍",
                fmt,
                Some(thumb_obj("thumbnailFormatWebp", 64, 64, 88)),
            );
            assert_eq!(id, Some(88), "{fmt} must use the trusted static thumbnail");
        }
        // Without a trusted thumbnail, an animated sticker has no static image.
        assert_eq!(
            sticker_display("s2", 22, "👍", "stickerFormatTgs", None),
            None
        );
        // A non-static thumbnail for an animated sticker is not trusted.
        let id = sticker_display(
            "s2",
            22,
            "👍",
            "stickerFormatTgs",
            Some(thumb_obj("thumbnailFormatMpeg4", 64, 64, 88)),
        );
        assert_eq!(id, None);
    }
}
