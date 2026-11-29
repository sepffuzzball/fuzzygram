//! Bounded coordinator that resolves a local GIF/sticker catalog ref back to an
//! **exact** `TelegramMessageSource` and yields ephemeral, render-ready display
//! metadata (full file + optional bounded thumb) — no rendering, no network loop.
//!
//! The catalog stores provenance per ref (`TelegramMessageSource` pairs from
//! `save_telegram_gif` / `save_telegram_sticker`). Those numeric pairs are safe to
//! persist but are *not* live handles: the underlying message can be edited,
//! deleted, or made inaccessible. This module walks a deterministic, bounded list of
//! candidate sources for one or a few local refs, re-verifies each against the live
//! server with `getMessage` + correlated `getMessageProperties`, and only then
//! surfaces the **current** transient `file.id` (never a persisted or guessed id).
//!
//! # Fail-closed rules
//!
//! * We probe an **alternate source only on a definitive missing-source error**
//!   (TDLib `error` 400 `"Message not found"` / `"Chat not found"`) or when a
//!   resolved message no longer holds the media (kind / durable id mismatch). We
//!   never guess or probe on a transient/unknown error.
//! * A candidate that *does* hold the media but is not freely displayable fails
//!   closed for that ref (no probe): secret/spoiler/hidden content
//!   ([`raster::content_reveal`]), an expiring/ephemeral message, or forbidden /
//!   protected content (`messageProperties` not permitting reuse) each mark the ref
//!   unavailable.
//! * Anything stale (deadline passed), malformed, or overflowed beyond the bounded
//!   ref budget fails closed too.
//!
//! # Reused building blocks
//!
//! * [`super::media`] parses the reply (kind / durable id / dimensions) and the
//!   message-level eligibility signals.
//! * [`super::raster`] bounds the optional static thumb and decides spoiler/secret
//!   reveal; the thumb is a `raster::RasterThumb` the raster pipeline can consume.
//! * The request shapes and the two-step `getMessage` → `getMessageProperties`
//!   correlation mirror [`super::resend`] / [`super::filing`]; this coordinator does
//!   **not** depend on the renderer's pending-work APIs.
//!
//! The coordinator holds no catalog and no connection. The caller supplies candidate
//! sources (e.g. via [`catalog_candidates`]) and sends the JSON this coordinator
//! returns through its normal `TgClient`; it then feeds typed replies back to
//! [`DrawerSourceCoordinator::handle`].

// This is a standalone deliverable: most host-facing API (the accessors and reason
// label) is not consumed until the host wires the coordinator in. Keep the build
// warning-free in the meantime, mirroring `link_media`.
#![allow(dead_code)]

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fuzzygram::TelegramMessageSource;
use serde_json::Value;

use super::media::{self, Media, MediaParse, MediaSource};
use super::raster;

/// Monotonic `@extra` prefix dedicated to this coordinator. Distinct from `fz` /
/// `fzg` (filing) / `fzr` (resend) / `fzdt` (document transfer) / `fzpin` (pinned
/// messages) / `fzpreview` and `fzdp` (drawer autoplay downloads).
const EXTRA_PREFIX: &str = "fzds";

/// Default time-to-live for one ref's resolution before it fails closed.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// Default bound on refs tracked at once (current + queued).
const DEFAULT_MAX_REFS: usize = 8;
/// Bound alternate-source lookups for a single visible drawer entry.
const MAX_CANDIDATES_PER_REF: usize = 8;

/// Process-global counter shared by every coordinator instance, so a new account
/// instance never reuses an `@extra` token from an older one. Exhaustion fails
/// closed rather than wrapping and reusing tokens.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this drawer-source coordinator.
#[must_use]
pub fn is_drawer_source_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// The media kind a local ref stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    /// A saved animation (GIF/MP4) ref.
    Gif,
    /// A saved sticker ref.
    Sticker,
}

/// A local catalog ref plus its deterministic candidate Telegram sources.
///
/// The caller obtains `candidates` from the catalog (no schema change needed — v3
/// already stores provenance via [`fuzzygram::Catalog::telegram_sources_for_gif`] /
/// [`fuzzygram::Catalog::telegram_sources_for_sticker`]) or via [`catalog_candidates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerRef {
    /// Stable local anchor: the durable ref key (the `remote.unique_id` the
    /// `AnimationRef`/`StickerRef` wraps). Used as the identity for results.
    pub key: String,
    pub kind: DrawerKind,
    /// Candidate sources, tried in order. Validated at `begin`; invalid or empty
    /// lists fail closed for the ref.
    pub candidates: Vec<TelegramMessageSource>,
}

impl DrawerRef {
    /// Builds a [`DrawerRef`]. `candidates` is not de-duplicated or reordered here.
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        kind: DrawerKind,
        candidates: Vec<TelegramMessageSource>,
    ) -> Self {
        Self {
            key: key.into(),
            kind,
            candidates,
        }
    }

    /// Whether this ref is usable (nonzero key, at least one valid candidate).
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !self.key.is_empty()
            && self
                .candidates
                .iter()
                .any(|source| source.validate().is_ok())
    }
}

/// Static display sticker format, for the host to decide playability (WebP static vs
/// TGS/WebM animated) and fallback. Reuses [`media::StickerFormat`] to avoid a
/// parallel taxonomy.
pub type DrawerStickerFormat = media::StickerFormat;

