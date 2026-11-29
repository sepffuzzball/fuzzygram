#![allow(dead_code)]
//! Bounded, standalone download + frame-readiness adapter for sponsored
//! GIF/video media.
//!
//! This is the playback slice of the sponsored integration. It deliberately owns
//! no network call and no UI: it only holds the state needed to (a) drive a
//! single `downloadFile` per sponsored animation/video, (b) validate the TDLib
//! durable local-cache path exactly like [`super::sponsored_media::validate_cached`],
//! and (c) decode renderable frames through the existing bounded, credential-free
//! FFmpeg worker ([`crate::telegram::playback::Player`]). It never touches the
//! thumbnail/cover, so a cover alone can never fake a real decoded frame.
//!
//! # Integration contract
//!
//! The owning session drives the adapter like this:
//!
//! 1. **Register** each roster animation/video ad
//!    ([`SponsoredPlayback::ensure`]) and send the returned `downloadFile`
//!    JSON string verbatim. `ensure` returns `None` while a download is already
//!    in flight or the entry is ready/terminal, so it never spams TDLib.
//! 2. **Feed** every `updateFile` / `downloadFile` reply through
//!    [`SponsoredPlayback::on_file_state`], converting to a
//!    [`super::sponsored_media::FileState`]. The adapter correlates by **exact
//!    file id**, ignoring foreign files, and only accepts a genuinely completed
//!    local cache entry.
//! 3. **Pump** frames by calling [`SponsoredPlayback::try_frame`] each frame
//!    (or when the ad is visible). The first successful call lazily opens the
//!    muted [`playback::Player`] on the completed path and pulls the first frame,
//!    so a *real* decoded frame is what authorizes display/impression — never a
//!    cover.
//! 4. Read a stable rendered frame via [`SponsoredPlayback::frame_ref`]; only
//!    after it returns `Some` should the roster gate open and the timeline show
//!    the ad.
//! 5. Advance deadlines with [`SponsoredPlayback::tick`] each frame; a timed-out
//!    download is reported so the caller can re-issue `ensure`, and the deadline
//!    is retired so the caller cannot repeatedly retry a stalled transfer.
//!
//! # Correctness contract
//!
//! * **Exact correlation** — every transition keys off the exact full-media file
//!   id (and the exact `MediaKey`); unrelated file updates and stale decodes are
//!   ignored.
//! * **No cover-only unlock** — `is_renderable` is true only once a real frame
//!   has been decoded from the full file; a ready path with no decoded frame is
//!   not renderable.
//! * **Cached-file validation** — a player is only opened on a path that
//!   passes [`super::sponsored_media::validate_cached`] (completed + non-empty
//!   path + nonzero size) and is validated against the trusted `files_root` by
//!   the playback worker.
//! * **Strict bounds** — the number of tracked ads and the number of *concurrent
//!   live players* are both capped; FIFO entry eviction never keeps a
//!   hostile roster alive without limit.
//! * **Fail closed** — a missing FFmpeg, a corrupt/oversized source, an unknown
//!   path, or a player error all transition the entry to terminal `Failed`, so
//!   nothing is shown or impressed.
//! * **Muted playback** — [`playback::Player`] selects only the first video
//!   stream with `-an`, so no audio is decoded.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::telegram::playback;
use crate::telegram::sponsored::sponsored_media::{
    FileState, MediaKey, SponsoredMediaIdentity, SponsoredMediaKind, validate_cached,
};

// ---------------------------------------------------------------- defaults

/// Default cap on concurrently tracked sponsored playback ads (FIFO eviction).
pub const DEFAULT_MAX_TRACKED: usize = 64;
/// Default cap on concurrently live FFmpeg players (each is a muted subprocess).
pub const DEFAULT_MAX_PLAYERS: usize = 2;
/// Default time before a not-yet-downloaded file is reported as timed out.
pub const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// The extra byte lets us reject an oversized partial transfer without
/// considering that prefix a complete sponsored attachment.
pub const DOWNLOAD_LIMIT: i64 = playback::DEFAULT_MAX_FILE_BYTES as i64 + 1;

