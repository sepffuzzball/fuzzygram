//! Bounded, correlated join-request manager: list, approve, decline.
//!
//! This module owns the admin *pending join requests* slice of a chat. It lists
//! `getChatJoinRequests` (paged at [`PAGE_LIMIT`], offset by the last request so
//! the server-side cursor advances), approves/declines one request
//! (`processChatJoinRequest`), and approves/declines all pending requests
//! (`processChatJoinRequests`, always confirm-gated). It is deliberately
//! **self-contained**: it parses raw JSON, tags every correlated request with a
//! unique `fzjr` `@extra`, and never touches the session, parse dispatch, or
//! chats/accounts. The lead wires it in, sends each [`Cmd::Send`] JSON verbatim,
//! routes raw replies back through [`JoinRequests::on_reply`], and renders the
//! list via [`show`]. It never logs message text.
//!
//! # Pinned schema
//!
//! ```text
//! getChatJoinRequests chat_id:int53 invite_link:string query:string
//!     offset_request:chatJoinRequest limit:int32 = ChatJoinRequests;
//! chatJoinRequests total_count:int32 requests:vector<chatJoinRequest> = ChatJoinRequests;
//! chatJoinRequest user_id:int53 date:int32 bio:string = ChatJoinRequest;
//! processChatJoinRequest chat_id:int53 user_id:int53 approve:Bool = Ok;
//! processChatJoinRequests chat_id:int53 invite_link:string approve:Bool = Ok;
//! ```
//!
//! # Correctness contract
//!
//! * **Exact correlation per auth epoch / token.** Every request carries a unique
//!   `@extra` token (prefix [`TOKEN_PREFIX`]) recorded with the auth epoch it was
//!   issued under; a reply is only applied when the token matches the outstanding
//!   request **and** that epoch is current. Foreign/expired replies are dropped.
//! * **No optimistic removal.** A row is removed only when the server returns `ok`
//!   for its `processChatJoinRequest`; an `error` leaves it in place.
//! * **Explicit confirmation + server authority.** Approve-all / decline-all enter
//!   an armed confirmation phase ([`JoinRequests::pending`]); only
//!   [`JoinRequests::confirm_all`] issues the `processChatJoinRequests`.
//! * **Fail closed.** A malformed/missing `@type`, a mismatched scope, or an
//!   `error` surfaces a generic note and never mutates list state with garbage.
//! * **Bounded.** The request list is capped at [`MAX_REQUESTS`]; only one request
//!   is in flight at a time.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

// ------------------------------------------------------------------ constants

/// Prefix for every `@extra` token this module generates. The lead should route
/// raw replies whose `@extra` begins with this prefix to [`JoinRequests::on_reply`]
/// (or route everything, which is also safe).
pub const TOKEN_PREFIX: &str = "fzjr";

/// Default bound on how long a correlated request may remain in flight before it
/// is surfaced as a timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Page size for `getChatJoinRequests`.
pub const PAGE_LIMIT: i32 = 50;

/// Hard cap on the number of join-request rows retained.
pub const MAX_REQUESTS: usize = 200;

/// Maximum `limit` accepted by the schema (`getChatJoinRequests` caps at 100).
pub const MAX_LIMIT: i32 = 100;

/// Process-global counter so a token is never recycled across sessions.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Whether an `@extra` was allocated by this join-request manager. Only
/// digit-suffixed tokens (`fzjr<n>`) are claimed, since that is the exact shape
/// this module allocates (never a bare `fzjr`, never `fzjrX`).
#[must_use]
pub fn is_join_requests_extra(extra: &str) -> bool {
    extra
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// A fresh, unique `@extra` token in this module's prefix. `None` only on
/// (theoretical) `u64` exhaustion.
fn fresh_token() -> Option<String> {
    NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{TOKEN_PREFIX}{n}"))
}

// ---------------------------------------------------------------- typed model

/// A pending join request (mirror of the `chatJoinRequest` struct). `user_id` is
/// required by parse; `date`/`bio` default to safe values when omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRequest {
    pub user_id: i64,
    pub date: i32,
    pub bio: String,
}

impl JoinRequest {
    /// Parse a `chatJoinRequest` object. Fails closed on a missing/mistyped
    /// `user_id`.
    #[must_use]
    pub fn parse(v: &Value) -> Option<Self> {
        Some(JoinRequest {
            user_id: i64_at(v, "user_id")?,
            date: i32_at(v, "date").unwrap_or(0),
            bio: v
                .get("bio")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }

    /// The TDLib `chatJoinRequest` object (used as `offset_request` for paging).
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "@type": "chatJoinRequest",
            "user_id": self.user_id,
            "date": self.date,
            "bio": self.bio,
        })
    }

    /// A short, non-secret human label for UI text.
    #[must_use]
    pub fn label(&self) -> String {
        format!("user {}", self.user_id)
    }
}

// ------------------------------------------------------------- request builders

