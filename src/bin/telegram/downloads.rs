//! Bounded, correlated **download-manager** state for TDLib's file download list.
//!
//! This module is the pure logic slice of the "Downloads" panel: it owns the *state* of
//! TDLib's download list (rows keyed by `file_id`, aggregate totals, paging cursor, and
//! the sequential-mode priority counter), issues the exact correlated TDLib requests, and
//! routes raw replies/updates back into that state. It never touches the session, never
//! draws anything, and never performs the "Save as" copy — the lead sends the
//! [`Command::Send`] JSON via its client, routes raw replies with [`Downloads::on_reply`],
//! calls the mutating methods on UI intent, and performs the actual file copy via
//! [`crate::telegram::document_export`].
//!
//! # What this module owns
//!
//! - **The download list rows**. Each row is keyed by `file_id` (a TDLib `int32`, stored as
//!   `i64`) and carries the message `(chat_id, message_id)`, a media [`DownloadKind`]
//!   derived from the message content, a display name, total `size` and progress
//!   `downloaded_size`, the add/complete unix dates, and the paused flag. The row store is
//!   bounded ([`Config::max_rows`], default 200) and evicts the least-recently-used row on
//!   overflow, so the list can never grow without limit.
//! - **Paged search** over the download list via `searchFileDownloads`. A fresh
//!   [`Downloads::search`] resets the list and fetches the first page (`limit`
//!   [`Config::page_limit`], default 50); [`Downloads::load_more`] fetches the next page
//!   using TDLib's opaque `next_offset`. Each request is exactly correlated by a unique
//!   `fzdl`-prefixed `@extra` token, and the reply is applied only for the matching token
//!   and current auth epoch.
//! - **Aggregate totals** from the `updateFileDownloads` update (total size / count and
//!   downloaded size). These are the only authoritative totals; per-file counts in the
//!   download-list updates are not used for the aggregate.
//! - **The removal confirmation gate.** Removing a file *with* `delete_from_cache` is a
//!   destructive operation, so it is armed first and only fires on a second, explicit
//!   confirmation (fail closed). Removing without deleting from cache goes straight
//!   through.
//! - **Sequential-mode priority assignment.** When enabled, every
//!   [`Downloads::add_to_downloads`] assigns a priority in *increasing* order
//!   (1 → 32, wrapping), so each newly added file is given a higher priority than the one
//!   before it. Because TDLib schedules higher-priority downloads earlier, the most
//!   recently added file is always the next one to be downloaded, which serializes the
//!   download queue around the user's latest additions (one file at a time). Off, a
//!   constant default priority ([`DEFAULT_PRIORITY`]) is used.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation.** Rows change only from TDLib replies/updates: a search
//!   reply replaces/appends rows, and `updateFileAddedToDownloads` /
//!   `updateFileDownload` / `updateFileRemovedFromDownloads` / `updateFile` mutate them.
//!   A pause/remove click never flips local state until the server confirms via an update.
//! * **Exact correlation + epoch discard.** Every `searchFileDownloads` is stamped with a
//!   unique `@extra` under the `fzdl` prefix; a reply is applied only for the matching
//!   token. Clearing the pending request on [`set_auth_ready`](Downloads::set_auth_ready)
//!   / [`set_auth_not_ready`](Downloads::set_auth_not_ready) means any reply that arrives
//!   after an auth/epoch change is dropped rather than resurrecting stale state.
//! * **Bounded.** Rows, the page limit, and the pending/search state are all capped.
//! * **Fail closed.** A `delete_from_cache` removal needs an explicit second confirmation;
//!   a search reply that is an `error` leaves the list as it was (never partially applied).
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! fileDownload file_id:int32 message:message add_date:int32 complete_date:int32
//!     is_paused:Bool = FileDownload;                                         // :4143
//! downloadedFileCounts active_count:int32 paused_count:int32
//!     completed_count:int32 = DownloadedFileCounts;                          // :4149
//! foundFileDownloads total_counts:downloadedFileCounts files:vector<fileDownload>
//!     next_offset:string = FoundFileDownloads;                               // :4155
//! updateFileDownloads total_size:int53 total_count:int32
//!     downloaded_size:int53 = Update;                                        // :12095
//! updateFileAddedToDownloads file_download:fileDownload
//!     counts:downloadedFileCounts = Update;                                  // :12100
//! updateFileDownload file_id:int32 complete_date:int32 is_paused:Bool
//!     counts:downloadedFileCounts = Update;                                  // :12107
//! updateFileRemovedFromDownloads file_id:int32 counts:downloadedFileCounts = Update; // :12112
//! addFileToDownloads file_id:int32 chat_id:int53 message_id:int53
//!     priority:int32 = File;                                                 // :15817
//! toggleDownloadIsPaused file_id:int32 is_paused:Bool = Ok;                 // :15822
//! toggleAllDownloadsArePaused are_paused:Bool = Ok;                         // :15825
//! removeFileFromDownloads file_id:int32 delete_from_cache:Bool = Ok;        // :15828
//! searchFileDownloads query:string only_active:Bool only_completed:Bool
//!     offset:string limit:int32 = FoundFileDownloads;                        // :15842
//! updateFile file:file = Update;                                            // :12077
//! localFile path:string can_be_downloaded:Bool can_be_deleted:Bool
//!     is_downloading_active:Bool is_downloading_completed:Bool
//!     download_offset:int53 downloaded_prefix_size:int53
//!     downloaded_size:int53 = LocalFile;                                     // :325
//! file id:int32 size:int53 expected_size:int53 local:localFile
//!     remote:remoteFile = File;                                              // :346
//! ```
//!
//! `int64`/`int53` ids are accepted as either a JSON number or a JSON string (TDLib may
//! serialize large ids as strings), see [`i64_at`].

use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::document;
use super::lru_map::LruMap;
use super::mini_apps::Epoch;

/// Prefix for every `@extra` token this module generates. The lead routes raw replies
/// whose `@extra` begins with this prefix (or any of the download-list updates) to
/// [`Downloads::on_reply`]. Chosen to be neither a prefix of, nor prefixed by, any other
/// `fz…` tag in the crate (asserted in [`tests::tag_prefixes_do_not_collide`]).
pub const TOKEN_PREFIX: &str = "fzdl";

/// Default cap on held rows (at most this many rows are ever kept; the least-recently-used
/// row is evicted on overflow).
pub const DEFAULT_MAX_ROWS: usize = 200;
/// Default number of files returned per `searchFileDownloads` page.
pub const DEFAULT_PAGE_LIMIT: i32 = 50;
/// Default `addFileToDownloads` priority when sequential mode is off. Higher = scheduled
/// earlier, so a user-initiated add is prioritized.
pub const DEFAULT_PRIORITY: i32 = 32;

/// EMA smoothing factor for the per-file download-rate estimate (0..1).
const RATE_ALPHA: f64 = 0.3;
/// Minimum samples in a run before a speed is shown.
const RATE_MIN_SAMPLES: usize = 2;
/// Minimum wall-clock span (seconds) of a run before a speed is shown.
const RATE_MIN_SPAN_SECS: f64 = 0.5;
/// A gap between consecutive samples longer than this invalidates the rate run.
const RATE_STALE_GAP: Duration = Duration::from_secs(10);

/// Whether `extra` is one of this module's own correlation tokens (a `fzdl` hex token).
#[must_use]
pub fn is_downloads_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// The kind of a downloadable file, derived from the message content. Used both for the
/// client-side type filter and as a row label. A `messageSticker` is treated as a photo
/// (an image), everything unknown falls back to [`DownloadKind::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadKind {
    Photo,
    Video,
    Audio,
    Voice,
    Document,
    Animation,
    Other,
}

impl DownloadKind {
    /// A human-readable label for the kind.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            DownloadKind::Photo => "Photo",
            DownloadKind::Video => "Video",
            DownloadKind::Audio => "Audio",
            DownloadKind::Voice => "Voice",
            DownloadKind::Document => "Document",
            DownloadKind::Animation => "Animation",
            DownloadKind::Other => "File",
        }
    }
}

