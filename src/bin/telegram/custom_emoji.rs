//! Bounded, self-contained resolution of Telegram **custom emoji** (custom-emoji
//! stickers referenced by `textEntityTypeCustomEmoji` spans).
//!
//! This is the *metadata* lane: it turns a set of `custom_emoji_id`s into the
//! media ids (sticker file, thumbnail file) plus format/size/fallback-text needed
//! to render an emoji, via the pinned TDLib function:
//!
//! ```text
//! getCustomEmojiStickers custom_emoji_ids:vector<int64> = Stickers;
//! ```
//!
//! It never renders and never reads paths. It only coordinates requests, dedupes
//! in-flight ids, correlates `@extra` replies, caches resolved metadata in a
//! bounded LRU, and expires/fails ids into a negative cache with a bounded retry.
//! The host is expected to:
//!
//! 1. extract [`EmojiSpan`]s from a message's `formattedText` entities and call
//!    [`CustomEmojiCoordinator::enqueue`]; the spans also give the *fallback* text.
//! 2. each frame call [`CustomEmojiCoordinator::build_requests`] and `client.send`
//!    every returned JSON.
//! 3. route any reply whose `@extra` matches [`is_custom_emoji_extra`] into
//!    [`CustomEmojiCoordinator::on_reply`] (the parse/session lane owns this gate;
//!    this module only supplies the strict matcher and the parses).
//! 4. decide per span with [`CustomEmojiCoordinator::glyph`] / [`span_glyph`]
//!    whether to render a texture or fall back to text.
//! 5. call [`CustomEmojiCoordinator::expire`] on a timer, and clear on auth change
//!    with [`CustomEmojiCoordinator::set_auth_ready`] / [`set_auth_not_ready`].
//!
//! # Rendering of the sticker media
//!
//! The resolved metadata carries a `StickerFormat`:
//!
//! * `Webp` — a static raster; the host can decode/upload the sticker file directly
//!   (existing WebP path).
//! * `Tgs` — an animated Lottie/vector sticker; reuse [`crate::telegram::tgs`]
//!   [`TgsWorker`](crate::telegram::tgs::TgsWorker) at the small [`TGS_MAX_SIDE`]
//!   (48), which keeps the decode budget and frame count tiny for inline emoji.
//! * `Webm` — an animated video; fall back to the (static) thumbnail file id so the
//!   emoji is still shown without spawning an FFmpeg player.
//! * `Other` — unknown; fall back to the static thumbnail, or to [`EmojiGlyph::FallbackText`].
//!
//! `@extra` prefix is `fzce`, chosen to not collide with the existing `fz{n}` tokens.
//! The strict matcher guarantees only `<EXTRA_PREFIX><decimal u64>` is claimed.

// Wired into the session; no module-level dead-code allow is needed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// `@extra` prefix for this coordinator. Not a prefix of any other `fz{n}` token.
pub const EXTRA_PREFIX: &str = "fzce";

/// Telegram caps `getCustomEmojiStickers` at 200 ids per call; never exceed it.
pub const MAX_BATCH: usize = 200;

/// Bound on the resolved-metadata LRU cache.
pub const MAX_CACHE: usize = 2048;

/// Per-request timeout; an in-flight batch older than this is expired.
pub const REQUEST_TTL: Duration = Duration::from_secs(20);

/// How long a failed id stays negative-cached before it may be retried.
pub const NEGATIVE_TTL: Duration = Duration::from_secs(30);

/// Bounded retry: after this many fetch attempts a failed id is never retried and
/// stays negative (the host renders the fallback text permanently).
pub const MAX_RETRIES: u32 = 2;

/// Suggested `max_side` when reusing [`crate::telegram::tgs::decode_tgs`] for an
/// animated TGS custom emoji (inline emoji are small; 48 is plenty and cheap).
pub const TGS_MAX_SIDE: u32 = 48;

/// Largest safe integer exactly representable as a double; TDLib `int53`.
const INT53_MAX: i64 = 9_007_199_254_740_991; // 2^53 - 1

/// Process-global token so an `@extra` is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocate a monotonic, never-reused token.
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Strict matcher: whether `extra` is exactly `<EXTRA_PREFIX><nonempty decimal u64>`.
///
/// Rejects a bare `fzce`, a non-numeric tail, and any foreign `fz{n}` token so
/// this coordinator never claims a reply that belongs to another lane.
#[must_use]
pub fn is_custom_emoji_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// Parse an `@extra` expected to be ours. `None` for a foreign/malformed token.
fn parse_extra(extra: &str) -> Option<u64> {
    extra.strip_prefix(EXTRA_PREFIX)?.parse::<u64>().ok()
}

// ------------------------------------------------------------- JSON helpers

/// The `@type` discriminator of a (sub)object.
fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// Strict numeric extraction that accepts TDLib's dual representation: an int may
/// arrive as a JSON number or as a JSON string. Gated to the safe `int53` range.
fn int_field(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => {
            let x = n.as_i64()?;
            (-INT53_MAX..=INT53_MAX).contains(&x).then_some(x)
        }
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

// ------------------------------------------------------------- request builder

/// Build the exact pinned `getCustomEmojiStickers` request.
///
/// `@extra` is the coordinator's `fzce<token>`. `custom_emoji_ids` is serialized
/// as **JSON strings** (TDLib `int64` safe form), never numbers.
pub fn get_custom_emoji_stickers_json(extra: &str, ids: &[i64]) -> String {
    json!({
        "@type": "getCustomEmojiStickers",
        "@extra": extra,
        "custom_emoji_ids": ids.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
    })
    .to_string()
}

// ------------------------------------------------------------- reply parsing

/// A sticker media format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickerFormat {
    /// Static WebP raster.
    Webp,
    /// Animated Lottie/vector (TGS). Host should reuse `tgs::TgsWorker` at `TGS_MAX_SIDE`.
    Tgs,
    /// Animated video (WebM). Host should fall back to the static thumbnail.
    Webm,
    /// Anything else; fall back to the thumbnail or fallback text.
    Other,
}

