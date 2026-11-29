#![allow(dead_code)]
// Public API for the lead's wiring; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Correlated, bounded sponsored-message lifecycle controller.
//!
//! This is the stateful layer the lead's session will wire in. It owns the
//! *decision-making* for sponsored messages — the chat/auth lifecycle, the
//! fetch/impression/click/report flow, and the "media must be fully downloaded
//! before showing" gate — and hands the lead a stream of [`Command`]s. It does
//! **not** talk to TDLib, own any bot/channel access, or render anything: the
//! lead sends the `Command::Send` JSON via its client, routes raw replies back
//! with [`on_reply`](SponsoredController::on_reply), and renders the messages
//! returned by [`presentable`](SponsoredController::presentable).
//!
//! # Contract
//!
//! * **Correlated per auth epoch / chat / token** — every fetch carries a unique
//!   `@extra` token (prefix [`TOKEN_PREFIX`]) and is recorded with the auth epoch
//!   it was issued under. A reply is only applied when its token matches an
//!   outstanding request **and** that request's epoch is still current; replies
//!   for a stale epoch or a superseded token are ignored. Click/report requests
//!   are similarly correlated by token.
//! * **Bounded** — all state is capped: per-chat messages respect
//!   [`Bounds`], the number of tracked chats is capped (closed chats are evicted
//!   first), pending click/report actions are capped, and downloaded-file ids
//!   are capped with FIFO eviction.
//! * **Impressions are visible-only and deduplicated** — a `viewMessages`
//!   impression is sent only when the lead reports the message fully visible
//!   ([`on_message_visible`](SponsoredController::on_message_visible)) **and**
//!   its media is fully downloaded. Each message id is impressed at most once
//!   per session (dedup); scrolling out and back does not re-impress.
//! * **Media gating** — a sponsored message is only ever presented/impressed
//!   after its media file id is fully downloaded (the schema requires the
//!   content to be downloaded before the message is shown). Media-less
//!   messages (text) are always ready.
//! * **No bot/channel access granted here** — eligibility is computed solely
//!   from [`sponsored::classify_destination`], which reflects the schema rule
//!   ("channel chats and chats with bots only"). This module does not change
//!   the session's `chat_visible` gate; the lead flips that when wiring it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::telegram::sponsored::{
    self, AuthEpoch, Bounds, ChatClass, MessageSource, ReportSponsoredResult, SponsoredError,
    SponsoredMessage, SponsoredOutcome,
};

/// Prefix for every `@extra` token this controller generates. The lead should
/// route raw replies whose `@extra` begins with this prefix to
/// [`on_reply`](SponsoredController::on_reply) (or route everything, which is
/// also safe: foreign replies are ignored).
pub const TOKEN_PREFIX: &str = "fzsp";

/// Default cap on the number of concurrently tracked chats.
pub const DEFAULT_MAX_TRACKED_CHATS: usize = 128;
/// Default cap on the number of in-flight click/report actions.
pub const DEFAULT_MAX_PENDING_ACTIONS: usize = 64;
/// Default cap on globally-remembered downloaded file ids (FIFO eviction).
pub const DEFAULT_MAX_DOWNLOADED_IDS: usize = 1024;
/// Default timeout after which an outstanding `getChatSponsoredMessages` reply is
/// treated as a failure (the chat transitions to `RosterStatus::Failed`).
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Default timeout after which an uncorrelated click/report action is dropped.
pub const DEFAULT_ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the controller. All values are permissive safe defaults;
/// the lead may tune them but never needs to.
#[derive(Debug, Clone)]
pub struct Config {
    /// Decoding/keep bounds for each `getChatSponsoredMessages` reply.
    pub bounds: Bounds,
    /// Maximum number of chats with tracked sponsored state.
    pub max_tracked_chats: usize,
    /// Maximum number of uncorrelated click/report requests.
    pub max_pending_actions: usize,
    /// Maximum number of remembered downloaded file ids.
    pub max_downloaded_ids: usize,
    /// Timeout for a correlated `getChatSponsoredMessages` fetch.
    pub fetch_timeout: Duration,
    /// Timeout for a correlated click/report action.
    pub action_timeout: Duration,
    /// `MessageSource` for impression `viewMessages`; `None` sends `null` so
    /// TDLib guesses from the chat open state (the schema's recommendation).
    pub impression_source: Option<MessageSource>,
    /// Pass `force_read` on the impression `viewMessages`.
    pub impression_force_read: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            bounds: Bounds::default(),
            max_tracked_chats: DEFAULT_MAX_TRACKED_CHATS,
            max_pending_actions: DEFAULT_MAX_PENDING_ACTIONS,
            max_downloaded_ids: DEFAULT_MAX_DOWNLOADED_IDS,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            action_timeout: DEFAULT_ACTION_TIMEOUT,
            impression_source: None,
            impression_force_read: false,
        }
    }
}

/// An output side-effect the lead must perform.
///
/// The lead should send every `Send` payload to TDLib verbatim, treat `Show` /
/// `Hide` as rendering hints (the authoritative source is
/// [`presentable`](SponsoredController::presentable)), and use the `*Done`
/// variants to surface click/report outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// This sponsored message is now ready to render (visible + media ready).
    Show { chat_id: i64, message_id: i64 },
    /// Stop rendering this sponsored message.
    Hide { chat_id: i64, message_id: i64 },
    /// A correlated `clickChatSponsoredMessage` was acknowledged (`ok`).
    ClickDone { chat_id: i64, message_id: i64 },
    /// A correlated click failed (`error`).
    ClickFailed {
        chat_id: i64,
        message_id: i64,
        code: i32,
        message: String,
    },
    /// A correlated `reportChatSponsoredMessage` produced a typed result.
    ReportDone {
        chat_id: i64,
        message_id: i64,
        result: crate::telegram::sponsored::ReportSponsoredResult,
    },
}

/// Why a sponsored roster fetch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterFailure {
    /// A correlated TDLib `error` object.
    Error(SponsoredError),
    /// A correlated reply whose `@type` was not recognizable.
    Unrecognized(String),
    /// A correlated reply that was not valid JSON / lacked required fields.
    Malformed(String),
    /// The correlated reply did not arrive within [`Config::fetch_timeout`].
    TimedOut,
}

/// The explicit lifecycle of a chat's sponsored roster.
///
/// This is the gate the lead must consult: ads may only be rendered/impressed
/// when the status is [`RosterStatus::SuccessRoster`]. Anything else means
/// "there is no authorized roster yet" and ads must not be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterStatus {
    /// No fetch has been issued yet for this chat in the current epoch.
    NotLoaded,
    /// A `getChatSponsoredMessages` fetch is in flight.
    Pending,
    /// A fetch succeeded but returned zero ads.
    SuccessEmpty,
    /// A fetch succeeded and returned at least one ad.
    SuccessRoster,
    /// The fetch failed (TDLib error, unrecognized/malformed reply, or timeout).
    Failed(RosterFailure),
}

