//! Bounded, credential-free playback driver for Telegram **animated (TGS) stickers**
//! shown as live tiles in the drawer or as timeline sticker messages, and for the
//! TGS variant of inline custom emoji.
//!
//! This is the *decode/delivery* lane that sits on top of [`super::tgs::TgsWorker`] and
//! owns:
//!
//! * the shared [`TgsWorker`](super::tgs::TgsWorker) (off-UI-thread decode, bounded
//!   concurrency and queue),
//! * a bounded set of **slots** keyed by a stable host string (never the transient
//!   TDLib `file.id`), each with its own download + decode state machine,
//! * the `@extra` correlation for the `downloadFile` commands it emits,
//! * cancellation on deactivation / epoch reset.
//!
//! The host (session) drives it one frame at a time and never blocks: it calls
//! [`begin_frame`](Self::begin_frame), marks the slots that are currently **active**
//! (visible + hovered/focused) with [`activate`](Self::activate), then calls
//! [`end_frame`](Self::end_frame) to cancel anything not seen active and to collect
//! any `downloadFile` JSON to send. It must also route correlated `downloadFile`
//! replies / `updateFile` updates / `error` results to [`handle_reply`](Self::handle_reply)
//! / [`handle_update`](Self::handle_update) / [`handle_error`](Self::handle_error), and
//! call [`poll`](Self::poll) each frame to drain decoded animations. Painting + texture
//! upload belong to the host; this lane only ever exposes a decoded
//! [`TgsAnimation`](super::tgs::TgsAnimation) per slot.
//!
//! A slot that is deactivated while **decoding** has its worker request cancelled (the
//! decode stops between frames; no partial result is delivered) and is reset so that
//! re-activating it re-decodes from the retained local path. A slot that **fails** (bad
//! file, over-size, timeout, decode error) is negative-cached as `Failed` for the
//! lifetime of the current epoch — it is never retried in a hot loop. The host paints
//! the static thumbnail / fallback in that case.
//!
//! # Bounds
//!
//! | resource | bound |
//! |---|---|
//! | concurrent decodes | [`TgsWorker`] `max_workers` (default 2) |
//! | queued decodes | [`TgsWorker`] `max_queued` (default 8) |
//! | retained slots | [`DEFAULT_MAX_SLOTS`] (inactive slots evicted past it) |
//! | per-slot download timeout | [`DOWNLOAD_TIMEOUT`] |
//! | compressed bytes read per file | [`tgs::MAX_COMPRESSED_BYTES`] |
//!
//! This lane intentionally does **not** use FFmpeg. It reuses the [`super::tgs`]
//! decoder, which is pure Rust, so a TGS tile still animates on a system without
//! FFmpeg. `downloadFile` is issued for the sticker's own media file (never its static
//! thumbnail).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::preview::TdFile;
use super::tgs::{self, TgsAnimation, TgsWorker};

/// `@extra` prefix for TGS `downloadFile` requests. Deliberately not a prefix of any
/// other `fz*` token, so a reply can never be misrouted to another lane.
const EXTRA_PREFIX: &str = "fztg";

/// Default concurrent decode workers (the host can override via
/// [`with_capacity`](Self::with_capacity)).
const DEFAULT_WORKERS: usize = 2;
/// Default queued-decode bound.
const DEFAULT_QUEUED: usize = 8;
/// Default retained-slot cap. Only inactive slots are evicted past this.
const DEFAULT_MAX_SLOTS: usize = 96;
/// How long a `downloadFile` may stay in flight before the slot is failed.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);

/// Parse an `@extra` value expected to be one of ours (`fztg<u64>`).
fn parse_extra(extra: &str) -> Option<u64> {
    extra.strip_prefix(EXTRA_PREFIX)?.parse::<u64>().ok()
}

/// Strict matcher: whether `extra` is an exact `fztg<u64>` token.
#[must_use]
pub fn is_tgs_extra(extra: &str) -> bool {
    parse_extra(extra).is_some()
}

/// A slot's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    /// Not yet requested this epoch.
    Idle,
    /// A `downloadFile` for the media file is outstanding.
    Downloading,
    /// The file completed and bytes were submitted to the decode worker.
    Decoding,
    /// A decoded animation is available.
    Ready,
    /// Permanent negative cache (bad file / decode error / timeout); never retried.
    Failed,
}