/// Build a correlated `getChatJoinRequests` request. `offset_request` is `null`
/// from the beginning, or the last [`JoinRequest`] of a prior page (paging by the
/// last request). `invite_link` empty means all links; `query` is a search term.
#[must_use]
pub fn get_join_requests_json(
    chat_id: i64,
    invite_link: &str,
    query: &str,
    offset_request: Option<&JoinRequest>,
    limit: i32,
    extra: &str,
) -> String {
    json!({
        "@type": "getChatJoinRequests",
        "@extra": extra,
        "chat_id": chat_id,
        "invite_link": invite_link,
        "query": query,
        "offset_request": offset_request.map(JoinRequest::to_value).unwrap_or(Value::Null),
        "limit": limit.clamp(1, MAX_LIMIT),
    })
    .to_string()
}

/// Build a correlated `processChatJoinRequest` request (approve/decline one).
#[must_use]
pub fn process_one_json(chat_id: i64, user_id: i64, approve: bool, extra: &str) -> String {
    json!({
        "@type": "processChatJoinRequest",
        "@extra": extra,
        "chat_id": chat_id,
        "user_id": user_id,
        "approve": approve,
    })
    .to_string()
}

/// Build a correlated `processChatJoinRequests` request (approve/decline all).
#[must_use]
pub fn process_all_json(chat_id: i64, invite_link: &str, approve: bool, extra: &str) -> String {
    json!({
        "@type": "processChatJoinRequests",
        "@extra": extra,
        "chat_id": chat_id,
        "invite_link": invite_link,
        "approve": approve,
    })
    .to_string()
}

// ------------------------------------------------------------------ coordinator

/// A side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Send this JSON to TDLib verbatim.
    Send(String),
}

/// An armed, not-yet-confirmed approve-all/decline-all action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    ApproveAll { invite_link: String },
    DeclineAll { invite_link: String },
}

enum FlightKind {
    List {
        chat: i64,
    },
    Process {
        chat: i64,
        user_id: i64,
        approve: bool,
    },
    ProcessAll {
        chat: i64,
        approve: bool,
        invite_link: String,
    },
}

struct InFlight {
    token: String,
    epoch: u64,
    deadline: Instant,
    kind: FlightKind,
}

/// Bounded, correlated join-request manager. Scoped to exactly one chat at a time.
/// The lead owns the session/UI and calls [`reset`](Self::reset) on auth loss or
/// chat switch.
pub struct JoinRequests {
    ttl: Duration,
    epoch: u64,
    now: Instant,
    chat: Option<i64>,
    invite_link: String,
    /// The invite-link filter the *current* list reflects (a fresh first-page
    /// request was issued for it). `None` before the first page.
    list_invite_link: Option<String>,
    requests: Vec<JoinRequest>,
    total_count: Option<i32>,
    next_offset: Option<JoinRequest>,
    at_end: bool,
    flight: Option<InFlight>,
    pending: Option<Pending>,
    list_error: Option<String>,
}

impl Default for JoinRequests {
    fn default() -> Self {
        Self::new()
    }
}

impl JoinRequests {
    /// Create a manager with the default timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Create a manager with a custom timeout (for tests / tuning).
    #[must_use]
    pub fn with_timeout(ttl: Duration) -> Self {
        Self {
            ttl,
            epoch: 0,
            now: Instant::now(),
            chat: None,
            invite_link: String::new(),
            list_invite_link: None,
            requests: Vec::new(),
            total_count: None,
            next_offset: None,
            at_end: false,
            flight: None,
            pending: None,
            list_error: None,
        }
    }

    /// Set the correlation clock (auth epoch and wall-clock). The lead calls this
    /// before issuing requests so tokens/deadlines are bound to the current scope.
    pub fn set_clock(&mut self, epoch: u64, now: Instant) {
        self.epoch = epoch;
        self.now = now;
    }

    /// Set the invite-link filter (empty = all links). Used for both listing and
    /// the approve-all/decline-all scope. If the filter differs from the one the
    /// current list was fetched with and a chat is bound (and no request is in
    /// flight), re-issue a fresh first-page request bound to the new filter and
    /// return it. This binds the filter to the list instead of letting a stale
    /// unfiltered page linger.
    pub fn set_invite_link(&mut self, invite_link: &str) -> Option<Cmd> {
        self.invite_link = invite_link.to_string();
        if self.list_invite_link.as_deref() == Some(self.invite_link.as_str()) {
            return None;
        }
        if self.chat.is_some() && self.flight.is_none() {
            return self.refresh_first_page();
        }
        None
    }

