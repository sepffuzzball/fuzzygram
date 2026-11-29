//! Bounded, typed **write** coordinator for the account favorites lists
//! (favorite stickers + saved animations).
//!
//! This is the writable complement to [`super::favorites`]: it never renders and
//! never holds the authoritative lists. It only *requests* TDLib mutations and
//! tracks the one in-flight mutation per item. The authoritative state always comes
//! from the read-only [`super::favorites`] coordinator, which is refreshed by the
//! `updateFavoriteStickers` / `updateSavedAnimations` server push after a successful
//! mutation — so there is **no optimistic mutation** here. The UI reflects a change
//! only after TDLib returns `Ok` *and* the read-only list is re-fetched.
//!
//! # Lifecycle for one mutation
//!   1. [`FavoritesWriteCoordinator::add_favorite_sticker`] /
//!      [`remove_favorite_sticker`](FavoritesWriteCoordinator::remove_favorite_sticker)
//!      / [`add_saved_animation`](FavoritesWriteCoordinator::add_saved_animation) /
//!      [`remove_saved_animation`](FavoritesWriteCoordinator::remove_saved_animation)
//!      emit a correlated `addFavoriteSticker` / `removeFavoriteSticker` /
//!      `addSavedAnimation` / `removeSavedAnimation` JSON (using `inputFileId` with
//!      the TDLib file id) and arm an in-flight slot keyed by the item's durable
//!      `unique_id`. If that item already has a mutation in flight, no request is
//!      stacked (`None` is returned).
//!   2. The correlated `ok` / `error` reply is fed to
//!      [`FavoritesWriteCoordinator::handle_reply`]. `ok` clears the slot
//!      (`Fulfilled`); an `error` or deadline pass clears it too (`Denied`) with a
//!      generic note that never leaks the raw TDLib message.
//!   3. Nothing here mutates the cached list. The host waits for the server update,
//!      which the read-only [`super::favorites`] coordinator turns into a refresh, so
//!      the drawn state is always authoritative.
//!
//! # Fail-closed / bounded
//! * One in-flight mutation per item (`(kind, unique_id)`), each with a bounded TTL.
//! * A deadline pass is a terminal `Denied` (never silently stuck); the item's slot
//!   is freed and a generic note is surfaced.
//! * Requests are correlated by a globally unique monotonic `fzw:` `@extra` token, so
//!   a stale/foreign reply is `Ignored`. Tokens never collide with any other lane.
//! * Errors are generic: the host shows a fixed label, never a raw RPC string.
//!
//! # Integration contract
//! * **Request emission.** The host sends any returned JSON and routes the correlated
//!   reply back through [`FavoritesWriteCoordinator::handle_reply`] (raw JSON), as
//!   `TgEvent::FavoritesWrite`. Only exact `@extra` is accepted.
//! * **Busy gating.** Read [`is_busy`](FavoritesWriteCoordinator::is_busy) /
//!   [`is_any_busy`](FavoritesWriteCoordinator::is_any_busy) to disable the relevant
//!   menu item so a mutation cannot be double-submitted while in flight.
//! * **Auth reset.** Call [`FavoritesWriteCoordinator::reset`] on account/auth change so
//!   a new account never awaits another account's replies.
//! * **Expiry.** Schedule a repaint using [`next_deadline`](FavoritesWriteCoordinator::next_deadline)
//!   and call [`expire`](FavoritesWriteCoordinator::expire) so a hung mutation cannot
//!   keep an item busy forever.
//!
//! Pinned schema (see `td_api.tl`):
//!   * `addFavoriteSticker sticker:InputFile = Ok;`
//!   * `removeFavoriteSticker sticker:InputFile = Ok;`
//!   * `addSavedAnimation animation:InputFile = Ok;`
//!   * `removeSavedAnimation animation:InputFile = Ok;`
//!   * `inputFileId id:int32 = InputFile;`

// Standalone deliverable: most host-facing mutators are not consumed until the session
// lane is fully wired. Keep the build warning-free in the meantime.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::favorites::{FavoritesEntry, FavoritesKind};

/// Monotonic `@extra` prefix dedicated to this write coordinator. Kept distinct from
/// every existing lane prefix (`fzg`, `fzr`, `fzq`, `fza`, `fzf`, `fzdt`, `fzpin`,
/// `fzdp`, `fzds`, `fzip`, `fzfw`, `fzcd`, `fzcl`, `fzcf`, `fzci`, `fzib`, `fzli`,
/// `fzsp`, `fzcm`, `fzsq`, `fzgp`, `fzft`, `fzme`, `fzma`, `fzkb`, `fzfa`, `fzra`)
/// and never a prefix of, nor prefixed by, any of them.
const EXTRA_PREFIX: &str = "fzw";