struct Slot {
    file_id: i32,
    max_side: u32,
    /// The completed local file path, retained after a decode so a re-activation can
    /// re-decode from disk without a fresh download.
    path: Option<PathBuf>,
    state: SlotState,
    animation: Option<TgsAnimation>,
    worker_key: Option<u64>,
    download_started: Option<Instant>,
    /// Monotonic LRU tick stamped on every [`TgsStickers::activate`]; used to evict the
    /// least-recently-used slot when the hard slot cap is exceeded even if all are active.
    last_tick: u64,
}

/// A bounded, off-UI-thread TGS decode + delivery controller. See the module docs.
pub struct TgsStickers {
    worker: TgsWorker,
    max_slots: usize,
    epoch: u64,
    now: Instant,
    active_this_frame: HashSet<String>,
    slots: HashMap<String, Slot>,
    extras: HashMap<String, String>,
    /// Maps an active decode worker `key` back to the slot that owns it, so a
    /// `Ready`/`Failed`/`Cancelled` event can be routed to the right slot.
    worker_slots: HashMap<u64, String>,
    commands: Vec<String>,
    next_token: Option<u64>,
    /// Monotonic tick used for LRU ordering of slot activations.
    next_tick: u64,
    /// Host keys of slots evicted (by cap enforcement or explicit `drop_slot`) since the
    /// last [`take_evicted`](Self::take_evicted), so the host can drop their textures/state.
    evicted: Vec<String>,
}

impl Default for TgsStickers {
    fn default() -> Self {
        Self::new()
    }
}