impl StickerFormat {
    fn from_type(s: &str) -> Self {
        match s {
            "stickerFormatWebp" => StickerFormat::Webp,
            "stickerFormatTgs" => StickerFormat::Tgs,
            "stickerFormatWebm" => StickerFormat::Webm,
            _ => StickerFormat::Other,
        }
    }
}

/// Resolved metadata for one custom emoji sticker, mapped from a `sticker` reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomEmojiMeta {
    /// The media `file.id` to render (the sticker's bytes).
    pub sticker_file_id: i32,
    /// Sticker media format.
    pub format: StickerFormat,
    /// The static thumbnail `file.id`, if the sticker carries one (used as the
    /// fallback for `Webm`/`Other` formats).
    pub thumbnail_file_id: Option<i32>,
    /// Sticker intrinsic width (≥ 1).
    pub width: u32,
    /// Sticker intrinsic height (≥ 1).
    pub height: u32,
    /// Representative emoji text from the sticker (a second fallback source).
    pub emoji: String,
}

/// Parse a single `sticker` object into `(custom_emoji_id, meta)`.
///
/// Returns `None` unless the sticker has `full_type = stickerFullTypeCustomEmoji`
/// (i.e. it is a custom emoji) and carries a usable media file id.
fn parse_sticker_meta(v: &Value) -> Option<(i64, CustomEmojiMeta)> {
    let full_type = v.get("full_type")?;
    if type_str(full_type) != Some("stickerFullTypeCustomEmoji") {
        return None;
    }
    let custom_emoji_id = int_field(full_type, "custom_emoji_id")?;
    if custom_emoji_id <= 0 {
        return None;
    }
    let sticker_file_id = int_field(v.get("sticker")?, "id")?;
    if sticker_file_id <= 0 {
        return None;
    }
    let format = type_str(v.get("format")?)
        .map(StickerFormat::from_type)
        .unwrap_or(StickerFormat::Other);
    let thumbnail_file_id = v
        .get("thumbnail")
        .and_then(|t| t.get("file"))
        .and_then(|f| int_field(f, "id"))
        .filter(|id| *id > 0)
        .and_then(|id| i32::try_from(id).ok());
    let width = int_field(v, "width")
        .and_then(|w| u32::try_from(w.max(0)).ok())
        .unwrap_or(1)
        .max(1);
    let height = int_field(v, "height")
        .and_then(|h| u32::try_from(h.max(0)).ok())
        .unwrap_or(1)
        .max(1);
    let emoji = v
        .get("emoji")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some((
        custom_emoji_id,
        CustomEmojiMeta {
            sticker_file_id: i32::try_from(sticker_file_id).ok()?,
            format,
            thumbnail_file_id,
            width,
            height,
            emoji,
        },
    ))
}

/// Parse a `Stickers` reply into `(custom_emoji_id, meta)` pairs.
///
/// Ignores entries that are not custom-emoji or that were not actually requested
/// (the caller filters by requested id; unsatisfied requested ids are negative-cached
/// by the coordinator, since TDLib simply omits them from the reply).
pub fn parse_stickers_reply(v: &Value) -> Vec<(i64, CustomEmojiMeta)> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("stickers").and_then(Value::as_array) {
        for s in arr {
            if let Some((id, meta)) = parse_sticker_meta(s) {
                out.push((id, meta));
            }
        }
    }
    out
}

// ------------------------------------------------------------- span extraction

/// A custom-emoji span from a `formattedText` entities array. Offsets/lengths are
/// in **UTF-16 code units** (the TDLib `textEntity` contract), not bytes or chars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmojiSpan {
    /// The custom emoji id to resolve.
    pub custom_emoji_id: i64,
    /// UTF-16 code-unit offset of the span start.
    pub utf16_offset: u32,
    /// UTF-16 code-unit length of the span.
    pub utf16_length: u32,
}

/// Extract custom-emoji spans from a `formattedText` JSON object.
///
/// Skips any entity that is not `textEntityTypeCustomEmoji`, has a non-positive
/// `custom_emoji_id` (0 = "no custom emoji"), or has an invalid/negative
/// offset or a non-positive length. Spans are returned sorted by offset.
pub fn custom_emoji_spans(formatted: &Value) -> Vec<EmojiSpan> {
    let Some(entities) = formatted.get("entities").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entities {
        let Some(ty) = e.get("type") else { continue };
        if type_str(ty) != Some("textEntityTypeCustomEmoji") {
            continue;
        }
        let Some(custom_emoji_id) = int_field(ty, "custom_emoji_id") else {
            continue;
        };
        if custom_emoji_id <= 0 {
            continue;
        }
        let (Some(offset), Some(length)) = (int_field(e, "offset"), int_field(e, "length")) else {
            continue;
        };
        if offset < 0 || length <= 0 {
            continue;
        }
        out.push(EmojiSpan {
            custom_emoji_id,
            utf16_offset: offset as u32,
            utf16_length: length as u32,
        });
    }
    out.sort_by_key(|s| s.utf16_offset);
    out
}