/// Configuration for the sponsored playback adapter. All values are permissive
/// safe defaults; the lead may tune them but never needs to.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of tracked sponsored ads.
    pub max_tracked: usize,
    /// Maximum concurrent live players (muted FFmpeg subprocesses).
    pub max_players: usize,
    /// Time before a pending download is reported as timed out.
    pub download_timeout: Duration,
    /// Playback worker config (ffmpeg path, fps cap, output box, size cap,
    /// trusted files root).
    pub playback: playback::PlaybackConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_tracked: DEFAULT_MAX_TRACKED,
            max_players: DEFAULT_MAX_PLAYERS,
            download_timeout: DEFAULT_DOWNLOAD_TIMEOUT,
            playback: playback::PlaybackConfig::default(),
        }
    }
}

// -------------------------------------------------------------- state

/// The bounded state of one tracked sponsored media ad.
struct Entry {
    identity: SponsoredMediaIdentity,
    /// The completed durable local-cache path once validated, if any.
    path: Option<PathBuf>,
    /// Whether a `downloadFile` for the full file is currently in flight.
    downloading: bool,
    download_token: Option<u64>,
    /// Deadline for the current download; armed only while downloading.
    deadline: Option<Instant>,
    /// The live muted player, if one is open.
    player: Option<playback::Player>,
    /// The most recent real decoded frame (RGBA), if any.
    last_frame: Option<playback::Frame>,
    /// Terminal failure (FFmpeg missing, corrupt/oversized source, player error,
    /// or an invalid file id). Fail-closed: nothing is rendered/impressed.
    failed: bool,
    /// Whether to relaunch a looping player after it finishes naturally.
    looping: bool,
    finished: bool,
}

impl Entry {
    fn new(identity: SponsoredMediaIdentity) -> Self {
        let looping = match identity.kind {
            SponsoredMediaKind::Animation => true,
            SponsoredMediaKind::Video => false,
            SponsoredMediaKind::Photo => false,
        };
        Entry {
            identity,
            path: None,
            downloading: false,
            download_token: None,
            deadline: None,
            player: None,
            last_frame: None,
            failed: false,
            looping,
            finished: false,
        }
    }

    fn full_file_id(&self) -> i64 {
        self.identity.full_file_id
    }
}

// ---------------------------------------------------------------- adapter

/// A bounded, standalone sponsored GIF/video download and frame-readiness
/// adapter. Not `Send`-required on its own; it is driven from the session/GUI
/// thread and hands decoded frames to the renderer.
pub struct SponsoredPlayback {
    cfg: Config,
    entries: HashMap<MediaKey, Entry>,
    order: VecDeque<MediaKey>,
    next_seq: u64,
}

impl Default for SponsoredPlayback {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl SponsoredPlayback {
    pub fn new(cfg: Config) -> Self {
        SponsoredPlayback {
            cfg,
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_seq: 0,
        }
    }

    // ------------------------------------------------------------- queries

    pub fn tracked_count(&self) -> usize {
        self.entries.len()
    }

    /// Count of live players currently streaming (each occupies a subprocess slot).
    pub fn active_player_count(&self) -> usize {
        self.entries.values().filter(|e| e.player.is_some()).count()
    }

    /// Whether a real decoded frame is available for `key`. This is the *only*
    /// readiness that may open the roster/timeline gate: a validated path with
    /// no decoded frame is not renderable (no cover-only unlock).
    pub fn is_renderable(&self, key: &MediaKey) -> bool {
        self.entries
            .get(key)
            .is_some_and(|e| !e.failed && e.last_frame.is_some())
    }

    /// The last tempo-known real frame for `key`, if any.
    pub fn frame_ref(&self, key: &MediaKey) -> Option<&playback::Frame> {
        self.entries.get(key)?.last_frame.as_ref()
    }