/// The two download tabs. These map to the `only_active` / `only_completed` flags of
/// `searchFileDownloads` (active includes paused, per the schema).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadTab {
    Active,
    Completed,
}

/// The server-side search filter for the download list. The `kind` filter is **not** a
/// native TDLib search parameter, so it is applied client-side by the UI; the controller
/// only ever sends `query` + `tab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// Which tab (active vs completed) to search; drives `only_active`/`only_completed`.
    pub tab: DownloadTab,
    /// `searchFileDownloads` query string (may be empty for all files).
    pub query: String,
}

/// One row of the download list. This is the authoritative per-file state; the UI never
/// mutates it.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadRow {
    /// TDLib `file.id` (int32), stored as `i64`; the list key.
    pub file_id: i64,
    /// Chat id of the message carrying the file (int53).
    pub chat_id: i64,
    /// Message id of the message carrying the file (int53).
    pub message_id: i64,
    /// Media kind derived from the message content.
    pub kind: DownloadKind,
    /// Human display name (sanitized file name, title, or a kind default).
    pub name: String,
    /// Total file size in bytes (0 if unknown).
    pub size: i64,
    /// Downloaded bytes, from the file's `local.downloaded_size` as reported by TDLib
    /// (via `updateFile` / the message's embedded file).
    pub downloaded_size: i64,
    /// Unix timestamp when the file was added to the download list.
    pub add_date: i64,
    /// Unix timestamp when the download completed; `0` means not completed.
    pub complete_date: i64,
    /// Whether downloading of the file is paused.
    pub is_paused: bool,
    /// The TDLib cache path of the downloaded file, when known.
    pub local_path: Option<String>,
    /// Measured download throughput (bytes/sec), when a stable estimate is available.
    /// Host-side only: never derived from TDLib rows. `None` until at least two samples
    /// spanning 0.5 s have been observed, and after a pause/regression/complete reset.
    pub rate: Option<f64>,
    /// Whether the host may offer an "Open file" affordance for this row. Host-side only:
    /// set by the session from the file path + provenance + privacy gates. `false` for
    /// a not-yet-complete row or a path/failed-gate row.
    pub open_file: bool,
}

impl DownloadRow {
    /// Whether this row is an active (not completed) download. A row is completed iff it
    /// has a non-zero `complete_date`.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        self.complete_date > 0
    }
}

/// A bounded, per-file estimate of download throughput (bytes/sec).
///
/// Pure: every time-dependent decision is injected as an `Instant`, so the estimator is
/// deterministic and unit-testable. A run is seeded by [`RateEstimator::observe`]; the
/// smoothed rate is an exponentially weighted moving average ([`RATE_ALPHA`]) of the
/// instantaneous byte delta between consecutive samples.
///
/// The estimator resets itself (dropping the smoothed rate) when the download is not
/// active or has completed, when the byte count regresses, or when the gap between
/// samples exceeds [`RATE_STALE_GAP`]. A speed is only reported once at least
/// [`RATE_MIN_SAMPLES`] samples span at least [`RATE_MIN_SPAN_SECS`] seconds.
#[derive(Debug, Clone)]
pub struct RateEstimator {
    last_bytes: i64,
    last_time: Option<Instant>,
    first_time: Option<Instant>,
    rate: f64,
    count: usize,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl RateEstimator {
    /// An empty estimator with no recorded run.
    #[must_use]
    pub fn new() -> Self {
        RateEstimator {
            last_bytes: 0,
            last_time: None,
            first_time: None,
            rate: 0.0,
            count: 0,
        }
    }

    /// Feed one sample and update the estimate, applying the fail-closed reset rules.
    ///
    /// `active` and `completed` come from the TDLib `localFile` flags; the estimator
    /// resets (rather than samples) when the download is paused/not active, when the file
    /// has completed, when the byte count regresses, or when the gap since the last
    /// sample is stale (over [`RATE_STALE_GAP`]).
    pub fn observe(&mut self, bytes: i64, active: bool, completed: bool, now: Instant) {
        let Some(last_time) = self.last_time else {
            // No samples yet: seed the run.
            self.reset(bytes, now);
            return;
        };
        let stale = now.duration_since(last_time) > RATE_STALE_GAP;
        let regressed = bytes < self.last_bytes;
        if !active || completed || stale || regressed {
            self.reset(bytes, now);
            return;
        }
        let dt = now.duration_since(last_time).as_secs_f64();
        if dt <= 0.0 {
            // Same instant: keep the anchor, no new contribution.
            self.last_bytes = bytes;
            self.last_time = Some(now);
            return;
        }
        let instantaneous = (bytes - self.last_bytes) as f64 / dt;
        self.rate = RATE_ALPHA * instantaneous.max(0.0) + (1.0 - RATE_ALPHA) * self.rate;
        self.last_bytes = bytes;
        self.last_time = Some(now);
        self.count += 1;
    }

    /// Begin a fresh run anchored at `now` with `bytes`, dropping any prior rate. The
    /// anchoring observation itself is the first sample of the run (it provides the
    /// baseline from which the first inter-sample delta is measured), so a subsequent
    /// delta is the second sample.
    pub fn reset(&mut self, bytes: i64, now: Instant) {
        self.last_bytes = bytes;
        self.last_time = Some(now);
        self.first_time = Some(now);
        self.rate = 0.0;
        self.count = 1;
    }

    /// The smoothed throughput (bytes/sec), or `None` until a run is long enough.
    #[must_use]
    pub fn rate(&self) -> Option<f64> {
        if self.count < RATE_MIN_SAMPLES {
            return None;
        }
        let (Some(first), Some(last)) = (self.first_time, self.last_time) else {
            return None;
        };
        let span = last.duration_since(first).as_secs_f64();
        if span < RATE_MIN_SPAN_SECS {
            return None;
        }
        if self.rate <= 0.0 {
            return None;
        }
        Some(self.rate)
    }

    /// The remaining download time (a `Duration`), when it can be estimated: only when
    /// the expected total size is known (`> 0`), the rate is available and positive, and
    /// bytes remain. `None` otherwise. The panel computes its own ETA from the row's rate
    /// and byte counts, so this convenience method is kept as a tested pure helper.
    #[must_use]
    #[allow(dead_code)]
    pub fn eta(&self, expected_size: i64) -> Option<Duration> {
        if expected_size <= 0 {
            return None;
        }
        let rate = self.rate()?;
        let remaining = (expected_size - self.last_bytes).max(0) as f64;
        if remaining <= 0.0 {
            return None;
        }
        Some(Duration::from_secs_f64(remaining / rate))
    }
}

/// Aggregate totals of the download list, from `updateFileDownloads` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadTotals {
    /// Total size of files in the download list, in bytes.
    pub total_size: i64,
    /// Total number of files in the download list.
    pub total_count: i64,
    /// Total downloaded size of files in the download list, in bytes.
    pub downloaded_size: i64,
}

/// Configuration for the controller. All values are permissive safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of rows held; the least-recently-used row is evicted on overflow.
    pub max_rows: usize,
    /// Number of files requested per `searchFileDownloads` page.
    pub page_limit: i32,
    /// Default `addFileToDownloads` priority when sequential mode is off (1-32).
    pub default_priority: i32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_rows: DEFAULT_MAX_ROWS,
            page_limit: DEFAULT_PAGE_LIMIT,
            default_priority: DEFAULT_PRIORITY.clamp(1, 32),
        }
    }
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim (`searchFileDownloads` /
    /// `addFileToDownloads` / `toggleDownloadIsPaused` /
    /// `toggleAllDownloadsArePaused` / `removeFileFromDownloads`).
    Send(String),
}

/// A pending, not-yet-correlated `searchFileDownloads` request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    kind: PendingKind,
}

/// Whether a correlated search reply starts a fresh list or appends the next page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    FirstPage,
    NextPage,
}