/// Summary metadata for one resolved drawer media item. This is **display** data only:
/// it never renders, never downloads, and never loops. The transient ids are ephemeral
/// and valid only for the current connection/session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerMedia {
    /// The local ref key this resolves to.
    pub key: String,
    pub kind: DrawerKind,
    /// The exact source this was resolved from.
    pub source: TelegramMessageSource,
    /// Current transient TDLib `file.id` (positive `i32`) for the **full** media file.
    pub file_id: i32,
    pub width: u32,
    pub height: u32,
    /// Sender-defined duration in seconds (0 if unknown / for stickers).
    pub duration: i64,
    /// Whether the source loops (animations and animated stickers) — not a decode gate.
    pub looping: bool,
    /// MIME type for animations; `None` for stickers.
    pub mime: Option<String>,
    /// Sticker emoji; `None` for animations or unknown.
    pub emoji: Option<String>,
    /// Sticker format; `None` for animations.
    pub format: Option<DrawerStickerFormat>,
    /// Optional bounded static preview (the raster pipeline can decode this id).
    /// `None` when the media has no independent raster thumbnail (e.g. an MP4
    /// animation without a cover, or an animated sticker without a still).
    pub thumb: Option<raster::RasterThumb>,
}

impl DrawerMedia {
    /// Adapt revalidated local media to the shared drawer renderer. Keep the
    /// original sticker file for WebP, but don't treat TGS or video as rasters.
    pub fn preview_entry(&self) -> super::favorites::FavoritesEntry {
        use super::favorites::{FavoritesEntry, StickerFormat};

        let format = self.format.as_ref().map(|format| match format {
            DrawerStickerFormat::Webp => StickerFormat::Webp,
            DrawerStickerFormat::Tgs => StickerFormat::Tgs,
            DrawerStickerFormat::Webm => StickerFormat::Webm,
            _ => StickerFormat::Other,
        });
        let display_file_id = if format == Some(StickerFormat::Webp) {
            Some(i64::from(self.file_id))
        } else {
            self.thumb.map(|thumb| i64::from(thumb.file_id))
        };
        FavoritesEntry {
            unique_id: self.key.clone(),
            file_id: i64::from(self.file_id),
            width: i64::from(self.width),
            height: i64::from(self.height),
            duration: self.duration,
            format,
            emoji: self.emoji.clone(),
            name: None,
            display_file_id,
        }
    }
}

/// Why a ref failed closed. Used for host diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// No candidates, or none were valid.
    NoCandidates,
    /// Every candidate was a definitive missing-source error (404).
    SourceNotFound,
    /// A candidate resolved but is no longer the media (kind / durable id mismatch).
    ContentChanged,
    /// The candidate holds the media but it is hidden/secret/spoiled.
    Hidden,
    /// The candidate message is expiring/ephemeral.
    Expiring,
    /// The candidate's `messageProperties` forbids reuse (protected / not savable).
    Forbidden,
    /// The coordinator responded with an unknown/transient `error`.
    Error,
    /// The media metadata was malformed or a needed id was missing.
    Malformed,
    /// The ref's deadline passed before resolution.
    Stale,
    /// Dropped because the bounded ref budget was already full.
    Dropped,
}

impl UnavailableReason {
    /// A short, human-readable label (not the raw RPC text).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            UnavailableReason::NoCandidates => "no candidates",
            UnavailableReason::SourceNotFound => "source not found",
            UnavailableReason::ContentChanged => "content changed",
            UnavailableReason::Hidden => "hidden/spoiler",
            UnavailableReason::Expiring => "expiring",
            UnavailableReason::Forbidden => "forbidden",
            UnavailableReason::Error => "server error",
            UnavailableReason::Malformed => "malformed",
            UnavailableReason::Stale => "stale",
            UnavailableReason::Dropped => "dropped",
        }
    }
}

/// Outcome of a coordinator step; the single action/result enum for wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawerOutcome {
    /// A JSON RPC request the caller must send now (`getMessage` / `getMessageProperties`).
    Request(String),
    /// A ref fully resolved to an exact source and ephemeral display metadata.
    Resolved(DrawerMedia),
    /// A ref failed closed; `key` is the local anchor and `reason` the cause.
    Unavailable {
        key: String,
        reason: UnavailableReason,
    },
    /// The reply did not belong to the active coordinator (stale/replayed/duplicate).
    Ignored,
}

/// The network step currently awaited for the in-flight ref.
#[derive(Debug)]
enum Phase {
    /// Awaiting a `message` reply from `getMessage` for `candidates[index]`.
    AwaitMessage {
        /// The `getMessage` `@extra` in flight.
        extra: String,
    },
    /// Awaiting a `messageProperties` reply after a validated `message`.
    AwaitProperties {
        /// The `getMessageProperties` `@extra` in flight.
        extra: String,
        /// The raw content from the validated message (for reveal + thumb derivation).
        content: Value,
        /// The validated media metadata.
        media: Media,
    },
}

/// In-flight state for the single ref currently being resolved.
#[derive(Debug)]
struct Slot {
    r#ref: DrawerRef,
    /// Index into `ref.candidates` of the candidate being verified.
    index: usize,
    phase: Phase,
    deadline: Instant,
}

/// Configuration for a [`DrawerSourceCoordinator`].
#[derive(Debug, Clone)]
pub struct DrawerSourceConfig {
    /// Time-to-live for resolving one ref before it fails closed.
    pub ttl: Duration,
    /// Maximum number of refs tracked at once (current + queued). Overflowing refs
    /// fail closed immediately with [`UnavailableReason::Dropped`].
    pub max_refs: usize,
}

impl Default for DrawerSourceConfig {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_TTL,
            max_refs: DEFAULT_MAX_REFS,
        }
    }
}