    /// Whether an entry is terminal-failed (FFmpeg missing, bad source, player
    /// error) and must fail closed.
    pub fn is_failed(&self, key: &MediaKey) -> bool {
        self.entries.get(key).is_some_and(|e| e.failed)
    }

    /// Whether the entry has a validated complete local-cache path (regardless of
    /// whether a player is open yet). Used for diagnostics, never as a gate.
    pub fn has_cached_path(&self, key: &MediaKey) -> bool {
        self.entries.get(key).is_some_and(|e| e.path.is_some())
    }

    // ------------------------------------------------------------ mutations

    /// Register (or re-register) an ad and, when needed, return a `downloadFile`
    /// JSON command to send. If the ad identity changed (a refreshed roster gave a
    /// new file id), the old path/player/frame are discarded and a fresh download
    /// is issued so a stale decode never leaks into the new ad.
    pub fn ensure(&mut self, key: MediaKey, identity: SponsoredMediaIdentity) -> Option<String> {
        if let Some(existing) = self.entries.get(&key) {
            if existing.identity.full_file_id != identity.full_file_id {
                // Identity changed under the same key (roster refresh / edit):
                // replace the entry so a stale path/player/frame never leaks into
                // the new ad, and re-download.
                self.entries.insert(key, Entry::new(identity));
            }
        } else {
            if self.entries.len() >= self.cfg.max_tracked {
                self.evict_one();
            }
            self.entries.insert(key, Entry::new(identity));
        }
        self.order.retain(|k| *k != key);
        self.order.push_back(key);
        self.issue_download(key)
    }

    /// Generate (or not) the `downloadFile` command for `key`. Returns `None`
    /// while a download is already in flight, when the entry is already fully
    /// downloaded, or when it is terminal-failed.
    fn issue_download(&mut self, key: MediaKey) -> Option<String> {
        let (has_valid_id, file_id) = {
            let entry = self.entries.get(&key)?;
            if entry.downloading || entry.failed || entry.path.is_some() {
                return None;
            }
            let file_id = entry.full_file_id();
            (file_id > 0, file_id)
        };
        if !has_valid_id {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.failed = true;
            }
            return None;
        }
        let seq = self.next_seq;
        self.next_seq = seq.checked_add(1)?;
        let extra = format!("fzsv:{seq}");
        let json = serde_json::json!({
            "@type": "downloadFile",
            "file_id": file_id,
            "priority": 1,
            "offset": 0,
            "limit": self.download_limit(),
            "synchronous": false,
            "@extra": extra,
        })
        .to_string();
        let entry = self.entries.get_mut(&key).expect("entry just checked");
        entry.downloading = true;
        entry.download_token = Some(seq);
        entry.deadline = Some(Instant::now() + self.cfg.download_timeout);
        Some(json)
    }

    /// Feed a TDLib file update/reply. Only the exact full-media file id of a
    /// tracked ad is acted on; a foreign id is ignored. A genuinely completed
    /// local cache entry (per [`validate_cached`]) records the durable path and
    /// stops the download; a merely-started or path-less file leaves the entry
    /// downloading (the gate stays closed).
    pub fn on_file_state(&mut self, state: &FileState) {
        let limit = self.download_limit();
        let ready = validate_cached(state) && state.size < limit;
        for entry in self.entries.values_mut() {
            if entry.full_file_id() != state.id {
                continue;
            }
            if entry.failed {
                continue;
            }
            if state.size >= limit {
                entry.failed = true;
                entry.downloading = false;
                entry.download_token = None;
                entry.deadline = None;
                entry.player = None;
                entry.last_frame = None;
                continue;
            }
            if ready {
                entry.path = Some(PathBuf::from(state.path.clone().unwrap_or_default()));
                entry.downloading = false;
                entry.download_token = None;
                entry.deadline = None;
            }
            // A non-complete update keeps downloading; the deadline is managed by
            // `tick` so an update never silently extends it.
        }
    }