/// The download-manager controller. The lead owns it, advances auth via
/// [`set_auth_ready`](Downloads::set_auth_ready)/[`set_auth_not_ready`](Downloads::set_auth_not_ready),
/// issues searches via [`search`](Downloads::search)/[`load_more`](Downloads::load_more) and
/// mutations via the `add_*`/`toggle_*`/`request_remove` methods, routes raw replies via
/// [`on_reply`](Downloads::on_reply), and reads state through the `rows`/`totals`/… getters
/// to build a UI snapshot.
pub struct Downloads {
    cfg: Config,
    ready: bool,
    epoch: Epoch,
    rows: LruMap<i64, DownloadRow>,
    /// Per-file throughput estimators, keyed by `file_id`. Bounded by the row cap.
    rates: HashMap<i64, RateEstimator>,
    applied: Option<Filter>,
    next_offset: Option<String>,
    totals: Option<DownloadTotals>,
    pending: Option<Pending>,
    next_token: u64,
    remove_pending: Option<i64>,
    sequential_mode: bool,
    next_priority: i32,
}

impl Default for Downloads {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Downloads {
    /// Builds a controller with the given configuration.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        let max_rows = cfg.max_rows.max(1);
        Downloads {
            cfg,
            ready: false,
            epoch: Epoch(0),
            rows: LruMap::new(max_rows),
            rates: HashMap::new(),
            applied: None,
            next_offset: None,
            totals: None,
            pending: None,
            next_token: 0,
            remove_pending: None,
            sequential_mode: false,
            next_priority: 1,
        }
    }

    // --------------------------------------------------------------- lifecycle

