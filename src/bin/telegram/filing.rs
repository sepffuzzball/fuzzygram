//! Reusable coordinator for "capture this Telegram media into the catalog".
//!
//! This ties the sibling [`media`] parsing boundary to the public
//! [`fuzzygram::Catalog`] API. It owns no TDLib connection, no renderer, and does
//! not create a catalog: the caller supplies a [`fuzzygram::Catalog`], sends the
//! JSON this coordinator returns, and feeds parsed replies back to
//! [`FilingCoordinator::handle`]. It is free of any egui/eframe type so the same
//! path works from a context-menu "root" action or a drag-and-drop.
//!
//! Lifecycle for one capture:
//!   1. [`FilingCoordinator::request`] emits a `getMessage` JSON with a globally
//!      unique, monotonic `@extra` and registers a bounded in-flight capture.
//!   2. A matching `message` reply is validated (source, kind, durable id,
//!      message-level eligibility, not secret) and promotes the capture to a
//!      `getMessageProperties` JSON with a *distinct* `@extra`.
//!   3. Only an exact, permissive `messageProperties` reply commits
//!      `save_telegram_gif` / `save_telegram_sticker` atomically.
//!
//! Outcomes are generic and never leak raw RPC text. Expiry is explicit: a reply
//! that matches an already-expired capture returns [`FilingResult::Expired`], and
//! unrelated captures are reaped only by the caller's scheduled
//! [`FilingCoordinator::expire`] (scheduled using
//! [`FilingCoordinator::next_deadline`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fuzzygram::{AnimationRef, Catalog, FolderId, StickerRef, TelegramMessageSource};
use serde_json::Value;

use super::media::{self, FreshProperties, MediaKind, MediaParse, MediaSource, ReusableRef};

/// Default bound on captures kept in flight at once.
const IN_FLIGHT_LIMIT: usize = 32;

/// Default time-to-live for a pending capture before it is expired.
const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// Monotonic `@extra` prefix dedicated to this coordinator, so its token never
/// collides with any other request the session might be tracking.
const EXTRA_PREFIX: &str = "fzg";