/// A bounded state machine that resolves a small batch of local refs one at a time.
///
/// Only one ref is resolved at a time (bounded to a single in-flight network step), so
/// network use stays minimal and the retained state stays tiny. Refs are driven in the
/// order they were supplied; [`DrawerOutcome::Unavailable`] outcomes are produced in
/// that same order after the queue drains.
pub struct DrawerSourceCoordinator {
    config: DrawerSourceConfig,
    current: Option<Slot>,
    queue: VecDeque<DrawerRef>,
}

impl DrawerSourceCoordinator {
    /// Builds a coordinator with the default budget.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(DrawerSourceConfig::default())
    }

    /// Builds a coordinator with an explicit configuration.
    #[must_use]
    pub fn with_config(config: DrawerSourceConfig) -> Self {
        let config = DrawerSourceConfig {
            ttl: config.ttl,
            max_refs: config.max_refs.max(1),
        };
        Self {
            config,
            current: None,
            queue: VecDeque::new(),
        }
    }

    /// Enqueues a batch of refs and starts resolving if no ref is in flight.
    ///
    /// Returns the immediate actions: the first `getMessage` request (when a ref
    /// starts) plus any [`DrawerOutcome::Unavailable`] for refs that were invalid or
    /// dropped by the bound. Any refs already queued continue to drain in order.
    pub fn begin(&mut self, refs: Vec<DrawerRef>) -> Vec<DrawerOutcome> {
        let mut out = Vec::new();
        for mut r#ref in refs {
            let mut seen = HashSet::with_capacity(MAX_CANDIDATES_PER_REF);
            r#ref.candidates = r#ref
                .candidates
                .into_iter()
                .filter(|source| source.validate().is_ok() && seen.insert(*source))
                .take(MAX_CANDIDATES_PER_REF)
                .collect();
            if r#ref.candidates.is_empty() {
                out.push(DrawerOutcome::Unavailable {
                    key: r#ref.key,
                    reason: UnavailableReason::NoCandidates,
                });
                continue;
            }
            // Total tracked is `current` (0 or 1) + `queue.len()`. The queued head is
            // promoted to `current` after the loop, so while `current` is `None` the
            // queue may hold up to `capacity`; once something is in flight it may only
            // reach `capacity - 1`.
            if self.remaining_capacity() == 0 {
                out.push(DrawerOutcome::Unavailable {
                    key: r#ref.key,
                    reason: UnavailableReason::Dropped,
                });
                continue;
            }
            self.queue.push_back(r#ref);
        }
        // Start the head only if nothing is already in flight.
        if self.current.is_none()
            && let Some(req) = self.start_head()
        {
            out.push(req);
        }
        out
    }

    /// Process one reply `Value` (already parsed by the host) targeted at this
    /// coordinator. Only an exact pending `@extra` is accepted; stale/replayed replies
    /// are [`DrawerOutcome::Ignored`]. May emit a terminal outcome plus (when the
    /// queue is nonempty) the next ref's first request.
    pub fn handle(&mut self, value: &Value, now: Instant) -> Vec<DrawerOutcome> {
        let Some(extra) = value
            .get("@extra")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return vec![DrawerOutcome::Ignored];
        };
        let Some(slot) = self.current.as_ref() else {
            return vec![DrawerOutcome::Ignored];
        };
        let expected = match &slot.phase {
            Phase::AwaitMessage { extra } => extra,
            Phase::AwaitProperties { extra, .. } => extra,
        };
        if *expected != extra {
            return vec![DrawerOutcome::Ignored];
        }
        // Stale: the reply belongs to us but our deadline already passed.
        if slot.deadline <= now {
            let key = slot.r#ref.key.clone();
            return self.finish_current(DrawerOutcome::Unavailable {
                key,
                reason: UnavailableReason::Stale,
            });
        }
        match &slot.phase {
            Phase::AwaitMessage { .. } => self.on_message(value),
            Phase::AwaitProperties { .. } => self.on_properties(value, now),
        }
    }

    /// Reap the in-flight ref if its deadline passed, failing it closed and advancing
    /// the queue. Returns any outcomes (the [`DrawerOutcome::Unavailable`] plus the
    /// next request, if the queue is nonempty).
    pub fn expire(&mut self, now: Instant) -> Vec<DrawerOutcome> {
        let Some(slot) = self.current.as_ref() else {
            return Vec::new();
        };
        if slot.deadline <= now {
            let key = slot.r#ref.key.clone();
            return self.finish_current(DrawerOutcome::Unavailable {
                key,
                reason: UnavailableReason::Stale,
            });
        }
        Vec::new()
    }

    pub fn remaining_capacity(&self) -> usize {
        self.config.max_refs.saturating_sub(self.pending_refs())
    }

    /// Drops every in-flight and queued ref (auth/account change, drawer close). The
    /// global `@extra` counter is preserved so a later request never reuses a token.
    pub fn reset(&mut self) {
        self.current = None;
        self.queue.clear();
    }

    /// The ref key currently being resolved, if any.
    #[must_use]
    pub fn current_key(&self) -> Option<&str> {
        self.current.as_ref().map(|s| s.r#ref.key.as_str())
    }

    /// The exact source currently being verified, if any (for edit/delete invalidation).
    #[must_use]
    pub fn current_source(&self) -> Option<TelegramMessageSource> {
        let slot = self.current.as_ref()?;
        let source = slot.r#ref.candidates[slot.index];
        Some(source)
    }

    /// Whether any ref is in flight or queued.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.current.is_some() || !self.queue.is_empty()
    }

    /// Number of refs still pending (in flight + queued).
    #[must_use]
    pub fn pending_refs(&self) -> usize {
        usize::from(self.current.is_some()) + self.queue.len()
    }

    /// The earliest outstanding deadline, for scheduling a repaint/expire.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.current.as_ref().map(|s| s.deadline)
    }

    // -------------------------------------------------------------- internals

    fn start_head(&mut self) -> Option<DrawerOutcome> {
        let r#ref = self.queue.pop_front()?;
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        let deadline = Instant::now() + self.config.ttl;
        let source = r#ref.candidates[0];
        self.current = Some(Slot {
            r#ref,
            index: 0,
            phase: Phase::AwaitMessage {
                extra: extra.clone(),
            },
            deadline,
        });
        Some(DrawerOutcome::Request(get_message_json(source, &extra)))
    }

    /// Takes the current slot out, emits `outcome`, then (if the queue is nonempty)
    /// starts the next ref. Returns the joined outcomes.
    fn finish_current(&mut self, outcome: DrawerOutcome) -> Vec<DrawerOutcome> {
        let mut out = vec![outcome];
        self.current = None;
        if let Some(req) = self.start_head() {
            out.push(req);
        }
        out
    }

    fn on_message(&mut self, value: &Value) -> Vec<DrawerOutcome> {
        let Some(slot) = self.current.as_ref() else {
            return vec![DrawerOutcome::Ignored];
        };
        let index = slot.index;
        let candidate = slot.r#ref.candidates[index];
        let key = slot.r#ref.key.clone();
        let kind = slot.r#ref.kind;

        match type_str(value) {
            Some("error") => {
                if is_missing_source_error(value) {
                    self.advance_by().map(|r| vec![r]).unwrap_or_else(|| {
                        self.finish_current(DrawerOutcome::Unavailable {
                            key,
                            reason: UnavailableReason::SourceNotFound,
                        })
                    })
                } else {
                    self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Error,
                    })
                }
            }
            Some("message") => {
                let parsed = media::parse_media(value);
                let signals = media::parse_save_signals(value);
                let content: Value = match value.get("content") {
                    Some(c) => c.clone(),
                    None => {
                        return self.finish_current(DrawerOutcome::Unavailable {
                            key,
                            reason: UnavailableReason::Malformed,
                        });
                    }
                };
                let media = match parsed {
                    MediaParse::Media(m) => m,
                    MediaParse::Malformed => {
                        return self.finish_current(DrawerOutcome::Unavailable {
                            key,
                            reason: UnavailableReason::Malformed,
                        });
                    }
                    MediaParse::Unsupported => {
                        return self.advance_by().map(|r| vec![r]).unwrap_or_else(|| {
                            self.finish_current(DrawerOutcome::Unavailable {
                                key,
                                reason: UnavailableReason::ContentChanged,
                            })
                        });
                    }
                };
                let expected_source = MediaSource {
                    chat_id: candidate.chat_id,
                    message_id: candidate.message_id,
                };
                let source_ok =
                    media.source() == expected_source && signals.source == media.source();
                let kind_ok = media.kind() == draw_kind(kind);
                let id_ok = media.file_ref().unique_id.as_deref() == Some(key.as_str());
                if !source_ok || !kind_ok || !id_ok {
                    return self.advance_by().map(|r| vec![r]).unwrap_or_else(|| {
                        self.finish_current(DrawerOutcome::Unavailable {
                            key,
                            reason: UnavailableReason::ContentChanged,
                        })
                    });
                }
                // Display-level gates: hidden/spoiler/secret and expiring/ephemeral.
                if !raster::content_reveal(&content) || media.is_secret() {
                    return self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Hidden,
                    });
                }
                if signals.expiring || signals.ephemeral {
                    return self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Expiring,
                    });
                }
                if media.file_ref().file_id.is_none() {
                    return self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Malformed,
                    });
                }
                // Promote to the correlated properties check for the same source.
                let Some(token) = alloc_token() else {
                    return self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Malformed,
                    });
                };
                let props_extra = format!("{EXTRA_PREFIX}{token}");
                let slot = self.current.as_mut().expect("active");
                slot.phase = Phase::AwaitProperties {
                    extra: props_extra.clone(),
                    content,
                    media,
                };
                vec![DrawerOutcome::Request(get_message_properties_json(
                    candidate,
                    &props_extra,
                ))]
            }
            _ => vec![DrawerOutcome::Ignored],
        }
    }

    fn on_properties(&mut self, value: &Value, _now: Instant) -> Vec<DrawerOutcome> {
        let Some(slot) = self.current.as_ref() else {
            return vec![DrawerOutcome::Ignored];
        };
        let key = slot.r#ref.key.clone();
        let kind = slot.r#ref.kind;

        match type_str(value) {
            Some("messageProperties") => {
                let props = media::parse_save_properties(value);
                if !props.allows_reuse() {
                    return self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Forbidden,
                    });
                }
                // Materialize the display metadata from the retained media + content.
                let slot = self.current.as_ref().expect("active");
                let (content, media) = match &slot.phase {
                    Phase::AwaitProperties { content, media, .. } => (content, media),
                    _ => {
                        return self.finish_current(DrawerOutcome::Unavailable {
                            key,
                            reason: UnavailableReason::Malformed,
                        });
                    }
                };
                let source = slot.r#ref.candidates[slot.index];
                let built = build_media(&key, kind, source, content, media);
                match built {
                    Some(dm) => self.finish_current(DrawerOutcome::Resolved(dm)),
                    None => self.finish_current(DrawerOutcome::Unavailable {
                        key,
                        reason: UnavailableReason::Malformed,
                    }),
                }
            }
            Some("error") => self.finish_current(DrawerOutcome::Unavailable {
                key,
                reason: UnavailableReason::Forbidden,
            }),
            _ => self.finish_current(DrawerOutcome::Unavailable {
                key,
                reason: UnavailableReason::Malformed,
            }),
        }
    }

    /// Advance to the next candidate. Returns a `Request` for the new `getMessage`,
    /// or `None` when the candidate list is exhausted (the caller then fails closed).
    fn advance_by(&mut self) -> Option<DrawerOutcome> {
        let slot = self.current.as_mut()?;
        if slot.index + 1 >= slot.r#ref.candidates.len() {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        slot.index += 1;
        let source = slot.r#ref.candidates[slot.index];
        slot.phase = Phase::AwaitMessage {
            extra: extra.clone(),
        };
        Some(DrawerOutcome::Request(get_message_json(source, &extra)))
    }
}