    /// Mark auth as not ready: drop the whole download-list state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.rows.clear();
        self.rates.clear();
        self.applied = None;
        self.next_offset = None;
        self.totals = None;
        self.pending = None;
        self.remove_pending = None;
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior download-list state is
    /// discarded; a reply from before the reset is dropped.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.rows.clear();
        self.rates.clear();
        self.applied = None;
        self.next_offset = None;
        self.totals = None;
        self.pending = None;
        self.remove_pending = None;
        Vec::new()
    }

    /// Whether auth is ready (and search/mutations are meaningful).
    #[cfg_attr(not(test), allow(dead_code))] // used by the session auth-reset test.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    // ------------------------------------------------------------------ search

    /// Start a fresh search over the download list for `filter` (first page). Replaces any
    /// existing rows with the first page of results once the reply arrives. Returns the
    /// correlated `searchFileDownloads` to send, or nothing when not ready.
    pub fn search(&mut self, filter: Filter) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.applied = Some(filter.clone());
        self.rows.clear();
        self.next_offset = None;
        let token = self.fresh_token();
        self.pending = Some(Pending {
            token: token.clone(),
            kind: PendingKind::FirstPage,
        });
        vec![Command::Send(search_json(
            &token,
            &filter,
            "",
            self.cfg.page_limit,
        ))]
    }

    /// Fetch the next page using TDLib's current `next_offset`. Returns nothing when there
    /// are no more results, when not ready, or when no search has been issued yet.
    pub fn load_more(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let Some(applied) = self.applied.clone() else {
            return Vec::new();
        };
        let Some(offset) = self.next_offset.clone().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let token = self.fresh_token();
        self.pending = Some(Pending {
            token: token.clone(),
            kind: PendingKind::NextPage,
        });
        vec![Command::Send(search_json(
            &token,
            &applied,
            &offset,
            self.cfg.page_limit,
        ))]
    }

    // ---------------------------------------------------------------- mutations

    /// Add a file to the download list.
    ///
    /// In sequential mode the priority is assigned in *increasing* order (starting at 1,
    /// wrapping to 1 after 32), so each new file is given a higher priority than the one
    /// before it; TDLib downloads higher-priority files earlier, so the most recently added
    /// file is always downloaded first, which serializes the queue one-at-a-time around the
    /// newest additions. Off, [`Config::default_priority`] is used.
    #[cfg_attr(not(test), allow(dead_code))] // host "add to downloads" entry point; covered by unit tests.
    pub fn add_to_downloads(
        &mut self,
        file_id: i64,
        chat_id: i64,
        message_id: i64,
    ) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let priority = if self.sequential_mode {
            let p = self.next_priority;
            self.next_priority = if p >= 32 { 1 } else { p + 1 };
            p
        } else {
            self.cfg.default_priority
        };
        let token = self.fresh_token();
        vec![Command::Send(
            json!({
                "@type": "addFileToDownloads",
                "@extra": token,
                "file_id": file_id,
                "chat_id": chat_id,
                "message_id": message_id,
                "priority": priority,
            })
            .to_string(),
        )]
    }

    /// Set the paused state of a single download.
    pub fn toggle_paused(&mut self, file_id: i64, is_paused: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let token = self.fresh_token();
        vec![Command::Send(
            json!({
                "@type": "toggleDownloadIsPaused",
                "@extra": token,
                "file_id": file_id,
                "is_paused": is_paused,
            })
            .to_string(),
        )]
    }

    /// Pause / resume every download in the list.
    pub fn toggle_all_paused(&mut self, are_paused: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let token = self.fresh_token();
        vec![Command::Send(
            json!({
                "@type": "toggleAllDownloadsArePaused",
                "@extra": token,
                "are_paused": are_paused,
            })
            .to_string(),
        )]
    }

    /// Request removal of a file from the download list.
    ///
    /// `delete_from_cache == false` is non-destructive and goes straight through. With
    /// `delete_from_cache == true` the removal is destructive, so it is **armed** first:
    /// the first call for a `file_id` records it as pending (returning no command), and a
    /// second call for the *same* `file_id` confirms the removal and emits the
    /// `removeFileFromDownloads` request. Arming a different file replaces the pending one.
    /// This is fail-closed: nothing is deleted from cache without an explicit confirm.
    pub fn request_remove(&mut self, file_id: i64, delete_from_cache: bool) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if delete_from_cache {
            if self.remove_pending == Some(file_id) {
                self.remove_pending = None;
                vec![Command::Send(remove_json(
                    &self.fresh_token(),
                    file_id,
                    true,
                ))]
            } else {
                self.remove_pending = Some(file_id);
                Vec::new()
            }
        } else {
            self.remove_pending = None;
            vec![Command::Send(remove_json(
                &self.fresh_token(),
                file_id,
                false,
            ))]
        }
    }

    /// Cancel a pending destructive-removal confirmation (does nothing to the list).
    pub fn cancel_remove(&mut self) -> Vec<Command> {
        self.remove_pending = None;
        Vec::new()
    }

    /// Toggle sequential-mode priority assignment.
    pub fn set_sequential_mode(&mut self, enabled: bool) {
        self.sequential_mode = enabled;
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply/update into the download-list state. Applies only when auth
    /// is ready; a search reply is applied only for the matching `fzdl` token. Any
    /// `searchFileDownloads` reply with a foreign/stale token is discarded, and an `error`
    /// search reply leaves the list as it was.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        self.on_reply_at(raw, Instant::now())
    }

    /// Route a raw reply, injecting the observation time for the rate estimator.
    ///
    /// The exported [`on_reply`](Self::on_reply) uses `Instant::now()`; tests can call
    /// this form directly for deterministic timing. All other behavior is identical.
    pub fn on_reply_at(&mut self, raw: &str, now: Instant) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        match type_str(&v).unwrap_or("") {
            "updateFileDownloads" => {
                self.apply_update_file_downloads(&v);
            }
            "updateFileAddedToDownloads" => {
                self.apply_update_file_added(&v);
            }
            "updateFileDownload" => {
                self.apply_update_file_download(&v, now);
            }
            "updateFileRemovedFromDownloads" => {
                self.apply_update_file_removed(&v);
            }
            "updateFile" => {
                self.apply_update_file(&v, now);
            }
            _ => self.apply_correlated(&v),
        }
        self.bound_rates();
        Vec::new()
    }

    /// Apply a `foundFileDownloads` search reply, only for the currently stored token.
    fn apply_correlated(&mut self, v: &Value) {
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return;
        };
        if !is_downloads_extra(extra) {
            return;
        }
        let Some(pending) = self.pending.clone() else {
            return;
        };
        if pending.token != extra {
            return; // a newer search replaced this token; drop the stale reply
        }
        if type_str(v) == Some("foundFileDownloads") {
            self.apply_found(v, pending);
        } else {
            // A TDLib `error` for the search leaves the list as it is (fail closed).
            self.pending = None;
        }
    }

    /// Apply a `foundFileDownloads` reply: replace the list on a first page, append on a
    /// next page; update the paging cursor.
    fn apply_found(&mut self, v: &Value, pending: Pending) {
        let files = v
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match pending.kind {
            PendingKind::FirstPage => {
                self.rows.clear();
                self.rows_from(files);
            }
            PendingKind::NextPage => self.rows_from(files),
        }
        self.next_offset = v
            .get("next_offset")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        self.pending = None;
    }

    /// Insert parsed rows (ignoring unparseable ones). The LRU bound evicts the oldest
    /// untouched row if the list grows past [`Config::max_rows`].
    fn rows_from(&mut self, files: Vec<Value>) {
        for file in &files {
            if let Some(row) = parse_file_download(file) {
                self.rows.insert(row.file_id, row);
            }
        }
    }

    fn apply_update_file_downloads(&mut self, v: &Value) {
        let total_size = i64_at(v, "total_size").unwrap_or(0);
        let total_count = i64_at(v, "total_count").unwrap_or(0);
        let downloaded_size = i64_at(v, "downloaded_size").unwrap_or(0);
        self.totals = Some(DownloadTotals {
            total_size,
            total_count,
            downloaded_size,
        });
    }

    fn apply_update_file_added(&mut self, v: &Value) {
        let Some(fd) = v.get("file_download") else {
            return;
        };
        if let Some(row) = parse_file_download(fd) {
            self.rows.insert(row.file_id, row);
        }
    }

    fn apply_update_file_download(&mut self, v: &Value, now: Instant) {
        let Some(file_id) = i64_at(v, "file_id") else {
            return;
        };
        let complete_date = i64_at(v, "complete_date").unwrap_or(0);
        let is_paused = bool_at(v, "is_paused");
        if let Some(row) = self.rows.get_mut(&file_id) {
            row.complete_date = complete_date;
            row.is_paused = is_paused;
            if complete_date > 0 {
                // A completed download holds every byte, and no further rate applies.
                row.downloaded_size = row.size;
                if let Some(est) = self.rates.get_mut(&file_id) {
                    est.reset(row.downloaded_size, now);
                }
            }
        }
    }

    fn apply_update_file_removed(&mut self, v: &Value) {
        if let Some(file_id) = i64_at(v, "file_id") {
            self.rows.remove(&file_id);
            self.rates.remove(&file_id);
            if self.remove_pending == Some(file_id) {
                self.remove_pending = None;
            }
        }
    }

    fn apply_update_file(&mut self, v: &Value, now: Instant) {
        let Some(file) = v.get("file") else {
            return;
        };
        let Some(file_id) = i64_at(file, "id") else {
            return;
        };
        // A deferred feed: the mutable `row` borrow must end before `feed_rate` (which
        // needs `&mut self`) can run.
        let mut feed: Option<(i64, i64, bool, bool, Instant)> = None;
        if let Some(row) = self.rows.get_mut(&file_id) {
            if let Some(size) = i64_at(file, "size") {
                row.size = size;
            }
            if let Some(local) = file.get("local") {
                if let Some(ds) = i64_at(local, "downloaded_size") {
                    row.downloaded_size = ds;
                }
                if let Some(path) = str_at(local, "path").filter(|p| !p.is_empty()) {
                    row.local_path = Some(path.to_string());
                }
                // Feed the per-file throughput estimator so the panel can show speed/ETA.
                let active = bool_at(local, "is_downloading_active");
                let completed = bool_at(local, "is_downloading_completed");
                feed = Some((file_id, row.downloaded_size, active, completed, now));
            }
        }
        if let Some((file_id, bytes, active, completed, now)) = feed {
            self.feed_rate(file_id, bytes, active, completed, now);
        }
    }

    /// Feed the rate estimator for `file_id`. The estimator applies its own fail-closed
    /// reset rules; the controller only relays the TDLib local-file activity flags.
    fn feed_rate(&mut self, file_id: i64, bytes: i64, active: bool, completed: bool, now: Instant) {
        self.rates
            .entry(file_id)
            .or_default()
            .observe(bytes, active, completed, now);
    }

    /// Drop estimator entries for rows that are no longer tracked, so the estimator map
    /// never exceeds the row cap.
    fn bound_rates(&mut self) {
        if self.rates.len() <= self.cfg.max_rows {
            return;
        }
        self.rates.retain(|id, _| self.rows.contains_key(id));
    }

    // ------------------------------------------------------------------ getters

    /// The current rows, newest first (by add date, then file id, descending). This is a
    /// *snapshot clone* for building a UI view.
    #[must_use]
    pub fn rows(&self) -> Vec<DownloadRow> {
        let mut out: Vec<DownloadRow> = self
            .rows
            .iter()
            .map(|(_, r)| {
                let mut row = r.clone();
                row.rate = self.rates.get(&row.file_id).and_then(RateEstimator::rate);
                row
            })
            .collect();
        out.sort_by(|a, b| {
            b.add_date
                .cmp(&a.add_date)
                .then_with(|| b.file_id.cmp(&a.file_id))
        });
        out
    }

    /// The row for `file_id`, if tracked.
    #[must_use]
    pub fn row(&self, file_id: i64) -> Option<&DownloadRow> {
        // `LruMap::get` touches recency (and needs `&mut`); a read-only probe iterates
        // instead. Rows are capped small, so this is cheap.
        self.rows
            .iter()
            .find(|(k, _)| **k == file_id)
            .map(|(_, r)| r)
    }

    /// The aggregate totals (from `updateFileDownloads`), if it has arrived.
    #[must_use]
    pub fn totals(&self) -> Option<DownloadTotals> {
        self.totals
    }

    /// Whether another page of results remains (a non-empty `next_offset`).
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.next_offset.is_some()
    }

    /// The file id whose destructive removal is awaiting confirmation, if any.
    #[must_use]
    pub fn remove_pending(&self) -> Option<i64> {
        self.remove_pending
    }

    /// Whether sequential-mode priority assignment is enabled.
    #[must_use]
    pub fn sequential_mode(&self) -> bool {
        self.sequential_mode
    }

    /// The number of rows currently held (diagnostics/bounding).
    #[cfg(test)]
    fn row_count(&self) -> usize {
        self.rows.len()
    }

    // --------------------------------------------------------------- internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

// ------------------------------------------------------------- json/tl helpers

/// Build a correlated `searchFileDownloads` request.
fn search_json(token: &str, filter: &Filter, offset: &str, limit: i32) -> String {
    json!({
        "@type": "searchFileDownloads",
        "@extra": token,
        "query": filter.query,
        "only_active": filter.tab == DownloadTab::Active,
        "only_completed": filter.tab == DownloadTab::Completed,
        "offset": offset,
        "limit": limit,
    })
    .to_string()
}

/// Build a correlated `removeFileFromDownloads` request.
fn remove_json(token: &str, file_id: i64, delete_from_cache: bool) -> String {
    json!({
        "@type": "removeFileFromDownloads",
        "@extra": token,
        "file_id": file_id,
        "delete_from_cache": delete_from_cache,
    })
    .to_string()
}

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// `int53`/`int64` field that TDLib may serialize as a JSON number or a JSON string.
fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Parse a `fileDownload` object into a row. Returns `None` when it is not a fileDownload or
/// its message/file cannot be read.
fn parse_file_download(v: &Value) -> Option<DownloadRow> {
    if type_str(v) != Some("fileDownload") {
        return None;
    }
    let file_id = positive_i64_at(v, "file_id")?;
    let message = v.get("message")?;
    let info = content_info(message);
    Some(DownloadRow {
        file_id,
        chat_id: i64_at(message, "chat_id").unwrap_or(0),
        message_id: i64_at(message, "id").unwrap_or(0),
        kind: info.kind,
        name: info.name,
        size: info.size,
        downloaded_size: info.downloaded_size,
        add_date: i64_at(v, "add_date").unwrap_or(0),
        complete_date: i64_at(v, "complete_date").unwrap_or(0),
        is_paused: bool_at(v, "is_paused"),
        local_path: info.local_path,
        rate: None,
        open_file: false,
    })
}