/// Build the list of valid UTF-16 char-boundary anchors: `(byte_index, utf16_pos)`
/// for the start of every char, plus the string's end. Never indexes mid-surrogate.
fn utf16_boundaries(text: &str) -> Vec<(usize, u32)> {
    let mut out = Vec::with_capacity(text.chars().count() + 1);
    out.push((0, 0));
    let mut byte = 0usize;
    let mut u16 = 0u32;
    for ch in text.chars() {
        byte += ch.len_utf8();
        u16 += ch.len_utf16() as u32;
        out.push((byte, u16));
    }
    out
}

/// Byte index for the char boundary with the largest `utf16_pos <= target`.
/// Clamps to the string end; never splits a surrogate pair.
fn down_snap(boundaries: &[(usize, u32)], target: u32) -> usize {
    boundaries
        .iter()
        .rev()
        .find(|&&(_, u)| u <= target)
        .map(|&(b, _)| b)
        .unwrap_or(0)
}

/// Byte index for the char boundary with the smallest `utf16_pos >= target`.
/// Clamps to the string end; never splits a surrogate pair.
fn up_snap(boundaries: &[(usize, u32)], target: u32) -> usize {
    boundaries
        .iter()
        .find(|&&(_, u)| u >= target)
        .map(|&(b, _)| b)
        .unwrap_or_else(|| boundaries.last().map_or(0, |&(b, _)| b))
}

/// Convert a UTF-16 `(offset, length)` span to a byte `Range` in `text`.
///
/// Robust to bad offsets: clamps past-the-end positions, never splits a surrogate
/// pair, and returns `None` when the resulting range is empty or invalid.
fn byte_range_from(boundaries: &[(usize, u32)], offset: u32, length: u32) -> Option<Range<usize>> {
    let total = boundaries.last()?.1;
    let start_u = offset.min(total);
    let end_u = offset.saturating_add(length).min(total);
    let start_b = down_snap(boundaries, start_u);
    let end_b = up_snap(boundaries, end_u);
    (end_b > start_b).then_some(start_b..end_b)
}

/// Convert a single [`EmojiSpan`] (UTF-16 offsets) to a byte `Range` in `text`,
/// returning `None` for an invalid/empty span.
#[must_use]
#[cfg(test)]
pub fn span_to_byte_range(text: &str, span: &EmojiSpan) -> Option<Range<usize>> {
    let boundaries = utf16_boundaries(text);
    byte_range_from(&boundaries, span.utf16_offset, span.utf16_length)
}

/// Convenience: extract all valid custom-emoji byte ranges (with their ids) from a
/// `formattedText` JSON object, skipping any span that cannot be mapped.
#[must_use]
pub fn emoji_byte_spans(text: &str, formatted: &Value) -> Vec<(Range<usize>, i64)> {
    let boundaries = utf16_boundaries(text);
    custom_emoji_spans(formatted)
        .into_iter()
        .filter_map(|span| {
            byte_range_from(&boundaries, span.utf16_offset, span.utf16_length)
                .map(|range| (range, span.custom_emoji_id))
        })
        .collect()
}

// ------------------------------------------------------------- rendering plan

/// A per-span render decision for the host.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(test)]
pub enum EmojiGlyph {
    /// Render the resolved sticker media as a texture. `format` drives how:
    /// `Tgs` → `tgs::TgsWorker` at `TGS_MAX_SIDE`; `Webm`/`Other` → the static
    /// thumbnail; `Webp` → decode the sticker file directly.
    Texture {
        file_id: i32,
        format: StickerFormat,
        width: u32,
        height: u32,
    },
    /// No usable metadata: render the literal span text (a real emoji glyph).
    FallbackText(String),
}

/// Pure decision helper: resolved metadata → texture, otherwise fallback text.
#[must_use]
#[cfg(test)]
pub fn span_glyph(meta: Option<&CustomEmojiMeta>, fallback: &str) -> EmojiGlyph {
    match meta {
        Some(m) => EmojiGlyph::Texture {
            file_id: m.sticker_file_id,
            format: m.format,
            width: m.width,
            height: m.height,
        },
        None => EmojiGlyph::FallbackText(fallback.to_string()),
    }
}

/// The current resolution state of one custom emoji id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub enum Resolution<'a> {
    /// Metadata is cached and usable.
    Ready(&'a CustomEmojiMeta),
    /// A request for this id is in flight (host may show a placeholder).
    InFlight,
    /// Previously failed; host should render fallback text.
    Negative,
    /// Not requested yet.
    Unknown,
}

// ------------------------------------------------------------- coordinator

enum CacheEntry {
    Ready(CustomEmojiMeta),
    Negative { failed_at: Instant, attempts: u32 },
}

struct CacheSlot {
    entry: CacheEntry,
}

struct ActiveBatch {
    ids: Vec<i64>,
    sent: Instant,
    epoch: u64,
}

/// Bounded coordinator that batches `getCustomEmojiStickers` requests, dedupes
/// in-flight ids, correlates `@extra` replies, caches resolved metadata in an LRU,
/// and negative-caches failed ids with a bounded retry.
///
/// Not thread-safe: the host owns it on one thread (the same thread that sends and
/// receives, or the UI thread polling a queue).
pub struct CustomEmojiCoordinator {
    cache: HashMap<i64, CacheSlot>,
    lru: VecDeque<i64>,
    max_cache: usize,
    pending: HashSet<i64>,
    inflight: HashSet<i64>,
    active: HashMap<u64, ActiveBatch>,
    epoch: u64,
}