impl Default for DrawerSourceCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- media building

fn build_media(
    key: &str,
    kind: DrawerKind,
    source: TelegramMessageSource,
    content: &Value,
    media: &Media,
) -> Option<DrawerMedia> {
    // The current transient file id must be a positive i32.
    let file_id = i32::try_from(media.file_ref().file_id?).ok()?;
    if file_id <= 0 {
        return None;
    }
    let (width, height, duration, looping, mime, emoji, format) = match media {
        Media::Animation(a) => (
            bounded_dim(a.width)?,
            bounded_dim(a.height)?,
            a.duration,
            true,
            (!a.mime.is_empty()).then(|| a.mime.clone()),
            None,
            None,
        ),
        Media::Sticker(s) => (
            bounded_dim(s.width)?,
            bounded_dim(s.height)?,
            0,
            matches!(
                s.format,
                media::StickerFormat::Tgs | media::StickerFormat::Webm
            ),
            None,
            s.emoji.clone(),
            Some(s.format.clone()),
        ),
    };
    let thumb = derive_thumb(content);
    Some(DrawerMedia {
        key: key.to_string(),
        kind,
        source,
        file_id,
        width,
        height,
        duration,
        looping,
        mime,
        emoji,
        format,
        thumb,
    })
}

/// Bounded width/height: strictly positive and within [`raster::MAX_DIM`].
fn bounded_dim(value: i64) -> Option<u32> {
    let value = u32::try_from(value).ok()?;
    (1..=raster::MAX_DIM).contains(&value).then_some(value)
}