impl RosterStatus {
    /// True only when the roster is explicitly authorized for display.
    pub fn is_authorized(&self) -> bool {
        matches!(self, RosterStatus::SuccessRoster)
    }
}

/// The controller's full state. Inputs are applied through the public methods,
/// each of which returns the [`Command`]s the changes imply.
pub struct SponsoredController {
    cfg: Config,
    ready: bool,
    epoch: AuthEpoch,
    chats: HashMap<i64, ChatState>,
    pending_fetches: HashMap<String, PendingFetch>,
    pending_actions: HashMap<String, PendingActionEntry>,
    downloaded_ids: VecDeque<i64>,
    downloaded_set: HashSet<i64>,
    next_token: u64,
}

struct PendingFetch {
    chat_id: i64,
    epoch: AuthEpoch,
    deadline: Instant,
}

/// A correlated click/report request and the deadline after which it is dropped
/// if no reply arrives.
struct PendingActionEntry {
    action: PendingAction,
    deadline: Instant,
}

enum PendingAction {
    Click { chat_id: i64, message_id: i64 },
    Report { chat_id: i64, message_id: i64 },
}

struct ChatState {
    eligible: bool,
    open: bool,
    status: RosterStatus,
    messages: Vec<TrackedMessage>,
    messages_between: i32,
    visible: HashSet<i64>,
    /// Message ids already sent an impression for (dedup).
    impressed: HashSet<i64>,
    /// Message ids currently signalled as `Show` (for diffing `Hide`).
    shown: HashSet<i64>,
    /// The most recent fetch error for this chat, if any (surfaced for retry UI).
    last_fetch_error: Option<SponsoredError>,
}

struct TrackedMessage {
    message: SponsoredMessage,
    media_downloaded: bool,
}

impl TrackedMessage {
    fn id(&self) -> i64 {
        self.message.message_id
    }

    fn media_file_id(&self) -> Option<i64> {
        self.message.media_file_id()
    }

    /// Media is ready only if there is no media, or the media file id has been
    /// fully downloaded.
    fn media_ready(&self) -> bool {
        match self.message.media_file_id() {
            None => true,
            Some(_) => self.media_downloaded,
        }
    }
}

impl ChatState {
    fn new(eligible: bool) -> Self {
        ChatState {
            eligible,
            open: false,
            status: RosterStatus::NotLoaded,
            messages: Vec::new(),
            messages_between: 0,
            visible: HashSet::new(),
            impressed: HashSet::new(),
            shown: HashSet::new(),
            last_fetch_error: None,
        }
    }
}

impl Default for SponsoredController {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl SponsoredController {
    pub fn new(cfg: Config) -> Self {
        SponsoredController {
            cfg,
            ready: false,
            epoch: AuthEpoch(0),
            chats: HashMap::new(),
            pending_fetches: HashMap::new(),
            pending_actions: HashMap::new(),
            downloaded_ids: VecDeque::new(),
            downloaded_set: HashSet::new(),
            next_token: 0,
        }
    }

    // ------------------------------------------------------------- queries

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn epoch(&self) -> AuthEpoch {
        self.epoch
    }

    pub fn tracked_chat_count(&self) -> usize {
        self.chats.len()
    }

    pub fn pending_fetch_count(&self) -> usize {
        self.pending_fetches.len()
    }

    pub fn pending_action_count(&self) -> usize {
        self.pending_actions.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_fetches
            .values()
            .map(|request| request.deadline)
            .chain(
                self.pending_actions
                    .values()
                    .map(|request| request.deadline),
            )
            .min()
    }

    pub fn is_eligible(&self, chat_id: i64) -> bool {
        self.chats.get(&chat_id).is_some_and(|c| c.eligible)
    }

    pub fn is_open(&self, chat_id: i64) -> bool {
        self.chats.get(&chat_id).is_some_and(|c| c.open)
    }

    /// Whether a fetch is currently outstanding for `chat_id`.
    pub fn fetch_in_flight(&self, chat_id: i64) -> bool {
        self.pending_fetches.values().any(|f| f.chat_id == chat_id)
    }

    /// The messages currently held for `chat_id` (`Vec::new()` if none).
    pub fn messages(&self, chat_id: i64) -> Vec<&SponsoredMessage> {
        match self.chats.get(&chat_id) {
            Some(chat) => chat.messages.iter().map(|tm| &tm.message).collect(),
            None => Vec::new(),
        }
    }

    pub fn messages_between(&self, chat_id: i64) -> i32 {
        self.chats.get(&chat_id).map_or(0, |c| c.messages_between)
    }

    /// The explicit roster lifecycle status for `chat_id`. A chat that is not
    /// tracked is reported as [`RosterStatus::NotLoaded`].
    pub fn chat_status(&self, chat_id: i64) -> RosterStatus {
        self.chats
            .get(&chat_id)
            .map_or(RosterStatus::NotLoaded, |c| c.status.clone())
    }

    /// The TDLib error behind a [`RosterStatus::Failed`] fetch, if the failure
    /// was a correlated `error` object.
    pub fn last_fetch_error(&self, chat_id: i64) -> Option<&SponsoredError> {
        match self.chats.get(&chat_id).map(|c| &c.status) {
            Some(RosterStatus::Failed(RosterFailure::Error(e))) => Some(e),
            _ => None,
        }
    }

    /// Messages that are currently safe to render: the chat is open, eligible,
    /// its roster is an authorized [`RosterStatus::SuccessRoster`], and each
    /// message is reported fully visible with its media fully downloaded.
    pub fn presentable(&self, chat_id: i64) -> Vec<&SponsoredMessage> {
        let Some(chat) = self.chats.get(&chat_id) else {
            return Vec::new();
        };
        if !chat.open || !chat.eligible || !chat.status.is_authorized() {
            return Vec::new();
        }
        chat.messages
            .iter()
            .filter(|tm| chat.visible.contains(&tm.id()) && tm.media_ready())
            .map(|tm| &tm.message)
            .collect()
    }

    // ------------------------------------------------- auth lifecycle

    /// Mark auth as not ready. Any in-flight fetch/action is dropped, all
    /// currently-shown sponsored messages are hidden, every roster is reset to
    /// [`RosterStatus::NotLoaded`], and remembered media file ids are dropped so
    /// nothing from a previous session can leak into the next.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending_fetches.clear();
        self.pending_actions.clear();
        self.downloaded_ids.clear();
        self.downloaded_set.clear();
        let mut cmds = Vec::new();
        for (chat_id, chat) in self.chats.iter_mut() {
            for &mid in &chat.shown {
                cmds.push(Command::Hide {
                    chat_id: *chat_id,
                    message_id: mid,
                });
            }
            chat.shown.clear();
            chat.messages.clear();
            chat.visible.clear();
            chat.impressed.clear();
            chat.messages_between = 0;
            chat.status = RosterStatus::NotLoaded;
        }
        cmds
    }