fn positive_i64_at(v: &Value, key: &str) -> Option<i64> {
    i64_at(v, key).filter(|x| *x > 0)
}

/// Extracted identity/size from a message's content.
struct ContentInfo {
    kind: DownloadKind,
    name: String,
    size: i64,
    downloaded_size: i64,
    local_path: Option<String>,
}

impl ContentInfo {
    fn empty() -> Self {
        ContentInfo {
            kind: DownloadKind::Other,
            name: "File".to_string(),
            size: 0,
            downloaded_size: 0,
            local_path: None,
        }
    }
}

/// Derive content identity from a TDLib `message` object. Unknown content yields
/// [`DownloadKind::Other`]; the name is a sanitized file name, title, caption, or kind
/// default; size/downloaded size/path come from the message's embedded primary file.
fn content_info(message: &Value) -> ContentInfo {
    let content = message.get("content");
    let ty = content
        .and_then(|c| c.get("@type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut info = ContentInfo::empty();
    match ty {
        "messagePhoto" => {
            info.kind = DownloadKind::Photo;
            info.name = caption_or(content, "Photo");
            if let Some(f) = largest_photo_file(content) {
                fill_file(&mut info, f);
            }
        }
        "messageVideo" => {
            info.kind = DownloadKind::Video;
            info.name = path_name_or(content, "/video/file_name", "Video");
            if let Some(f) = pointer(content, "/video/video") {
                fill_file(&mut info, f);
            }
        }
        "messageAudio" => {
            info.kind = DownloadKind::Audio;
            info.name = audio_name(content);
            if let Some(f) = pointer(content, "/audio/audio") {
                fill_file(&mut info, f);
            }
        }
        "messageVoiceNote" => {
            info.kind = DownloadKind::Voice;
            info.name = "Voice note".to_string();
            if let Some(f) = pointer(content, "/voice_note/voice") {
                fill_file(&mut info, f);
            }
        }
        "messageDocument" => {
            info.kind = DownloadKind::Document;
            info.name = document_name(content);
            if let Some(f) = pointer(content, "/document/document") {
                fill_file(&mut info, f);
            }
        }
        "messageAnimation" => {
            info.kind = DownloadKind::Animation;
            info.name = path_name_or(content, "/animation/file_name", "Animation");
            if let Some(f) = pointer(content, "/animation/animation") {
                fill_file(&mut info, f);
            }
        }
        "messageSticker" => {
            info.kind = DownloadKind::Photo;
            info.name = path_name_or(content, "/sticker/emoji", "Sticker");
            if let Some(f) = pointer(content, "/sticker/sticker") {
                fill_file(&mut info, f);
            }
        }
        _ => {
            info.kind = DownloadKind::Other;
            info.name = other_name(content);
        }
    }
    info
}

/// Read size/downloaded size/local path from a `file` object into an [`ContentInfo`].
fn fill_file(info: &mut ContentInfo, file: &Value) {
    if type_str(file) != Some("file") {
        return;
    }
    if let Some(size) = i64_at(file, "size") {
        info.size = size;
    }
    if let Some(local) = file.get("local") {
        if let Some(ds) = i64_at(local, "downloaded_size") {
            info.downloaded_size = ds;
        }
        if let Some(path) = str_at(local, "path").filter(|p| !p.is_empty()) {
            info.local_path = Some(path.to_string());
        }
    }
}

/// The largest photo `file` among a photo's `sizes` (the same file TDLib tracks for the
/// download list), or `None` if the photo has no readable sizes. Sizes live at
/// `/photo/sizes` (see the `messagePhoto`/`photo` schema).
fn largest_photo_file(content: Option<&Value>) -> Option<&Value> {
    let arr = pointer(content, "/photo/sizes")?.as_array()?;
    let mut best: Option<&Value> = None;
    let mut best_size = -1i64;
    for size in arr {
        let Some(photo) = size.get("photo") else {
            continue;
        };
        let sz = i64_at(photo, "size").unwrap_or(0);
        if sz > best_size {
            best_size = sz;
            best = Some(photo);
        }
    }
    best
}

fn pointer<'a>(content: Option<&'a Value>, path: &str) -> Option<&'a Value> {
    content?.pointer(path)
}