/// Derive a bounded static thumb from a validated message content, reusing the raster
/// thumbnail extraction. Order: server-supplied raster thumbnail; the first frame of a
/// genuine GIF; then a static WebP sticker's own file. Animated/TGS/WebM stickers and
/// coverless MP4 animations yield `None`.
fn derive_thumb(content: &Value) -> Option<raster::RasterThumb> {
    if let Some(t) = raster::raster_thumbnail(content) {
        return clamp_thumb(t);
    }
    if let Some(t) = raster::native_gif_cover(content) {
        return clamp_thumb(t);
    }
    sticker_static_thumb(content).and_then(clamp_thumb)
}

fn sticker_static_thumb(content: &Value) -> Option<raster::RasterThumb> {
    if content.get("@type").and_then(Value::as_str) != Some("messageSticker") {
        return None;
    }
    // Only a static WebP sticker's own file is a usable raster still; animated
    // (TGS/WebM) stickers rely on a server thumbnail (already attempted) or none.
    if content.pointer("/sticker/format/@type")?.as_str()? != "stickerFormatWebp" {
        return None;
    }
    let file = content.pointer("/sticker/sticker")?;
    if file.get("@type").and_then(Value::as_str) != Some("file") {
        return None;
    }
    let file_id = i32::try_from(file.get("id")?.as_i64()?).ok()?;
    let width = u32::try_from(content.pointer("/sticker/width")?.as_i64()?).ok()?;
    let height = u32::try_from(content.pointer("/sticker/height")?.as_i64()?).ok()?;
    Some(raster::RasterThumb {
        file_id,
        width,
        height,
        format: raster::RasterFormat::Webp,
    })
}

/// Clamp a thumb's dimensions into `[1, MAX_DIM]` (proportional downscale) so the
/// raster decode bound can never be exceeded by the reported metadata.
fn clamp_thumb(thumb: raster::RasterThumb) -> Option<raster::RasterThumb> {
    if thumb.file_id <= 0 || thumb.width == 0 || thumb.height == 0 {
        return None;
    }
    let max_edge = thumb.width.max(thumb.height);
    if max_edge <= raster::MAX_DIM {
        return Some(thumb);
    }
    let scale = raster::MAX_DIM as f64 / max_edge as f64;
    let width = ((thumb.width as f64 * scale).floor() as u32).max(1);
    let height = ((thumb.height as f64 * scale).floor() as u32).max(1);
    Some(raster::RasterThumb {
        file_id: thumb.file_id,
        width,
        height,
        format: thumb.format,
    })
}

// ------------------------------------------------------------- catalog conveniences

/// Reads the deterministic candidate sources for a local ref directly from the
/// catalog (read-only; no schema change). `key` is the durable ref key the ref was
/// saved under. Returns an error if the key cannot be re-wrapped as a valid ref.
///
/// The caller is responsible for using a `key` that belongs to `kind`; a mismatched
/// kind simply returns an empty candidate list (which fails closed).
pub fn catalog_candidates(
    catalog: &fuzzygram::Catalog,
    key: &str,
    kind: DrawerKind,
) -> fuzzygram::Result<Vec<TelegramMessageSource>> {
    match kind {
        DrawerKind::Gif => {
            let animation = fuzzygram::AnimationRef::new(key.to_string())?;
            catalog.telegram_sources_for_gif(&animation)
        }
        DrawerKind::Sticker => {
            let sticker = fuzzygram::StickerRef::new(key.to_string())?;
            catalog.telegram_sources_for_sticker(&sticker)
        }
    }
}

// ---------------------------------------------------------------- request builders