impl TgsStickers {
    /// A controller with the default decode/queue bounds and slot cap.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_WORKERS, DEFAULT_QUEUED, DEFAULT_MAX_SLOTS)
    }

    /// A controller with an explicit decode/queue concurrency and slot cap.
    #[must_use]
    pub fn with_capacity(max_workers: usize, max_queued: usize, max_slots: usize) -> Self {
        TgsStickers {
            worker: TgsWorker::with_capacity(max_workers.max(1), max_queued.max(1)),
            max_slots: max_slots.max(1),
            epoch: 0,
            now: Instant::now(),
            active_this_frame: HashSet::new(),
            slots: HashMap::new(),
            extras: HashMap::new(),
            worker_slots: HashMap::new(),
            commands: Vec::new(),
            next_token: Some(0),
            next_tick: 0,
            evicted: Vec::new(),
        }
    }

    /// Set the auth/account epoch. A changed epoch drops every slot and pending
    /// download/decode; a same-epoch call is a no-op.
    pub fn set_epoch(&mut self, epoch: u64) {
        if epoch == self.epoch {
            return;
        }
        self.epoch = epoch;
        self.clear();
    }

    /// Drop every slot, pending download and in-flight decode (auth/account change).
    pub fn clear(&mut self) {
        for (wk, _) in std::mem::take(&mut self.worker_slots) {
            self.worker.cancel_key(wk);
        }
        self.slots.clear();
        self.extras.clear();
        self.commands.clear();
        self.active_this_frame.clear();
    }

    /// Begin one UI frame: reset the per-frame active set.
    pub fn begin_frame(&mut self, now: Instant) {
        self.now = now;
        self.active_this_frame.clear();
    }

    /// Mark a slot active for this frame (visible + hovered/focused).
    ///
    /// If the slot is new, or its media file changed, the previous state is discarded.
    /// Issues a `downloadFile` (if the file is not yet on disk) or submits bytes to the
    /// decode worker (if the file is already complete). Returns whether the slot still
    /// has outstanding work (downloading / decoding).
    ///
    /// `key` is a stable host string (e.g. a drawer tile's remote `unique_id` + file
    /// id, or `ce:{id}:{file_id}` for an inline glyph); `file_id` is the sticker's own
    /// media file (never a thumbnail). `max_side` bounds the decode edge.
    #[must_use]
    pub fn activate(&mut self, key: &str, file_id: i32, max_side: u32) -> bool {
        self.active_this_frame.insert(key.to_string());
        let changed = match self.slots.get(key) {
            Some(s) => s.file_id != file_id || s.max_side != max_side,
            None => true,
        };
        if changed {
            self.reset_slot(key, file_id, max_side);
        }
        let state = self
            .slots
            .get(key)
            .map(|s| s.state)
            .unwrap_or(SlotState::Idle);
        match state {
            SlotState::Idle => {
                if self.slots.get(key).and_then(|s| s.path.clone()).is_some() {
                    self.submit_decode(key);
                } else {
                    self.issue_download(key);
                }
            }
            SlotState::Downloading | SlotState::Decoding | SlotState::Ready => {}
            SlotState::Failed => {}
        }
        // Stamp this slot as the most-recently-used (LRU tick) so the hard cap can evict a
        // least-recently-used slot even when every slot is active.
        if let Some(slot) = self.slots.get_mut(key) {
            slot.last_tick = self.next_tick;
            self.next_tick = self.next_tick.wrapping_add(1);
        }
        self.slots
            .get(key)
            .map(|s| !matches!(s.state, SlotState::Ready | SlotState::Failed))
            .unwrap_or(false)
    }

    /// End one UI frame: cancel decode requests for slots that were not seen active,
    /// fail stalled downloads, evict inactive slots past the cap, and return any
    /// `downloadFile` JSON to send.
    pub fn end_frame(&mut self) -> Vec<String> {
        let inactive: Vec<String> = self
            .slots
            .keys()
            .filter(|k| !self.active_this_frame.contains(*k))
            .cloned()
            .collect();
        for key in &inactive {
            self.deactivate(key);
        }
        let mut failed: Vec<String> = Vec::new();
        for (key, slot) in &self.slots {
            if matches!(slot.state, SlotState::Downloading)
                && slot.download_started.is_some_and(|started| {
                    self.now.saturating_duration_since(started) >= DOWNLOAD_TIMEOUT
                })
            {
                failed.push(key.clone());
            }
        }
        for key in failed {
            self.mark_failed(&key);
        }
        self.bound_slots();
        self.extras.retain(|_, key| self.slots.contains_key(key));
        self.worker_slots
            .retain(|_, key| self.slots.contains_key(key));
        std::mem::take(&mut self.commands)
    }

    /// Drain any completed decode events (non-blocking). Populates slots with decoded
    /// animations, or marks slots failed/cancelled. Call once per frame after
    /// [`begin_frame`](Self::begin_frame).
    pub fn poll(&mut self) {
        for event in self.worker.drain() {
            match event {
                tgs::TgsEvent::Ready { key, animation } => {
                    if let Some(slot_key) = self.worker_slots.remove(&key)
                        && let Some(slot) = self.slots.get_mut(&slot_key)
                    {
                        slot.animation = Some(animation);
                        slot.state = SlotState::Ready;
                        slot.worker_key = None;
                    }
                }
                tgs::TgsEvent::Failed { key, .. } => {
                    if let Some(slot_key) = self.worker_slots.remove(&key)
                        && let Some(slot) = self.slots.get_mut(&slot_key)
                    {
                        slot.state = SlotState::Failed;
                        slot.worker_key = None;
                    }
                }
                tgs::TgsEvent::Cancelled { key } => {
                    // Cancelled because the slot was deactivated (or evicted): reset to
                    // Idle so a later `activate` re-decodes from the retained path.
                    if let Some(slot_key) = self.worker_slots.remove(&key)
                        && let Some(slot) = self.slots.get_mut(&slot_key)
                    {
                        slot.state = SlotState::Idle;
                        slot.worker_key = None;
                    }
                }
            }
        }
    }

    /// The decoded animation for a slot, if ready.
    #[must_use]
    pub fn animation(&self, key: &str) -> Option<&TgsAnimation> {
        self.slots
            .get(key)
            .filter(|s| matches!(s.state, SlotState::Ready))
            .and_then(|s| s.animation.as_ref())
    }

    /// Whether a slot has a decoded animation ready.
    #[must_use]
    pub fn is_ready(&self, key: &str) -> bool {
        self.slots
            .get(key)
            .is_some_and(|s| matches!(s.state, SlotState::Ready))
    }

    /// Whether a slot is negative-cached as failed (host must fall back).
    #[must_use]
    pub fn is_failed(&self, key: &str) -> bool {
        self.slots
            .get(key)
            .is_some_and(|s| matches!(s.state, SlotState::Failed))
    }

    /// Whether any slot is downloading, decoding, or has a live animation (used to
    /// schedule a bounded repaint so a completed decode surfaces promptly).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.slots.values().any(|s| {
            matches!(
                s.state,
                SlotState::Downloading | SlotState::Decoding | SlotState::Ready
            )
        })
    }

    /// Time until the earliest in-flight download times out, for a bounded repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.slots
            .values()
            .filter_map(|s| s.download_started)
            .map(|started| DOWNLOAD_TIMEOUT.saturating_sub(started.elapsed()))
            .min()
    }

    /// Whether the worker queue still has pending decodes to poll.
    #[must_use]
    pub fn has_pending_work(&self) -> bool {
        !self.worker.is_empty()
    }

    /// Drop a slot entirely (host eviction or cap enforcement). Its decode request, if any,
    /// is cancelled, and the key is recorded so the host can drop its texture/state.
    pub fn drop_slot(&mut self, key: &str) {
        if let Some(slot) = self.slots.remove(key)
            && let Some(wk) = slot.worker_key
        {
            self.worker.cancel_key(wk);
            self.worker_slots.remove(&wk);
        }
        self.evicted.push(key.to_string());
        self.extras.retain(|_, k| k != key);
    }

    /// Returns the host keys of slots evicted (by cap enforcement or an explicit
    /// `drop_slot`) since the last call, so the host can drop the matching GPU texture and
    /// timing entries. Drains the buffer.
    ///
    /// Wired by the session host; currently unused in this crate, so it is allowed to be
    /// dead until the wiring lands.
    #[must_use]
    pub fn take_evicted(&mut self) -> Vec<String> {
        std::mem::take(&mut self.evicted)
    }

    /// Handle a correlated `downloadFile` reply (`fztg<u64>` exact token).
    pub fn handle_reply(&mut self, extra: &str, file: &TdFile) {
        if !is_tgs_extra(extra) {
            return;
        }
        let Some(key) = self.extras.get(extra).cloned() else {
            return;
        };
        self.handle_transfer(&key, file);
    }

    /// Retire a single exact download on a TDLib error.
    pub fn handle_error(&mut self, extra: &str) -> bool {
        if !is_tgs_extra(extra) {
            return false;
        }
        let Some(key) = self.extras.get(extra).cloned() else {
            return false;
        };
        self.mark_failed(&key);
        true
    }

    /// Handle an `updateFile` update. Only a slot downloading the same file id is
    /// advanced, so a progress update never leaks across file ids.
    pub fn handle_update(&mut self, file: &TdFile) {
        let keys: Vec<String> = self
            .slots
            .iter()
            .filter(|(_, s)| s.file_id == file.id && matches!(s.state, SlotState::Downloading))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.handle_transfer(&key, file);
        }
    }

    fn reset_slot(&mut self, key: &str, file_id: i32, max_side: u32) {
        self.cancel_worker(key);
        self.extras.retain(|_, k| k != key);
        self.slots.insert(
            key.to_string(),
            Slot {
                file_id,
                max_side,
                path: None,
                state: SlotState::Idle,
                animation: None,
                worker_key: None,
                download_started: None,
                last_tick: 0,
            },
        );
    }

    fn deactivate(&mut self, key: &str) {
        // Cancel in-flight work so a hovered-away / scrolled-off slot is never busy and
        // never leaks a worker slot or a tracked download.
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        match slot.state {
            SlotState::Decoding => {
                if let Some(wk) = slot.worker_key.take() {
                    self.worker.cancel_key(wk);
                    self.worker_slots.remove(&wk);
                }
                slot.state = SlotState::Idle;
                slot.worker_key = None;
            }
            SlotState::Downloading => {
                // Keep the download `@extra` tracked so a completed local path is still
                // retained for a cheap resume, but never count this slot as busy. The next
                // `activate` re-decodes from the retained path or re-downloads.
                slot.state = SlotState::Idle;
                slot.download_started = None;
            }
            _ => {}
        }
    }

    fn submit_decode(&mut self, key: &str) {
        let Some(path) = self.slots.get(key).and_then(|s| s.path.clone()) else {
            self.issue_download(key);
            return;
        };
        let Some(max_side) = self.slots.get(key).map(|s| s.max_side) else {
            return;
        };
        let Some(bytes) = read_bounded(&path, tgs::MAX_COMPRESSED_BYTES) else {
            self.mark_failed(key);
            return;
        };
        let Some(wk) = self.next_token() else {
            self.mark_failed(key);
            return;
        };
        self.worker.request(wk, bytes, max_side);
        if let Some(slot) = self.slots.get_mut(key) {
            slot.state = SlotState::Decoding;
            slot.worker_key = Some(wk);
            slot.download_started = None;
        }
        self.worker_slots.insert(wk, key.to_string());
    }

    fn issue_download(&mut self, key: &str) {
        let Some(file_id) = self.slots.get(key).map(|s| s.file_id) else {
            return;
        };
        let Some(extra) = self.next_extra() else {
            self.mark_failed(key);
            return;
        };
        self.extras.insert(extra.clone(), key.to_string());
        self.commands.push(download_json(file_id, &extra));
        if let Some(slot) = self.slots.get_mut(key) {
            slot.state = SlotState::Downloading;
            slot.download_started = Some(self.now);
        }
    }

    fn handle_transfer(&mut self, key: &str, file: &TdFile) {
        let path = file.local_path.as_ref().map(PathBuf::from);
        let should_decode = {
            let Some(slot) = self.slots.get_mut(key) else {
                return;
            };
            if file.id != slot.file_id {
                return;
            }
            if !(file.download_completed && path.is_some()) {
                return;
            }
            slot.path = path;
            slot.download_started = None;
            matches!(slot.state, SlotState::Downloading)
        };
        if should_decode {
            if let Some(slot) = self.slots.get_mut(key) {
                slot.state = SlotState::Idle;
            }
            self.submit_decode(key);
        }
    }

    fn mark_failed(&mut self, key: &str) {
        self.cancel_worker(key);
        self.extras.retain(|_, k| k != key);
        if let Some(slot) = self.slots.get_mut(key) {
            slot.state = SlotState::Failed;
            slot.animation = None;
            slot.download_started = None;
        }
    }

    fn cancel_worker(&mut self, key: &str) {
        if let Some(slot) = self.slots.get_mut(key)
            && let Some(wk) = slot.worker_key.take()
        {
            self.worker.cancel_key(wk);
            self.worker_slots.remove(&wk);
        }
    }

    fn bound_slots(&mut self) {
        while self.slots.len() > self.max_slots {
            // Prefer an inactive slot (least harmful), else evict the least-recently-used
            // active slot so the hard cap is never exceeded even when every slot is active.
            let victim = self
                .slots
                .iter()
                .filter(|(key, _)| !self.active_this_frame.contains(*key))
                .map(|(k, _)| k.clone())
                .next()
                .or_else(|| {
                    self.slots
                        .iter()
                        .min_by(|a, b| a.1.last_tick.cmp(&b.1.last_tick))
                        .map(|(k, _)| k.clone())
                });
            let Some(victim) = victim else { break };
            self.drop_slot(&victim);
        }
    }

    fn next_extra(&mut self) -> Option<String> {
        self.next_token().map(|t| format!("{EXTRA_PREFIX}{t}"))
    }

    fn next_token(&mut self) -> Option<u64> {
        let token = self.next_token?;
        self.next_token = token.checked_add(1);
        Some(token)
    }
}