    /// Rebind the list to a *new* first-page request carrying `invite_link`,
    /// replacing the current rows/paging/total and dropping any armed confirmation
    /// (the scope changed, so a stale approve-all scope must not persist). Fails
    /// closed (returns `None`) when a chat is not bound or a request is in flight.
    fn start_first_page(&mut self, chat: i64, invite_link: &str) -> Option<Cmd> {
        if self.flight.is_some() {
            return None;
        }
        self.requests.clear();
        self.total_count = None;
        self.next_offset = None;
        self.at_end = false;
        self.list_error = None;
        self.pending = None;
        self.list_invite_link = Some(invite_link.to_string());
        let token = fresh_token()?;
        let json = get_join_requests_json(chat, invite_link, "", None, PAGE_LIMIT, &token);
        self.flight = Some(InFlight {
            token,
            epoch: self.epoch,
            deadline: self.now + self.ttl,
            kind: FlightKind::List { chat },
        });
        Some(Cmd::Send(json))
    }

    /// Clear the list and issue a fresh first-page request bound to the *current*
    /// invite-link filter.
    fn refresh_first_page(&mut self) -> Option<Cmd> {
        let chat = self.chat?;
        let invite_link = self.invite_link.clone();
        self.start_first_page(chat, &invite_link)
    }

    /// The current invite-link filter. Only tests read it back (the render flow
    /// binds the text field to the UI state and pushes it via
    /// [`JoinRequests::set_invite_link`]).
    #[must_use]
    #[cfg(test)]
    pub fn invite_link(&self) -> &str {
        &self.invite_link
    }