    fn download_limit(&self) -> i64 {
        // Request exactly the configured byte cap + 1 (the "+1" sentinel lets a file
        // exactly at the cap pass, while any over-cap transfer is rejected as
        // oversized in `on_file_state`). Do NOT clamp to the default constant: a
        // caller may raise `max_file_bytes` above the default, and clamping here
        // would silently truncate a large sponsored video to the default budget.
        let bytes = self.cfg.playback.max_file_bytes;
        if bytes == 0 {
            // "No limit" means request the whole file (TDLib's `limit=0`).
            0
        } else {
            bytes.saturating_add(1) as i64
        }
    }

    /// Retire only the outstanding request named by an exact TDLib error.
    pub fn on_error(&mut self, extra: &str) -> bool {
        let Some(number) = extra.strip_prefix("fzsv:") else {
            return false;
        };
        let Ok(token) = number.parse::<u64>() else {
            return false;
        };
        if token.to_string() != number {
            return false;
        }
        let Some(entry) = self
            .entries
            .values_mut()
            .find(|entry| entry.download_token == Some(token))
        else {
            return false;
        };
        entry.downloading = false;
        entry.download_token = None;
        entry.deadline = None;
        entry.failed = true;
        true
    }

    /// Pull the next real decoded frame for `key`, lazily opening the muted
    /// player the first time a validated path is available and a player slot is
    /// free. Returns the decoded frame if a new one arrived, otherwise the last
    /// known frame. `None` only when there is nothing renderable yet (still
    /// downloading, no player slot, or terminal failure).
    pub fn try_frame(&mut self, key: &MediaKey) -> Option<playback::Frame> {
        self.entries.get(key)?;
        // A live player: drain one frame/finish state.
        if self.entries[key].player.is_some() {
            self.step_player(key);
        }
        // No player yet but a validated path and a free slot: open one.
        if self.entries[key].player.is_none()
            && !self.entries[key].failed
            && !self.entries[key].finished
        {
            self.try_open_player(key);
        }
        self.entries[key].last_frame.clone()
    }

    /// Prepare one real frame for the roster before the card is visible.
    /// A primed, off-screen card never keeps one of the live decoder slots.
    pub fn prime(&mut self, key: &MediaKey) -> bool {
        if !self.is_renderable(key) {
            if self.entries.get(key).is_some_and(|e| e.player.is_some()) {
                self.step_player(key);
            } else if self
                .entries
                .get(key)
                .is_some_and(|e| !e.failed && !e.finished)
            {
                self.try_open_player(key);
            }
        }
        let ready = self.is_renderable(key);
        if ready {
            self.pause(key);
        }
        ready
    }