/// Whether a reply `@extra` belongs to this coordinator (so the parser can route raw
/// `message` / `messageProperties` / `error` replies here without touching any other
/// request the session tracks).
#[must_use]
pub fn is_filing_extra(extra: &str) -> bool {
    // Tokens are `fzg` + decimal; a digits-only tail keeps `fzgp:` (membership) unclaimed.
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// Process-global counter shared by every `FilingCoordinator` instance, so a new
/// account instance never reuses an `@extra` token from an older instance.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Allocates the next globally unique monotonic token, or `None` on exhaustion.
fn alloc_token(counter: &AtomicU64) -> Option<u64> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Outcome of a capture step. This is the single action/result enum for wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilingResult {
    /// A JSON RPC request the caller must send now (`getMessage` or
    /// `getMessageProperties`).
    Request(String),
    /// The item was committed to the catalog.
    Filed,
    /// The capture could not complete: wrong kind/id, malformed or unauthorized
    /// response, protected content, source mismatch, invalid input, an
    /// unexpected correlated reply, or the in-flight window was full.
    Denied,
    /// The matching capture's deadline had passed when its reply arrived.
    Expired,
    /// A database write to the catalog failed (e.g. wrong folder kind or a
    /// transient storage error), distinct from an eligibility `Denied`.
    CatalogError,
    /// The reply did not belong to a live pending capture (stale, replayed,
    /// duplicate) or carried no relevant `@extra`.
    Ignored,
}

/// A registered capture, tracked by whichever `@extra` is currently outstanding.
#[derive(Debug)]
struct PendingCapture {
    source: TelegramMessageSource,
    kind: MediaKind,
    unique_id: String,
    destination: Option<FolderId>,
    /// The `@extra` used for the `getMessageProperties` request, once promoted.
    props_extra: Option<String>,
    /// Parsed media retained from the validated `message` reply.
    media: Option<media::Media>,
    /// Message-level save signals retained from the `message` reply.
    signals: Option<media::SaveSignals>,
    deadline: Instant,
}

/// A pure state machine driving the two-step capture flow.
pub struct FilingCoordinator {
    catalog: Catalog,
    pending: HashMap<String, PendingCapture>,
    ttl: Duration,
    in_flight_limit: usize,
}

impl FilingCoordinator {
    /// Builds a coordinator backed by a catalog. Requests are never queued
    /// without a catalog, because the catalog is required here.
    pub fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            pending: HashMap::new(),
            ttl: DEFAULT_TTL,
            in_flight_limit: IN_FLIGHT_LIMIT,
        }
    }

    /// A shared view of the catalog this coordinator writes to.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Starts a capture. Emits a `getMessage` JSON with a globally unique
    /// `@extra`, or a terminal [`FilingResult::Denied`] when the source/unique id
    /// is invalid, token allocation is exhausted, or the in-flight window is full.
    ///
    /// `destination` is `Some(folder)` to file into a named folder, or `None` to
    /// file into the library root. The same caller path is used for a root-menu
    /// action and a drag-and-drop.
    pub fn request(
        &mut self,
        source: TelegramMessageSource,
        kind: MediaKind,
        unique_id: &str,
        destination: Option<FolderId>,
        now: Instant,
    ) -> FilingResult {
        if source.validate().is_err() || unique_id.is_empty() {
            return FilingResult::Denied;
        }
        if self.pending.len() >= self.in_flight_limit {
            return FilingResult::Denied;
        }
        let Some(token) = alloc_token(&NEXT_TOKEN) else {
            return FilingResult::Denied;
        };
        let message_extra = format!("{EXTRA_PREFIX}{token}");
        self.pending.insert(
            message_extra.clone(),
            PendingCapture {
                source,
                kind,
                unique_id: unique_id.to_string(),
                destination,
                props_extra: None,
                media: None,
                signals: None,
                deadline: now + self.ttl,
            },
        );
        FilingResult::Request(
            serde_json::json!({
                "@type": "getMessage",
                "chat_id": source.chat_id,
                "message_id": source.message_id,
                "@extra": message_extra,
            })
            .to_string(),
        )
    }

    /// Processes one already-parsed TDLib reply. A reply is accepted only when
    /// its `@extra` matches an exact pending capture; anything else is
    /// `Ignored` (stale, replayed, duplicate, or no relevant `@extra`). A
    /// matching capture whose deadline has passed returns `Expired`. Expired but
    /// unrelated captures are reaped by the caller's scheduled `expire`.
    pub fn handle(&mut self, value: &Value, now: Instant) -> FilingResult {
        let Some(extra) = value
            .get("@extra")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return FilingResult::Ignored;
        };
        if !self.pending.contains_key(&extra) {
            return FilingResult::Ignored;
        }
        if self
            .pending
            .get(&extra)
            .is_some_and(|capture| capture.deadline <= now)
        {
            self.pending.remove(&extra);
            return FilingResult::Expired;
        }
        match type_str(value) {
            Some("error") => {
                self.pending.remove(&extra);
                FilingResult::Denied
            }
            Some("message") => self.handle_message(value, &extra),
            Some("messageProperties") => self.handle_properties(value, &extra),
            // A reply correlated to one of our captures but of an unexpected type
            // is a hard failure: deny it and clear the capture rather than leaving
            // it pending forever.
            _ => {
                self.pending.remove(&extra);
                FilingResult::Denied
            }
        }
    }

    /// Reaps captures whose deadline has passed, returning how many were expired.
    /// The caller should schedule this using [`FilingCoordinator::next_deadline`].
    pub fn expire(&mut self, now: Instant) -> usize {
        let before = self.pending.len();
        self.pending.retain(|_, capture| capture.deadline > now);
        before - self.pending.len()
    }

    /// The earliest pending deadline, if any, so the caller can schedule the next
    /// [`FilingCoordinator::expire`] call.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|capture| capture.deadline).min()
    }

    /// Drops every pending capture whose source matches, e.g. after an
    /// `updateMessageContent` or `updateDeleteMessages`. Returns how many were
    /// removed. No write occurs for a removed capture.
    pub fn invalidate_source(&mut self, source: &TelegramMessageSource) -> usize {
        let before = self.pending.len();
        self.pending.retain(|_, capture| capture.source != *source);
        before - self.pending.len()
    }

    /// Drops every pending capture, e.g. across an account/auth change. The
    /// process-global monotonic `@extra` counter is deliberately preserved, so a
    /// request issued after a reset never reuses a token from before it.
    pub fn reset(&mut self) -> usize {
        let cleared = self.pending.len();
        self.pending.clear();
        cleared
    }

    fn handle_message(&mut self, value: &Value, extra: &str) -> FilingResult {
        let mut capture = match self.pending.remove(extra) {
            Some(c) => c,
            None => return FilingResult::Ignored,
        };
        // A `message` reply is only expected while awaiting `getMessage`.
        if capture.props_extra.is_some() {
            self.pending.insert(extra.to_string(), capture);
            return FilingResult::Ignored;
        }
        let parsed = match media::parse_media(value) {
            MediaParse::Media(m) => m,
            _ => return FilingResult::Denied,
        };
        let signals = media::parse_save_signals(value);
        let expected_source = MediaSource {
            chat_id: capture.source.chat_id,
            message_id: capture.source.message_id,
        };
        if parsed.source() != expected_source
            || signals.source != parsed.source()
            || !signals.message_eligible()
            || parsed.is_secret()
            || parsed.kind() != capture.kind
            || parsed.file_ref().unique_id.as_deref() != Some(capture.unique_id.as_str())
        {
            return FilingResult::Denied;
        }
        let Some(props_token) = alloc_token(&NEXT_TOKEN) else {
            return FilingResult::Denied;
        };
        let chat_id = capture.source.chat_id;
        let message_id = capture.source.message_id;
        let props_extra = format!("{EXTRA_PREFIX}{props_token}");
        capture.props_extra = Some(props_extra.clone());
        capture.media = Some(parsed);
        capture.signals = Some(signals);
        self.pending.insert(props_extra.clone(), capture);
        FilingResult::Request(
            serde_json::json!({
                "@type": "getMessageProperties",
                "chat_id": chat_id,
                "message_id": message_id,
                "@extra": props_extra,
            })
            .to_string(),
        )
    }

    fn handle_properties(&mut self, value: &Value, extra: &str) -> FilingResult {
        let capture = match self.pending.remove(extra) {
            Some(c) => c,
            None => return FilingResult::Ignored,
        };
        // A properties reply is only expected after promotion.
        if capture.props_extra.is_none() {
            self.pending.insert(extra.to_string(), capture);
            return FilingResult::Ignored;
        }
        let Some(ref parsed) = capture.media else {
            return FilingResult::Denied;
        };
        let Some(ref signals) = capture.signals else {
            return FilingResult::Denied;
        };
        let props = media::parse_save_properties(value);
        let fresh = FreshProperties {
            source: MediaSource {
                chat_id: capture.source.chat_id,
                message_id: capture.source.message_id,
            },
            props,
        };
        let reusable = match parsed.reusable_ref(signals, Some(fresh)) {
            Some(reusable) => reusable,
            None => return FilingResult::Denied,
        };
        self.commit(&capture, &reusable)
    }

    fn commit(&self, capture: &PendingCapture, reusable: &ReusableRef) -> FilingResult {
        let source = capture.source;
        let destination = capture.destination;
        let result = match reusable.kind {
            MediaKind::Animation => {
                AnimationRef::new(reusable.unique_id.clone()).map(|animation| {
                    self.catalog
                        .save_telegram_gif(destination, &animation, source)
                })
            }
            MediaKind::Sticker => StickerRef::new(reusable.unique_id.clone()).map(|sticker| {
                self.catalog
                    .save_telegram_sticker(destination, &sticker, source)
            }),
        };
        match result {
            Ok(Ok(())) => FilingResult::Filed,
            Ok(Err(_)) | Err(_) => FilingResult::CatalogError,
        }
    }
}