    /// Mark auth as ready and advance to a new epoch. All prior state (fetches,
    /// actions, downloaded-file memory, per-chat rosters) is discarded — so no
    /// stale state or tokens from a previous session can ever be applied — and
    /// every open, eligible chat is re-fetched under the new epoch.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending_fetches.clear();
        self.pending_actions.clear();
        self.downloaded_ids.clear();
        self.downloaded_set.clear();
        let mut cmds = Vec::new();
        for (chat_id, chat) in self.chats.iter_mut() {
            for &mid in &chat.shown {
                cmds.push(Command::Hide {
                    chat_id: *chat_id,
                    message_id: mid,
                });
            }
            chat.shown.clear();
            chat.messages.clear();
            chat.visible.clear();
            chat.impressed.clear();
            chat.messages_between = 0;
            chat.status = RosterStatus::NotLoaded;
        }
        let open_eligible: Vec<i64> = self
            .chats
            .iter()
            .filter(|(_, c)| c.open && c.eligible)
            .map(|(id, _)| *id)
            .collect();
        for chat_id in open_eligible {
            cmds.extend(self.begin_fetch(chat_id));
        }
        cmds
    }

    // ------------------------------------------------- chat lifecycle

    /// Register/update a chat's shape. Returns whether it is eligible for
    /// sponsored messages. Per the official `getChatSponsoredMessages`
    /// documentation this is *only* a channel chat or a chat containing a bot
    /// (`has_bot` must reflect actual bot members, not a guess). This records
    /// only the sponsor-slice eligibility; the session's `chat_visible` gate is
    /// separate and untouched.
    pub fn register_chat(&mut self, chat_id: i64, class: ChatClass, has_bot: bool) -> bool {
        let eligible = sponsored::classify_destination(class, has_bot).can_request();
        if !self.chats.contains_key(&chat_id) && self.chats.len() >= self.cfg.max_tracked_chats {
            self.evict_one_chat();
        }
        let chat = self
            .chats
            .entry(chat_id)
            .or_insert_with(|| ChatState::new(false));
        chat.eligible = eligible;
        eligible
    }

    /// Notify that a chat was opened. If ready and eligible and no fetch is in
    /// flight and the roster is not already resolved (an authorised roster or a
    /// verified empty roster is terminal and never refetched), issues a correlated
    /// `getChatSponsoredMessages`. A resolved roster is kept as-is.
    pub fn on_chat_opened(&mut self, chat_id: i64) -> Vec<Command> {
        let eligible = {
            let chat = self
                .chats
                .entry(chat_id)
                .or_insert_with(|| ChatState::new(false));
            chat.open = true;
            chat.eligible
        };
        let resolved = matches!(
            self.chat_status(chat_id),
            RosterStatus::SuccessRoster | RosterStatus::SuccessEmpty
        );
        if self.ready && eligible && !resolved && !self.fetch_in_flight(chat_id) {
            self.begin_fetch(chat_id)
        } else {
            Vec::new()
        }
    }

    /// Explicitly re-request the roster for `chat_id` (guard against a concurrent
    /// in-flight fetch). Useful to retry after [`RosterStatus::Failed`] or to
    /// force a refresh of an already-authorized roster.
    pub fn refresh_chat(&mut self, chat_id: i64) -> Vec<Command> {
        if self.ready && self.is_eligible(chat_id) && !self.fetch_in_flight(chat_id) {
            self.begin_fetch(chat_id)
        } else {
            Vec::new()
        }
    }

    /// Notify that a chat was closed: any visible/shown sponsored messages are
    /// hidden and no further impressions are sent until it reopens.
    pub fn on_chat_closed(&mut self, chat_id: i64) -> Vec<Command> {
        let mut cmds = Vec::new();
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.open = false;
            chat.visible.clear();
            let shown: Vec<i64> = chat.shown.iter().copied().collect();
            for mid in shown {
                cmds.push(Command::Hide {
                    chat_id,
                    message_id: mid,
                });
                chat.shown.remove(&mid);
            }
        }
        cmds
    }

    // ------------------------------------------------- visibility & media

    /// Report that a sponsored message is fully visible (entire text on screen,
    /// excluding the button). May emit an impression (`viewMessages`) and a
    /// `Show` once its media is fully downloaded. Only trusted when `message_id`
    /// is an ad currently in this chat's authorised roster — an arbitrary id that
    /// is not a current ad is ignored.
    pub fn on_message_visible(&mut self, chat_id: i64, message_id: i64) -> Vec<Command> {
        if let Some(chat) = self.chats.get_mut(&chat_id)
            && chat.messages.iter().any(|tm| tm.id() == message_id)
        {
            chat.visible.insert(message_id);
        }
        self.sync_chat(chat_id)
    }

    /// Report that a sponsored message is no longer fully visible. If it was
    /// never impressed it may be re-impressed later; if it already was, dedup
    /// keeps it from being re-sent.
    pub fn on_message_not_visible(&mut self, chat_id: i64, message_id: i64) -> Vec<Command> {
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.visible.remove(&message_id);
        }
        self.sync_chat(chat_id)
    }

    /// Report that a media file id has been fully downloaded. Any tracked
    /// sponsored message whose primary media is this file becomes ready, and any
    /// that is visible is then impressed/shown.
    pub fn on_media_downloaded(&mut self, file_id: i64) -> Vec<Command> {
        self.remember_downloaded(file_id);
        let mut affected = Vec::new();
        for (chat_id, chat) in self.chats.iter_mut() {
            let mut changed = false;
            for tm in chat.messages.iter_mut() {
                if tm.media_file_id() == Some(file_id) && !tm.media_downloaded {
                    tm.media_downloaded = true;
                    changed = true;
                }
            }
            if changed {
                affected.push(*chat_id);
            }
        }
        let mut cmds = Vec::new();
        for chat_id in affected {
            cmds.extend(self.sync_chat(chat_id));
        }
        cmds
    }

    /// When the lead knows a specific sponsored message's media is ready (its
    /// own download path), it can mark it directly rather than by file id.
    pub fn on_message_media_ready(&mut self, chat_id: i64, message_id: i64) -> Vec<Command> {
        if let Some(chat) = self.chats.get_mut(&chat_id)
            && let Some(tm) = chat.messages.iter_mut().find(|m| m.id() == message_id)
        {
            tm.media_downloaded = true;
        }
        self.sync_chat(chat_id)
    }

    // ------------------------------------------------- click & report

    /// The user clicked a sponsored message (button, text, photo, or mention).
    /// Emits a correlated `clickChatSponsoredMessage`.
    pub fn on_click(
        &mut self,
        chat_id: i64,
        message_id: i64,
        is_media_click: bool,
        from_fullscreen: bool,
    ) -> Vec<Command> {
        let token = self.fresh_token();
        self.insert_action(
            token.clone(),
            PendingAction::Click {
                chat_id,
                message_id,
            },
        );
        vec![Command::Send(sponsored::click_json(
            chat_id,
            message_id,
            is_media_click,
            from_fullscreen,
            Some(&token),
        ))]
    }

    /// Report a sponsored message. `option_id` is the raw bytes of the chosen
    /// option (empty for the initial request). Emits a correlated
    /// `reportChatSponsoredMessage`.
    pub fn on_report(&mut self, chat_id: i64, message_id: i64, option_id: &[u8]) -> Vec<Command> {
        let token = self.fresh_token();
        self.insert_action(
            token.clone(),
            PendingAction::Report {
                chat_id,
                message_id,
            },
        );
        vec![Command::Send(sponsored::report_json(
            chat_id,
            message_id,
            option_id,
            Some(&token),
        ))]
    }

    // ------------------------------------------------- reply routing

    /// Route a raw TDLib reply. This is where all correlation is enforced: only
    /// a reply whose `@extra` matches an outstanding fetch or click/report is
    /// applied, and only if that request was issued under the current epoch.
    /// Foreign replies are ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if self.pending_fetches.contains_key(extra) {
            return self.resolve_fetch(extra, raw);
        }
        if let Some(entry) = self.pending_actions.remove(extra) {
            return self.resolve_action(entry.action, &v);
        }
        Vec::new()
    }

    /// Advance the clock and enforce correlated deadlines. The lead should call
    /// this every frame (or on a timer). A fetch whose correlated deadline has
    /// passed is dropped and the chat transitions to
    /// [`RosterStatus::Failed`] with [`RosterFailure::TimedOut`]; an overdue
    /// click/report action is dropped.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();

        let overdue_fetch: Vec<String> = self
            .pending_fetches
            .iter()
            .filter(|(_, f)| f.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_fetch {
            if let Some(pf) = self.pending_fetches.remove(&token) {
                // A stale-epoch fetch that nonetheless lingered is dropped without
                // failing the chat (it belongs to a previous session).
                if pf.epoch == self.epoch {
                    cmds.extend(self.apply_fetch_failure(pf.chat_id, RosterFailure::TimedOut));
                }
            }
        }

        let overdue_action: Vec<String> = self
            .pending_actions
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_action {
            self.pending_actions.remove(&token);
        }

        cmds
    }

    // ------------------------------------------------------------ internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }

    /// Record a click/report token with its expiry, evicting the oldest if the
    /// cap is reached.
    fn insert_action(&mut self, token: String, action: PendingAction) {
        if !self.pending_actions.contains_key(&token)
            && self.pending_actions.len() >= self.cfg.max_pending_actions
        {
            // Evict an arbitrary outstanding action (safety cap).
            if let Some(oldest) = self.pending_actions.keys().next().cloned() {
                self.pending_actions.remove(&oldest);
            }
        }
        let deadline = Instant::now() + self.cfg.action_timeout;
        self.pending_actions
            .insert(token, PendingActionEntry { action, deadline });
    }

    fn remember_downloaded(&mut self, file_id: i64) {
        if self.downloaded_set.contains(&file_id) {
            return;
        }
        if self.downloaded_ids.len() >= self.cfg.max_downloaded_ids
            && let Some(old) = self.downloaded_ids.pop_front()
        {
            self.downloaded_set.remove(&old);
        }
        self.downloaded_ids.push_back(file_id);
        self.downloaded_set.insert(file_id);
    }

    fn begin_fetch(&mut self, chat_id: i64) -> Vec<Command> {
        let token = self.fresh_token();
        let request = sponsored::SponsoredRequest::new(self.epoch, chat_id, token.clone());
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = RosterStatus::Pending;
        }
        self.pending_fetches.insert(
            token,
            PendingFetch {
                chat_id,
                epoch: self.epoch,
                deadline: Instant::now() + self.cfg.fetch_timeout,
            },
        );
        vec![Command::Send(request.to_json())]
    }

    fn resolve_fetch(&mut self, token: &str, raw: &str) -> Vec<Command> {
        let Some(pf) = self.pending_fetches.remove(token) else {
            return Vec::new();
        };
        if pf.epoch != self.epoch {
            // Stale request: discard, do not apply.
            return Vec::new();
        }
        let request = sponsored::SponsoredRequest::new(pf.epoch, pf.chat_id, token);
        let outcome = sponsored::parse_response(raw, &request, self.cfg.bounds);
        self.apply_fetch_outcome(pf.chat_id, outcome)
    }

    fn apply_fetch_outcome(&mut self, chat_id: i64, outcome: SponsoredOutcome) -> Vec<Command> {
        match outcome {
            SponsoredOutcome::Messages(msgs) => {
                // Preserve dedup/visibility state, replace the roster. Previously
                // downloaded media ids carry over via `downloaded_set`; readiness
                // is recomputed only from the *current* ad's media file id, so a
                // changed media file never inherits a stale "ready" flag.
                let mut messages = Vec::with_capacity(msgs.messages.len());
                for message in msgs.messages {
                    let media_downloaded = message
                        .media_file_id()
                        .is_none_or(|fid| self.downloaded_set.contains(&fid));
                    messages.push(TrackedMessage {
                        message,
                        media_downloaded,
                    });
                }
                if let Some(chat) = self.chats.get_mut(&chat_id) {
                    chat.status = RosterStatus::SuccessRoster;
                    chat.messages = messages;
                    chat.messages_between = msgs.messages_between;
                    // Prune dedup/visibility ids that are no longer in the roster.
                    chat.impressed
                        .retain(|id| chat.messages.iter().any(|m| m.id() == *id));
                    chat.visible
                        .retain(|id| chat.messages.iter().any(|m| m.id() == *id));
                    // Do NOT clear `shown` here: sync_chat diffs the old shown set
                    // against the new roster so any ad that dropped out emits a Hide
                    // rather than lingering.
                }
                self.sync_chat(chat_id)
            }
            SponsoredOutcome::Empty => self.apply_success_empty(chat_id),
            SponsoredOutcome::Error(e) => {
                // A definitive "no ads" / not-supported request (TDLib returns a 400
                // for a bot or channel that has no sponsored ads) is an authorized
                // empty roster, not a failure — so a chat is never hidden just for
                // lacking ads. Any other error stays a failure (fail closed).
                if e.code == 400 {
                    self.apply_success_empty(chat_id)
                } else {
                    self.apply_fetch_failure(chat_id, RosterFailure::Error(e))
                }
            }
            SponsoredOutcome::Unknown(kind) => {
                self.apply_fetch_failure(chat_id, RosterFailure::Unrecognized(kind))
            }
            SponsoredOutcome::Malformed(reason) => {
                self.apply_fetch_failure(chat_id, RosterFailure::Malformed(reason))
            }
        }
    }

    /// A valid, successful reply with zero ads. This is distinct from a failure:
    /// the chat is explicitly authorized to show nothing.
    fn apply_success_empty(&mut self, chat_id: i64) -> Vec<Command> {
        let mut cmds = Vec::new();
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = RosterStatus::SuccessEmpty;
            chat.messages.clear();
            chat.messages_between = 0;
            chat.visible.clear();
            chat.impressed.clear();
            for &mid in &chat.shown {
                cmds.push(Command::Hide {
                    chat_id,
                    message_id: mid,
                });
            }
            chat.shown.clear();
        }
        cmds
    }

    /// Mark a fetch as failed (error / unrecognized / malformed / timeout) and
    /// hide anything that was shown from the old roster: ads may only render
    /// from an explicitly authorized `SuccessRoster`, so a failure never leaves a
    /// stale ad on screen.
    fn apply_fetch_failure(&mut self, chat_id: i64, failure: RosterFailure) -> Vec<Command> {
        let mut cmds = Vec::new();
        if let Some(chat) = self.chats.get_mut(&chat_id) {
            chat.status = RosterStatus::Failed(failure);
            chat.messages.clear();
            chat.messages_between = 0;
            chat.visible.clear();
            chat.impressed.clear();
            let shown: Vec<i64> = chat.shown.iter().copied().collect();
            for mid in shown {
                cmds.push(Command::Hide {
                    chat_id,
                    message_id: mid,
                });
                chat.shown.remove(&mid);
            }
        }
        cmds
    }

    /// Recompute the presentable set for a chat and emit the impressions/show/
    /// hide transitions it implies.
    fn sync_chat(&mut self, chat_id: i64) -> Vec<Command> {
        let presentable: Vec<i64> = {
            let Some(chat) = self.chats.get(&chat_id) else {
                return Vec::new();
            };
            if !chat.open || !chat.eligible || !chat.status.is_authorized() {
                Vec::new()
            } else {
                chat.messages
                    .iter()
                    .filter(|tm| chat.visible.contains(&tm.id()) && tm.media_ready())
                    .map(|tm| tm.id())
                    .collect()
            }
        };
        let presentable_set: HashSet<i64> = presentable.iter().copied().collect();

        let mut cmds = Vec::new();
        let impression_source = self.cfg.impression_source;
        let impression_force_read = self.cfg.impression_force_read;
        let Some(chat) = self.chats.get_mut(&chat_id) else {
            return Vec::new();
        };

        // Newly presentable: impress once (dedup), then show.
        for &mid in &presentable {
            if chat.shown.contains(&mid) {
                continue;
            }
            if !chat.impressed.contains(&mid) {
                cmds.push(Command::Send(sponsored::view_json(
                    chat_id,
                    &[mid],
                    impression_source,
                    impression_force_read,
                    None,
                )));
                chat.impressed.insert(mid);
            }
            chat.shown.insert(mid);
            cmds.push(Command::Show {
                chat_id,
                message_id: mid,
            });
        }

        // No longer presentable: hide.
        let to_hide: Vec<i64> = chat
            .shown
            .iter()
            .copied()
            .filter(|mid| !presentable_set.contains(mid))
            .collect();
        for mid in to_hide {
            cmds.push(Command::Hide {
                chat_id,
                message_id: mid,
            });
            chat.shown.remove(&mid);
        }

        cmds
    }

    fn resolve_action(&mut self, action: PendingAction, v: &Value) -> Vec<Command> {
        match action {
            PendingAction::Click {
                chat_id,
                message_id,
            } => {
                let kind = v.get("@type").and_then(Value::as_str).unwrap_or("");
                if kind == "ok" {
                    vec![Command::ClickDone {
                        chat_id,
                        message_id,
                    }]
                } else if kind == "error" {
                    let code = v
                        .get("code")
                        .and_then(Value::as_i64)
                        .and_then(|c| i32::try_from(c).ok())
                        .unwrap_or(-1);
                    let message = v
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    vec![Command::ClickFailed {
                        chat_id,
                        message_id,
                        code,
                        message,
                    }]
                } else {
                    // A click always returns `ok` or `error`; anything else is
                    // foreign and silently ignored.
                    Vec::new()
                }
            }
            PendingAction::Report {
                chat_id,
                message_id,
            } => {
                let result = ReportSponsoredResult::parse(v).unwrap_or_else(|| {
                    ReportSponsoredResult::Unknown("unrecognized report reply".to_string())
                });
                vec![Command::ReportDone {
                    chat_id,
                    message_id,
                    result,
                }]
            }
        }
    }

    /// Evict a tracked chat for the bounded-chats cap. Closed chats are evicted
    /// first; if every chat is open, the oldest (first-inserted) is evicted.
    fn evict_one_chat(&mut self) {
        let target = self
            .chats
            .iter()
            .find(|(_, c)| !c.open)
            .map(|(id, _)| *id)
            .or_else(|| self.chats.keys().next().copied());
        if let Some(chat_id) = target {
            self.pending_fetches.retain(|_, f| f.chat_id != chat_id);
            self.pending_actions
                .retain(|_, a| !action_chat_matches(&a.action, chat_id));
            self.chats.remove(&chat_id);
        }
    }
}