    /// Whether any correlated request is outstanding. While true the UI should not
    /// issue a new one.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.flight.is_some()
    }

    /// The armed approve-all/decline-all confirmation, if any.
    #[must_use]
    pub fn pending(&self) -> &Option<Pending> {
        &self.pending
    }

    /// The tracked chat, if any.
    #[must_use]
    pub fn chat(&self) -> Option<i64> {
        self.chat
    }

    /// The loaded request rows (bounded at [`MAX_REQUESTS`]).
    #[must_use]
    pub fn requests(&self) -> &[JoinRequest] {
        &self.requests
    }

    /// The total pending count from the server, if reported.
    #[must_use]
    pub fn total_count(&self) -> Option<i32> {
        self.total_count
    }

    /// Whether another page of requests is still available. Set from the actual
    /// page fullness (a short page ends paging), so removals never make it spin.
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.chat.is_some() && !self.at_end && self.next_offset.is_some()
    }

    /// The last generic list/process error, if any.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.list_error.as_deref()
    }

    /// The earliest in-flight deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.flight.as_ref().map(|f| f.deadline)
    }

    // -------------------------------------------------------------- listing

    /// Bind to `chat_id` and issue the first `getChatJoinRequests` page. Refuses
    /// while a request is in flight. Resets any prior rows/scope.
    pub fn open(&mut self, chat_id: i64, epoch: u64, now: Instant) -> Option<Cmd> {
        if self.flight.is_some() {
            return None;
        }
        self.epoch = epoch;
        self.now = now;
        self.chat = Some(chat_id);
        self.requests.clear();
        self.total_count = None;
        self.next_offset = None;
        self.at_end = false;
        self.list_error = None;
        self.pending = None;
        self.list_invite_link = Some(self.invite_link.clone());
        let token = fresh_token()?;
        let json = get_join_requests_json(chat_id, &self.invite_link, "", None, PAGE_LIMIT, &token);
        self.flight = Some(InFlight {
            token,
            epoch,
            deadline: now + self.ttl,
            kind: FlightKind::List { chat: chat_id },
        });
        Some(Cmd::Send(json))
    }

    /// Fetch the next page, offset by the last request of the previous page.
    pub fn load_more(&mut self) -> Option<Cmd> {
        let chat = self.chat?;
        if self.flight.is_some() || !self.has_more() {
            return None;
        }
        let token = fresh_token()?;
        let json = get_join_requests_json(
            chat,
            &self.invite_link,
            "",
            self.next_offset.as_ref(),
            PAGE_LIMIT,
            &token,
        );
        self.flight = Some(InFlight {
            token,
            epoch: self.epoch,
            deadline: self.now + self.ttl,
            kind: FlightKind::List { chat },
        });
        Some(Cmd::Send(json))
    }

    // ----------------------------------------------------- process one/all

    /// Approve a single pending request. Returns the `processChatJoinRequest` JSON,
    /// or `None` if no scope/row or a request is already in flight.
    pub fn approve(&mut self, user_id: i64) -> Option<Cmd> {
        self.process(user_id, true)
    }

    /// Decline a single pending request.
    pub fn decline(&mut self, user_id: i64) -> Option<Cmd> {
        self.process(user_id, false)
    }

    fn process(&mut self, user_id: i64, approve: bool) -> Option<Cmd> {
        let chat = self.chat?;
        if self.flight.is_some() {
            return None;
        }
        self.list_error = None;
        let token = fresh_token()?;
        let json = process_one_json(chat, user_id, approve, &token);
        self.flight = Some(InFlight {
            token,
            epoch: self.epoch,
            deadline: self.now + self.ttl,
            kind: FlightKind::Process {
                chat,
                user_id,
                approve,
            },
        });
        Some(Cmd::Send(json))
    }

    /// Arm an approve-all for `invite_link` (empty = all links). Nothing is sent
    /// until [`confirm_all`](Self::confirm_all).
    pub fn request_approve_all(&mut self, invite_link: &str) {
        self.pending = Some(Pending::ApproveAll {
            invite_link: invite_link.to_string(),
        });
    }

    /// Arm a decline-all for `invite_link` (empty = all links). Confirm-gated.
    pub fn request_decline_all(&mut self, invite_link: &str) {
        self.pending = Some(Pending::DeclineAll {
            invite_link: invite_link.to_string(),
        });
    }

    /// Cancel an armed approve-all/decline-all.
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Confirm the armed approve-all/decline-all, issuing `processChatJoinRequests`.
    pub fn confirm_all(&mut self) -> Option<Cmd> {
        let chat = self.chat?;
        if self.flight.is_some() {
            return None;
        }
        let pending = self.pending.take()?;
        let (approve, invite_link) = match pending {
            Pending::ApproveAll { invite_link } => (true, invite_link),
            Pending::DeclineAll { invite_link } => (false, invite_link),
        };
        self.list_error = None;
        let token = fresh_token()?;
        let json = process_all_json(chat, &invite_link, approve, &token);
        self.flight = Some(InFlight {
            token,
            epoch: self.epoch,
            deadline: self.now + self.ttl,
            kind: FlightKind::ProcessAll {
                chat,
                approve,
                invite_link,
            },
        });
        Some(Cmd::Send(json))
    }

    // --------------------------------------------------------- correlation

    /// Process a raw reply tagged `fzjr`. Foreign tokens and stale epochs are
    /// dropped. A process-one `ok` removes that row; a process-all `ok` clears the
    /// list. Returns any follow-up request to send (`None` — removals are applied
    /// directly, no re-list).
    #[must_use]
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Option<Cmd> {
        self.expire(now);
        let v: Value = serde_json::from_str(raw).ok()?;
        let extra = v["@extra"].as_str()?;
        let flight = self.flight.take()?;
        if flight.token != extra {
            // A foreign token: restore the outstanding flight untouched so the
            // foreign reply is ignored without consuming our request.
            self.flight = Some(flight);
            return None;
        }
        if flight.epoch != epoch {
            // Stale epoch: the request is dropped with no state change.
            return None;
        }
        match flight.kind {
            FlightKind::List { chat } => self.apply_list_reply(&v, chat),
            FlightKind::Process {
                chat,
                user_id,
                approve,
            } => {
                if self.chat != Some(chat) {
                    return None;
                }
                if self.is_ok(&v) {
                    self.requests.retain(|r| r.user_id != user_id);
                    self.list_error = None;
                } else if approve {
                    self.list_error = Some("Couldn’t approve that request.".to_string());
                } else {
                    self.list_error = Some("Couldn’t decline that request.".to_string());
                }
                None
            }
            FlightKind::ProcessAll {
                chat,
                approve,
                invite_link,
            } => {
                if self.chat != Some(chat) {
                    return None;
                }
                if self.is_ok(&v) {
                    // The scope was mutated, so re-list the *same* invite-link scope
                    // (not all rows): clearing the whole list would show requests from
                    // other links that are still pending. A fresh first page bound to
                    // the approve/decline scope is authoritative.
                    self.list_error = None;
                    return self.start_first_page(chat, &invite_link);
                }
                if approve {
                    self.list_error = Some("Couldn’t approve the requests.".to_string());
                } else {
                    self.list_error = Some("Couldn’t decline the requests.".to_string());
                }
                None
            }
        }
    }

    fn apply_list_reply(&mut self, v: &Value, chat: i64) -> Option<Cmd> {
        if self.chat != Some(chat) {
            return None;
        }
        match v.get("@type").and_then(Value::as_str) {
            Some("chatJoinRequests") => match parse_page(v) {
                Some((total, page)) => {
                    // Capture the last row of *this* page before appending so the
                    // next load_more offsets past the most recent request we have
                    // seen, not a stale one from a prior page.
                    let page_last = page.last().cloned();
                    let page_len = page.len();
                    for row in page {
                        if !self.requests.iter().any(|r| r.user_id == row.user_id)
                            && self.requests.len() < MAX_REQUESTS
                        {
                            self.requests.push(row);
                        }
                    }
                    self.total_count = Some(total);
                    // A page shorter than PAGE_LIMIT (or empty) ends paging.
                    self.at_end = page_len < PAGE_LIMIT as usize;
                    self.next_offset = page_last.or_else(|| self.requests.last().cloned());
                    self.list_error = None;
                }
                None => {
                    self.list_error = Some("Couldn’t read the join requests.".to_string());
                }
            },
            Some("error") => {
                self.list_error = Some("Couldn’t load the join requests.".to_string());
            }
            _ => {
                self.list_error = Some("Couldn’t load the join requests.".to_string());
            }
        }
        None
    }

    fn is_ok(&self, v: &Value) -> bool {
        v.get("@type").and_then(Value::as_str) == Some("ok")
    }

    /// Expire an in-flight request whose deadline has passed, surfacing a generic
    /// note. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        if let Some(flight) = &self.flight
            && flight.deadline <= now
        {
            match &flight.kind {
                FlightKind::List { .. } => {
                    self.list_error = Some("Loading the join requests timed out.".to_string());
                }
                FlightKind::Process { .. } | FlightKind::ProcessAll { .. } => {
                    self.list_error = Some("Updating the requests timed out.".to_string());
                }
            }
            self.flight = None;
            return true;
        }
        false
    }

    /// Drop all state (auth loss / chat switch).
    pub fn reset(&mut self) {
        self.chat = None;
        self.requests.clear();
        self.total_count = None;
        self.next_offset = None;
        self.at_end = false;
        self.flight = None;
        self.pending = None;
        self.list_error = None;
    }
}