fn type_str(value: &Value) -> Option<&str> {
    value.get("@type")?.as_str()
}

#[cfg(test)]
impl FilingCoordinator {
    /// Test-only: sets the capture time-to-live.
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Test-only: sets the maximum number of captures kept in flight.
    fn with_in_flight_limit(mut self, limit: usize) -> Self {
        self.in_flight_limit = limit;
        self
    }

    /// Test-only: number of captures currently in flight.
    fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuzzygram::FolderKind;
    use serde_json::Value;
    use std::collections::HashSet;
    use std::time::Duration;

    #[test]
    fn filing_extra_requires_digits_only_suffix() {
        assert!(is_filing_extra("fzg0"));
        assert!(is_filing_extra("fzg42"));
        assert!(!is_filing_extra("fzg"));
        assert!(!is_filing_extra("fzgp:1"));
        assert!(!is_filing_extra("fzg1a"));
    }

    fn tg(chat_id: i64, message_id: i64) -> TelegramMessageSource {
        TelegramMessageSource::new(chat_id, message_id).unwrap()
    }

    fn take_request(result: &FilingResult) -> String {
        match result {
            FilingResult::Request(json) => json.clone(),
            other => panic!("expected Request, got {other:?}"),
        }
    }

    fn extra_of(json: &str) -> String {
        let value: Value = serde_json::from_str(json).unwrap();
        value.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    fn anim_reply(
        chat_id: i64,
        message_id: i64,
        uid: &str,
        extra: &str,
        can_be_saved: bool,
        is_secret: bool,
        expiring: bool,
    ) -> Value {
        serde_json::json!({
            "@type": "message",
            "id": message_id,
            "chat_id": chat_id,
            "date": 1,
            "is_outgoing": false,
            "can_be_saved": can_be_saved,
            "self_destruct_in": if expiring { 10.0 } else { 0.0 },
            "auto_delete_in": 0.0,
            "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageAnimation",
                "animation": {
                    "@type": "animation",
                    "duration": 1,
                    "width": 10,
                    "height": 10,
                    "file_name": "a.gif",
                    "mime_type": "image/gif",
                    "has_stickers": false,
                    "animation": {
                        "@type": "file",
                        "id": 42,
                        "size": 1,
                        "local": {"@type": "localFile", "path": "/tmp/a"},
                        "remote": {"@type": "remoteFile", "id": "r", "unique_id": uid}
                    }
                },
                "is_secret": is_secret
            }
        })
    }