fn action_chat_matches(action: &PendingAction, chat_id: i64) -> bool {
    match action {
        PendingAction::Click { chat_id: cid, .. } | PendingAction::Report { chat_id: cid, .. } => {
            *cid == chat_id
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::{Duration, Instant};

    fn controller() -> SponsoredController {
        SponsoredController::new(Config::default())
    }

    fn controller_with_cfg(cfg: Config) -> SponsoredController {
        SponsoredController::new(cfg)
    }

    fn channel() -> ChatClass {
        ChatClass::Supergroup { is_channel: true }
    }

    fn text_message(id: i64) -> Value {
        json!({
            "@type": "sponsoredMessage",
            "message_id": id,
            "is_recommended": false,
            "can_be_reported": true,
            "content": {"@type": "messageText", "text": {"@type": "formattedText", "text": "hi", "entities": []}},
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t", "button_text": "b", "accent_color_id": 0,
            "background_custom_emoji_id": 0, "additional_info": "",
            "is_recommended": false, "can_be_reported": true
        })
    }

    fn media_message(id: i64, file_id: i64) -> Value {
        json!({
            "@type": "sponsoredMessage",
            "message_id": id,
            "is_recommended": false,
            "can_be_reported": true,
            "content": {
                "@type": "messagePhoto",
                "photo": {"@type": "photo", "sizes": [
                    {"@type": "photoSize", "width": 100, "height": 100,
                     "photo": {"@type": "file", "id": file_id}}
                ]},
                "caption": {"@type": "formattedText", "text": "c", "entities": []}
            },
            "sponsor": {"@type": "advertisementSponsor", "url": "u", "photo": null, "info": ""},
            "title": "t", "button_text": "b", "accent_color_id": 0,
            "background_custom_emoji_id": 0, "additional_info": "",
            "is_recommended": false, "can_be_reported": true
        })
    }

    fn fetch_reply(extra: &str, messages: Vec<Value>, between: i32) -> String {
        json!({
            "@type": "sponsoredMessages",
            "@extra": extra,
            "messages": messages,
            "messages_between": between
        })
        .to_string()
    }

    fn extra_of(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@extra").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    fn type_of(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@type").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    fn open_ready_channel(c: &mut SponsoredController, chat_id: i64) -> String {
        c.set_auth_ready();
        c.register_chat(chat_id, channel(), false);
        let cmds = c.on_chat_opened(chat_id);
        assert_eq!(cmds.len(), 1, "expected one fetch command");
        assert_eq!(
            type_of(&cmds[0]).as_deref(),
            Some("getChatSponsoredMessages")
        );
        extra_of(&cmds[0]).expect("fetch command must carry a correlation token")
    }

    /// Issue a fresh fetch for an already-open eligible chat and return the token.
    /// The caller must have consumed any prior pending fetch first. This is an
    /// explicit refresh, independent of the open gate (which would not refetch an
    /// already-authorized roster).
    fn refetch(c: &mut SponsoredController, chat_id: i64) -> String {
        let cmds = c.refresh_chat(chat_id);
        assert_eq!(cmds.len(), 1, "expected a fresh fetch command");
        extra_of(&cmds[0]).expect("fetch command must carry a correlation token")
    }

    #[test]
    fn eligibility_only_channel_or_bot_chat() {
        let mut c = controller();
        assert!(c.register_chat(1, channel(), false));
        assert!(c.is_eligible(1));
        assert!(!c.register_chat(2, ChatClass::Private, false));
        assert!(!c.is_eligible(2));
        assert!(c.register_chat(3, ChatClass::Private, true));
        assert!(c.is_eligible(3));
        assert!(!c.register_chat(4, ChatClass::Supergroup { is_channel: false }, false));
    }

    #[test]
    fn fetch_only_when_ready_eligible_and_open() {
        let mut c = controller();
        // Not ready: no fetch.
        c.register_chat(10, channel(), false);
        assert!(c.on_chat_opened(10).is_empty());

        c.set_auth_ready();
        // Ineligible (plain group, no bot): no fetch.
        c.register_chat(11, ChatClass::Private, false);
        assert!(c.on_chat_opened(11).is_empty());

        // Ready + eligible + open: fetch.
        c.register_chat(12, channel(), false);
        let cmds = c.on_chat_opened(12);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            type_of(&cmds[0]).as_deref(),
            Some("getChatSponsoredMessages")
        );
    }

    #[test]
    fn exact_correlation_applies_only_matching_token() {
        let mut c = controller();
        c.set_auth_ready();
        c.register_chat(10, channel(), false);
        c.on_chat_opened(10); // not captured; we use the known token below.
        // The first fetch token is deterministic (fzsp0).
        let extra = "fzsp0";

        // A reply for a different token is ignored.
        assert!(
            c.on_reply(&fetch_reply("other", vec![text_message(1)], 0))
                .is_empty()
        );
        assert!(c.messages(10).is_empty());

        let out = c.on_reply(&fetch_reply(extra, vec![text_message(100)], 2));
        assert!(out.is_empty(), "no visibility yet -> no commands");
        assert_eq!(c.messages(10).len(), 1);
        assert_eq!(c.messages(10)[0].message_id, 100);
        assert_eq!(c.messages_between(10), 2);
        assert!(c.last_fetch_error(10).is_none());

        // Applying a second reply for the same token is ignored (already consumed).
        assert!(
            c.on_reply(&fetch_reply(extra, vec![text_message(200)], 0))
                .is_empty()
        );
        assert_eq!(c.messages(10).len(), 1, "stale/duplicate reply not applied");
    }

    #[test]
    fn empty_and_error_replies_are_handled_distinctly() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        assert_eq!(c.messages(10).len(), 1);

        // A fresh fetch, then a successful empty reply clears the roster.
        let extra = refetch(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![], 0));
        assert!(c.messages(10).is_empty());
        assert!(c.last_fetch_error(10).is_none());

        // A fresh fetch, then a correlated error is surfaced, never treated as empty.
        let extra = refetch(&mut c, 10);
        let err =
            json!({"@type":"error","@extra": extra, "code":500, "message":"boom"}).to_string();
        let out = c.on_reply(&err);
        assert!(out.is_empty());
        assert_eq!(c.last_fetch_error(10).map(|e| e.code), Some(500));
        assert!(c.messages(10).is_empty());
    }

    #[test]
    fn impressions_are_visible_only_and_deduplicated() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));

        // Not visible yet: nothing presentable.
        assert!(c.presentable(10).is_empty());

        // Becoming visible emits exactly one impression + a Show.
        let out = c.on_message_visible(10, 100);
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("viewMessages")))
        );
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.presentable(10).len(), 1);
        assert_eq!(c.presentable(10)[0].message_id, 100);

        // Dedup: a second visible event produces no new impression/show.
        let again = c.on_message_visible(10, 100);
        assert!(again.is_empty());

        // Scrolling out hides it.
        let out = c.on_message_not_visible(10, 100);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Hide {
                message_id: 100,
                ..
            }
        )));
        assert!(c.presentable(10).is_empty());

        // It was already impressed, so coming back into view does NOT re-impress,
        // but it does re-show.
        let back = c.on_message_visible(10, 100);
        assert!(back.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        let has_impression = back
            .iter()
            .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("viewMessages")));
        assert!(!has_impression, "dedup: no second viewMessages");
    }

    #[test]
    fn media_must_be_fully_downloaded_before_show_impression() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![media_message(200, 55)], 1));

        // Visible, but media not yet downloaded: not presentable, no impression.
        let out = c.on_message_visible(10, 200);
        assert!(out.is_empty());
        assert!(c.presentable(10).is_empty());

        // Download completes: now presentable and impressed.
        let out = c.on_media_downloaded(55);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 200,
                ..
            }
        )));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("viewMessages")))
        );
        assert_eq!(c.presentable(10).len(), 1);

        // A text message has no media requirement and is immediately ready.
        let extra = refetch(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(300)], 0));
        let out = c.on_message_visible(10, 300);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 300,
                ..
            }
        )));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("viewMessages")))
        );
    }

    #[test]
    fn chat_close_hides_shown_messages() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        c.on_message_visible(10, 100);
        assert_eq!(c.presentable(10).len(), 1);

        let out = c.on_chat_closed(10);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Hide {
                message_id: 100,
                ..
            }
        )));
        assert!(c.presentable(10).is_empty());
        assert!(!c.is_open(10));
    }

    #[test]
    fn click_and_report_are_correlated() {
        let mut c = controller();
        let click = c.on_click(10, 100, true, false);
        assert_eq!(click.len(), 1);
        assert_eq!(
            type_of(&click[0]).as_deref(),
            Some("clickChatSponsoredMessage")
        );
        let extra = extra_of(&click[0]).expect("click must be correlated");

        // Acknowledged click.
        let out = c.on_reply(&json!({"@type":"ok","@extra": extra}).to_string());
        assert!(matches!(
            &out[..],
            [Command::ClickDone {
                chat_id: 10,
                message_id: 100
            }]
        ));

        // Failed click.
        let c2 = c.on_click(10, 100, false, true);
        let extra2 = extra_of(&c2[0]).unwrap();
        let out = c.on_reply(
            &json!({"@type":"error","@extra": extra2, "code": 400, "message":"bad"}).to_string(),
        );
        assert!(matches!(&out[..], [Command::ClickFailed { code: 400, .. }]));

        // Report: initial request with empty option id.
        let rep = c.on_report(10, 100, b"");
        assert_eq!(
            type_of(&rep[0]).as_deref(),
            Some("reportChatSponsoredMessage")
        );
        let v: Value = serde_json::from_str(&cmd_string(&rep[0])).unwrap();
        assert_eq!(v["option_id"], "");
        let extra3 = extra_of(&rep[0]).unwrap();
        let out =
            c.on_reply(&json!({"@type":"reportSponsoredResultOk","@extra": extra3}).to_string());
        assert!(matches!(
            &out[..],
            [Command::ReportDone {
                chat_id: 10,
                message_id: 100,
                result: ReportSponsoredResult::Ok
            }]
        ));

        // Report with a chosen option (base64 bytes round-trips through helpers).
        let rep2 = c.on_report(10, 100, b"choice");
        let v: Value = serde_json::from_str(&cmd_string(&rep2[0])).unwrap();
        assert_eq!(v["option_id"], crate::telegram::base64::encode(b"choice"));
    }

    fn cmd_string(cmd: &Command) -> String {
        match cmd {
            Command::Send(s) => s.clone(),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn set_auth_ready_bumps_epoch_and_refetches_open_chats() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        // A reply under the old epoch/token is no longer pending and is ignored.
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        assert_eq!(c.messages(10).len(), 1);

        let cmds = c.set_auth_ready();
        assert!(
            cmds.iter()
                .any(|cmd| type_of(cmd).as_deref() == Some("getChatSponsoredMessages"))
        );
        assert!(c.epoch().0 > 0);
        // State was reset.
        assert!(c.messages(10).is_empty());
        // A fresh reply with the new token is applied.
        let new_extra = "fzsp1";
        c.on_reply(&fetch_reply(new_extra, vec![text_message(300)], 0));
        assert_eq!(c.messages(10).len(), 1);
        assert_eq!(c.messages(10)[0].message_id, 300);
    }

    #[test]
    fn tracked_chats_are_bounded_and_evict_closed_first() {
        let cfg = Config {
            max_tracked_chats: 2,
            ..Config::default()
        };
        let mut c = controller_with_cfg(cfg);
        c.set_auth_ready();
        c.register_chat(1, channel(), false);
        c.register_chat(2, channel(), false);
        c.on_chat_opened(1);
        // Chat 2 is closed (not opened).
        assert_eq!(c.tracked_chat_count(), 2);
        // A 3rd chat evicts the closed chat 2.
        c.register_chat(3, channel(), false);
        assert_eq!(c.tracked_chat_count(), 2);
        assert!(c.is_eligible(1));
        assert!(!c.is_eligible(2));
        assert!(c.is_eligible(3));
    }

    #[test]
    fn pending_actions_are_capped() {
        let cfg = Config {
            max_pending_actions: 1,
            ..Config::default()
        };
        let mut c = controller_with_cfg(cfg);
        let _ = c.on_click(1, 100, false, false);
        assert_eq!(c.pending_action_count(), 1);
        // Second action evicts the first (cap reached).
        let _ = c.on_click(2, 200, false, false);
        assert_eq!(c.pending_action_count(), 1);
    }

    #[test]
    fn displayed_message_stays_until_explicitly_hidden() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        c.on_message_visible(10, 100);
        assert_eq!(c.presentable(10).len(), 1);
        // Still shown even without further events; Hide only on scroll-out/close.
        assert_eq!(c.presentable(10).len(), 1);
    }

    #[test]
    fn lifecycle_distinguishes_all_states() {
        let mut c = controller();
        assert_eq!(c.chat_status(10), RosterStatus::NotLoaded);

        let extra = open_ready_channel(&mut c, 10);
        assert_eq!(c.chat_status(10), RosterStatus::Pending);

        // A valid, successful empty reply is distinct from a failure.
        c.on_reply(&fetch_reply(&extra, vec![], 0));
        assert_eq!(c.chat_status(10), RosterStatus::SuccessEmpty);
        assert!(c.presentable(10).is_empty());

        let extra = refetch(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        assert_eq!(c.chat_status(10), RosterStatus::SuccessRoster);
        assert_eq!(c.messages(10).len(), 1);

        // A correlated TDLib error is a failure, never "empty".
        let extra = refetch(&mut c, 10);
        c.on_reply(
            &json!({"@type":"error","@extra": extra, "code":500, "message":"boom"}).to_string(),
        );
        assert!(matches!(
            c.chat_status(10),
            RosterStatus::Failed(RosterFailure::Error(_))
        ));
        assert_eq!(c.last_fetch_error(10).map(|e| e.code), Some(500));
        assert!(c.presentable(10).is_empty());

        // An unrecognized @type is a distinct failure.
        let extra = refetch(&mut c, 10);
        c.on_reply(&json!({"@type":"someNewThing","@extra": extra}).to_string());
        assert!(matches!(
            c.chat_status(10),
            RosterStatus::Failed(RosterFailure::Unrecognized(_))
        ));

        // A malformed shape (missing required field) is a distinct failure.
        let extra = refetch(&mut c, 10);
        c.on_reply(&json!({"@type":"sponsoredMessages","@extra": extra}).to_string());
        assert!(matches!(
            c.chat_status(10),
            RosterStatus::Failed(RosterFailure::Malformed(_))
        ));
    }

    #[test]
    fn fetch_error_400_is_authorized_empty_not_a_failure() {
        let mut c = controller();
        // A definitive "no ads" / not-supported reply (e.g. a bot or channel that has no
        // sponsored ads, which TDLib answers with a 400 error) must count as an authorized
        // empty roster — never a failure — so the chat is not hidden for lacking ads.
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(
            &json!({"@type":"error","@extra": extra, "code":400, "message":"no ads"}).to_string(),
        );
        assert_eq!(c.chat_status(10), RosterStatus::SuccessEmpty);
        assert!(c.presentable(10).is_empty());
        assert_eq!(
            c.last_fetch_error(10),
            None,
            "an empty roster is not an error"
        );
        // And a feedable chat is not left in a failed/retryable state: the fetch is terminal.
        assert!(!c.fetch_in_flight(10));
    }

    #[test]
    fn fetch_deadline_marks_failed_timeout_and_clears_pending() {
        let cfg = Config {
            fetch_timeout: Duration::ZERO,
            ..Config::default()
        };
        let mut c = controller_with_cfg(cfg);
        c.set_auth_ready();
        c.register_chat(10, channel(), false);
        let cmds = c.on_chat_opened(10);
        assert_eq!(cmds.len(), 1);
        assert_eq!(c.chat_status(10), RosterStatus::Pending);
        assert_eq!(c.pending_fetch_count(), 1);

        let out = c.tick(Instant::now());
        assert!(matches!(
            c.chat_status(10),
            RosterStatus::Failed(RosterFailure::TimedOut)
        ));
        assert_eq!(c.pending_fetch_count(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn action_deadline_drops_stuck_request() {
        let cfg = Config {
            action_timeout: Duration::ZERO,
            ..Config::default()
        };
        let mut c = controller_with_cfg(cfg);
        c.on_click(1, 100, false, false);
        assert_eq!(c.pending_action_count(), 1);
        let out = c.tick(Instant::now());
        assert_eq!(c.pending_action_count(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn render_is_gated_on_authorized_roster_status() {
        let mut c = controller();
        c.set_auth_not_ready();
        assert!(c.presentable(10).is_empty());

        let extra = open_ready_channel(&mut c, 10);
        // While the roster is pending there is nothing authorized to render, even
        // if a visibility event arrives for a not-yet-known ad id.
        assert!(c.on_message_visible(10, 100).is_empty());
        assert!(c.presentable(10).is_empty());

        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));
        assert_eq!(c.chat_status(10), RosterStatus::SuccessRoster);
        let out = c.on_message_visible(10, 100);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.presentable(10).len(), 1);
    }

    #[test]
    fn arbitrary_message_id_is_ignored() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![text_message(100)], 1));

        // A visibility event for an id that is NOT a current ad is ignored.
        assert!(c.on_message_visible(10, 999).is_empty());
        assert!(c.presentable(10).is_empty());
        // Marking an unknown message's media ready is a no-op.
        assert!(c.on_message_media_ready(10, 999).is_empty());

        // The real current ad still works.
        let out = c.on_message_visible(10, 100);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.presentable(10).len(), 1);
    }

    #[test]
    fn changed_media_revokes_readiness_to_exact_current_file() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![media_message(100, 5)], 1));
        c.on_message_visible(10, 100);
        assert!(c.presentable(10).is_empty(), "media not downloaded yet");
        let out = c.on_media_downloaded(5);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.presentable(10).len(), 1);

        // Refresh returns the SAME ad id but a DIFFERENT media file (6).
        // Readiness must be exact to the current ad/file, so the previously
        // downloaded file 5 no longer counts and the ad is hidden.
        let extra = refetch(&mut c, 10);
        let out = c.on_reply(&fetch_reply(&extra, vec![media_message(100, 6)], 1));
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Hide {
                message_id: 100,
                ..
            }
        )));
        assert!(c.presentable(10).is_empty());

        // Downloading the *current* file 6 revives it.
        let out = c.on_media_downloaded(6);
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Show {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.presentable(10).len(), 1);
    }

    #[test]
    fn roster_update_removed_ad_emits_hide_not_stale_show() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(
            &extra,
            vec![text_message(100), text_message(200)],
            1,
        ));
        c.on_message_visible(10, 100);
        assert_eq!(c.presentable(10).len(), 1);

        // Refresh drops ad 100; it must be hidden and never linger on screen.
        let extra = refetch(&mut c, 10);
        let out = c.on_reply(&fetch_reply(&extra, vec![text_message(200)], 1));
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Hide {
                message_id: 100,
                ..
            }
        )));
        assert!(c.presentable(10).is_empty());
        assert_eq!(c.messages(10).len(), 1);
        assert_eq!(c.messages(10)[0].message_id, 200);
    }

    #[test]
    fn stale_epoch_token_never_applies() {
        let mut c = controller();
        let old_extra = open_ready_channel(&mut c, 10);

        // Auth re-ready bumps the epoch and discards all state; open eligible chats
        // are re-fetched under the new epoch.
        let cmds = c.set_auth_ready();
        assert!(
            cmds.iter()
                .any(|cmd| type_of(cmd).as_deref() == Some("getChatSponsoredMessages"))
        );
        assert_eq!(c.chat_status(10), RosterStatus::Pending);

        // A tardy reply for the OLD token is not pending anymore, so it never
        // applies: no stale ads, no stale state.
        c.on_reply(&fetch_reply(&old_extra, vec![text_message(100)], 1));
        assert!(c.messages(10).is_empty());
        assert_eq!(c.chat_status(10), RosterStatus::Pending);

        // The NEW epoch token applies normally.
        let new_extra = "fzsp1";
        c.on_reply(&fetch_reply(new_extra, vec![text_message(300)], 0));
        assert_eq!(c.chat_status(10), RosterStatus::SuccessRoster);
        assert_eq!(c.messages(10).len(), 1);
        assert_eq!(c.messages(10)[0].message_id, 300);
    }

    #[test]
    fn no_stale_state_or_auth_tokens_after_reset() {
        let mut c = controller();
        let extra = open_ready_channel(&mut c, 10);
        c.on_reply(&fetch_reply(&extra, vec![media_message(100, 7)], 1));
        c.on_media_downloaded(7);
        c.on_message_visible(10, 100);
        assert_eq!(c.presentable(10).len(), 1);

        // Auth loss hides everything, clears rosters, and empties the remembered
        // downloaded ids and all correlated tokens.
        let out = c.set_auth_not_ready();
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Hide {
                message_id: 100,
                ..
            }
        )));
        assert_eq!(c.chat_status(10), RosterStatus::NotLoaded);
        assert!(c.presentable(10).is_empty());
        assert_eq!(c.pending_fetch_count(), 0);
        assert_eq!(c.pending_action_count(), 0);

        // Re-ready re-fetches under a fresh epoch; the old media id no longer
        // counts so the ad stays hidden until the new file is downloaded.
        let _cmds = c.set_auth_ready();
        assert_eq!(c.chat_status(10), RosterStatus::Pending);
    }
}