/// Build the `downloadFile` JSON for one TGS media file (full file; the payload cap is
/// enforced by the decoder, not by the download limit).
fn download_json(file_id: i32, extra: &str) -> String {
    serde_json::json!({
        "@type": "downloadFile", "file_id": file_id,
        "priority": 1, "offset": 0, "limit": 0,
        "synchronous": false, "@extra": extra,
    })
    .to_string()
}

/// Read at most `cap + 1` bytes from `path`, so an over-size file is detected without
/// reading it all (the decoder rejects it anyway). Returns `None` on I/O error.
fn read_bounded(path: &Path, cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_file(id: i32) -> TdFile {
        TdFile {
            id,
            size: 4,
            local_path: Some("/nonexistent/fixture/tgs.tgs".into()),
            download_completed: true,
            downloaded_prefix_size: 4,
            download_offset: 0,
        }
    }

    fn extra_of(req: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(req).unwrap();
        v["@extra"].as_str().unwrap().to_string()
    }

    /// Write a minimal, valid gzipped Lottie to a temp file so a slot can reach the
    /// `Decoding` state through the real worker path. Returns the file path.
    fn write_temp_tgs() -> PathBuf {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 30, "w": 16, "h": 16,
            "layers": [
                {
                    "ty": 4, "ind": 1, "nm": "dot",
                    "ks": {
                        "o": {"a":0,"k":100}, "r": {"a":0,"k":0}, "p": {"a":0,"k":[8,8,0]},
                        "a": {"a":0,"k":[0,0,0]}, "s": {"a":0,"k":[100,100,100]}
                    },
                    "shapes": [], "ip": 0, "op": 30, "st": 0, "bm": 0
                }
            ]
        })
        .to_string();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(lottie.as_bytes()).unwrap();
        let gz = enc.finish().unwrap();
        let mut path = std::env::temp_dir();
        path.push("fztg_worker_eviction_test.tgs");
        std::fs::write(&path, &gz).unwrap();
        path
    }

    #[test]
    fn extra_matcher_is_strict() {
        assert!(is_tgs_extra("fztg0"));
        assert!(is_tgs_extra("fztg18446744073709551615"));
        assert!(!is_tgs_extra("fztg"));
        assert!(!is_tgs_extra("fztgabc"));
        assert!(!is_tgs_extra("fztg-1"));
        assert!(!is_tgs_extra("fzdp1"));
    }

    #[test]
    fn activate_issues_download_once() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let reqs = c.end_frame();
        assert_eq!(reqs.len(), 1, "first activation must issue a download");
        let v: serde_json::Value = serde_json::from_str(&reqs[0]).unwrap();
        assert_eq!(v["@type"], "downloadFile");
        assert_eq!(v["file_id"], 7);
        assert!(is_tgs_extra(v["@extra"].as_str().unwrap()));

        // Re-activating the same slot (still downloading) must not issue a second download.
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        assert!(c.end_frame().is_empty(), "no duplicate download in flight");
    }

    #[test]
    fn activate_resets_on_file_change() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let _ = c.end_frame();
        c.begin_frame(now);
        let _ = c.activate("k", 9, 64);
        assert_eq!(
            c.end_frame().len(),
            1,
            "file change must re-issue a download"
        );
    }

    #[test]
    fn reply_for_foreign_extra_is_ignored() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let _ = c.end_frame();
        // A foreign/bare extra must be ignored, never crash.
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        c.handle_reply("fztg", &complete_file(7));
        c.handle_reply("fzq", &complete_file(7));
        c.poll();
        c.end_frame();
        assert!(!c.is_ready("k"));
    }

    #[test]
    fn missing_file_marks_failed_permanently() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let extra = extra_of(&c.end_frame()[0]);
        c.handle_reply(&extra, &complete_file(7));
        c.poll();
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let _ = c.end_frame();
        // The path does not exist on disk -> decode submission reads 0 bytes and fails.
        assert!(c.is_failed("k"), "missing file must become Failed");
        // Reactivating again must not issue a new download (no hot-loop retry).
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        assert!(c.end_frame().is_empty(), "failed slot must not re-download");
    }

    #[test]
    fn deactivation_cancels_decode() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        // Activate, then deactivate in the next frame; no panic, no busy state.
        c.begin_frame(now);
        let _ = c.activate("k", 7, 64);
        let _ = c.end_frame();
        c.begin_frame(now);
        // Do not activate -> end_frame deactivates the slot.
        let _ = c.end_frame();
        c.poll();
        assert!(!c.is_busy());
    }

    #[test]
    fn slot_eviction_bounds_the_map() {
        let mut c = TgsStickers::with_capacity(2, 4, 2);
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("a", 1, 32);
        let _ = c.activate("b", 2, 32);
        let _ = c.end_frame();
        c.begin_frame(now);
        // 'a' and 'b' are inactive this frame; opening 'c' pushes past the cap and must
        // evict an inactive slot.
        let _ = c.activate("c", 3, 32);
        let _ = c.end_frame();
        assert!(
            c.slots.len() <= 2,
            "slots must be bounded: {}",
            c.slots.len()
        );
    }

    #[test]
    fn polling_with_no_work_is_safe() {
        let mut c = TgsStickers::new();
        let now = Instant::now();
        c.begin_frame(now);
        c.poll();
        c.end_frame();
        assert!(!c.is_busy());
        assert!(!c.has_pending_work());
    }

    #[test]
    fn slot_cap_evicts_active_lru_hard_cap() {
        // Open three slots in a single frame so every slot is active. The cap (2) cannot
        // find an inactive victim, so it must evict the least-recently-used active slot and
        // report it through take_evicted — the hard cap must never be exceeded even when all
        // slots are busy.
        let mut c = TgsStickers::with_capacity(2, 4, 2);
        let now = Instant::now();
        c.begin_frame(now);
        let _ = c.activate("a", 1, 32);
        let _ = c.activate("b", 2, 32);
        let _ = c.activate("c", 3, 32);
        let _ = c.end_frame();

        assert!(
            c.slots.len() <= 2,
            "hard slot cap must be enforced: {}",
            c.slots.len()
        );
        assert!(
            !c.slots.contains_key("a"),
            "the least-recently-used active slot must be evicted"
        );
        assert!(c.slots.contains_key("b"), "b is more recently used than a");
        assert!(c.slots.contains_key("c"), "c is the most recently used");

        let evicted = c.take_evicted();
        assert_eq!(evicted, vec!["a".to_string()], "eviction must be reported");
        assert!(
            c.take_evicted().is_empty(),
            "take_evicted must drain its buffer"
        );
    }

    #[test]
    fn worker_eviction_does_not_strand_slots() {
        // A single worker + a queue cap of 1. The first decode is made slow via the worker's
        // test mode so that, while it is still running, further submissions overflow the
        // queue and the worker evicts the oldest queued request. The controller must reset
        // those evicted slots to `Idle` (so a later activate re-submits), never strand them in
        // `Decoding` with a worker key that will never resolve.
        let path = write_temp_tgs();
        let file = TdFile {
            id: 1,
            size: 4096,
            local_path: Some(path.to_string_lossy().into_owned()),
            download_completed: true,
            downloaded_prefix_size: 4096,
            download_offset: 0,
        };

        let mut c = TgsStickers::with_capacity(1, 1, 6);
        c.worker.set_test_mode(tgs::TEST_MODE_SLOW);

        let now = Instant::now();
        c.begin_frame(now);
        for key in ["a", "b", "c", "d"] {
            let _ = c.activate(key, 1, 32);
        }
        let reqs = c.end_frame();
        assert_eq!(reqs.len(), 4, "one download must be issued per slot");

        // Route the completed download to each slot. Each submit_decode spawns/queues a
        // decode; while `a` is still busy, `b` is queued, then `c` evicts `b`, then `d`
        // evicts `c`. Only `a` runs and `d` stays pending.
        for (_slot, idx) in [("a", 0), ("b", 1), ("c", 2), ("d", 3)] {
            let extra = extra_of(&reqs[idx]);
            c.handle_reply(&extra, &file);
        }
        c.worker.set_test_mode(tgs::TEST_MODE_NORMAL);

        // Drain the buffered eviction notices: the evicted slots must be reset to Idle,
        // never stranded in Decoding.
        c.poll();
        assert_eq!(
            c.slots.get("a").unwrap().state,
            SlotState::Decoding,
            "a is still the running decode"
        );
        assert_eq!(
            c.slots.get("d").unwrap().state,
            SlotState::Decoding,
            "d stays queued, it was not evicted"
        );
        assert_eq!(
            c.slots.get("b").unwrap().state,
            SlotState::Idle,
            "b was evicted and must be reset"
        );
        assert_eq!(
            c.slots.get("c").unwrap().state,
            SlotState::Idle,
            "c was evicted and must be reset"
        );

        // An evicted slot is not stranded: re-activating it immediately re-submits a decode
        // (synchronously, because it retains its local path) rather than being stuck.
        c.begin_frame(now);
        let _ = c.activate("b", 1, 32);
        assert_eq!(
            c.slots.get("b").unwrap().state,
            SlotState::Decoding,
            "a re-activated evicted slot must re-decode"
        );
        let _ = c.end_frame();
    }
}