    fn sticker_reply(chat_id: i64, message_id: i64, uid: &str, extra: &str) -> Value {
        serde_json::json!({
            "@type": "message",
            "id": message_id,
            "chat_id": chat_id,
            "date": 1,
            "is_outgoing": false,
            "can_be_saved": true,
            "self_destruct_in": 0.0,
            "auto_delete_in": 0.0,
            "ephemeral_message_id": 0,
            "@extra": extra,
            "content": {
                "@type": "messageSticker",
                "sticker": {
                    "@type": "sticker",
                    "id": "1",
                    "set_id": "1",
                    "width": 10,
                    "height": 10,
                    "emoji": "",
                    "format": {"@type": "stickerFormatWebp"},
                    "sticker": {
                        "@type": "file",
                        "id": 7,
                        "size": 1,
                        "local": {"@type": "localFile", "path": "/tmp/s"},
                        "remote": {"@type": "remoteFile", "id": "r7", "unique_id": uid}
                    }
                },
                "is_premium": false
            }
        })
    }

    fn props_reply(extra: &str, can_be_saved: bool, cur: bool, other: bool) -> Value {
        serde_json::json!({
            "@type": "messageProperties",
            "@extra": extra,
            "can_be_saved": can_be_saved,
            "has_protected_content_by_current_user": cur,
            "has_protected_content_by_other_user": other,
        })
    }