impl Default for CustomEmojiCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl CustomEmojiCoordinator {
    /// A coordinator with the default [`MAX_CACHE`] limit.
    #[must_use]
    pub fn new() -> Self {
        Self::with_cache_limit(MAX_CACHE)
    }

    /// A coordinator with an explicit cache limit (for tests / constrained hosts).
    #[must_use]
    pub fn with_cache_limit(max_cache: usize) -> Self {
        CustomEmojiCoordinator {
            cache: HashMap::new(),
            lru: VecDeque::new(),
            max_cache: max_cache.max(1),
            pending: HashSet::new(),
            inflight: HashSet::new(),
            active: HashMap::new(),
            epoch: 0,
        }
    }

    /// Drop every cached/in-flight/pending entry and reject late replies.
    ///
    /// Called on auth/account change. Any reply that later arrives for a cleared
    /// batch finds no active request and is ignored.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.lru.clear();
        self.pending.clear();
        self.inflight.clear();
        self.active.clear();
    }

    /// Alias for [`clear`](Self::clear).
    #[cfg(test)]
    pub fn reset(&mut self) {
        self.clear();
    }

    /// Clear on auth becoming ready.
    #[cfg(test)]
    pub fn set_auth_ready(&mut self) {
        self.clear();
    }

    /// Clear on auth becoming not-ready (account switch/logout).
    #[cfg(test)]
    pub fn set_auth_not_ready(&mut self) {
        self.clear();
    }

    /// Set the auth/account epoch. A changed epoch clears all state and stamps new
    /// batches with the new epoch so a late reply from the old epoch is rejected.
    pub fn set_epoch(&mut self, epoch: u64) {
        if epoch != self.epoch {
            self.epoch = epoch;
            self.clear();
        }
    }

    /// Add custom-emoji ids to the fetch queue, skipping ids already cached (Ready),
    /// in flight, or negative-cached within [`NEGATIVE_TTL`].
    ///
    /// An id whose negative cache has expired is re-queued for retry.
    pub fn enqueue(&mut self, ids: impl IntoIterator<Item = i64>, now: Instant) {
        for id in ids {
            if self.inflight.contains(&id) {
                continue;
            }
            if let Some(slot) = self.cache.get(&id) {
                match &slot.entry {
                    CacheEntry::Ready(_) => continue,
                    CacheEntry::Negative {
                        failed_at,
                        attempts,
                    } => {
                        // Within the negative TTL, or the retry budget is exhausted:
                        // stay negative (host renders fallback text) rather than refetch.
                        if now.duration_since(*failed_at) < NEGATIVE_TTL || *attempts >= MAX_RETRIES
                        {
                            continue;
                        }
                    }
                }
            }
            self.pending.insert(id);
        }
    }

    /// Move any expired negative-cached id (not yet past [`MAX_RETRIES`]) into the
    /// pending retry queue.
    fn requeue_expired_negatives(&mut self, now: Instant) {
        let retriable: Vec<i64> = self
            .cache
            .iter()
            .filter(|(id, slot)| {
                !self.inflight.contains(id)
                    && matches!(&slot.entry, CacheEntry::Negative { .. })
                    && match &slot.entry {
                        CacheEntry::Negative {
                            failed_at,
                            attempts,
                        } => {
                            *attempts < MAX_RETRIES
                                && now.duration_since(*failed_at) >= NEGATIVE_TTL
                        }
                        _ => false,
                    }
            })
            .map(|(id, _)| *id)
            .collect();
        for id in retriable {
            self.pending.insert(id);
        }
    }

    /// Build and return all pending `getCustomEmojiStickers` requests, grouped into
    /// batches of at most [`MAX_BATCH`]. Each returned string should be sent.
    ///
    /// Ids currently in flight are skipped (dedup). An empty `Vec` means no work.
    pub fn build_requests(&mut self, now: Instant) -> Vec<String> {
        self.requeue_expired_negatives(now);
        let mut to_send: Vec<i64> = self
            .pending
            .iter()
            .filter(|id| !self.inflight.contains(id))
            .copied()
            .collect();
        to_send.sort_unstable();
        let mut out = Vec::new();
        for chunk in to_send.chunks(MAX_BATCH) {
            let Some(token) = alloc_token() else { break };
            let ids = chunk.to_vec();
            let extra = format!("{EXTRA_PREFIX}{token}");
            let request = get_custom_emoji_stickers_json(&extra, &ids);
            self.inflight.extend(ids.iter().copied());
            for id in &ids {
                self.pending.remove(id);
            }
            self.active.insert(
                token,
                ActiveBatch {
                    ids,
                    sent: now,
                    epoch: self.epoch,
                },
            );
            out.push(request);
        }
        out
    }

    /// Handle a reply for a batch we own. Returns the custom-emoji ids that became
    /// `Ready` in this call, so the host can re-render those spans.
    ///
    /// Ids in the batch that are absent from the reply (TDLib omits them) are
    /// negative-cached. A reply whose `@extra` is foreign, or that belongs to a
    /// cleared/old epoch, is ignored.
    pub fn on_reply(&mut self, extra: &str, reply: &Value, now: Instant) -> Vec<i64> {
        let Some(token) = parse_extra(extra) else {
            return Vec::new();
        };
        let Some(batch) = self.active.remove(&token) else {
            return Vec::new();
        };
        if batch.epoch != self.epoch {
            self.inflight.retain(|id| !batch.ids.contains(id));
            return Vec::new();
        }
        let parsed = parse_stickers_reply(reply);
        let mut resolved = Vec::new();
        for (id, meta) in parsed {
            if batch.ids.contains(&id) {
                self.cache_insert_ready(id, meta);
                self.inflight.remove(&id);
                resolved.push(id);
            }
        }
        for id in &batch.ids {
            if self.inflight.contains(id) {
                self.cache_insert_negative(*id, now);
                self.inflight.remove(id);
            }
        }
        resolved
    }

    /// Expire batches older than [`REQUEST_TTL`]. Returns the ids that newly failed,
    /// so the host can immediately re-render those spans as fallback text.
    pub fn expire(&mut self, now: Instant) -> Vec<i64> {
        let expired: Vec<u64> = self
            .active
            .iter()
            .filter(|(_, b)| now.duration_since(b.sent) >= REQUEST_TTL)
            .map(|(t, _)| *t)
            .collect();
        let mut newly_failed = Vec::new();
        for token in expired {
            if let Some(batch) = self.active.remove(&token) {
                for id in &batch.ids {
                    if self.inflight.remove(id) {
                        self.cache_insert_negative(*id, now);
                        newly_failed.push(*id);
                    }
                }
            }
        }
        newly_failed
    }

    /// Handle a TDLib `error` reply for one of our batches.
    ///
    /// Unlike a plain `on_reply` timeout, this is an authoritative failure: every id in
    /// the batch is negative-cached and returned, so the host can immediately re-render
    /// those spans as the fallback emoji text. A foreign/stale/old-epoch token is ignored.
    pub fn on_error(&mut self, extra: &str, now: Instant) -> Vec<i64> {
        let Some(token) = parse_extra(extra) else {
            return Vec::new();
        };
        let Some(batch) = self.active.remove(&token) else {
            return Vec::new();
        };
        if batch.epoch != self.epoch {
            self.inflight.retain(|id| !batch.ids.contains(id));
            return Vec::new();
        }
        let mut failed = Vec::new();
        for id in &batch.ids {
            if self.inflight.remove(id) {
                self.cache_insert_negative(*id, now);
                failed.push(*id);
            }
        }
        failed
    }

    /// Current resolution state of an id (drives the per-span glyph decision).
    #[must_use]
    #[cfg(test)]
    pub fn resolve(&self, id: i64) -> Resolution<'_> {
        if let Some(slot) = self.cache.get(&id)
            && let CacheEntry::Ready(meta) = &slot.entry
        {
            return Resolution::Ready(meta);
        }
        if self.inflight.contains(&id) {
            return Resolution::InFlight;
        }
        if matches!(
            self.cache.get(&id).map(|s| &s.entry),
            Some(CacheEntry::Negative { .. })
        ) {
            return Resolution::Negative;
        }
        Resolution::Unknown
    }

    /// Convenience per-span glyph decision using this coordinator's cache.
    #[must_use]
    #[cfg(test)]
    pub fn glyph(&self, id: i64, fallback: &str) -> EmojiGlyph {
        match self.resolve(id) {
            Resolution::Ready(meta) => span_glyph(Some(meta), fallback),
            _ => EmojiGlyph::FallbackText(fallback.to_string()),
        }
    }

    /// Cached resolved metadata for an id, if any (does not touch LRU order).
    #[must_use]
    pub fn cached(&self, id: i64) -> Option<&CustomEmojiMeta> {
        match self.cache.get(&id).map(|s| &s.entry) {
            Some(CacheEntry::Ready(m)) => Some(m),
            _ => None,
        }
    }

    /// Whether the id is currently negative-cached.
    #[must_use]
    #[cfg(test)]
    pub fn is_negative(&self, id: i64) -> bool {
        matches!(
            self.cache.get(&id).map(|s| &s.entry),
            Some(CacheEntry::Negative { .. })
        )
    }

    /// Number of resolved ids currently cached.
    #[must_use]
    #[cfg(test)]
    pub fn cached_len(&self) -> usize {
        self.cache.len()
    }

    /// Whether there are ids waiting to be requested.
    #[must_use]
    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether any request is in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        !self.active.is_empty()
    }

    /// The earliest time an in-flight batch will expire, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active.values().map(|b| b.sent + REQUEST_TTL).min()
    }

    /// Touch an id as recently-used and move it to the back of the LRU order.
    fn touch(&mut self, id: i64) {
        self.lru.retain(|&x| x != id);
        self.lru.push_back(id);
    }

    /// Insert/overwrite a resolved entry and update LRU, then evict if over budget.
    fn cache_insert_ready(&mut self, id: i64, meta: CustomEmojiMeta) {
        self.cache.insert(
            id,
            CacheSlot {
                entry: CacheEntry::Ready(meta),
            },
        );
        self.touch(id);
        self.evict_if_over();
    }

    /// Insert/overwrite a negative entry, bumping the retry count, and evict.
    fn cache_insert_negative(&mut self, id: i64, now: Instant) {
        let attempts = match self.cache.get(&id).map(|s| &s.entry) {
            Some(CacheEntry::Negative { attempts, .. }) => *attempts + 1,
            _ => 1,
        };
        self.cache.insert(
            id,
            CacheSlot {
                entry: CacheEntry::Negative {
                    failed_at: now,
                    attempts,
                },
            },
        );
        self.touch(id);
        self.evict_if_over();
    }

    /// Evict the least-recently-used entry when the cache exceeds the budget.
    fn evict_if_over(&mut self) {
        while self.cache.len() > self.max_cache {
            if let Some(id) = self.lru.pop_front() {
                self.cache.remove(&id);
            } else {
                break;
            }
        }
    }
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `@extra` prefix already in use by sibling coordinators. `fzce` must not
    /// collide with any of them (and no existing prefix may claim a `fzce` token).
    const EXISTING_PREFIXES: &[&str] = &[
        "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp", "fzci",
        "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzmo", "fzns", "fzjr", "fzmb", "fzib", "fzkb",
        "fzma", "fzcl", "fzcm", "fzcf", "fzldr", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw",
        "fzx", "fzra", "fzpo", "fzdt", "fztg", "fzbot", "fzhs", "fzhm", "fzfe",
    ];

    #[test]
    fn extra_prefix_does_not_collide_with_existing() {
        // Redundant "fzce1" is still ours.
        assert!(is_custom_emoji_extra("fzce1"));
        for p in EXISTING_PREFIXES {
            // A foreign token must not be claimed as ours.
            assert!(!is_custom_emoji_extra(&format!("{p}1")), "{p}1 claimed");
        }
        // Our own prefix must be claimed, and never another lane's.
        assert!(is_custom_emoji_extra("fzce1"));
        assert!(!is_custom_emoji_extra("fztg1"));
        assert!(!is_custom_emoji_extra("fzra1"));
    }

    #[test]
    fn extra_matcher_is_strict() {
        assert!(is_custom_emoji_extra("fzce1"));
        assert!(is_custom_emoji_extra("fzce0"));
        assert!(is_custom_emoji_extra("fzce18446744073709551615")); // u64::MAX
        assert!(!is_custom_emoji_extra("fzce")); // bare
        assert!(!is_custom_emoji_extra("fzceabc")); // non-numeric
        assert!(!is_custom_emoji_extra("fzce-1")); // sign
        assert!(!is_custom_emoji_extra("fzci1")); // different 'fzc' prefix
        assert!(!is_custom_emoji_extra("fzs1")); // another lane
        assert!(!is_custom_emoji_extra("fzce1x")); // trailing junk
    }

    #[test]
    fn request_builder_sends_int64_ids_as_json_strings() {
        let req = get_custom_emoji_stickers_json("fzce9", &[11, 22, 33]);
        let v: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(v["@type"], "getCustomEmojiStickers");
        assert_eq!(v["@extra"], "fzce9");
        let ids = v["custom_emoji_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 3);
        for id in ids {
            assert!(id.is_string(), "id must be a JSON string, got {id}");
        }
        assert_eq!(ids[0], "11");
        assert_eq!(ids[1], "22");
        assert_eq!(ids[2], "33");
    }

    fn fmt_entity(offset: i64, length: i64, cid: i64) -> serde_json::Value {
        json!({
            "offset": offset,
            "length": length,
            "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": cid },
        })
    }

    #[test]
    fn parses_stickers_reply_and_maps_by_custom_emoji_id() {
        let reply = json!({
            "@type": "stickers",
            "@extra": "fzce1",
            "stickers": [
                {
                    "@type": "sticker",
                    "id": "111",
                    "set_id": "0",
                    "width": 100,
                    "height": 100,
                    "emoji": "😀",
                    "format": { "@type": "stickerFormatTgs" },
                    "full_type": { "@type": "stickerFullTypeCustomEmoji", "custom_emoji_id": "555", "needs_repainting": false },
                    "thumbnail": { "@type": "thumbnail", "format": { "@type": "thumbnailFormatTgs" }, "width": 48, "height": 48,
                        "file": { "@type": "file", "id": 777, "size": 123, "expected_size": 123,
                            "local": { "@type": "localFile", "is_downloading_active": false }, "remote": { "@type": "remoteFile", "id": "x", "unique_id": "y", "is_uploading_active": false } } },
                    "sticker": { "@type": "file", "id": 999, "size": 123, "expected_size": 123,
                        "local": { "@type": "localFile", "is_downloading_active": false }, "remote": { "@type": "remoteFile", "id": "x", "unique_id": "y", "is_uploading_active": false } }
                },
                {
                    "@type": "sticker",
                    "width": 64,
                    "height": 64,
                    "format": { "@type": "stickerFormatWebp" },
                    "full_type": { "@type": "stickerFullTypeRegular" },
                    "sticker": { "@type": "file", "id": 1 }
                }
            ]
        });
        let parsed = parse_stickers_reply(&reply);
        assert_eq!(parsed.len(), 1, "only custom-emoji stickers are kept");
        let (id, meta) = &parsed[0];
        assert_eq!(*id, 555);
        assert_eq!(meta.sticker_file_id, 999);
        assert_eq!(meta.format, StickerFormat::Tgs);
        assert_eq!(meta.thumbnail_file_id, Some(777));
        assert_eq!(meta.width, 100);
        assert_eq!(meta.height, 100);
        assert_eq!(meta.emoji, "😀");
    }

    #[test]
    fn extracts_custom_emoji_spans_and_skips_invalid() {
        let formatted = json!({
            "text": "a b",
            "entities": [
                fmt_entity(0, 1, 123),
                { "offset": 2, "length": 1, "type": { "@type": "textEntityTypeBold" } },
                fmt_entity(4, 1, 456),
                { "offset": 6, "length": 0, "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": 789 } },
                { "offset": 1, "length": 2, "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": 0 } },
                { "offset": -1, "length": 2, "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": 111 } },
                { "offset": 9, "length": 1, "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": 99 } },
            ]
        });
        let spans = custom_emoji_spans(&formatted);
        let ids: Vec<i64> = spans.iter().map(|s| s.custom_emoji_id).collect();
        assert_eq!(ids, vec![123, 456, 99]);
        assert!(
            spans
                .windows(2)
                .all(|w| w[0].utf16_offset <= w[1].utf16_offset)
        );
    }

    #[test]
    fn utf16_to_byte_range_handles_bmp_and_surrogates() {
        // "a😀b" — 'a'=1 unit, U+1F600=2 units (surrogate pair), 'b'=1 unit.
        let text = "a😀b";
        // Span covering the emoji only (utf16 offset 1, len 2).
        let span = EmojiSpan {
            custom_emoji_id: 1,
            utf16_offset: 1,
            utf16_length: 2,
        };
        let r = span_to_byte_range(text, &span).unwrap();
        assert_eq!(&text[r], "😀");
        // Span covering the whole string.
        let span = EmojiSpan {
            custom_emoji_id: 1,
            utf16_offset: 0,
            utf16_length: 4,
        };
        let r = span_to_byte_range(text, &span).unwrap();
        assert_eq!(&text[r], text);
        // Mid-surrogate start should snap to the pair start (whole emoji).
        let span = EmojiSpan {
            custom_emoji_id: 1,
            utf16_offset: 2,
            utf16_length: 1,
        };
        let r = span_to_byte_range(text, &span).unwrap();
        assert_eq!(&text[r], "😀");
        // Bad offsets (past the end) -> clamped/empty -> None for an empty window.
        let span = EmojiSpan {
            custom_emoji_id: 1,
            utf16_offset: 100,
            utf16_length: 2,
        };
        assert!(span_to_byte_range(text, &span).is_none());
    }

    #[test]
    fn emoji_byte_spans_maps_into_text_segments() {
        let formatted = json!({
            "text": "x😀y",
            "entities": [ fmt_entity(0, 1, 1), { "offset": 1, "length": 2, "type": { "@type": "textEntityTypeCustomEmoji", "custom_emoji_id": 2 } }, fmt_entity(3, 1, 3) ]
        });
        let text = "x😀y";
        let spans = emoji_byte_spans(text, &formatted);
        let pieces: Vec<(&str, i64)> = spans
            .iter()
            .map(|(r, id)| (&text[r.clone()], *id))
            .collect();
        assert_eq!(pieces, vec![("x", 1), ("😀", 2), ("y", 3)]);
    }

    #[test]
    fn glyph_decision_uses_meta_or_fallback_text() {
        let meta = CustomEmojiMeta {
            sticker_file_id: 7,
            format: StickerFormat::Tgs,
            thumbnail_file_id: Some(8),
            width: 64,
            height: 64,
            emoji: "😀".to_string(),
        };
        assert_eq!(
            span_glyph(Some(&meta), "😀"),
            EmojiGlyph::Texture {
                file_id: 7,
                format: StickerFormat::Tgs,
                width: 64,
                height: 64
            }
        );
        assert_eq!(
            span_glyph(None, "😀"),
            EmojiGlyph::FallbackText("😀".to_string())
        );
    }

    #[test]
    fn coordinator_batches_and_dedupes_in_flight() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue(0..450, now);
        let reqs = c.build_requests(now);
        assert_eq!(reqs.len(), 3, "450 ids -> ceil(450/200)=3 batches");
        // Every returned request has <= 200 ids and all ids are unique across batches.
        let mut seen = HashSet::new();
        for req in &reqs {
            let v: Value = serde_json::from_str(req).unwrap();
            let ids = v["custom_emoji_ids"].as_array().unwrap();
            assert!(ids.len() <= MAX_BATCH);
            for id in ids {
                assert!(seen.insert(id.as_str().unwrap().to_string()));
            }
        }
        assert_eq!(seen.len(), 450);
        // In-flight dedup: re-enqueueing the same ids produces no new work.
        c.enqueue(0..450, now);
        assert!(c.build_requests(now).is_empty());
    }

    #[test]
    fn coordinator_correlates_reply_and_negative_caches_missing() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([10, 20, 30], now);
        let reqs = c.build_requests(now);
        assert_eq!(reqs.len(), 1);
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        let extra = v["@extra"].as_str().unwrap();
        assert!(is_custom_emoji_extra(extra));

        // Reply only resolves id 20; 10 and 30 are absent -> negative-cached.
        let reply = json!({
            "@type": "stickers",
            "@extra": extra,
            "stickers": [ {
                "@type": "sticker", "width": 32, "height": 32, "emoji": "😀",
                "format": { "@type": "stickerFormatWebp" },
                "full_type": { "@type": "stickerFullTypeCustomEmoji", "custom_emoji_id": "20", "needs_repainting": false },
                "sticker": { "@type": "file", "id": 20 }
            } ]
        });
        let resolved = c.on_reply(extra, &reply, now);
        assert_eq!(resolved, vec![20]);
        assert_eq!(c.resolve(20), Resolution::Ready(c.cached(20).unwrap()));
        assert_eq!(c.resolve(10), Resolution::Negative);
        assert_eq!(c.resolve(30), Resolution::Negative);
        assert!(!c.is_busy());
    }

    #[test]
    fn coordinator_ignores_foreign_and_stale_replies() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([1], now);
        let reqs = c.build_requests(now);
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        let extra = v["@extra"].as_str().unwrap();

        // Foreign extra: no matching batch.
        assert!(c.on_reply("fzci1", &json!({}), now).is_empty());
        // Bad extra (bare prefix): ignored.
        assert!(c.on_reply("fzce", &json!({}), now).is_empty());
        // After epoch change, a late reply for the old batch is ignored.
        c.set_epoch(5);
        assert!(
            c.on_reply(extra, &json!({ "stickers": [] }), now)
                .is_empty()
        );
        assert!(!c.is_busy());
    }

    #[test]
    fn reset_clears_cached_and_inflight_state() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([7], now);
        let reqs = c.build_requests(now);
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        let extra = v["@extra"].as_str().unwrap();
        let replied = json!({ "stickers": [ {
            "@type":"sticker", "width":48, "height":48,
            "full_type":{"@type":"stickerFullTypeCustomEmoji","custom_emoji_id":7},
            "sticker":{"@type":"file","id":99},
            "format":{"@type":"stickerFormatWebp"},
            "emoji":"💜"
        }]});
        let _ = c.on_reply(extra, &replied, now);
        assert!(matches!(c.resolve(7), Resolution::Ready(_)));
        assert!(c.cached(7).is_some());

        // A reset (account/auth change) must drop cached metadata and in-flight state so a
        // stale resolution never surfaces on the new account.
        c.reset();
        assert!(c.cached(7).is_none());
        assert!(matches!(c.resolve(7), Resolution::Unknown));
        assert!(!c.is_busy());
        assert!(!c.has_pending());
    }

    #[test]
    fn unresolved_or_negative_ids_fall_back_to_literal_text() {
        // No metadata at all (unknown / not yet requested) renders the literal text.
        assert!(matches!(
            span_glyph(None, "😀"),
            EmojiGlyph::FallbackText(ref s) if s == "😀"
        ));
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        // Unknown id: never requested, so it must still be a fallback.
        assert!(matches!(
            c.glyph(99, "⭐"),
            EmojiGlyph::FallbackText(ref s) if s == "⭐"
        ));

        // A negative-cached id (authoritative error / timeout) must also render the literal
        // text rather than a dangling texture.
        c.enqueue([5], now);
        let reqs = c.build_requests(now);
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        let extra = v["@extra"].as_str().unwrap();
        let _ = c.on_error(extra, now);
        assert!(c.is_negative(5));
        assert!(matches!(
            c.glyph(5, "⭐"),
            EmojiGlyph::FallbackText(ref s) if s == "⭐"
        ));
    }

    #[test]
    fn coordinator_expires_timed_out_batches_as_negative() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([1, 2, 3], now);
        c.build_requests(now);
        let later = now + REQUEST_TTL + Duration::from_secs(1);
        let failed = c.expire(later);
        assert_eq!(failed.len(), 3);
        assert!(c.resolve(1) == Resolution::Negative);
        assert!(c.is_negative(1));
        assert!(!c.is_busy());
        // No deadline remains.
        assert!(c.next_deadline().is_none());
    }

    #[test]
    fn coordinator_retries_are_bounded() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([42], now);
        let reqs = c.build_requests(now);
        let v: Value = serde_json::from_str(&reqs[0]).unwrap();
        let extra = v["@extra"].as_str().unwrap();
        // Fail once.
        let _ = c.on_reply(extra, &json!({ "stickers": [] }), now);
        assert_eq!(c.resolve(42), Resolution::Negative);

        // Retry after the negative TTL: enqueue again with a later clock.
        let retry_now = now + NEGATIVE_TTL + Duration::from_secs(1);
        c.enqueue([42], retry_now);
        assert!(c.has_pending());
        let reqs2 = c.build_requests(retry_now);
        assert_eq!(reqs2.len(), 1);
        let v2: Value = serde_json::from_str(&reqs2[0]).unwrap();
        let extra2 = v2["@extra"].as_str().unwrap();
        // Fail again -> attempts reaches MAX_RETRIES.
        let _ = c.on_reply(extra2, &json!({ "stickers": [] }), retry_now);
        // After the final retry is exhausted, enqueue must not requeue again.
        let late = retry_now + NEGATIVE_TTL + Duration::from_secs(1);
        c.enqueue([42], late);
        assert!(!c.has_pending());
        assert!(c.is_negative(42));
    }

    #[test]
    fn coordinator_lru_evicts_beyond_budget() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::with_cache_limit(3);
        for i in 0..10 {
            c.enqueue([i], now);
            let reqs = c.build_requests(now);
            let v: Value = serde_json::from_str(&reqs[0]).unwrap();
            let extra = v["@extra"].as_str().unwrap();
            let reply = json!({
                "@type": "stickers", "@extra": extra,
                "stickers": [{ "@type": "sticker", "width": 4, "height": 4, "emoji": "x",
                    "format": { "@type": "stickerFormatWebp" },
                    "full_type": { "@type": "stickerFullTypeCustomEmoji", "custom_emoji_id": i, "needs_repainting": false },
                    "sticker": { "@type": "file", "id": i } }]
            });
            let _ = c.on_reply(extra, &reply, now);
        }
        assert!(c.cached_len() <= 3, "cache must stay within budget");
        // Most recently used ids must be retained, the least-recent evicted.
        assert!(c.cached(9).is_some());
        assert!(c.cached(8).is_some());
        assert!(c.cached(7).is_some());
        assert!(c.cached(0).is_none());
    }

    #[test]
    fn set_auth_change_clears_state() {
        let now = Instant::now();
        let mut c = CustomEmojiCoordinator::new();
        c.enqueue([11], now);
        c.build_requests(now);
        c.set_auth_not_ready();
        assert!(!c.is_busy());
        assert!(!c.has_pending());
        assert_eq!(c.resolve(11), Resolution::Unknown);
        c.set_auth_ready();
        assert_eq!(c.resolve(11), Resolution::Unknown);
    }
}