// ------------------------------------------------------------- json helpers

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    i64_at(v, key).and_then(|x| i32::try_from(x).ok())
}

fn parse_page(v: &Value) -> Option<(i32, Vec<JoinRequest>)> {
    let total = i32_at(v, "total_count")?;
    let requests = v["requests"]
        .as_array()?
        .iter()
        .filter_map(JoinRequest::parse)
        .collect();
    Some((total, requests))
}

// ------------------------------------------------------------------ egui UI

/// Host-owned ephemeral egui state for the join-request panel.
#[derive(Debug, Clone, Default)]
pub struct JoinRequestsUiState {
    /// Draft invite-link filter (empty = all links). Applied via
    /// [`JoinRequests::set_invite_link`] each frame.
    pub invite_link: String,
}

/// Render the join-request panel. Produces the commands the host must send. The
/// host must set the clock ([`JoinRequests::set_clock`]) before rendering so
/// approve/decline/confirm can issue correlated requests. `name_of` maps a user id
/// to a display label (the panel never fetches names itself).
pub fn show(ui: &mut egui::Ui, jr: &mut JoinRequests, state: &mut JoinRequestsUiState) -> Vec<Cmd> {
    let mut cmds = Vec::new();
    // Binding the filter to a fresh first-page request (when it changes) is a
    // send-producing step, so push any resulting command.
    if let Some(cmd) = jr.set_invite_link(&state.invite_link) {
        cmds.push(cmd);
    }

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Join requests").strong());
        if let Some(total) = jr.total_count() {
            ui.weak(format!("· {total} pending"));
        } else if !jr.in_flight() && jr.chat().is_some() {
            ui.weak("(awaiting list)");
        }
    });
    ui.horizontal(|ui| {
        ui.label("Link filter:");
        ui.add(
            egui::TextEdit::singleline(&mut state.invite_link)
                .hint_text("empty = all links")
                .desired_width(ui.available_width() * 0.6),
        );
    });

    // Armed approve-all/decline-all confirmation. The exact scope is shown so the
    // user knows whether they are approving/declining a single link or all links.
    match jr.pending().clone() {
        Some(Pending::ApproveAll { invite_link }) => {
            let scope = scope_label(&invite_link);
            ui.horizontal(|ui| {
                ui.label(format!("Approve all pending requests from {scope}?"));
                if ui.button("Approve all").clicked()
                    && let Some(cmd) = jr.confirm_all()
                {
                    cmds.push(cmd);
                }
                if ui.button("Cancel").clicked() {
                    jr.cancel();
                }
            });
        }
        Some(Pending::DeclineAll { invite_link }) => {
            let scope = scope_label(&invite_link);
            ui.horizontal(|ui| {
                ui.label(format!("Decline all pending requests from {scope}?"));
                if ui.button("Decline all").clicked()
                    && let Some(cmd) = jr.confirm_all()
                {
                    cmds.push(cmd);
                }
                if ui.button("Cancel").clicked() {
                    jr.cancel();
                }
            });
        }
        None => {
            let busy = jr.in_flight();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("Approve all"))
                    .clicked()
                {
                    jr.request_approve_all(&state.invite_link);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Decline all"))
                    .clicked()
                {
                    jr.request_decline_all(&state.invite_link);
                }
            });
        }
    }

    // Row list.
    let busy = jr.in_flight();
    for req in jr.requests().to_vec() {
        let name = req.label();
        ui.horizontal(|ui| {
            ui.label(name);
            if !req.bio.is_empty() {
                ui.weak(format!("· {}", req.bio));
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Approve"))
                .clicked()
                && let Some(cmd) = jr.approve(req.user_id)
            {
                cmds.push(cmd);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Decline"))
                .clicked()
                && let Some(cmd) = jr.decline(req.user_id)
            {
                cmds.push(cmd);
            }
        });
    }
    if jr.requests().is_empty() && !jr.in_flight() {
        ui.weak("No pending requests.");
    }

    if jr.has_more()
        && ui.button("Load more").clicked()
        && let Some(cmd) = jr.load_more()
    {
        cmds.push(cmd);
    }

    if let Some(err) = jr.error() {
        ui.colored_label(egui::Color32::RED, err);
    }

    cmds
}

/// A human-scope label for an armed approve-all/decline-all confirmation: "all links"
/// for the empty filter, otherwise the exact link.
fn scope_label(invite_link: &str) -> String {
    if invite_link.is_empty() {
        "all links".to_string()
    } else {
        format!("the link {invite_link}")
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "fzjr0";

    fn req(user: i64, bio: &str) -> Value {
        json!({
            "@type": "chatJoinRequest",
            "user_id": user,
            "date": 123,
            "bio": bio,
        })
    }

    #[test]
    fn is_join_requests_extra_prefix() {
        assert!(is_join_requests_extra("fzjr0"));
        assert!(is_join_requests_extra("fzjr123"));
        assert!(!is_join_requests_extra("fzjr"));
        assert!(!is_join_requests_extra("fzjrX"));
        assert!(!is_join_requests_extra("fzme0"));
        assert!(!is_join_requests_extra("fzci0"));
    }

    #[test]
    fn get_join_requests_json_null_offset() {
        let wire: Value =
            serde_json::from_str(&get_join_requests_json(5, "", "", None, 50, TOKEN)).unwrap();
        assert_eq!(wire["@type"], "getChatJoinRequests");
        assert_eq!(wire["chat_id"], 5);
        assert_eq!(wire["invite_link"], "");
        assert_eq!(wire["query"], "");
        assert_eq!(wire["offset_request"], Value::Null);
        assert_eq!(wire["limit"], 50);
    }

    #[test]
    fn get_join_requests_json_offset_by_last_request() {
        let last = JoinRequest {
            user_id: 7,
            date: 99,
            bio: "bio".into(),
        };
        let wire: Value =
            serde_json::from_str(&get_join_requests_json(5, "", "", Some(&last), 50, TOKEN))
                .unwrap();
        assert_eq!(
            wire["offset_request"],
            json!({
                "@type": "chatJoinRequest",
                "user_id": 7,
                "date": 99,
                "bio": "bio",
            })
        );
    }

    #[test]
    fn get_join_requests_json_clamps_limit() {
        let wire: Value =
            serde_json::from_str(&get_join_requests_json(5, "", "", None, 1000, TOKEN)).unwrap();
        assert_eq!(wire["limit"], MAX_LIMIT);
    }

    #[test]
    fn process_one_and_all_json() {
        let one: Value = serde_json::from_str(&process_one_json(5, 7, true, TOKEN)).unwrap();
        assert_eq!(one["@type"], "processChatJoinRequest");
        assert_eq!(one["user_id"], 7);
        assert_eq!(one["approve"], true);

        let all: Value = serde_json::from_str(&process_all_json(5, "link", false, TOKEN)).unwrap();
        assert_eq!(all["@type"], "processChatJoinRequests");
        assert_eq!(all["invite_link"], "link");
        assert_eq!(all["approve"], false);
    }

    #[test]
    fn join_request_parse_fails_closed_on_missing_user() {
        assert_eq!(JoinRequest::parse(&req(7, "hi")).unwrap().user_id, 7);
        assert_eq!(
            JoinRequest::parse(&json!({ "@type": "chatJoinRequest", "date": 1 })),
            None
        );
    }

    #[test]
    fn open_issues_first_list_and_stores_rows_on_reply() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        let Cmd::Send(json) = j.open(5, 1, j.now).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "getChatJoinRequests");
        let token = v["@extra"].as_str().unwrap().to_string();
        assert!(j.in_flight());

        let reply = json!({
            "@type": "chatJoinRequests",
            "@extra": token,
            "total_count": 2,
            "requests": [req(1, "a"), req(2, "b")],
        })
        .to_string();
        assert!(j.on_reply(&reply, 1, j.now).is_none());
        assert_eq!(j.requests().len(), 2);
        assert_eq!(j.total_count(), Some(2));
        assert!(!j.in_flight());
        // Short page (2 < PAGE_LIMIT) → no more pages.
        assert!(!j.has_more(), "page len 2 < PAGE_LIMIT → at_end");
    }

    #[test]
    fn paging_offsets_by_last_request_and_ends_on_short_page() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();

        // First page: exactly PAGE_LIMIT rows → more to load.
        let page1: Vec<Value> = (0..PAGE_LIMIT).map(|i| req(i as i64, "")).collect();
        let token1 = j.flight.as_ref().unwrap().token.clone();
        let reply1 = json!({
            "@type": "chatJoinRequests",
            "@extra": token1,
            "total_count": 51,
            "requests": page1,
        })
        .to_string();
        assert!(j.on_reply(&reply1, 1, j.now).is_none());
        assert_eq!(j.requests().len(), PAGE_LIMIT as usize);
        assert!(j.has_more());

        // load_more must offset by the last request of the previous page.
        let Cmd::Send(json) = j.load_more().unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["offset_request"]["@type"], "chatJoinRequest");
        assert_eq!(v["offset_request"]["user_id"], (PAGE_LIMIT - 1) as i64);

        // A short final page ends paging.
        let token2 = j.flight.as_ref().unwrap().token.clone();
        let reply2 = json!({
            "@type": "chatJoinRequests",
            "@extra": token2,
            "total_count": 51,
            "requests": [req(50, "last")],
        })
        .to_string();
        assert!(j.on_reply(&reply2, 1, j.now).is_none());
        assert_eq!(j.requests().len(), (PAGE_LIMIT + 1) as usize);
        assert!(!j.has_more(), "a short page ends paging");
    }

    #[test]
    fn approve_removes_row_only_on_ok() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();
        let reply = json!({
            "@type": "chatJoinRequests",
            "@extra": token,
            "total_count": 2,
            "requests": [req(1, "a"), req(2, "b")],
        })
        .to_string();
        assert!(j.on_reply(&reply, 1, j.now).is_none());

        let Cmd::Send(json) = j.approve(1).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "processChatJoinRequest");
        assert_eq!(v["approve"], true);
        let token = v["@extra"].as_str().unwrap().to_string();

        // Error → row kept.
        assert!(
            j.on_reply(
                &json!({ "@type": "error", "@extra": token, "code": 400, "message": "x" })
                    .to_string(),
                1,
                j.now
            )
            .is_none()
        );
        assert_eq!(j.requests().len(), 2);

        // Re-approve and ok → row removed (no optimistic removal).
        let Cmd::Send(json) = j.approve(1).unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        let token = v["@extra"].as_str().unwrap().to_string();
        assert!(
            j.on_reply(
                &json!({ "@type": "ok", "@extra": token }).to_string(),
                1,
                j.now
            )
            .is_none()
        );
        assert_eq!(j.requests().len(), 1, "row removed only on server ok");
        assert!(!j.requests().iter().any(|r| r.user_id == 1));
    }

    #[test]
    fn approve_all_requires_armed_confirmation() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        // Consume the list flight.
        let token = j.flight.as_ref().unwrap().token.clone();
        assert!(
            j.on_reply(
                &json!({
                    "@type": "chatJoinRequests", "@extra": token, "total_count": 2,
                    "requests": [req(1, ""), req(2, "")]
                })
                .to_string(),
                1,
                j.now
            )
            .is_none()
        );

        // Arm only: nothing sent.
        j.request_approve_all("");
        assert!(j.pending().is_some());
        assert!(!j.in_flight());

        // Confirm issues the request and clears the armed state.
        let Cmd::Send(json) = j.confirm_all().unwrap();
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["@type"], "processChatJoinRequests");
        assert_eq!(v["approve"], true);
        assert!(j.pending().is_none());

        // Server ok refetches the same scope (empty = all links) instead of merely
        // clearing the list, so the rows always reflect the filter the user acted on.
        let token = v["@extra"].as_str().unwrap().to_string();
        let Some(Cmd::Send(refetch)) = j.on_reply(
            &json!({ "@type": "ok", "@extra": token }).to_string(),
            1,
            j.now,
        ) else {
            panic!("server ok must issue a fresh first page for the scope");
        };
        let rv: Value = serde_json::from_str(&refetch).unwrap();
        assert_eq!(rv["@type"], "getChatJoinRequests");
        assert_eq!(rv["invite_link"], "");
        assert!(j.requests().is_empty());
    }

    #[test]
    fn cancel_drops_armed_all_without_sending() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();
        assert!(
            j.on_reply(
                &json!({
                    "@type": "chatJoinRequests", "@extra": token, "total_count": 0, "requests": []
                })
                .to_string(),
                1,
                j.now
            )
            .is_none()
        );

        j.request_decline_all("");
        assert!(j.pending().is_some());
        j.cancel();
        assert!(j.pending().is_none());
        assert!(!j.in_flight());
        assert!(j.confirm_all().is_none());
    }

    #[test]
    fn foreign_token_and_stale_epoch_are_dropped() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();

        // Foreign token (other coordinator) ignored.
        assert!(j.on_reply(&json!({
            "@type": "chatJoinRequests", "@extra": "fzjr999", "total_count": 1, "requests": [req(1, "")]
        }).to_string(), 1, j.now).is_none());
        assert!(j.in_flight(), "foreign reply must not consume the flight");
        assert!(j.requests().is_empty());

        // Stale epoch: the flight is cleared with no state change.
        assert!(j.on_reply(&json!({
            "@type": "chatJoinRequests", "@extra": token, "total_count": 1, "requests": [req(1, "")]
        }).to_string(), 2, j.now).is_none());
        assert!(!j.in_flight(), "stale epoch must clear the flight");
        assert!(j.requests().is_empty(), "stale epoch must not mutate rows");
    }

    #[test]
    fn timeout_expires_list() {
        let mut j = JoinRequests::with_timeout(Duration::from_secs(1));
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let late = j.now + Duration::from_secs(2);
        assert!(j.expire(late));
        assert!(!j.in_flight());
        assert!(j.error().is_some());
    }

    #[test]
    fn reset_drops_everything() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();
        assert!(j.on_reply(&json!({
            "@type": "chatJoinRequests", "@extra": token, "total_count": 2, "requests": [req(1, ""), req(2, "")]
        }).to_string(), 1, j.now).is_none());
        j.request_approve_all("");
        j.reset();
        assert_eq!(j.chat(), None);
        assert!(j.requests().is_empty());
        assert!(!j.in_flight());
        assert!(j.pending().is_none());
    }

    #[test]
    fn changing_filter_rebinds_to_fresh_first_page() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        let Cmd::Send(first) = j.open(5, 1, j.now).unwrap();
        let v: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["invite_link"], "");
        let token = v["@extra"].as_str().unwrap().to_string();
        let reply = json!({
            "@type": "chatJoinRequests", "@extra": token, "total_count": 1, "requests": [req(1, "a")]
        })
        .to_string();
        assert!(j.on_reply(&reply, 1, j.now).is_none());
        assert_eq!(j.requests().len(), 1, "first page loaded");

        // Changing the filter rebinds to a fresh first page bound to the new filter:
        // the stale unfiltered rows are dropped and a getChatJoinRequests is issued.
        assert!(j.set_invite_link("").is_none(), "same filter -> no refresh");
        let Cmd::Send(refresh) = j.set_invite_link("mylink").unwrap();
        let rv: Value = serde_json::from_str(&refresh).unwrap();
        assert_eq!(rv["@type"], "getChatJoinRequests");
        assert_eq!(rv["invite_link"], "mylink");
        assert!(j.requests().is_empty(), "old rows dropped on rebind");
        assert!(j.in_flight());
        // Re-applying the now-bound filter is a no-op (no needless refetch).
        assert!(j.set_invite_link("mylink").is_none());
    }

    #[test]
    fn process_all_ok_refetches_the_same_scope() {
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();
        let reply = json!({
            "@type": "chatJoinRequests", "@extra": token, "total_count": 2,
            "requests": [req(1, "a"), req(2, "b")],
        })
        .to_string();
        assert!(j.on_reply(&reply, 1, j.now).is_none());
        assert_eq!(j.requests().len(), 2);

        j.request_approve_all("mylink");
        let Cmd::Send(proc) = j.confirm_all().unwrap();
        let pv: Value = serde_json::from_str(&proc).unwrap();
        assert_eq!(pv["@type"], "processChatJoinRequests");
        assert_eq!(pv["invite_link"], "mylink");
        let proc_token = pv["@extra"].as_str().unwrap().to_string();

        // On ok the controller must NOT clear the whole list: it refetches the same
        // invite-link scope with a fresh first page (rows await the new page).
        let ok = json!({"@type":"ok","@extra":proc_token}).to_string();
        let Some(Cmd::Send(refetch)) = j.on_reply(&ok, 1, j.now) else {
            panic!("ok must issue a fresh first page for the approved scope");
        };
        let rv: Value = serde_json::from_str(&refetch).unwrap();
        assert_eq!(rv["@type"], "getChatJoinRequests");
        assert_eq!(rv["invite_link"], "mylink");
        assert!(j.requests().is_empty(), "rows await the scoped refetch");
    }

    #[test]
    fn accessors_and_lifecycle() {
        let mut j = JoinRequests::new();
        j.set_clock(9, Instant::now());
        // No chat bound yet, so a filter change must not issue a refresh (None).
        assert!(j.set_invite_link("link").is_none());
        assert_eq!(j.invite_link(), "link");
        assert_eq!(j.chat(), None);
        assert!(j.next_deadline().is_none());
        assert!(j.open(5, 9, j.now).is_some());
        assert_eq!(j.chat(), Some(5));
        assert!(j.next_deadline().is_some());
        j.reset();
        assert_eq!(j.chat(), None);
        assert!(j.requests().is_empty());
    }

    #[test]
    fn show_smoke_produces_commands() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(600.0, 400.0);
        let mut j = JoinRequests::new();
        j.set_clock(1, Instant::now());
        j.open(5, 1, j.now).unwrap();
        let token = j.flight.as_ref().unwrap().token.clone();
        assert!(
            j.on_reply(
                &json!({
                    "@type": "chatJoinRequests", "@extra": token, "total_count": 2,
                    "requests": [req(1, "a"), req(2, "b")]
                })
                .to_string(),
                1,
                j.now
            )
            .is_none()
        );

        let mut state = JoinRequestsUiState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut cmds = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                cmds = show(ui, &mut j, &mut state);
            });
        });
        // No buttons clicked → no commands.
        assert!(cmds.is_empty());
        assert_eq!(j.total_count(), Some(2));
    }
}