    /// Runs the full happy path for a GIF destined for the library root and
    /// returns the final outcome, so callers decide what to assert.
    fn complete_root_gif(coordinator: &mut FilingCoordinator) -> FilingResult {
        let t = Instant::now();
        let req = coordinator.request(tg(5, 100), media::MediaKind::Animation, "uid-1", None, t);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);
        let reply = anim_reply(5, 100, "uid-1", &extra, true, false, false);
        let outcome = coordinator.handle(&reply, t);
        let props_json = take_request(&outcome);
        let props_extra = extra_of(&props_json);
        let props = props_reply(&props_extra, true, false, false);
        coordinator.handle(&props, t)
    }

    #[test]
    fn captures_gif_to_root_and_files() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        assert_eq!(complete_root_gif(&mut coord), FilingResult::Filed);
        assert!(
            coord
                .catalog()
                .gifs_in_root()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "uid-1")
        );
    }

    #[test]
    fn captures_sticker_to_root_and_files() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Sticker, "uid-9", None, t);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);
        let reply = sticker_reply(5, 100, "uid-9", &extra);
        let props_json = take_request(&coord.handle(&reply, t));
        let props_extra = extra_of(&props_json);
        let props = props_reply(&props_extra, true, false, false);
        assert_eq!(coord.handle(&props, t), FilingResult::Filed);
        assert!(
            coord
                .catalog()
                .stickers_in_root()
                .unwrap()
                .iter()
                .any(|s| s.as_str() == "uid-9")
        );
    }

    #[test]
    fn captures_gif_to_named_folder() {
        let cat = Catalog::open_in_memory().unwrap();
        let folder = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(
            tg(5, 100),
            media::MediaKind::Animation,
            "uid-2",
            Some(folder),
            t,
        );
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);
        let reply = anim_reply(5, 100, "uid-2", &extra, true, false, false);
        let props_json = take_request(&coord.handle(&reply, t));
        let props_extra = extra_of(&props_json);
        let props = props_reply(&props_extra, true, false, false);
        assert_eq!(coord.handle(&props, t), FilingResult::Filed);
        assert_eq!(
            coord.catalog().gifs_in_folder(folder).unwrap(),
            vec![AnimationRef::new("uid-2").unwrap()]
        );
        assert!(coord.catalog().gifs_in_root().unwrap().is_empty());
    }

    #[test]
    fn rejects_mismatched_kind_and_unique_id() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-3", None, t);
        let extra = extra_of(&take_request(&req));
        let sticker = sticker_reply(5, 100, "uid-3", &extra);
        assert_eq!(coord.handle(&sticker, t), FilingResult::Denied);

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-A", None, t);
        let extra = extra_of(&take_request(&req));
        let mismatch = anim_reply(5, 100, "uid-B", &extra, true, false, false);
        assert_eq!(coord.handle(&mismatch, t), FilingResult::Denied);

        assert!(coord.catalog().gifs_in_root().unwrap().is_empty());
    }

    #[test]
    fn rejects_mismatched_source() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-4", None, t);
        let extra = extra_of(&take_request(&req));
        let reply = anim_reply(6, 100, "uid-4", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, t), FilingResult::Denied);
    }

    #[test]
    fn denies_secret_unlistable_and_protected() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-5", None, t);
        let extra = extra_of(&take_request(&req));
        let secret = anim_reply(5, 100, "uid-5", &extra, true, true, false);
        assert_eq!(coord.handle(&secret, t), FilingResult::Denied);

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-5", None, t);
        let extra = extra_of(&take_request(&req));
        let unsaved = anim_reply(5, 100, "uid-5", &extra, false, false, false);
        assert_eq!(coord.handle(&unsaved, t), FilingResult::Denied);

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-5", None, t);
        let extra = extra_of(&take_request(&req));
        let expiring = anim_reply(5, 100, "uid-5", &extra, true, false, true);
        assert_eq!(coord.handle(&expiring, t), FilingResult::Denied);

        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-5", None, t);
        let extra = extra_of(&take_request(&req));
        let reply = anim_reply(5, 100, "uid-5", &extra, true, false, false);
        let props_json = take_request(&coord.handle(&reply, t));
        let props_extra = extra_of(&props_json);
        let protected_props = props_reply(&props_extra, true, true, false);
        assert_eq!(coord.handle(&protected_props, t), FilingResult::Denied);

        assert!(coord.catalog().gifs_in_root().unwrap().is_empty());
    }

    #[test]
    fn replay_and_duplicate_replies_are_ignored() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-6", None, t);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);
        let reply = anim_reply(5, 100, "uid-6", &extra, true, false, false);
        let props_json = take_request(&coord.handle(&reply, t));
        assert_eq!(coord.handle(&reply, t), FilingResult::Ignored);

        let props_extra = extra_of(&props_json);
        let props = props_reply(&props_extra, true, false, false);
        assert_eq!(coord.handle(&props, t), FilingResult::Filed);
        assert_eq!(coord.handle(&props, t), FilingResult::Ignored);
    }

    #[test]
    fn invalidate_source_removes_pending_so_reply_is_ignored() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-7", None, t);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);

        assert_eq!(coord.invalidate_source(&tg(5, 100)), 1);
        let reply = anim_reply(5, 100, "uid-7", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, t), FilingResult::Ignored);
        assert!(coord.catalog().gifs_in_root().unwrap().is_empty());
    }

    #[test]
    fn timeout_expires_matching_reply_and_late_reply_is_ignored() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t0 = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-8", None, t0);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);

        // Explicit scheduled expiry reaps the capture and returns a count.
        let late = t0 + Duration::from_secs(31);
        assert_eq!(coord.expire(late), 1);
        assert_eq!(coord.pending_len(), 0);

        // A reply arriving after expiry no longer matches -> Ignored.
        let reply = anim_reply(5, 100, "uid-8", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, late), FilingResult::Ignored);
    }

    #[test]
    fn matching_reply_after_deadline_returns_expired() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t0 = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-x", None, t0);
        let msg_json = take_request(&req);
        let extra = extra_of(&msg_json);

        // The matching reply arrives after the capture's deadline: Expired, and
        // the capture is cleared.
        let late = t0 + Duration::from_secs(31);
        let reply = anim_reply(5, 100, "uid-x", &extra, true, false, false);
        assert_eq!(coord.handle(&reply, late), FilingResult::Expired);
        assert_eq!(coord.pending_len(), 0);
    }

    #[test]
    fn next_deadline_and_expire_count() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        coord.request(tg(1, 1), media::MediaKind::Animation, "u", None, t);
        coord.request(tg(1, 2), media::MediaKind::Animation, "u", None, t);
        let deadline = coord.next_deadline().unwrap();
        assert_eq!(deadline, t + DEFAULT_TTL);
        assert_eq!(coord.expire(deadline + Duration::from_millis(1)), 2);
        assert_eq!(coord.pending_len(), 0);
    }

    #[test]
    fn catalog_write_error_is_surfaced() {
        let cat = Catalog::open_in_memory().unwrap();
        let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(
            tg(5, 100),
            media::MediaKind::Animation,
            "uid-err",
            Some(sfw),
            t,
        );
        let extra = extra_of(&take_request(&req));
        let reply = anim_reply(5, 100, "uid-err", &extra, true, false, false);
        let props_json = take_request(&coord.handle(&reply, t));
        let props_extra = extra_of(&props_json);
        let props = props_reply(&props_extra, true, false, false);
        // Saving a GIF into a sticker folder fails at the catalog: generic
        // CatalogError, distinct from a Denied eligibility outcome.
        assert_eq!(coord.handle(&props, t), FilingResult::CatalogError);
        assert_eq!(coord.pending_len(), 0);
    }

    #[test]
    fn unexpected_correlated_reply_denies_and_clears() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let req = coord.request(tg(5, 100), media::MediaKind::Animation, "uid-u", None, t);
        let extra = extra_of(&take_request(&req));
        // A reply that is correlated (same @extra) but of an unexpected type.
        let value = serde_json::json!({"@type": "updateNewMessage", "@extra": extra});
        assert_eq!(coord.handle(&value, t), FilingResult::Denied);
        assert_eq!(coord.pending_len(), 0);
    }

    #[test]
    fn no_catalog_requests_never_queue() {
        // `new` requires a catalog, so a capture can always be committed.
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let req = coord.request(
            tg(1, 2),
            media::MediaKind::Animation,
            "u",
            None,
            Instant::now(),
        );
        assert!(matches!(req, FilingResult::Request(_)));
    }

    #[test]
    fn invalid_input_is_denied() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let invalid = TelegramMessageSource {
            chat_id: 0,
            message_id: 1,
        };
        assert_eq!(
            coord.request(
                invalid,
                media::MediaKind::Animation,
                "u",
                None,
                Instant::now()
            ),
            FilingResult::Denied
        );
        assert_eq!(
            coord.request(
                tg(1, 2),
                media::MediaKind::Animation,
                "",
                None,
                Instant::now()
            ),
            FilingResult::Denied
        );
    }

    #[test]
    fn in_flight_is_bounded_to_32() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let mut accepted = 0;
        for i in 1..=35 {
            let result = coord.request(tg(1, i), media::MediaKind::Animation, "u", None, t);
            match result {
                FilingResult::Request(_) => accepted += 1,
                FilingResult::Denied => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(accepted, 32);
        assert_eq!(coord.pending_len(), 32);
    }

    #[test]
    fn tokens_are_globally_unique_across_instances() {
        let mut a = FilingCoordinator::new(Catalog::open_in_memory().unwrap());
        let mut b = FilingCoordinator::new(Catalog::open_in_memory().unwrap());
        let t = Instant::now();
        let mut seen = HashSet::new();
        for instance in [&mut a, &mut b] {
            for i in 1..=3 {
                let json = take_request(&instance.request(
                    tg(1, i),
                    media::MediaKind::Animation,
                    "u",
                    None,
                    t,
                ));
                let extra = extra_of(&json);
                assert!(seen.insert(extra.clone()), "token reused: {extra}");
                assert!(extra.starts_with("fzg"));
            }
        }
    }

    #[test]
    fn token_exhaustion_fails_closed() {
        let counter = AtomicU64::new(u64::MAX - 2);
        assert_eq!(alloc_token(&counter), Some(u64::MAX - 2));
        assert_eq!(alloc_token(&counter), Some(u64::MAX - 1));
        assert_eq!(alloc_token(&counter), None);
        assert_eq!(alloc_token(&counter), None);
    }

    #[test]
    fn custom_limits_apply() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat)
            .with_ttl(Duration::from_secs(1))
            .with_in_flight_limit(1);
        let t = Instant::now();
        assert!(matches!(
            coord.request(tg(1, 1), media::MediaKind::Animation, "u", None, t),
            FilingResult::Request(_)
        ));
        assert_eq!(
            coord.request(tg(1, 2), media::MediaKind::Animation, "u", None, t),
            FilingResult::Denied
        );
        // A 1s TTL means the capture expires once the deadline passes.
        assert_eq!(coord.expire(t + Duration::from_secs(2)), 1);
        assert_eq!(coord.pending_len(), 0);
    }

    #[test]
    fn reset_clears_pending_without_reusing_tokens() {
        let cat = Catalog::open_in_memory().unwrap();
        let mut coord = FilingCoordinator::new(cat);
        let t = Instant::now();
        let first = extra_of(&take_request(&coord.request(
            tg(1, 1),
            media::MediaKind::Animation,
            "u",
            None,
            t,
        )));
        assert_eq!(coord.pending_len(), 1);
        assert_eq!(coord.reset(), 1);
        assert_eq!(coord.pending_len(), 0);

        let second = extra_of(&take_request(&coord.request(
            tg(1, 2),
            media::MediaKind::Animation,
            "u",
            None,
            t,
        )));
        assert_ne!(first, second);
        let suffix = |extra: &str| -> u64 { extra.strip_prefix("fzg").unwrap().parse().unwrap() };
        assert!(suffix(&second) > suffix(&first));
    }
}