/// Default time-to-live for one mutation before it is treated as denied/expired.
const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// Process-global counter shared by every instance, so a new account never reuses a
/// token from an older one. Exhaustion fails closed: a request simply is not issued.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn alloc_token() -> Option<u64> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Whether an `@extra` was allocated by this favorites-write coordinator.
#[must_use]
pub fn is_favorites_write_extra(extra: &str) -> bool {
    extra.strip_prefix(EXTRA_PREFIX).is_some_and(|suffix| {
        let suffix = suffix.strip_prefix(':').unwrap_or(suffix);
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && suffix.parse::<u64>().is_ok()
    })
}

/// One in-flight mutation, correlated by its exact `@extra`.
#[derive(Debug, Clone)]
struct Pending {
    extra: String,
    deadline: Instant,
    kind: FavoritesKind,
    unique_id: String,
}

/// The outcome of feeding one raw reply to [`FavoritesWriteCoordinator::handle_reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FavoritesWriteReply {
    /// The `ok` reply matched a pending mutation; the slot was freed. The host should
    /// wait for the authoritative update/refresh (no optimistic mutation).
    Fulfilled {
        kind: FavoritesKind,
        unique_id: String,
    },
    /// The mutation failed (an `error` reply, an unexpected reply, or a deadline pass).
    /// The slot was freed. `note` is a generic, human-readable reason (never raw RPC).
    Denied {
        kind: FavoritesKind,
        unique_id: String,
        note: String,
    },
    /// The reply did not match any pending mutation (stale/foreign/duplicate).
    Ignored,
}

/// A pure, typed write coordinator for the account favorites lists.
pub struct FavoritesWriteCoordinator {
    pending: HashMap<String, Pending>,
    ttl: Duration,
}

impl FavoritesWriteCoordinator {
    /// Builds a coordinator with the default time-to-live.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            ttl: DEFAULT_TTL,
        }
    }

    /// Clears every in-flight slot for a fresh account (auth reset).
    pub fn reset(&mut self) {
        self.pending.clear();
    }

    /// Adds a sticker to the account favorites. Returns the correlated JSON to send, or
    /// `None` when that sticker already has a mutation in flight (or token allocation is
    /// exhausted).
    pub fn add_favorite_sticker(&mut self, entry: &FavoritesEntry, now: Instant) -> Option<String> {
        self.start(FavoritesKind::Stickers, entry, "addFavoriteSticker", now)
    }

    /// Removes a sticker from the account favorites. Returns the correlated JSON to send,
    /// or `None` when that sticker already has a mutation in flight.
    pub fn remove_favorite_sticker(
        &mut self,
        entry: &FavoritesEntry,
        now: Instant,
    ) -> Option<String> {
        self.start(FavoritesKind::Stickers, entry, "removeFavoriteSticker", now)
    }

    /// Adds an animation to the account's saved GIFs. Returns the correlated JSON to send,
    /// or `None` when that animation already has a mutation in flight.
    pub fn add_saved_animation(&mut self, entry: &FavoritesEntry, now: Instant) -> Option<String> {
        self.start(FavoritesKind::Animations, entry, "addSavedAnimation", now)
    }

    /// Removes an animation from the account's saved GIFs. Returns the correlated JSON to
    /// send, or `None` when that animation already has a mutation in flight.
    pub fn remove_saved_animation(
        &mut self,
        entry: &FavoritesEntry,
        now: Instant,
    ) -> Option<String> {
        self.start(
            FavoritesKind::Animations,
            entry,
            "removeSavedAnimation",
            now,
        )
    }

    /// Whether a mutation is currently in flight for a specific item.
    #[must_use]
    pub fn is_busy(&self, kind: FavoritesKind, unique_id: &str) -> bool {
        self.pending
            .values()
            .any(|p| p.kind == kind && p.unique_id == unique_id)
    }

    /// Whether any favorites mutation is in flight (disables an affected menu group).
    #[must_use]
    pub fn is_any_busy(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The number of in-flight mutations.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.pending.len()
    }

    /// Feeds one raw reply. Only an exact pending `@extra` is accepted; a stale/foreign
    /// reply is `Ignored`. An `ok` frees the slot (`Fulfilled`); an `error`, a deadline
    /// pass, or an unexpected reply frees it too (`Denied`) with a generic note.
    pub fn handle_reply(&mut self, value: &Value, now: Instant) -> FavoritesWriteReply {
        let Some(extra) = value.get("@extra").and_then(Value::as_str) else {
            return FavoritesWriteReply::Ignored;
        };
        let Some(pending) = self.pending.remove(extra) else {
            return FavoritesWriteReply::Ignored;
        };
        let (kind, unique_id) = (pending.kind, pending.unique_id);
        if pending.deadline <= now {
            return FavoritesWriteReply::Denied {
                kind,
                unique_id,
                note: "Favorites update timed out.".into(),
            };
        }
        match value.get("@type").and_then(Value::as_str) {
            Some("ok") => FavoritesWriteReply::Fulfilled { kind, unique_id },
            Some("error") => FavoritesWriteReply::Denied {
                kind,
                unique_id,
                note: generic_error(value, "Couldn’t update favorites."),
            },
            _ => FavoritesWriteReply::Denied {
                kind,
                unique_id,
                note: "Favorites update was not understood.".into(),
            },
        }
    }

    /// Drops any in-flight mutation whose deadline passed, marking it `Denied` (the slot
    /// is freed). Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let before = self.pending.len();
        self.pending.retain(|_, p| p.deadline > now);
        self.pending.len() != before
    }

    /// The earliest pending mutation deadline, if any, for scheduling a repaint/expire.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|p| p.deadline).min()
    }

    fn start(
        &mut self,
        kind: FavoritesKind,
        entry: &FavoritesEntry,
        method: &'static str,
        now: Instant,
    ) -> Option<String> {
        let uid = entry.unique_id.clone();
        if self
            .pending
            .values()
            .any(|p| p.kind == kind && p.unique_id == uid)
        {
            return None;
        }
        let token = alloc_token()?;
        let extra = format!("{EXTRA_PREFIX}{token}");
        let deadline = now + self.ttl;
        self.pending.insert(
            extra.clone(),
            Pending {
                extra: extra.clone(),
                deadline,
                kind,
                unique_id: uid,
            },
        );
        Some(build_mutation_json(method, &extra, entry.file_id))
    }
}