fn get_message_json(source: TelegramMessageSource, extra: &str) -> String {
    serde_json::json!({
        "@type": "getMessage",
        "chat_id": source.chat_id,
        "message_id": source.message_id,
        "@extra": extra,
    })
    .to_string()
}

fn get_message_properties_json(source: TelegramMessageSource, extra: &str) -> String {
    serde_json::json!({
        "@type": "getMessageProperties",
        "chat_id": source.chat_id,
        "message_id": source.message_id,
        "@extra": extra,
    })
    .to_string()
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

/// A definitive missing-source error: TDLib reports these as 400 with a specific
/// message. Unknown, rate-limit, and transport errors are left to fail closed.
fn is_missing_source_error(value: &Value) -> bool {
    value["code"].as_i64() == Some(400)
        && matches!(
            value["message"].as_str(),
            Some("Message not found" | "Chat not found")
        )
}

fn draw_kind(kind: DrawerKind) -> media::MediaKind {
    match kind {
        DrawerKind::Gif => media::MediaKind::Animation,
        DrawerKind::Sticker => media::MediaKind::Sticker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn tg(chat: i64, msg: i64) -> TelegramMessageSource {
        TelegramMessageSource::new(chat, msg).unwrap()
    }

    fn ref_gif(candidates: Vec<TelegramMessageSource>) -> DrawerRef {
        DrawerRef::new("uid-gif", DrawerKind::Gif, candidates)
    }

    fn ref_sticker(candidates: Vec<TelegramMessageSource>) -> DrawerRef {
        DrawerRef::new("uid-sticker", DrawerKind::Sticker, candidates)
    }

    fn anim_message(chat: i64, msg: i64, uid: &str, extra: &str) -> Value {
        json!({
            "@type": "message", "id": msg, "chat_id": chat, "date": 1,
            "is_outgoing": false, "can_be_saved": true,
            "self_destruct_in": 0.0, "auto_delete_in": 0.0, "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageAnimation",
                "has_spoiler": false, "is_secret": false,
                "animation": {
                    "@type": "animation", "duration": 3, "width": 240, "height": 180,
                    "file_name": "a.gif", "mime_type": "image/gif",
                    "animation": {
                        "@type": "file", "id": 42, "size": 1,
                        "remote": { "@type": "remoteFile", "id": "r", "unique_id": uid }
                    }
                }
            }
        })
    }

    fn sticker_message(chat: i64, msg: i64, uid: &str, extra: &str) -> Value {
        json!({
            "@type": "message", "id": msg, "chat_id": chat, "date": 1,
            "is_outgoing": false, "can_be_saved": true,
            "self_destruct_in": 0.0, "auto_delete_in": 0.0, "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageSticker",
                "sticker": {
                    "@type": "sticker", "id": "1", "set_id": "1",
                    "width": 512, "height": 512, "emoji": "😀",
                    "format": { "@type": "stickerFormatWebp" },
                    "sticker": {
                        "@type": "file", "id": 7, "size": 1,
                        "remote": { "@type": "remoteFile", "id": "r7", "unique_id": uid }
                    }
                }
            }
        })
    }

    fn props_ok(extra: &str) -> Value {
        json!({
            "@type": "messageProperties", "@extra": extra,
            "can_be_saved": true,
            "has_protected_content_by_current_user": false,
            "has_protected_content_by_other_user": false,
        })
    }

    fn props_forbidden(extra: &str) -> Value {
        json!({
            "@type": "messageProperties", "@extra": extra,
            "can_be_saved": false,
            "has_protected_content_by_current_user": false,
            "has_protected_content_by_other_user": false,
        })
    }

    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn request_extra(outcomes: &[DrawerOutcome]) -> String {
        for o in outcomes {
            if let DrawerOutcome::Request(json) = o {
                return extra_of(json);
            }
        }
        panic!("expected a Request outcome");
    }

    fn resolve_anim(
        coord: &mut DrawerSourceCoordinator,
        chat: i64,
        msg: i64,
        uid: &str,
        now: Instant,
    ) -> DrawerMedia {
        let first = coord.begin(vec![ref_gif(vec![tg(chat, msg)])]);
        let extra = request_extra(&first);
        let reply = anim_message(chat, msg, uid, &extra);
        let props_outcomes = coord.handle(&reply, now);
        let props_extra = request_extra(&props_outcomes);
        let props = props_ok(&props_extra);
        let outcomes = coord.handle(&props, now);
        match outcomes.into_iter().next() {
            Some(DrawerOutcome::Resolved(m)) => m,
            other => panic!("expected Resolved, got {other:?}"),
        }
    }

    #[test]
    fn is_drawer_source_extra_prefix() {
        assert!(is_drawer_source_extra("fzds0"));
        assert!(is_drawer_source_extra("fzds123"));
        assert!(!is_drawer_source_extra("fzds"));
        assert!(!is_drawer_source_extra("fzdsa1"));
        assert!(!is_drawer_source_extra("fzg0"));
        assert!(!is_drawer_source_extra("fzr0"));
        assert!(!is_drawer_source_extra("fzpin0"));
        assert!(!is_drawer_source_extra("fzdt2"));
        assert!(!is_drawer_source_extra("fzpreview:0"));
    }

    #[test]
    fn begin_emits_first_lookup_and_drops_overflow() {
        let mut coord = DrawerSourceCoordinator::with_config(DrawerSourceConfig {
            ttl: Duration::from_secs(20),
            max_refs: 2,
        });
        let refs = vec![
            ref_gif(vec![tg(5, 100)]),
            ref_gif(vec![tg(6, 200)]),
            ref_gif(vec![tg(7, 300)]),
        ];
        let outcomes = coord.begin(refs);
        // The first ref starts a getMessage; the third is dropped as overflow.
        let extra = request_extra(&outcomes);
        assert!(extra.starts_with("fzds"));
        let dropped: Vec<_> = outcomes
            .iter()
            .filter_map(|o| match o {
                DrawerOutcome::Unavailable { key, reason } => Some((key.as_str(), *reason)),
                _ => None,
            })
            .collect();
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].0, "uid-gif");
        assert_eq!(dropped[0].1, UnavailableReason::Dropped);
    }

    #[test]
    fn resolves_animation_source_to_ephemeral_media_with_thumb() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let media = resolve_anim(&mut coord, 5, 100, "uid-gif", now);
        assert_eq!(media.key, "uid-gif");
        assert_eq!(media.kind, DrawerKind::Gif);
        assert_eq!(media.source, tg(5, 100));
        assert_eq!(media.file_id, 42, "ephemeral id from the fresh reply");
        assert_eq!(media.width, 240);
        assert_eq!(media.height, 180);
        assert_eq!(media.duration, 3);
        assert!(media.looping);
        assert!(media.mime.as_deref() == Some("image/gif"));
        // A real GIF has a first-frame cover, so a thumb is present and bounded.
        let thumb = media.thumb.expect("gif thumb");
        assert_eq!(thumb.file_id, 42);
        assert!(thumb.width <= raster::MAX_DIM);
        assert_eq!(thumb.format, raster::RasterFormat::Gif);
        let entry = media.preview_entry();
        assert_eq!(entry.unique_id, "uid-gif");
        assert_eq!(entry.display_file_id, Some(42));
        assert!(super::super::drawer_preview::playable(&entry));
        assert!(!coord.is_busy(), "plan cleared after Resolved");
    }

    #[test]
    fn resolves_sticker_source_with_emoji_and_static_thumb() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_sticker(vec![tg(5, 100)])]);
        let extra = request_extra(&first);
        let reply = sticker_message(5, 100, "uid-sticker", &extra);
        let props_extra = request_extra(&coord.handle(&reply, now));
        let outcomes = coord.handle(&props_ok(&props_extra), now);
        match outcomes.into_iter().next() {
            Some(DrawerOutcome::Resolved(m)) => {
                assert_eq!(m.kind, DrawerKind::Sticker);
                assert_eq!(m.file_id, 7);
                assert_eq!(m.emoji.as_deref(), Some("😀"));
                assert_eq!(m.format, Some(media::StickerFormat::Webp));
                assert!(!m.looping, "static webp sticker does not loop");
                let thumb = m.thumb.expect("static webp sticker has a self thumb");
                assert_eq!(thumb.file_id, 7);
                assert_eq!(thumb.format, raster::RasterFormat::Webp);
                let entry = m.preview_entry();
                assert_eq!(entry.display_file_id, Some(7));
                assert!(!super::super::drawer_preview::playable(&entry));
                let mut video = m;
                video.format = Some(media::StickerFormat::Webm);
                video.thumb = None;
                let entry = video.preview_entry();
                assert_eq!(entry.display_file_id, None);
                assert!(super::super::drawer_preview::playable(&entry));
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
    }

    #[test]
    fn only_definitive_missing_source_error_probes_alternate() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100), tg(6, 200)])]);
        let extra0 = request_extra(&first);

        // A 400 "Message not found" probes the next candidate.
        let err = json!({"@type":"error","@extra":extra0,"code":400,"message":"Message not found"});
        let outcomes = coord.handle(&err, now);
        let second_request = match outcomes
            .into_iter()
            .find(|o| matches!(o, DrawerOutcome::Request(_)))
        {
            Some(DrawerOutcome::Request(json)) => json,
            _ => panic!("expected a follow-up getMessage"),
        };
        let v: Value = serde_json::from_str(&second_request).unwrap();
        assert_eq!(v["chat_id"], 6, "must probe the second candidate's chat");
        assert_eq!(v["message_id"], 200);

        // Exhaustion on a second 404 fails closed as SourceNotFound (no more alternates).
        let extra1 = v["@extra"].as_str().unwrap().to_string();
        let err1 = json!({"@type":"error","@extra":extra1,"code":400,"message":"Chat not found"});
        let res = coord.handle(&err1, now);
        assert_eq!(
            res.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "uid-gif".to_string(),
                reason: UnavailableReason::SourceNotFound,
            })
        );
        assert!(!coord.is_busy());
    }

    #[test]
    fn alternates_are_unique_and_bounded() {
        let mut coord = DrawerSourceCoordinator::new();
        let candidates = (1..=20).flat_map(|id| [tg(5, id), tg(5, id)]).collect();
        let mut outcome = coord.begin(vec![ref_gif(candidates)]);
        let now = Instant::now();
        for id in 1..=MAX_CANDIDATES_PER_REF {
            assert_eq!(coord.current_source(), Some(tg(5, id as i64)));
            let err = json!({
                "@type":"error", "@extra":request_extra(&outcome),
                "code":400, "message":"Message not found"
            });
            outcome = coord.handle(&err, now);
        }
        assert!(matches!(
            outcome.as_slice(),
            [DrawerOutcome::Unavailable {
                reason: UnavailableReason::SourceNotFound,
                ..
            }]
        ));
        assert!(!coord.is_busy());
    }

    #[test]
    fn non_missing_error_does_not_probe() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100), tg(6, 200)])]);
        let extra = request_extra(&first);
        // A 429 rate-limit is left terminal (no fallback).
        let err = json!({"@type":"error","@extra":extra,"code":429,"message":"Too many requests"});
        let outcomes = coord.handle(&err, now);
        assert_eq!(
            outcomes.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "uid-gif".to_string(),
                reason: UnavailableReason::Error,
            })
        );
        assert!(!coord.is_busy());
    }

    #[test]
    fn content_kind_change_probes_next_candidate() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100), tg(6, 200)])]);
        let extra0 = request_extra(&first);
        // Candidate 0 returns a message that is not the media (a sticker for a gif ref).
        let reply = sticker_message(5, 100, "other", &extra0);
        let outcomes = coord.handle(&reply, now);
        let second = match outcomes
            .into_iter()
            .find(|o| matches!(o, DrawerOutcome::Request(_)))
        {
            Some(DrawerOutcome::Request(json)) => json,
            _ => panic!("expected a follow-up getMessage"),
        };
        let v: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(v["chat_id"], 6);
        assert_eq!(v["message_id"], 200);
    }

    #[test]
    fn hidden_spoiler_fails_closed_without_probe() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100), tg(6, 200)])]);
        let extra = request_extra(&first);
        let mut reply = anim_message(5, 100, "uid-gif", &extra);
        reply["content"]["has_spoiler"] = json!(true);
        let outcomes = coord.handle(&reply, now);
        assert_eq!(
            outcomes.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "uid-gif".to_string(),
                reason: UnavailableReason::Hidden,
            })
        );
        assert!(
            !coord.is_busy(),
            "hidden content must not probe candidate 2"
        );
    }

    #[test]
    fn expiring_message_fails_closed() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100)])]);
        let extra = request_extra(&first);
        let mut reply = anim_message(5, 100, "uid-gif", &extra);
        reply["self_destruct_in"] = json!(10.0);
        let outcomes = coord.handle(&reply, now);
        assert_eq!(
            outcomes.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "uid-gif".to_string(),
                reason: UnavailableReason::Expiring,
            })
        );
    }

    #[test]
    fn forbidden_properties_fail_closed() {
        let mut coord = DrawerSourceCoordinator::new();
        let now = Instant::now();
        let first = coord.begin(vec![ref_gif(vec![tg(5, 100)])]);
        let extra = request_extra(&first);
        let reply = anim_message(5, 100, "uid-gif", &extra);
        let props_extra = request_extra(&coord.handle(&reply, now));
        let outcomes = coord.handle(&props_forbidden(&props_extra), now);
        assert_eq!(
            outcomes.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "uid-gif".to_string(),
                reason: UnavailableReason::Forbidden,
            })
        );
    }

    #[test]
    fn stale_reply_ignored_and_expire_fails_closed_then_promotes() {
        let mut coord = DrawerSourceCoordinator::with_config(DrawerSourceConfig {
            ttl: Duration::from_secs(1),
            max_refs: 4,
        });
        let now = Instant::now();
        coord.begin(vec![ref_gif(vec![tg(5, 100)]), ref_gif(vec![tg(6, 200)])]);
        // A foreign extra is ignored and does not disturb the active ref.
        let foreign = anim_message(5, 100, "uid-gif", "fzds-unknown");
        assert_eq!(coord.handle(&foreign, now), vec![DrawerOutcome::Ignored]);
        // The first ref's deadline passes: fail closed (Stale) and promote the next.
        let late = now + Duration::from_secs(2);
        let outcomes = coord.expire(late);
        let first = outcomes.iter().find_map(|o| match o {
            DrawerOutcome::Unavailable { key, reason } => Some((key.as_str(), *reason)),
            _ => None,
        });
        assert_eq!(first, Some(("uid-gif", UnavailableReason::Stale)));
        assert!(
            outcomes
                .iter()
                .any(|o| matches!(o, DrawerOutcome::Request(_))),
            "the queue head must be promoted after expiry"
        );
    }

    #[test]
    fn no_candidates_fails_closed_immediately() {
        let mut coord = DrawerSourceCoordinator::new();
        let outcomes = coord.begin(vec![DrawerRef::new("x", DrawerKind::Gif, vec![])]);
        assert_eq!(
            outcomes.into_iter().next(),
            Some(DrawerOutcome::Unavailable {
                key: "x".to_string(),
                reason: UnavailableReason::NoCandidates,
            })
        );
        assert!(!coord.is_busy());
    }

    #[test]
    fn invalid_candidate_is_filtered_at_start() {
        let mut coord = DrawerSourceCoordinator::new();
        // A zero-chat candidate is invalid and should not be probed.
        let zero = TelegramMessageSource {
            chat_id: 0,
            message_id: 9,
        };
        let outcomes = coord.begin(vec![DrawerRef::new(
            "x",
            DrawerKind::Gif,
            vec![zero, tg(5, 1)],
        )]);
        let _ = outcomes;
        // begin filters unusable candidates; the remaining one starts.
        assert!(coord.is_busy());
        assert_eq!(coord.current_source(), Some(tg(5, 1)));
    }

    #[test]
    fn reset_clears_everything() {
        let mut coord = DrawerSourceCoordinator::new();
        coord.begin(vec![ref_gif(vec![tg(5, 100)]), ref_gif(vec![tg(6, 200)])]);
        assert!(coord.is_busy());
        coord.reset();
        assert!(!coord.is_busy());
        assert_eq!(coord.pending_refs(), 0);
    }

    #[test]
    fn catalog_candidates_reads_provenance_without_schema_change() {
        use fuzzygram::{AnimationRef, Catalog};
        let catalog = Catalog::open_in_memory().unwrap();
        let anim = AnimationRef::new("uid-from-cat").unwrap();
        let source = tg(7, 42);
        catalog.save_telegram_gif(None, &anim, source).unwrap();
        let candidates = catalog_candidates(&catalog, anim.as_str(), DrawerKind::Gif).unwrap();
        assert_eq!(candidates, vec![source]);
    }
}