fn caption_or(content: Option<&Value>, default: &str) -> String {
    pointer(content, "/caption/text")
        .and_then(Value::as_str)
        .map(|s| truncate(s.trim(), 120))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// A display name for an unrecognized content kind: prefer a caption, then the message
/// text (e.g. a `messageText`), and finally a generic "File" fallback.
fn other_name(content: Option<&Value>) -> String {
    if let Some(s) = pointer(content, "/caption/text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate(s, 120);
    }
    if let Some(s) = pointer(content, "/text/text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate(s, 120);
    }
    "File".to_string()
}

fn path_name_or(content: Option<&Value>, path: &str, default: &str) -> String {
    pointer(content, path)
        .and_then(Value::as_str)
        .map(document::sanitize_basename)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn audio_name(content: Option<&Value>) -> String {
    let title = pointer(content, "/audio/title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let file = pointer(content, "/audio/file_name")
        .and_then(Value::as_str)
        .map(document::sanitize_basename)
        .filter(|s| !s.is_empty());
    let performer = pointer(content, "/audio/performer")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(title) = title {
        match performer {
            Some(p) if !p.is_empty() => truncate(&format!("{title} — {p}"), 120),
            _ => truncate(&title, 120),
        }
    } else {
        file.unwrap_or_else(|| "Audio".to_string())
    }
}

fn document_name(content: Option<&Value>) -> String {
    let doc = pointer(content, "/document");
    document::suggested_basename(doc.unwrap_or(&Value::Null))
        .unwrap_or_else(|| "Document".to_string())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> Downloads {
        Downloads::new(Config::default())
    }

    fn ready(c: &mut Downloads) {
        c.set_auth_ready();
    }

    fn extra_of(cmds: &[Command]) -> String {
        cmds.iter()
            .find_map(|c| match c {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .expect("request must be correlated with an @extra")
    }

    /// The raw TDLib JSON of the first [`Command::Send`].
    fn raw_first(cmds: &[Command]) -> &str {
        match &cmds[0] {
            Command::Send(s) => s,
        }
    }

    fn found_reply(extra: &str, files: Vec<Value>, next_offset: &str) -> String {
        json!({
            "@type": "foundFileDownloads",
            "@extra": extra,
            "total_counts": {"@type": "downloadedFileCounts", "active_count": 1, "paused_count": 0, "completed_count": 0},
            "files": files,
            "next_offset": next_offset,
        })
        .to_string()
    }

    fn file_download(
        file_id: i64,
        chat_id: i64,
        message_id: i64,
        add_date: i64,
        ty: &str,
    ) -> Value {
        // Build content based on the requested kind.
        let content = match ty {
            "photo" => json!({ "@type": "messagePhoto",
                "photo": {"@type": "photo", "sizes": [
                    {"@type": "photoSize", "photo": {"@type": "file", "id": file_id, "size": 1000, "local": {"@type": "localFile", "path": "/tmp/p.jpg", "downloaded_size": 100}}},
                ]},
                "caption": {"@type": "formattedText", "text": "A view"} }),
            "video" => json!({ "@type": "messageVideo",
                "video": {"@type": "video", "file_name": "clip.mkv",
                    "video": {"@type": "file", "id": file_id, "size": 2000, "local": {"@type": "localFile", "path": "/tmp/clip.mkv", "downloaded_size": 200}}} }),
            "audio" => json!({ "@type": "messageAudio",
                "audio": {"@type": "audio", "title": "Song", "performer": "Band",
                    "audio": {"@type": "file", "id": file_id, "size": 3000, "local": {"@type": "localFile", "path": "/tmp/song.mp3", "downloaded_size": 300}}} }),
            "voice" => json!({ "@type": "messageVoiceNote",
                "voice_note": {"@type": "voiceNote", "voice": {"@type": "file", "id": file_id, "size": 4000, "local": {"@type": "localFile", "path": "/tmp/voice.ogg", "downloaded_size": 400}}} }),
            "document" => json!({ "@type": "messageDocument",
                "document": {"@type": "document", "file_name": "report.pdf", "mime_type": "application/pdf",
                    "document": {"@type": "file", "id": file_id, "size": 5000, "local": {"@type": "localFile", "path": "/tmp/report.pdf", "downloaded_size": 500}}} }),
            "animation" => json!({ "@type": "messageAnimation",
                "animation": {"@type": "animation", "file_name": "gif.gif",
                    "animation": {"@type": "file", "id": file_id, "size": 6000, "local": {"@type": "localFile", "path": "/tmp/gif.gif", "downloaded_size": 600}}} }),
            _ => {
                json!({ "@type": "messageText", "text": {"@type": "formattedText", "text": "hi"} })
            }
        };
        json!({
            "@type": "fileDownload",
            "file_id": file_id,
            "message": {"@type": "message", "id": message_id, "chat_id": chat_id, "content": content},
            "add_date": add_date,
            "complete_date": 0,
            "is_paused": false,
        })
    }

    // ----------------------------------------------------------- prefix hygiene

    #[test]
    fn tag_prefixes_do_not_collide() {
        let existing: &[&str] = &[
            "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp",
            "fzci", "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzib", "fzkb", "fzma", "fzcl", "fzcm",
            "fzcf", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw", "fzx", "fzce", "fztg", "fzra",
            "fzbr", "fzdt", "fzdl", /* self */
            "fzbm", "fzpo", "fzcd",
        ];
        assert!(
            !is_tag_conflicted(TOKEN_PREFIX, &existing[..existing.len() - 1]),
            "{TOKEN_PREFIX} collides with an existing lane"
        );
    }

    fn is_tag_conflicted(tag: &str, known: &[&str]) -> bool {
        known
            .iter()
            .any(|k| *k != tag && (k.starts_with(tag) || tag.starts_with(k)))
    }

    #[test]
    fn extra_prefix_matches_only_fzdl_hex_tokens() {
        assert!(is_downloads_extra("fzdl0"));
        assert!(is_downloads_extra("fzdla"));
        assert!(!is_downloads_extra("fzdl"));
        assert!(!is_downloads_extra("fzdt0"));
        assert!(!is_downloads_extra("fzds0"));
        assert!(!is_downloads_extra("fzdlx")); // non-hex tail
    }

    // ------------------------------------------------------------------- search

    #[test]
    fn search_issues_correlated_first_page_and_clears_old_rows() {
        let mut c = controller();
        ready(&mut c);
        // Seed a stale row via a reply, then re-search.
        let cmds = c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        });
        let extra = extra_of(&cmds);
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(7, 1, 2, 100, "photo")],
            "",
        ));
        assert_eq!(c.row_count(), 1);

        let cmds2 = c.search(Filter {
            tab: DownloadTab::Active,
            query: "x".to_string(),
        });
        let extra2 = extra_of(&cmds2);
        let v: Value = serde_json::from_str(raw_first(&cmds2)).unwrap();
        assert_eq!(v["@type"], "searchFileDownloads");
        assert_eq!(v["query"], "x");
        assert_eq!(v["only_active"], true);
        assert_eq!(v["only_completed"], false);
        assert_eq!(v["offset"], "");
        assert_eq!(v["limit"], 50);
        assert!(is_downloads_extra(&extra2));

        // The old rows were cleared when the fresh search was issued.
        assert_eq!(c.row_count(), 0);
    }

    #[test]
    fn completed_tab_sets_only_completed() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.search(Filter {
            tab: DownloadTab::Completed,
            query: "q".to_string(),
        });
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["only_active"], false);
        assert_eq!(v["only_completed"], true);
    }

    #[test]
    fn search_reply_populates_rows_and_has_more() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        });
        let extra = extra_of(&cmds);
        let reply = found_reply(&extra, vec![file_download(7, 1, 2, 100, "photo")], "abc123");
        assert!(c.on_reply(&reply).is_empty());
        let rows = c.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_id, 7);
        assert_eq!(rows[0].chat_id, 1);
        assert_eq!(rows[0].message_id, 2);
        assert_eq!(rows[0].kind, DownloadKind::Photo);
        assert_eq!(rows[0].name, "A view");
        assert_eq!(rows[0].size, 1000);
        assert_eq!(rows[0].downloaded_size, 100);
        assert_eq!(rows[0].add_date, 100);
        assert!(c.has_more());
        assert_eq!(
            c.totals(),
            None,
            "totals come from updateFileDownloads only"
        );
    }

    #[test]
    fn load_more_uses_next_offset_and_appends() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        }));
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(7, 1, 2, 100, "photo")],
            "off-1",
        ));
        assert_eq!(c.row_count(), 1);
        let more = c.load_more();
        let v: Value = serde_json::from_str(raw_first(&more)).unwrap();
        assert_eq!(v["offset"], "off-1");
        assert_eq!(v["query"], "");
        // Reply appends.
        let extra2 = extra_of(&more);
        c.on_reply(&found_reply(
            &extra2,
            vec![file_download(8, 1, 3, 101, "video")],
            "",
        ));
        assert_eq!(c.row_count(), 2);
        assert!(!c.has_more());
    }

    #[test]
    fn load_more_returns_nothing_when_no_more_or_no_search() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.load_more().is_empty(), "no search yet");
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        }));
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(7, 1, 2, 100, "photo")],
            "",
        ));
        assert!(c.load_more().is_empty(), "empty next_offset");
    }

    #[test]
    fn stale_token_reply_is_dropped() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        });
        let extra = extra_of(&cmds);
        // A reply under a token that was replaced (a new search) is dropped.
        let cmds2 = c.search(Filter {
            tab: DownloadTab::Active,
            query: "new".to_string(),
        });
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(7, 1, 2, 100, "photo")],
            "",
        ));
        assert_eq!(c.row_count(), 0, "stale reply must not resurrect rows");
        assert!(!c.has_more());
        // The genuine reply for the latest token applies.
        let extra2 = extra_of(&cmds2);
        c.on_reply(&found_reply(
            &extra2,
            vec![file_download(9, 1, 4, 102, "photo")],
            "",
        ));
        assert_eq!(c.row_count(), 1);
    }

    #[test]
    fn error_search_reply_leaves_list_unchanged() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        }));
        let err = json!({"@type":"error","@extra":extra,"code":400,"message":"raw"}).to_string();
        assert!(c.on_reply(&err).is_empty());
        assert!(c.row_count() == 0);
    }

    #[test]
    fn rows_are_bounded_oldest_dropped() {
        let mut c = controller();
        ready(&mut c);
        let mut files = Vec::new();
        for i in 0..(DEFAULT_MAX_ROWS + 5) {
            files.push(file_download(i as i64 + 1, 1, i as i64, i as i64, "photo"));
        }
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: String::new(),
        }));
        c.on_reply(&found_reply(&extra, files, ""));
        assert!(
            c.row_count() <= DEFAULT_MAX_ROWS,
            "must not exceed the row cap"
        );
        // The very first inserted file (lowest add_date) is the LRU and dropped first.
        assert!(c.row(1).is_none(), "oldest (LRU) row must be evicted");
    }

    // -------------------------------------------------------------- mutations

    #[test]
    fn add_to_downloads_sends_file_chat_message_and_priority() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.add_to_downloads(7, 1, 2);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "addFileToDownloads");
        assert_eq!(v["file_id"], 7);
        assert_eq!(v["chat_id"], 1);
        assert_eq!(v["message_id"], 2);
        assert_eq!(v["priority"], DEFAULT_PRIORITY);
        assert!(is_downloads_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn sequential_mode_assigns_increasing_priorities() {
        let mut c = controller();
        ready(&mut c);
        c.set_sequential_mode(true);
        let p1 = priority_of(&c.add_to_downloads(1, 1, 1));
        let p2 = priority_of(&c.add_to_downloads(2, 1, 2));
        let p3 = priority_of(&c.add_to_downloads(3, 1, 3));
        assert_eq!((p1, p2, p3), (1, 2, 3), "priorities must increase");
    }

    fn priority_of(cmds: &[Command]) -> i64 {
        serde_json::from_str::<Value>(raw_first(cmds)).unwrap()["priority"]
            .as_i64()
            .unwrap()
    }

    #[test]
    fn sequential_mode_wraps_after_32() {
        let mut c = controller();
        ready(&mut c);
        c.set_sequential_mode(true);
        let mut seen = Vec::new();
        for i in 0..33 {
            seen.push(priority_of(&c.add_to_downloads(i, 1, i)));
        }
        assert_eq!(seen[0], 1);
        assert_eq!(seen[31], 32);
        assert_eq!(seen[32], 1, "wraps back to 1 after 32");
    }

    #[test]
    fn toggle_and_toggle_all_paused_requests() {
        let mut c = controller();
        ready(&mut c);
        let v: Value = serde_json::from_str(raw_first(&c.toggle_paused(7, true))).unwrap();
        assert_eq!(v["@type"], "toggleDownloadIsPaused");
        assert_eq!(v["file_id"], 7);
        assert_eq!(v["is_paused"], true);

        let v2: Value = serde_json::from_str(raw_first(&c.toggle_all_paused(true))).unwrap();
        assert_eq!(v2["@type"], "toggleAllDownloadsArePaused");
        assert_eq!(v2["are_paused"], true);
        let v3: Value = serde_json::from_str(raw_first(&c.toggle_all_paused(false))).unwrap();
        assert_eq!(v3["are_paused"], false);
    }

    #[test]
    fn remove_without_cache_deletion_goes_direct() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.request_remove(7, false);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "removeFileFromDownloads");
        assert_eq!(v["file_id"], 7);
        assert_eq!(v["delete_from_cache"], false);
        assert_eq!(c.remove_pending(), None);
    }

    #[test]
    fn remove_with_cache_deletion_is_armed_then_confirmed() {
        let mut c = controller();
        ready(&mut c);
        // First call arms and sends nothing.
        let cmds = c.request_remove(7, true);
        assert!(cmds.is_empty(), "destructive removal must be armed first");
        assert_eq!(c.remove_pending(), Some(7));
        // Second call for the same file confirms.
        let cmds = c.request_remove(7, true);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "removeFileFromDownloads");
        assert_eq!(v["delete_from_cache"], true);
        assert_eq!(c.remove_pending(), None);
    }

    #[test]
    fn remove_confirm_is_fail_closed_without_a_second_click() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.request_remove(7, true).is_empty());
        // Not confirmed -> still pending, no command.
        assert_eq!(c.remove_pending(), Some(7));
        assert_eq!(c.cancel_remove(), vec![]);
        assert_eq!(c.remove_pending(), None);
    }

    #[test]
    fn arming_a_different_file_replaces_the_pending_confirm() {
        let mut c = controller();
        ready(&mut c);
        c.request_remove(7, true);
        assert_eq!(c.remove_pending(), Some(7));
        c.request_remove(8, true);
        assert_eq!(c.remove_pending(), Some(8), "new arm replaces old");
    }

    #[test]
    fn not_ready_issues_nothing() {
        let mut c = controller();
        assert!(
            c.search(Filter {
                tab: DownloadTab::Active,
                query: "".into()
            })
            .is_empty()
        );
        assert!(c.load_more().is_empty());
        assert!(c.add_to_downloads(7, 1, 2).is_empty());
        assert!(c.toggle_paused(7, true).is_empty());
        assert!(c.toggle_all_paused(true).is_empty());
        assert!(c.request_remove(7, false).is_empty());
        assert!(
            c.on_reply(&file_download(7, 1, 2, 1, "photo").to_string())
                .is_empty()
        );
    }

    // ------------------------------------------------------------------ updates

    #[test]
    fn update_file_downloads_sets_totals() {
        let mut c = controller();
        ready(&mut c);
        let update = json!({
            "@type": "updateFileDownloads",
            "total_size": "100000",
            "total_count": 12,
            "downloaded_size": "40000",
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        let t = c.totals().unwrap();
        assert_eq!(t.total_size, 100000);
        assert_eq!(t.total_count, 12);
        assert_eq!(t.downloaded_size, 40000);
    }

    #[test]
    fn update_file_added_upserts_a_row() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        let update = json!({
            "@type": "updateFileAddedToDownloads",
            "file_download": fd,
            "counts": {"@type": "downloadedFileCounts", "active_count": 1, "paused_count": 0, "completed_count": 0},
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        assert!(c.row(7).is_some());
        assert_eq!(c.rows().len(), 1);
    }

    #[test]
    fn update_file_download_changes_completion_and_pause() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        let update1 = json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string();
        c.on_reply(&update1);

        let upd = json!({
            "@type": "updateFileDownload",
            "file_id": 7,
            "complete_date": 200,
            "is_paused": true,
            "counts": {"@type": "downloadedFileCounts", "active_count": 0, "paused_count": 0, "completed_count": 1},
        })
        .to_string();
        assert!(c.on_reply(&upd).is_empty());
        let row = c.row(7).unwrap();
        assert_eq!(row.complete_date, 200);
        assert!(row.is_paused);
        assert!(row.is_completed());
        // A completed download reports full size.
        assert_eq!(row.downloaded_size, row.size);
    }

    #[test]
    fn update_file_removed_drops_the_row() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        c.on_reply(&json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string());
        assert!(c.row(7).is_some());
        c.on_reply(&json!({"@type":"updateFileRemovedFromDownloads","file_id":7,
            "counts":{"@type":"downloadedFileCounts","active_count":0,"paused_count":0,"completed_count":0}}).to_string());
        assert!(c.row(7).is_none());
    }

    #[test]
    fn update_file_tracks_downloaded_size_and_path() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        c.on_reply(&json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string());

        let update = json!({
            "@type": "updateFile",
            "file": {"@type": "file", "id": 7, "size": 1000,
                "local": {"@type": "localFile", "path": "/tmp/p.jpg", "downloaded_size": "750"}},
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        let row = c.row(7).unwrap();
        assert_eq!(row.downloaded_size, 750);
        assert_eq!(row.local_path.as_deref(), Some("/tmp/p.jpg"));
    }

    #[test]
    fn update_file_for_unrelated_file_is_ignored() {
        let mut c = controller();
        ready(&mut c);
        let update = json!({
            "@type": "updateFile",
            "file": {"@type": "file", "id": 999, "size": 1000,
                "local": {"@type": "localFile", "path": "/tmp/x", "downloaded_size": 100}},
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        assert_eq!(c.row_count(), 0);
    }

    #[test]
    fn int53_ids_accept_string_and_number() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        // Force chat_id/message_id as strings (int53 serialized as string).
        let mut fd = fd.clone();
        fd["message"]["chat_id"] = json!("12345");
        fd["message"]["id"] = json!("67890");
        let update = json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string();
        c.on_reply(&update);
        let row = c.row(7).unwrap();
        assert_eq!(row.chat_id, 12345);
        assert_eq!(row.message_id, 67890);
    }

    #[test]
    fn foreign_extra_and_garbage_are_ignored() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.search(Filter {
            tab: DownloadTab::Active,
            query: "".into(),
        });
        let _ = extra_of(&cmds);
        assert!(
            c.on_reply(
                &json!({"@type":"foundFileDownloads","@extra":"fzdt0","files":[]}).to_string()
            )
            .is_empty()
        );
        assert!(c.on_reply("not json").is_empty());
    }

    #[test]
    fn auth_reset_drops_everything_including_stale_replies() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: "".into(),
        }));
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(7, 1, 2, 100, "photo")],
            "off",
        ));
        assert_eq!(c.row_count(), 1);
        c.set_auth_ready();
        assert_eq!(c.row_count(), 0);
        assert_eq!(c.totals(), None);
        assert!(!c.has_more());
        assert_eq!(c.remove_pending(), None);
        // A reply for the old epoch's token is dropped.
        c.on_reply(&found_reply(
            &extra,
            vec![file_download(9, 1, 4, 101, "photo")],
            "",
        ));
        assert_eq!(c.row_count(), 0, "stale-epoch reply must be dropped");
    }

    #[test]
    fn kind_and_name_derivation_for_content_types() {
        let cases = [
            (
                file_download(1, 1, 1, 1, "photo"),
                DownloadKind::Photo,
                "A view",
            ),
            (
                file_download(2, 1, 1, 2, "video"),
                DownloadKind::Video,
                "clip.mkv",
            ),
            (
                file_download(3, 1, 1, 3, "audio"),
                DownloadKind::Audio,
                "Song — Band",
            ),
            (
                file_download(4, 1, 1, 4, "voice"),
                DownloadKind::Voice,
                "Voice note",
            ),
            (
                file_download(5, 1, 1, 5, "document"),
                DownloadKind::Document,
                "report.pdf",
            ),
            (
                file_download(6, 1, 1, 6, "animation"),
                DownloadKind::Animation,
                "gif.gif",
            ),
        ];
        for (fd, expected_kind, expected_name) in cases {
            let mut c = controller();
            ready(&mut c);
            c.on_reply(&json!({"@type":"updateFileAddedToDownloads","file_download":fd,
                "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string());
            let row = c.rows()[0].clone();
            assert_eq!(row.kind, expected_kind);
            assert_eq!(row.name, expected_name);
        }
    }

    #[test]
    fn unknown_content_kind_is_other() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "unknown");
        c.on_reply(&json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string());
        let row = c.rows()[0].clone();
        assert_eq!(row.kind, DownloadKind::Other);
        assert_eq!(row.name, "hi");
    }

    #[test]
    fn rows_are_sorted_newest_first() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.search(Filter {
            tab: DownloadTab::Active,
            query: "".into(),
        }));
        c.on_reply(&found_reply(
            &extra,
            vec![
                file_download(1, 1, 1, 10, "photo"),
                file_download(2, 1, 1, 30, "photo"),
                file_download(3, 1, 1, 20, "photo"),
            ],
            "",
        ));
        let rows = c.rows();
        let ids: Vec<i64> = rows.iter().map(|r| r.file_id).collect();
        assert_eq!(ids, vec![2, 3, 1], "rows sorted by add date desc");
    }

    #[test]
    fn epoch_advances_on_auth_ready() {
        let mut c = controller();
        let e0 = c.epoch;
        c.set_auth_ready();
        assert_ne!(c.epoch, e0);
        // (The exact numeric value is the module-private epoch; just ensure it advanced.)
        assert_eq!(c.epoch.0, e0.0 + 1);
    }

    // --------------------------------------------------------- rate estimation

    fn t(secs: f64) -> Instant {
        // A deterministic origin, advancing only by the provided seconds.
        let origin = Instant::now();
        origin + Duration::from_secs_f64(secs)
    }

    #[test]
    fn steady_growth_converges_on_the_expected_rate() {
        let mut est = RateEstimator::new();
        let mut secs = 0.0;
        let mut bytes = 0i64;
        // 1000 bytes gained every 1 s = 1000 bytes/s.
        for _ in 0..12 {
            est.observe(bytes, true, false, t(secs));
            secs += 1.0;
            bytes += 1000;
        }
        let rate = est.rate().expect("a steady growth must yield a rate");
        assert!(
            (rate - 1000.0).abs() < 100.0,
            "expected ~1000 B/s, got {rate}"
        );
    }

    #[test]
    fn speed_is_hidden_until_enough_samples_spread_out() {
        let mut est = RateEstimator::new();
        est.observe(0, true, false, t(0.0));
        assert_eq!(est.rate(), None, "one sample is not enough");
        est.observe(1000, true, false, t(0.4)); // span 0.4 s < 0.5
        assert_eq!(est.rate(), None, "span below 0.5 s is hidden");
        est.observe(2000, true, false, t(1.0)); // span 1.0 s
        assert!(est.rate().is_some(), "two samples over 0.5 s show a rate");
    }

    #[test]
    fn pause_resets_the_estimate() {
        let mut est = RateEstimator::new();
        est.observe(0, true, false, t(0.0));
        est.observe(1000, true, false, t(1.0));
        assert!(est.rate().is_some());
        // Pausing the download resets; no speed is shown while paused.
        est.observe(1000, false, false, t(2.0));
        assert_eq!(est.rate(), None, "paused download must reset the estimate");
        // Resuming starts a fresh run: no rate until enough new samples.
        est.observe(1000, true, false, t(3.0));
        assert_eq!(est.rate(), None, "a fresh run starts hidden");
    }

    #[test]
    fn regression_resets_the_estimate() {
        let mut est = RateEstimator::new();
        est.observe(2000, true, false, t(0.0));
        est.observe(4000, true, false, t(1.0));
        assert!(est.rate().is_some());
        // A byte count going DOWN (regression) resets the run.
        est.observe(2500, true, false, t(2.0));
        assert_eq!(est.rate(), None, "regression must reset the estimate");
    }

    #[test]
    fn stale_gap_resets_the_estimate() {
        let mut est = RateEstimator::new();
        est.observe(0, true, false, t(0.0));
        est.observe(1000, true, false, t(1.0));
        assert!(est.rate().is_some());
        // A gap over the 10 s staleness bound resets the run.
        est.observe(2000, true, false, t(12.0));
        assert_eq!(est.rate(), None, "a stale gap must reset the estimate");
    }

    #[test]
    fn completion_resets_the_estimate() {
        let mut est = RateEstimator::new();
        est.observe(0, true, false, t(0.0));
        est.observe(1000, true, false, t(1.0));
        assert!(est.rate().is_some());
        est.observe(1000, true, true, t(2.0));
        assert_eq!(est.rate(), None, "a completed download must reset");
    }

    #[test]
    fn eta_requires_known_size_and_positive_rate() {
        let mut est = RateEstimator::new();
        // No rate yet -> no ETA regardless of size.
        est.observe(0, true, false, t(0.0));
        assert_eq!(est.eta(1000), None);
        // A known, positive rate + remaining bytes -> an ETA.
        est.observe(100, true, false, t(0.5));
        est.observe(200, true, false, t(1.5));
        assert!(est.eta(1000).is_some());
        // Unknown size -> no ETA.
        assert_eq!(est.eta(0), None, "unknown size must hide the ETA");
        // No remaining bytes -> no ETA.
        assert_eq!(est.eta(200), None, "nothing remaining must hide the ETA");
    }

    #[test]
    fn rate_estimator_entries_are_dropped_when_the_row_vanishes() {
        let mut c = controller();
        ready(&mut c);
        let fd = file_download(7, 1, 2, 100, "photo");
        c.on_reply(&json!({"@type":"updateFileAddedToDownloads","file_download":fd,
            "counts":{"@type":"downloadedFileCounts","active_count":1,"paused_count":0,"completed_count":0}}).to_string());
        let update = json!({
            "@type": "updateFile",
            "file": {"@type": "file", "id": 7, "size": 1000,
                "local": {"@type": "localFile", "path": "/tmp/p.jpg", "downloaded_size": "100",
                    "is_downloading_active": true, "is_downloading_completed": false}},
        })
        .to_string();
        c.on_reply_at(&update, t(0.0));
        assert_eq!(c.rates.len(), 1);
        // Removing the row drops its estimator.
        c.on_reply(&json!({"@type":"updateFileRemovedFromDownloads","file_id":7,
            "counts":{"@type":"downloadedFileCounts","active_count":0,"paused_count":0,"completed_count":0}}).to_string());
        assert_eq!(c.rates.len(), 0);
    }
}