    /// Off-screen cards retain an already decoded frame, but stop playback.
    pub fn pause(&mut self, key: &MediaKey) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.player = None;
        }
    }

    /// Advance a live player by one non-blocking step, handling finish/error.
    fn step_player(&mut self, key: &MediaKey) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if entry.failed {
            return;
        }
        let frame = entry.player.as_mut().and_then(|p| p.try_next());
        if let Some(frame) = frame {
            entry.last_frame = Some(frame);
            return;
        }
        let finished = entry.player.as_ref().is_some_and(|p| p.is_finished());
        if !finished {
            return;
        }
        // The stream ended (EOF or error). A terminal error fails closed.
        let errored = entry.player.as_mut().and_then(|p| p.take_error()).is_some();
        entry.player = None;
        if errored {
            entry.failed = true;
            entry.last_frame = None;
            return;
        }
        // Natural end. A looping animation reopens from the same validated path;
        // a non-looping video keeps its last frame (terminal, no more requests).
        entry.finished = !entry.looping;
    }

    /// Open a bounded player for `key` if a validated path exists and a player
    /// slot is free. Uses [`playback::Player::open_auto`] so the demuxer is read
    /// from the file bytes (GIF/MP4/WebM) rather than guessed, and the worker
    /// picks only the muted video stream. Any setup failure (FFmpeg missing,
    /// corrupt/oversized source, path escape) fails the entry closed.
    fn try_open_player(&mut self, key: &MediaKey) {
        if self.entries[key].player.is_some() {
            return;
        }
        if self.active_player_count() >= self.cfg.max_players {
            return;
        }
        let Some(path) = self.entries[key].path.clone() else {
            return;
        };
        let source = playback::SourceSize {
            width: 0,
            height: 0,
        };
        match playback::Player::open_auto(&self.cfg.playback, &path, source) {
            Ok(player) => {
                self.entries.get_mut(key).expect("entry").player = Some(player);
            }
            Err(_) => {
                self.entries.get_mut(key).expect("entry").failed = true;
            }
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter_map(|entry| entry.deadline)
            .min()
    }

    /// Retire and report expired downloads once. A user-triggered refresh
    /// must unregister the old entry before trying again.
    pub fn tick(&mut self, now: Instant) -> Vec<MediaKey> {
        let mut out = Vec::new();
        for (key, entry) in self.entries.iter_mut() {
            if entry.downloading && entry.deadline.is_some_and(|d| d <= now) {
                entry.deadline = None;
                entry.download_token = None;
                entry.downloading = false;
                entry.failed = true;
                out.push(*key);
            }
        }
        out
    }

    /// Drop a single ad (roster refresh removed it, chat closed).
    pub fn unregister(&mut self, key: &MediaKey) {
        self.entries.remove(key);
        self.order.retain(|k| k != key);
    }

    /// Drop every tracked ad and its players (auth loss / account change / epoch).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    // ------------------------------------------------------------ eviction

    fn evict_one(&mut self) {
        // Evict enough entries to make room for one more insert: with `max_tracked`
        // entries present we must drop down to `max_tracked - 1` before the caller
        // inserts the new key.
        while self.entries.len() >= self.cfg.max_tracked {
            if let Some(key) = self.order.pop_front() {
                self.entries.remove(&key);
            } else {
                break;
            }
        }
    }

    /// Evict a single entry that is not the given key (used when re-registering
    /// an existing key pushed the count over the cap).
    fn evict_one_other_than(&mut self, keep: &MediaKey) {
        while self.entries.len() > self.cfg.max_tracked {
            if let Some(key) = self.order.pop_front() {
                if &key == keep {
                    if let Some(k2) = self.order.pop_front() {
                        self.entries.remove(&k2);
                    }
                    break;
                }
                self.entries.remove(&key);
            } else {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------- helpers

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::sponsored::sponsored_media::{MediaKey, SponsoredMediaKind};
    use std::path::Path;
    use std::time::Instant;

    fn key(c: i64, m: i64) -> MediaKey {
        MediaKey::new(c, m)
    }

    fn anim(_id: i64, file: i64) -> SponsoredMediaIdentity {
        SponsoredMediaIdentity::new(SponsoredMediaKind::Animation, file, None)
    }

    fn video(_id: i64, file: i64) -> SponsoredMediaIdentity {
        SponsoredMediaIdentity::new(SponsoredMediaKind::Video, file, None)
    }

    fn cfg_with_players(max_players: usize) -> Config {
        Config {
            max_tracked: 4,
            max_players,
            download_timeout: Duration::from_secs(30),
            playback: playback::PlaybackConfig::default(),
        }
    }

    fn valid_state(id: i64, path: &str) -> FileState {
        FileState::new(id, Some(path.to_string()), true, 1024, 1024)
    }

    /// Whether ffmpeg is reachable at the configured path; the player-decode
    /// tests skip when it is not, so a headless host without ffmpeg still passes.
    fn ffmpeg_available() -> bool {
        let cfg = playback::PlaybackConfig::default();
        cfg.ffmpeg.is_file()
    }

    #[test]
    fn download_command_is_issued_once_per_identity_and_carries_exact_file() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        let first = sp.ensure(key(1, 10), anim(1, 444));
        let j: serde_json::Value = serde_json::from_str(first.as_deref().unwrap()).unwrap();
        assert_eq!(j["@type"], "downloadFile");
        assert_eq!(j["file_id"], 444);
        assert_eq!(j["limit"], DOWNLOAD_LIMIT);
        // No duplicate while in flight.
        assert!(sp.ensure(key(1, 10), anim(1, 444)).is_none());
        // A *changed* identity re-issues (a refreshed roster must re-download).
        let second = sp
            .ensure(key(1, 10), anim(1, 999))
            .expect("a changed identity must re-issue a download");
        let j2: serde_json::Value = serde_json::from_str(&second).unwrap();
        assert_eq!(j2["file_id"], 999);
    }

    #[test]
    fn raised_max_file_bytes_raises_the_download_limit_and_zero_means_whole_file() {
        // A caller may raise `max_file_bytes` substantially above the default; the
        // download request must honor it (never clamp back to the default budget).
        let mut cfg = cfg_with_players(2);
        cfg.playback.max_file_bytes = 5_000_000;
        let mut sp = SponsoredPlayback::new(cfg);
        let wire = sp.ensure(key(1, 10), anim(1, 444)).unwrap();
        let request: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(request["limit"].as_i64(), Some(5_000_001));

        // A zero budget means "no cap": request the whole file (TDLib `limit=0`).
        let mut cfg = cfg_with_players(2);
        cfg.playback.max_file_bytes = 0;
        let mut sp = SponsoredPlayback::new(cfg);
        let wire = sp.ensure(key(1, 11), anim(1, 445)).unwrap();
        let request: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(request["limit"].as_i64(), Some(0));
    }

    #[test]
    fn file_state_correlates_by_exact_id_and_ignores_foreign_and_thumbnail() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        sp.ensure(key(1, 10), anim(1, 444));
        // A foreign completed file must not unlock it.
        sp.on_file_state(&valid_state(999, "/tmp/other.mp4"));
        assert!(!sp.is_renderable(&key(1, 10)));
        assert!(!sp.has_cached_path(&key(1, 10)));
        // An incomplete/path-less file must stay unready.
        sp.on_file_state(&FileState::new(444, Some("".into()), true, 0, 0));
        assert!(!sp.has_cached_path(&key(1, 10)));
        // The exact full-file id completes.
        sp.on_file_state(&valid_state(444, "/tmp/ad.mp4"));
        assert!(sp.has_cached_path(&key(1, 10)));
        assert_eq!(
            sp.entries[&key(1, 10)].path.as_deref(),
            Some(Path::new("/tmp/ad.mp4"))
        );
    }

    #[test]
    fn transfer_at_size_sentinel_never_becomes_renderable() {
        let mut cfg = cfg_with_players(2);
        cfg.playback.max_file_bytes = 1024;
        let mut sp = SponsoredPlayback::new(cfg);
        let k = key(1, 10);
        let wire = sp.ensure(k, anim(1, 444)).unwrap();
        let request: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(request["limit"], 1025);
        assert!(request["@extra"].as_str().unwrap().starts_with("fzsv:"));
        sp.on_file_state(&FileState::new(
            444,
            Some("/tmp/prefix.mp4".into()),
            true,
            1025,
            1025,
        ));
        assert!(sp.is_failed(&k));
        assert!(!sp.has_cached_path(&k));
        assert!(!sp.is_renderable(&k));
    }

    #[test]
    fn no_renderable_frame_before_decode_never_opens_gate() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        sp.ensure(key(2, 20), video(2, 555));
        // Validated path but no decoded frame yet: not renderable.
        sp.on_file_state(&valid_state(555, "/tmp/ad.mp4"));
        assert!(!sp.is_renderable(&key(2, 20)));
        assert!(sp.frame_ref(&key(2, 20)).is_none());
    }

    #[test]
    fn bad_or_missing_ffmpeg_fails_closed() {
        // A deliberately bogus ffmpeg path must produce a terminal Failed (fail
        // closed), never renderable.
        let mut cfg = cfg_with_players(2);
        cfg.playback.ffmpeg = PathBuf::from("/no/such/ffmpeg");
        let mut sp = SponsoredPlayback::new(cfg);
        sp.ensure(key(3, 30), anim(3, 777));
        sp.on_file_state(&valid_state(777, "/tmp/ad.mp4"));
        // Opening the player is lazy on the worker; pull frames until the worker
        // reports the terminal error (bounded).
        let mut failed = false;
        for _ in 0..100 {
            let _ = sp.try_frame(&key(3, 30));
            if sp.is_failed(&key(3, 30)) {
                failed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(failed, "a missing ffmpeg path must fail closed");
        assert!(!sp.is_renderable(&key(3, 30)));
    }

    #[test]
    fn max_players_bounds_concurrent_live_decoders() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(1));
        for (i, file) in [(1, 11), (2, 22), (3, 33)] {
            sp.ensure(key(i, 100 + i), anim(i, file));
            sp.on_file_state(&valid_state(file, &format!("/tmp/anim{file}.gif")));
        }
        // Players open lazily on first `try_frame`; none are active yet.
        assert_eq!(sp.active_player_count(), 0);
        // Whether or not the (fake) paths decode, the live-player cap must never be
        // exceeded across a long pump.
        for _ in 0..20 {
            for i in 1..=3 {
                let _ = sp.try_frame(&key(i, 100 + i));
            }
            assert!(
                sp.active_player_count() <= 1,
                "player cap must never be exceeded"
            );
        }
    }

    #[test]
    fn tracked_set_is_bounded_by_fifo_eviction() {
        let mut sp = SponsoredPlayback::new(Config {
            max_tracked: 2,
            max_players: 2,
            download_timeout: Duration::from_secs(30),
            playback: playback::PlaybackConfig::default(),
        });
        sp.ensure(key(1, 1), anim(1, 1));
        sp.ensure(key(1, 2), anim(1, 2));
        sp.ensure(key(1, 3), anim(1, 3));
        assert_eq!(sp.tracked_count(), 2);
        assert!(!sp.entries.contains_key(&key(1, 1)), "oldest evicted first");
        assert!(sp.entries.contains_key(&key(1, 2)));
        assert!(sp.entries.contains_key(&key(1, 3)));
    }

    #[test]
    fn timeout_reports_once_and_retires_transfer() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        sp.ensure(key(9, 90), video(9, 999));
        let now = Instant::now();
        let ahead = now + Duration::from_secs(40);
        let hits = sp.tick(ahead);
        assert_eq!(hits, vec![key(9, 90)]);
        assert!(sp.tick(ahead + Duration::from_millis(500)).is_empty());
        assert!(sp.tick(ahead + Duration::from_secs(40)).is_empty());
        assert!(sp.is_failed(&key(9, 90)));
        assert!(sp.ensure(key(9, 90), video(9, 999)).is_none());
    }

    #[test]
    fn exact_error_retires_only_its_request() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        let k = key(9, 90);
        sp.ensure(k, video(9, 999)).unwrap();
        assert!(!sp.on_error("fzsp:0"));
        assert!(!sp.on_error("fzsv:00"));
        assert!(sp.on_error("fzsv:0"));
        assert!(!sp.on_error("fzsv:0"));
        assert!(sp.is_failed(&k));
    }

    #[test]
    fn refresh_identity_change_resets_and_clears_stale_decode() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        // Old identity fully downloaded.
        sp.ensure(key(5, 50), video(5, 100));
        sp.on_file_state(&valid_state(100, "/tmp/old.mp4"));
        assert!(sp.has_cached_path(&key(5, 50)));
        // The roster refreshed to a new file id: the stale path must be dropped.
        sp.ensure(key(5, 50), video(5, 200));
        assert!(!sp.has_cached_path(&key(5, 50)));
        // A stale update for the old file id is now ignored.
        sp.on_file_state(&valid_state(100, "/tmp/old.mp4"));
        assert!(!sp.has_cached_path(&key(5, 50)));
        // Completing the new id works.
        sp.on_file_state(&valid_state(200, "/tmp/new.mp4"));
        assert!(sp.has_cached_path(&key(5, 50)));
    }

    #[test]
    fn unregister_and_clear_drop_all_state() {
        let mut sp = SponsoredPlayback::new(cfg_with_players(2));
        sp.ensure(key(1, 1), anim(1, 1));
        sp.ensure(key(2, 2), video(2, 2));
        sp.unregister(&key(1, 1));
        assert_eq!(sp.tracked_count(), 1);
        sp.clear();
        assert_eq!(sp.tracked_count(), 0);
    }

    #[test]
    fn real_gif_loop_produces_renderable_frames() {
        use image::{Rgba, RgbaImage};
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not present");
            return;
        }
        let td = std::env::temp_dir().join(format!(
            "fzsp-gif-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&td).unwrap();
        let gif_path = td.join("a.gif");
        let mut encoded = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut encoded);
            let img = RgbaImage::from_pixel(4, 4, Rgba([255u8, 0, 0, 255]));
            enc.encode_frame(image::Frame::new(img)).unwrap();
        }
        std::fs::write(&gif_path, &encoded).unwrap();
        let gif_s = gif_path.to_string_lossy().into_owned();

        let mut cfg = cfg_with_players(2);
        cfg.playback.files_root = Some(gif_path.parent().unwrap().to_path_buf());
        let mut sp = SponsoredPlayback::new(cfg);
        sp.ensure(key(7, 70), anim(7, 42));
        sp.on_file_state(&valid_state(42, &gif_s));

        let mut got = false;
        for _ in 0..200 {
            if let Some(frame) = sp.try_frame(&key(7, 70)) {
                assert_eq!(
                    frame.width as usize * frame.height as usize * 4,
                    frame.rgba.len()
                );
                got = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got, "a real GIF must decode to a renderable frame");
        assert!(sp.is_renderable(&key(7, 70)));
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn non_looping_video_stops_after_finish_and_keeps_last_frame() {
        // Uses the same real GIF as a stand-in for a non-looping video: the last
        // frame is retained and no new player is launched after normal finish.
        use image::{Rgba, RgbaImage};
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not present");
            return;
        }
        let td = std::env::temp_dir().join(format!(
            "fzsp-vid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&td).unwrap();
        let gif_path = td.join("v.gif");
        let mut encoded = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut encoded);
            let img = RgbaImage::from_pixel(2, 2, Rgba([0u8, 0, 255, 255]));
            enc.encode_frame(image::Frame::new(img)).unwrap();
        }
        std::fs::write(&gif_path, &encoded).unwrap();
        let gif_s = gif_path.to_string_lossy().into_owned();

        let mut cfg = cfg_with_players(2);
        cfg.playback.files_root = Some(gif_path.parent().unwrap().to_path_buf());
        let mut sp = SponsoredPlayback::new(cfg);
        sp.ensure(key(8, 80), video(8, 42));
        sp.on_file_state(&valid_state(42, &gif_s));

        let mut rendered = false;
        for _ in 0..300 {
            if let Some(frame) = sp.try_frame(&key(8, 80)) {
                assert_eq!(
                    frame.width as usize * frame.height as usize * 4,
                    frame.rgba.len()
                );
                rendered = true;
                let _ = sp.try_frame(&key(8, 80));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(rendered, "a real source must render at least one frame");
        assert!(
            !sp.is_failed(&key(8, 80)),
            "natural finish is not a failure"
        );
        assert!(sp.is_renderable(&key(8, 80)), "last frame must be retained");
        let _ = std::fs::remove_dir_all(&td);
    }
}