impl Default for FavoritesWriteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds the correlated mutation JSON. The `InputFile` is always `inputFileId` with the
/// TDLib numeric file id, so an already-known (possibly remote, not-yet-downloaded) file
/// is referenced without a path or bytes.
fn build_mutation_json(method: &str, extra: &str, file_id: i64) -> String {
    let field = match method {
        "addSavedAnimation" | "removeSavedAnimation" => "animation",
        _ => "sticker",
    };
    json!({
        "@type": method,
        "@extra": extra,
        field: { "@type": "inputFileId", "id": as_int32(file_id) },
    })
    .to_string()
}

/// Converts a TDLib file id (stored as `i64` for safety) into the `int32` the schema
/// demands, saturating rather than wrapping.
fn as_int32(file_id: i64) -> i32 {
    file_id.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// A generic, human-readable note for a TDLib `error` reply. Never leaks the raw RPC
/// message (which can carry account/channel identifiers); only a stable user-facing
/// fallback is returned.
fn generic_error(value: &Value, fallback: &str) -> String {
    match value.get("code").and_then(Value::as_i64) {
        Some(400 | 429) => "Favorites update failed — retry.".to_string(),
        Some(500) => "Telegram is temporarily unavailable.".to_string(),
        _ => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(uid: &str, file_id: i64) -> FavoritesEntry {
        FavoritesEntry {
            unique_id: uid.to_string(),
            file_id,
            width: 100,
            height: 100,
            duration: 0,
            format: None,
            emoji: None,
            name: None,
            display_file_id: Some(file_id),
        }
    }

    fn extra_of(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v.get("@extra").unwrap().as_str().unwrap().to_string()
    }

    #[test]
    fn prefix_is_exact_and_numeric() {
        assert!(is_favorites_write_extra("fzw0"));
        assert!(is_favorites_write_extra("fzw:0"));
        assert!(is_favorites_write_extra("fzw:123"));
        assert!(!is_favorites_write_extra("fzw:"));
        assert!(!is_favorites_write_extra("fzw:a"));
        assert!(!is_favorites_write_extra("fzw"));
        // A neighboring favorites prefix never matches the write lane.
        assert!(!is_favorites_write_extra("fzf0"));
        // `fzfw` (forward) does not start with `fzw`, so it is never claimed here.
        assert!(!is_favorites_write_extra("fzfw0"));
    }

    #[test]
    fn sticker_request_uses_input_file_id_int32() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let json = c
            .add_favorite_sticker(&entry("a", 42), now)
            .expect("request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "addFavoriteSticker");
        assert_eq!(v["sticker"]["@type"], "inputFileId");
        assert_eq!(v["sticker"]["id"], 42);
        // The id is an int32 JSON number, not a string.
        assert!(v["sticker"]["id"].is_number());
    }

    #[test]
    fn animation_request_uses_animation_field() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let json = c.add_saved_animation(&entry("g", 7), now).expect("request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "addSavedAnimation");
        assert_eq!(v["animation"]["@type"], "inputFileId");
        assert_eq!(v["animation"]["id"], 7);
    }

    #[test]
    fn file_id_is_saturating_clamped_to_int32() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let big = entry("big", (i64::from(i32::MAX)) + 10);
        let json = c.remove_favorite_sticker(&big, now).expect("request");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["sticker"]["id"], i32::MAX);
    }

    #[test]
    fn one_in_flight_per_item() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        assert!(c.add_favorite_sticker(&entry("a", 1), now).is_some());
        // Same item: no duplicate request.
        assert!(c.add_favorite_sticker(&entry("a", 1), now).is_none());
        // A different item is allowed.
        assert!(c.add_favorite_sticker(&entry("b", 2), now).is_some());
        assert!(c.is_busy(FavoritesKind::Stickers, "a"));
        assert!(c.is_busy(FavoritesKind::Stickers, "b"));
        assert!(!c.is_busy(FavoritesKind::Animations, "a"));
    }

    #[test]
    fn exact_extra_correlation_ignores_foreign() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let json = c.add_favorite_sticker(&entry("a", 1), now).unwrap();
        let extra = extra_of(&json);
        // A foreign extra is ignored and the slot stays busy.
        assert_eq!(
            c.handle_reply(&json!({"@type":"ok","@extra":"fzw999"}), now),
            FavoritesWriteReply::Ignored
        );
        assert!(c.is_busy(FavoritesKind::Stickers, "a"));
        // The exact extra, with `ok`, fulfills and frees the slot.
        assert_eq!(
            c.handle_reply(&json!({"@type":"ok","@extra":extra}), now),
            FavoritesWriteReply::Fulfilled {
                kind: FavoritesKind::Stickers,
                unique_id: "a".into(),
            }
        );
        assert!(!c.is_busy(FavoritesKind::Stickers, "a"));
        assert!(!c.is_any_busy());
    }

    #[test]
    fn denied_error_frees_slot_and_stays_generic() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let json = c.add_saved_animation(&entry("g", 1), now).unwrap();
        let extra = extra_of(&json);
        let reply = c.handle_reply(
            &json!({"@type":"error","@extra":extra,"code":500,"message":"secret: xyz"}),
            now,
        );
        let FavoritesWriteReply::Denied {
            unique_id, note, ..
        } = reply
        else {
            panic!("expected Denied");
        };
        assert_eq!(unique_id, "g");
        assert!(
            !note.contains("secret"),
            "note must never leak the raw message"
        );
        assert!(!c.is_busy(FavoritesKind::Animations, "g"));
    }

    #[test]
    fn expire_frees_slot_and_marks_denied() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let json = c.add_favorite_sticker(&entry("a", 1), now).unwrap();
        let extra = extra_of(&json);
        // Reply after the deadline is a denied + slot freed.
        let after = now + Duration::from_secs(60);
        let reply = c.handle_reply(&json!({"@type":"ok","@extra":extra}), after);
        assert!(matches!(reply, FavoritesWriteReply::Denied { .. }));
        assert!(!c.is_busy(FavoritesKind::Stickers, "a"));
    }

    #[test]
    fn expire_reaps_hung_mutations() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let _ = c.add_favorite_sticker(&entry("a", 1), now);
        let _ = c.add_saved_animation(&entry("g", 2), now);
        assert_eq!(c.in_flight(), 2);
        let after = now + Duration::from_secs(60);
        assert!(c.expire(after));
        assert_eq!(c.in_flight(), 0);
        assert_eq!(c.next_deadline(), None);
    }

    #[test]
    fn reset_clears_in_flight() {
        let mut c = FavoritesWriteCoordinator::new();
        let now = Instant::now();
        let _ = c.add_favorite_sticker(&entry("a", 1), now);
        c.reset();
        assert_eq!(c.in_flight(), 0);
        assert!(!c.is_any_busy());
    }
}
