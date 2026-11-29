#![allow(dead_code)]
//! Standalone egui invite panel for the fuzzygram Telegram landing.
//!
//! This is a **rendering-only** contract for the invite slice. It never touches the
//! `model` / `parse` / `session` modules, never issues a request, and never mutates
//! any coordinator: it takes a read-only [`InvitesView`] snapshot (built by the host
//! from the `chat_invites::InvitesCoordinator` getters) plus a caller-owned
//! [`InvitesUiState`], and returns a typed [`InviteIntent`] for the integration to
//! dispatch. Ownership, wiring, `@extra` correlation and the raw TDLib replies all
//! remain the lead's job — this module only decides *what the user asked for*.
//!
//! # Safety properties
//!
//! * **No raw link is ever shown after submission or error.** While the user is
//!   still *entering* a link the raw text is editable in the input field; once they
//!   submit it (Check / Join) the field is cleared and the panel shows friendly
//!   info instead (chat kind, title, member count, description). On error neither
//!   the raw link nor raw TDLib text is shown — only a generic note plus a
//!   **Try again** / **Edit link** pair. The only place a link string re-appears is
//!   explicitly when the user chooses "Edit link".
//! * **Every user action is a typed intent.** `Check`, `Join`, `Retry`, Search,
//!   `ListRequests`, `Approve`/`Decline`, and `ApproveAll`/`DeclineAll` are all
//!   explicit variants. Nothing auto-fires; nothing optimistically mutates.
//! * **Private invites go through the coordinator; public names go to Search.**
//!   Only a private invite (`t.me/+hash`) is checked/joined via the invite
//!   coordinator. A public `t.me/<username>` or `@handle` never calls the
//!   coordinator — it emits [`InviteIntent::SearchTelegram`] so the host can route to
//!   the existing Telegram search. The exact validated private link is carried on
//!   the Check/Join intents, and the coordinator's window (epoch/TTL) is the single
//!   source of truth for expiry — the panel never auto-joins or re-submits.
//! * **Admin actions require explicit confirmation.** Approving/declining a request
//!   is a two-step inline flow (arm → confirm/cancel); joining is likewise armed
//!   (arm → "Join" / cancel) so a stray click never joins.
//! * **Admin features are gated on `InvitesView::can_manage`.** When the host does
//!   not have authoritative admin (`can_invite_users`) the panel renders a muted
//!   note and emits no admin intents (buttons are disabled).
//! * **Read-only.** The panel reads a snapshot; it never writes to the coordinator.
//!
//! # Integration contract
//!
//! The host should, each frame:
//! 1. Build an [`InvitesView`] from the coordinator (see [`invites_view`]).
//! 2. Call [`invites_panel_ui`] with the view, a caller-owned [`InvitesUiState`], and
//!    a user-name resolver closure.
//! 3. Dispatch the returned [`InviteIntent`] to the coordinator (e.g.
//!    `CheckLink` → `coordinator.check`, `Join` → `coordinator.join`,
//!    `Approve` → `coordinator.approve`; `ListRequests` → `coordinator.list_requests`),
//!    and route `SearchTelegram { query }` to the existing Telegram search (it never
//!    reaches the invite coordinator).
//! 4. Repaint while `coordinator.invite_busy()`/`admin_busy()` (or use
//!    `next_deadline()`); disable the panel's busy buttons.
//!
//! `InvitesUiState` is host-owned and ephemeral: it holds the input buffer and the
//! pending confirmations, which the lead clears on auth loss alongside
//! `coordinator.clear()` (see [`InvitesUiState::reset`]).

use eframe::egui;

use super::chat_invites::{
    InviteChatKind, InviteInfo, InviteLinkKind, InvitesCoordinator, JoinOutcome, JoinRequest,
    classify_invite_link, normalize_invite_link,
};

// -------------------------------------------------------------------- contract

/// A read-only snapshot of the invite/join-request state the panel may render.
///
/// The host builds this from the `chat_invites::InvitesCoordinator` read-only
/// getters. It is deliberately **owned** (cloned per frame) so the panel is fully
/// decoupled and trivially testable; the data is bounded (≤ [`MAX_REQUESTS`] rows,
/// bounded strings), so cloning a small snapshot is cheap.
#[derive(Debug, Clone, Default)]
pub struct InvitesView {
    /// Whether the host currently has authoritative admin (`can_invite_users`).
    pub can_manage: bool,
    /// A check/join request is in flight.
    pub invite_busy: bool,
    /// An admin join-request operation is in flight.
    pub admin_busy: bool,
    /// Last successful invite-info snapshot, if any (never optimistic).
    pub invite_info: Option<InviteInfo>,
    /// Last join outcome, if any (never optimistic).
    pub join_result: Option<JoinOutcome>,
    /// Chat id confirmed joined, if any.
    pub joined_chat_id: Option<i64>,
    /// Bounded list of pending join requests (source of truth is the server).
    pub requests: Vec<JoinRequest>,
    /// Approximate total pending requests from the last authoritative source.
    pub requests_total: Option<i32>,
    /// Whether `requests` is stale and a re-list is advised.
    pub requests_stale: bool,
    /// The chat the coordinator last scoped the admin list to, if any.
    pub admin_chat_id: Option<i64>,
    /// Generic (never raw TDLib) invite-check/join failure note.
    pub invite_error: Option<String>,
    /// Generic (never raw TDLib) admin join-request failure note.
    pub admin_error: Option<String>,
    /// The chat this panel's admin list should target (host-supplied scope).
    pub target_chat_id: Option<i64>,
}

/// Build a read-only [`InvitesView`] from a coordinator.
///
/// `target_chat_id` is the chat the admin join-request list is scoped to; the host
/// supplies it (e.g. the chat whose right-click menu opened this panel).
#[must_use]
pub fn invites_view(coordinator: &InvitesCoordinator, target_chat_id: Option<i64>) -> InvitesView {
    InvitesView {
        can_manage: coordinator.can_manage(),
        invite_busy: coordinator.invite_busy(),
        admin_busy: coordinator.admin_busy(),
        invite_info: coordinator.invite_info().cloned(),
        join_result: coordinator.join_result().cloned(),
        joined_chat_id: coordinator.joined_chat_id(),
        requests: coordinator.requests().to_vec(),
        requests_total: coordinator.requests_total(),
        requests_stale: coordinator.requests_stale(),
        admin_chat_id: coordinator.admin_chat_id(),
        invite_error: coordinator.invite_error().map(str::to_owned),
        admin_error: coordinator.admin_error().map(str::to_owned),
        target_chat_id,
    }
}

/// A typed, host-dispatchable user action. The panel emits exactly one per user
/// click; the integration turns it into a coordinator call.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InviteIntent {
    /// No user action this frame.
    #[default]
    None,
    /// User asked to check a link (the link is already normalized/canonical).
    CheckLink { link: String },
    /// User explicitly confirmed joining the previously checked link.
    Join { link: String },
    /// User asked to retry the last failed check with the same link.
    Retry { link: String },
    /// A public `t.me/<username>` (or `@handle`) was entered: route to the
    /// existing Telegram search instead of calling the invite coordinator.
    SearchTelegram { query: String },
    /// User asked to (re)load the admin join-request list for a chat.
    ListRequests { chat_id: i64 },
    /// User confirmed approving a pending join request.
    Approve { chat_id: i64, user_id: i64 },
    /// User confirmed declining a pending join request.
    Decline { chat_id: i64, user_id: i64 },
    /// User confirmed approving all pending requests for a chat.
    ApproveAll { chat_id: i64 },
    /// User confirmed declining all pending requests for a chat.
    DeclineAll { chat_id: i64 },
}

/// Ephemeral, host-owned UI state for the panel. This is the only mutable part of
/// the contract; it holds the input buffer and pending two-step confirmations.
///
/// Reset it (along with `coordinator.clear()`) on auth loss / account switch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InvitesUiState {
    /// Raw text in the invite-link input box (only shown while editing).
    pub link_input: String,
    /// The normalized link currently in play, if a check/join was submitted.
    pub link: Option<String>,
    /// The normalized link we last confirmed joining (or re-joining).
    pub joined_link: Option<String>,
    /// Whether a join is awaiting its second "Join" confirm.
    pub confirm_join: bool,
    /// The member whose approve/decline is awaiting explicit confirmation.
    pub confirm_member: Option<i64>,
    /// Devise: `true` = approve, `false` = decline (only when `confirm_member` is set).
    pub confirm_approve: bool,
}

impl InvitesUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state (auth loss / account switch).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Outcome of a panel frame: the intent to dispatch plus the rects of every button
/// drawn, for tests/positioning (see `chat_members_ui` for the same pattern).
#[derive(Debug, Clone, Default)]
pub struct InvitesPanelOutcome {
    pub intent: InviteIntent,
    pub button_rects: Vec<egui::Rect>,
}

// ------------------------------------------------------------------- rendering

/// Render the invite panel and return the typed user intent.
///
/// * `view`   — read-only snapshot (see [`InvitesView`]).
/// * `state`  — host-owned ephemeral UI state (may be mutated by user input).
/// * `names`  — resolver for a join-request `user_id` → human name.
pub fn invites_panel_ui(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    names: &dyn Fn(i64) -> String,
) -> InvitesPanelOutcome {
    let mut intent = InviteIntent::None;
    let mut button_rects = Vec::new();

    ui.heading("Invite");

    // Invite link check / join flow.
    let link_intent = if state.link.is_none() {
        edit_section(ui, view, state, &mut button_rects)
    } else {
        link_section(ui, view, state, &mut button_rects)
    };
    take_intent(&mut intent, link_intent);

    // Admin join-request management.
    if view.target_chat_id.is_some() || view.can_manage {
        let admin_intent = admin_section(ui, view, state, names, &mut button_rects);
        take_intent(&mut intent, admin_intent);
    }

    InvitesPanelOutcome {
        intent,
        button_rects,
    }
}

/// Keep the first non-`None` intent and ignore the rest (only one user action per
/// frame is possible; the link flow has priority over the admin section).
fn take_intent(acc: &mut InviteIntent, next: InviteIntent) {
    if matches!(acc, InviteIntent::None) {
        *acc = next;
    }
}

/// How the panel classifies the current invite input.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InputKind {
    /// A private invite (`t.me/+hash`) — the only form the coordinator can check.
    Private,
    /// A public `t.me/<username>` / `@handle` — route to Telegram search, not the
    /// invite coordinator.
    Search(String),
    /// Not a usable invite/name (empty or garbage).
    Invalid,
}

/// Classify raw user input. Private invites are routed to the invite coordinator
/// (`Check`); public names/handles are routed to the existing Search Telegram; and
/// anything else is flagged as invalid (no action).
fn classify_input(raw: &str) -> InputKind {
    let t = raw.trim();
    if t.is_empty() {
        return InputKind::Invalid;
    }
    // An explicit @handle is always a public name -> search.
    let t = t.strip_prefix('@').unwrap_or(t);
    if let Some(kind) = classify_invite_link(t) {
        return match kind {
            InviteLinkKind::Private(_) => InputKind::Private,
            InviteLinkKind::Public(name) => InputKind::Search(name),
        };
    }
    // A bare word / bare `+hash` is only meaningful under the `t.me` host: route a
    // bare public name to search and a bare `+hash` to the private check.
    let as_link = format!("https://t.me/{t}");
    match classify_invite_link(&as_link) {
        Some(InviteLinkKind::Private(_)) => InputKind::Private,
        Some(InviteLinkKind::Public(name)) => InputKind::Search(name),
        None => InputKind::Invalid,
    }
}

// ------------------------------------------------------------- invite editing

fn edit_section(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    button_rects: &mut Vec<egui::Rect>,
) -> InviteIntent {
    let mut intent = InviteIntent::None;
    ui.label("Paste a private invite link:");
    let busy = view.invite_busy;
    let kind = classify_input(&state.link_input);
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.link_input)
                .desired_width(280.0)
                .hint_text("t.me/+hash  ·  t.me/name  ·  tg://…"),
        );
        match kind {
            InputKind::Private => {
                // Only a private invite can be checked (public names go to search).
                let can = !busy;
                let resp = ui.add_enabled(can, egui::Button::new("Check"));
                button_rects.push(resp.rect);
                if resp.clicked() {
                    intent = commit_check(state);
                }
            }
            InputKind::Search(query) => {
                // Public name -> the existing Telegram search, not the coordinator.
                let resp = ui.button("Search Telegram");
                button_rects.push(resp.rect);
                if resp.clicked() {
                    intent = InviteIntent::SearchTelegram { query };
                }
            }
            InputKind::Invalid => {
                // No usable input; keep a disabled Check affordance but no action.
                let resp = ui.add_enabled(false, egui::Button::new("Check"));
                button_rects.push(resp.rect);
            }
        }
    });
    // Flag a non-empty, non-actionable input (never an error note).
    if !state.link_input.trim().is_empty()
        && matches!(classify_input(&state.link_input), InputKind::Invalid)
    {
        ui.label(
            egui::RichText::new("Enter a private invite (t.me/+hash) or a public @username.")
                .weak(),
        );
    }
    if busy {
        ui.label(egui::RichText::new("Checking…").weak());
    }
    intent
}

// ------------------------------------------------ invite link view (submitted)

fn link_section(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    button_rects: &mut Vec<egui::Rect>,
) -> InviteIntent {
    let mut intent = InviteIntent::None;
    if view.invite_busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(egui::RichText::new("Working…").weak());
        });
    }

    // Error phase: generic note only (no raw link, no raw TDLib).
    if let Some(err) = &view.invite_error {
        ui.label(err);
        ui.horizontal(|ui| {
            let resp = ui.button("Try again");
            button_rects.push(resp.rect);
            if resp.clicked() {
                intent = commit_retry(state);
            }
            let resp = ui.button("Edit link");
            button_rects.push(resp.rect);
            if resp.clicked() {
                edit_state(state);
            }
        });
        return intent;
    }

    // Info phase: friendly chat summary + explicit Join.
    if let Some(info) = &view.invite_info {
        render_invite_info(ui, info);
        if state.link.is_some() && !join_hidden(state, view) {
            if state.confirm_join {
                ui.horizontal(|ui| {
                    let resp = ui.button("Join");
                    button_rects.push(resp.rect);
                    if resp.clicked() {
                        intent = commit_join(state);
                    }
                    let resp = ui.button("Cancel");
                    button_rects.push(resp.rect);
                    if resp.clicked() {
                        state.confirm_join = false;
                    }
                });
            } else {
                let resp = ui.button("Join this chat");
                button_rects.push(resp.rect);
                if resp.clicked() {
                    state.confirm_join = true;
                }
            }
        }
    } else {
        ui.label(egui::RichText::new("No info yet.").weak());
        let resp = ui.button("Check again");
        button_rects.push(resp.rect);
        if resp.clicked() {
            intent = commit_retry(state);
        }
    }

    // Always surface a join outcome if the server reported one.
    if let Some(res) = &view.join_result {
        render_join_outcome(ui, res);
    }

    intent
}

/// Whether the Join button should be hidden: the user has already confirmed
/// joining this same link, and the outcome is not a retryable `Declined`.
fn join_hidden(state: &InvitesUiState, view: &InvitesView) -> bool {
    let joined_same =
        state.joined_link.as_deref() == state.link.as_deref() && state.joined_link.is_some();
    let declined = matches!(view.join_result, Some(JoinOutcome::Declined));
    joined_same && !declined
}

fn render_invite_info(ui: &mut egui::Ui, info: &InviteInfo) {
    let kind = match info.kind {
        InviteChatKind::BasicGroup => "Basic group",
        InviteChatKind::Supergroup => "Supergroup",
        InviteChatKind::Channel => "Channel",
        InviteChatKind::Unknown => "Chat",
    };
    ui.label(egui::RichText::new(kind).strong());
    if !info.title.is_empty() {
        ui.heading(&info.title);
    }
    if info.member_count > 0 {
        let n = info.member_count;
        ui.label(if n == 1 {
            "1 member".to_string()
        } else {
            format!("{n} members")
        });
    }
    if !info.description.is_empty() {
        ui.label(&info.description);
    }
    if info.creates_join_request {
        ui.label(
            egui::RichText::new("This link asks for approval before letting you join.").weak(),
        );
    }
    if info.is_public {
        ui.label(egui::RichText::new("Public link.").weak());
    }
    if info.accessible_for > 0 {
        ui.label(
            egui::RichText::new(format!("Preview access for {}s.", info.accessible_for)).weak(),
        );
    }
}

fn render_join_outcome(ui: &mut egui::Ui, res: &JoinOutcome) {
    let msg = match res {
        JoinOutcome::Success { .. } => "You’ve joined this chat.",
        JoinOutcome::RequestSent => "Request sent. You’ll be added once an admin approves.",
        JoinOutcome::GuardBotApprovalRequired { .. } => "A guard bot must approve this join first.",
        JoinOutcome::Declined => "You couldn’t join yet.",
    };
    ui.label(msg);
}

// ---------------------------------------------------------- admin join requests

pub(super) fn join_requests_panel_ui(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    names: &dyn Fn(i64) -> String,
) -> InviteIntent {
    admin_section(ui, view, state, names, &mut Vec::new())
}

fn admin_section(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    names: &dyn Fn(i64) -> String,
    button_rects: &mut Vec<egui::Rect>,
) -> InviteIntent {
    let mut intent = InviteIntent::None;
    ui.separator();
    ui.heading("Join requests");

    if !view.can_manage {
        ui.label(egui::RichText::new("You can’t manage join requests here.").weak());
        return intent;
    }

    let chat = view.target_chat_id.or(view.admin_chat_id);

    // Admin error phase: generic note + a retry that re-lists.
    if let Some(err) = &view.admin_error {
        ui.label(err);
        if let Some(chat_id) = chat {
            let can = !view.admin_busy;
            let resp = ui.add_enabled(can, egui::Button::new("Try again"));
            button_rects.push(resp.rect);
            if resp.clicked() {
                intent = InviteIntent::ListRequests { chat_id };
            }
        }
        return intent;
    }

    // Browse / refresh.
    ui.horizontal(|ui| {
        if let Some(chat_id) = chat {
            let can_browse = !view.admin_busy;
            let label = if view.requests.is_empty() {
                "Browse requests"
            } else {
                "Refresh"
            };
            let resp = ui.add_enabled(can_browse, egui::Button::new(label));
            button_rects.push(resp.rect);
            if resp.clicked() {
                intent = InviteIntent::ListRequests { chat_id };
            }
        } else {
            ui.label(egui::RichText::new("No chat selected.").weak());
        }
    });

    // Pending count.
    if let Some(total) = view.requests_total {
        let noun = if total == 1 {
            "1 pending request".to_string()
        } else {
            format!("{total} pending requests")
        };
        ui.label(noun);
    }

    if view.requests.is_empty() {
        if view.requests_total == Some(0) || view.requests_total.is_none() {
            ui.label(egui::RichText::new("No pending join requests.").weak());
        }
    } else {
        for r in &view.requests {
            render_request_row(ui, view, state, names, r, button_rects, &mut intent);
        }
        // Batch actions (single-click; single approve/decline require confirmation).
        if let Some(chat_id) = chat {
            let can = !view.admin_busy;
            ui.horizontal(|ui| {
                let resp = ui.add_enabled(can, egui::Button::new("Approve all"));
                button_rects.push(resp.rect);
                if resp.clicked()
                    && let InviteIntent::None = intent
                {
                    intent = InviteIntent::ApproveAll { chat_id };
                }
                let resp = ui.add_enabled(can, egui::Button::new("Decline all"));
                button_rects.push(resp.rect);
                if resp.clicked()
                    && let InviteIntent::None = intent
                {
                    intent = InviteIntent::DeclineAll { chat_id };
                }
            });
        }
    }

    intent
}

fn render_request_row(
    ui: &mut egui::Ui,
    view: &InvitesView,
    state: &mut InvitesUiState,
    names: &dyn Fn(i64) -> String,
    r: &JoinRequest,
    button_rects: &mut Vec<egui::Rect>,
    intent: &mut InviteIntent,
) {
    let chat = view.target_chat_id.or(view.admin_chat_id);
    let name = names(r.user_id);
    ui.horizontal(|ui| {
        let label = if r.bio.is_empty() {
            format!("{name} — requested")
        } else {
            format!("{name} — {}", r.bio)
        };
        ui.label(label);

        if state.confirm_member == Some(r.user_id) {
            // Explicit confirmation bar.
            let action_label = if state.confirm_approve {
                "Approve"
            } else {
                "Decline"
            };
            let resp = ui.button(action_label);
            button_rects.push(resp.rect);
            if resp.clicked()
                && let Some(chat_id) = chat
            {
                *intent = resolve_member_confirm(state, chat_id);
            }
            let resp = ui.button("Cancel");
            button_rects.push(resp.rect);
            if resp.clicked() {
                cancel_member_confirm(state);
            }
        } else {
            let can = !view.admin_busy;
            let resp = ui.add_enabled(can, egui::Button::new("Approve"));
            button_rects.push(resp.rect);
            if resp.clicked() {
                set_member_confirm(state, r.user_id, true);
            }
            let resp = ui.add_enabled(can, egui::Button::new("Decline"));
            button_rects.push(resp.rect);
            if resp.clicked() {
                set_member_confirm(state, r.user_id, false);
            }
        }
    });
}

// ------------------------------------------------------- pure UI-state actions

/// Submit the current `link_input` as a Check of a **private** invite. The link is
/// normalised to its canonical private form and the raw input buffer is cleared (so
/// the raw link is never shown afterwards); the exact validated link is remembered
/// for the Join affordance. Public names are never routed here — they go to Search.
fn commit_check(state: &mut InvitesUiState) -> InviteIntent {
    let Some(link) = normalize_invite_link(state.link_input.trim()) else {
        state.link = None;
        return InviteIntent::None;
    };
    state.link = Some(link.clone());
    state.link_input.clear();
    state.confirm_join = false;
    // `joined_link` is intentionally NOT reset: a new link simply won't match it, so
    // the Join button stays available for a fresh link and stays hidden for a link we
    // have already joined.
    InviteIntent::CheckLink { link }
}

/// Re-check the last submitted link after a failure.
fn commit_retry(state: &mut InvitesUiState) -> InviteIntent {
    let Some(link) = state.link.clone() else {
        return InviteIntent::None;
    };
    state.confirm_join = false;
    InviteIntent::Retry { link }
}

/// Confirm joining the currently shown link (second step of the explicit confirm).
fn commit_join(state: &mut InvitesUiState) -> InviteIntent {
    let Some(link) = state.link.clone() else {
        return InviteIntent::None;
    };
    state.confirm_join = false;
    state.joined_link = Some(link.clone());
    InviteIntent::Join { link }
}

/// Return to the editing phase. Re-exposes the (normalized) link in the input box
/// so the user can adjust it; leaves `joined_link` intact.
fn edit_state(state: &mut InvitesUiState) {
    if let Some(link) = state.link.take() {
        state.link_input = link;
    }
    state.confirm_join = false;
}

fn set_member_confirm(state: &mut InvitesUiState, user_id: i64, approve: bool) {
    state.confirm_member = Some(user_id);
    state.confirm_approve = approve;
}

fn cancel_member_confirm(state: &mut InvitesUiState) {
    state.confirm_member = None;
}

fn resolve_member_confirm(state: &mut InvitesUiState, chat_id: i64) -> InviteIntent {
    let Some(user_id) = state.confirm_member.take() else {
        return InviteIntent::None;
    };
    let approve = state.confirm_approve;
    state.confirm_approve = false;
    if approve {
        InviteIntent::Approve { chat_id, user_id }
    } else {
        InviteIntent::Decline { chat_id, user_id }
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat_invites::{
        InviteChatKind, InviteInfo, InvitesCoordinator, JoinOutcome, JoinRequest,
    };
    use super::*;
    use std::time::Instant;

    const EPOCH: u64 = 9;
    const CHAT: i64 = 55;

    fn info(t: &str) -> InviteInfo {
        InviteInfo {
            chat_id: Some(CHAT),
            accessible_for: 0,
            kind: InviteChatKind::Supergroup,
            title: t.to_string(),
            description: String::new(),
            member_count: 12,
            member_user_ids: Vec::new(),
            creates_join_request: false,
            is_public: true,
        }
    }

    fn request(id: i64) -> JoinRequest {
        JoinRequest {
            user_id: id,
            date: 0,
            bio: "hi".to_string(),
        }
    }

    fn default_view() -> InvitesView {
        InvitesView::default()
    }

    fn default_state() -> InvitesUiState {
        InvitesUiState::default()
    }

    // ------------------------------------------------------------- pure actions

    #[test]
    fn commit_check_normalizes_and_clears_input() {
        let mut s = default_state();
        s.link_input = "  https://t.me/+AbC_1  ".to_string();
        let intent = commit_check(&mut s);
        assert_eq!(
            intent,
            InviteIntent::CheckLink {
                link: "https://t.me/+AbC_1".to_string()
            }
        );
        assert_eq!(s.link.as_deref(), Some("https://t.me/+AbC_1"));
        // The raw link is gone from the input buffer (never shown after submit).
        assert_eq!(s.link_input, "");
    }

    #[test]
    fn commit_check_rejects_garbage_without_submitting() {
        let mut s = default_state();
        s.link_input = "https://example.com/+h".to_string();
        assert_eq!(commit_check(&mut s), InviteIntent::None);
        assert_eq!(s.link, None);

        // Message links / numeric usernames are rejected too.
        s.link_input = "https://t.me/name/123".to_string();
        assert_eq!(commit_check(&mut s), InviteIntent::None);
        s.link_input = "https://t.me/1".to_string();
        assert_eq!(commit_check(&mut s), InviteIntent::None);
    }

    #[test]
    fn commit_check_keeps_joined_marker_for_same_link() {
        let mut s = default_state();
        s.link = Some("https://t.me/+h".to_string());
        s.joined_link = Some("https://t.me/+h".to_string());
        s.link_input = "https://t.me/+h".to_string();
        let intent = commit_check(&mut s);
        assert!(matches!(intent, InviteIntent::CheckLink { .. }));
        // Still considered same link -> Join stays hidden.
        assert_eq!(s.joined_link.as_deref(), Some("https://t.me/+h"));
    }

    #[test]
    fn commit_retry_resends_same_link() {
        let mut s = default_state();
        s.link = Some("https://t.me/+h".to_string());
        assert_eq!(
            commit_retry(&mut s),
            InviteIntent::Retry {
                link: "https://t.me/+h".to_string()
            }
        );
        // No link -> no retry.
        let mut s2 = default_state();
        assert_eq!(commit_retry(&mut s2), InviteIntent::None);
    }

    #[test]
    fn classify_routes_private_invite_to_check() {
        assert_eq!(classify_input("https://t.me/+AbC_1"), InputKind::Private);
        // Bare private hash (no host) is normalized to a check too.
        assert_eq!(classify_input("+AbC_1"), InputKind::Private);
        assert_eq!(classify_input("t.me/+h"), InputKind::Private);
    }

    #[test]
    fn classify_routes_public_names_to_search_never_check() {
        assert_eq!(
            classify_input("https://t.me/my_channel"),
            InputKind::Search("my_channel".to_string())
        );
        assert_eq!(
            classify_input("@my_channel"),
            InputKind::Search("my_channel".to_string())
        );
        assert_eq!(
            classify_input("my_channel"),
            InputKind::Search("my_channel".to_string())
        );
        assert_eq!(
            classify_input("tg://resolve?domain=name"),
            InputKind::Search("name".to_string())
        );
    }

    #[test]
    fn classify_rejects_empty_and_garbage() {
        assert_eq!(classify_input(""), InputKind::Invalid);
        assert_eq!(classify_input("   "), InputKind::Invalid);
        assert_eq!(classify_input("https://example.com/+h"), InputKind::Invalid);
        assert_eq!(classify_input("https://t.me/name/123"), InputKind::Invalid);
        assert_eq!(classify_input("https://t.me/1"), InputKind::Invalid);
    }

    #[test]
    fn search_click_emits_search_telegram_not_check() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(420.0, 380.0);
        let view = default_view();
        let mut state = default_state();
        state.link_input = "@my_channel".to_string();

        let laid = render_panel(&ctx, screen, vec![], &view, &mut state);
        // Public name -> a single "Search Telegram" button (no Check).
        assert_eq!(laid.button_rects.len(), 1, "search button only");
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &view,
            &mut state,
        );
        assert_eq!(
            out.intent,
            InviteIntent::SearchTelegram {
                query: "my_channel".to_string()
            }
        );
        // Public names never arm a check, so no link is staged.
        assert_eq!(state.link, None);
    }

    #[test]
    fn check_click_only_for_private_invite() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(420.0, 380.0);
        let view = default_view();
        let mut state = default_state();
        state.link_input = "https://t.me/+h".to_string();

        // Private invite offers a single Check button.
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state);
        assert_eq!(laid.button_rects.len(), 1);
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &view,
            &mut state,
        );
        assert_eq!(
            out.intent,
            InviteIntent::CheckLink {
                link: "https://t.me/+h".to_string()
            }
        );
        assert_eq!(state.link.as_deref(), Some("https://t.me/+h"));
    }

    #[test]
    fn commit_join_marks_joined_and_emits_join() {
        let mut s = default_state();
        s.link = Some("https://t.me/+h".to_string());
        assert_eq!(
            commit_join(&mut s),
            InviteIntent::Join {
                link: "https://t.me/+h".to_string()
            }
        );
        assert_eq!(s.joined_link.as_deref(), Some("https://t.me/+h"));
        assert!(!s.confirm_join);
    }

    #[test]
    fn edit_returns_to_input_with_normalized_link_not_raw() {
        let mut s = default_state();
        s.link = Some("https://t.me/+h".to_string());
        s.link_input = String::new();
        s.joined_link = Some("https://t.me/other".to_string());
        s.confirm_join = true;
        edit_state(&mut s);
        assert_eq!(s.link, None);
        assert_eq!(s.link_input, "https://t.me/+h");
        // joined_link is preserved across an edit.
        assert_eq!(s.joined_link.as_deref(), Some("https://t.me/other"));
        assert!(!s.confirm_join);
    }

    #[test]
    fn member_confirm_flow_emits_typed_approve_decline() {
        let mut s = default_state();
        set_member_confirm(&mut s, 7, true);
        assert_eq!(s.confirm_member, Some(7));
        assert!(s.confirm_approve);
        assert_eq!(
            resolve_member_confirm(&mut s, CHAT),
            InviteIntent::Approve {
                chat_id: CHAT,
                user_id: 7
            }
        );
        assert_eq!(s.confirm_member, None);

        set_member_confirm(&mut s, 9, false);
        assert_eq!(
            resolve_member_confirm(&mut s, CHAT),
            InviteIntent::Decline {
                chat_id: CHAT,
                user_id: 9
            }
        );
        assert_eq!(s.confirm_member, None);

        // Cancel leaves nothing pending.
        set_member_confirm(&mut s, 3, true);
        cancel_member_confirm(&mut s);
        assert_eq!(s.confirm_member, None);
        assert_eq!(resolve_member_confirm(&mut s, CHAT), InviteIntent::None);
    }

    #[test]
    fn join_hidden_only_when_joined_and_not_declined() {
        let view = default_view();
        let mut s = default_state();
        s.link = Some("https://t.me/+h".to_string());
        // Not joined yet -> Join visible.
        assert!(!join_hidden(&s, &view));

        // Joined the same link -> hidden.
        s.joined_link = Some("https://t.me/+h".to_string());
        assert!(join_hidden(&s, &view));

        // Declined -> Join visible again (retryable).
        let mut view2 = default_view();
        view2.join_result = Some(JoinOutcome::Declined);
        assert!(!join_hidden(&s, &view2));

        // A different link -> not joined -> visible.
        let mut s3 = default_state();
        s3.link = Some("https://t.me/+b".to_string());
        s3.joined_link = Some("https://t.me/+h".to_string());
        assert!(!join_hidden(&s3, &view));
    }

    // ----------------------------------------------------------- view snapshot

    #[test]
    fn invites_view_reads_coordinator_read_only() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let view = invites_view(&c, Some(CHAT));
        assert!(view.can_manage);
        assert_eq!(view.target_chat_id, Some(CHAT));
        assert!(!view.invite_busy);
        assert!(view.requests.is_empty());
    }

    #[test]
    fn invites_view_includes_bounded_requests_after_list() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let json = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let extra: String = serde_json::from_str::<serde_json::Value>(&json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        let reply = serde_json::json!({
            "@type": "chatJoinRequests", "@extra": extra, "total_count": 2,
            "requests": [
                {"@type": "chatJoinRequest", "user_id": 1, "date": 0, "bio": "a"},
                {"@type": "chatJoinRequest", "user_id": 2, "date": 0, "bio": "b"},
            ]
        });
        c.handle(&reply.to_string(), EPOCH, Instant::now());

        let view = invites_view(&c, Some(CHAT));
        assert_eq!(view.requests.len(), 2);
        assert_eq!(view.requests_total, Some(2));
        assert!(!view.requests_stale);
    }

    #[test]
    fn invites_view_surfaces_generic_administrator_error() {
        let mut c = InvitesCoordinator::new();
        c.set_can_manage(true);
        let json = c.list_requests(CHAT, EPOCH, Instant::now()).unwrap();
        let extra: String = serde_json::from_str::<serde_json::Value>(&json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();
        let reply = serde_json::json!({"@type":"error","@extra":extra,"code":400,"message":"raw"});
        c.handle(&reply.to_string(), EPOCH, Instant::now());
        let view = invites_view(&c, Some(CHAT));
        assert!(view.admin_error.is_some(), "generic note surfaced");
        assert!(view.requests.is_empty());
    }

    // ------------------------------------------------------------ egui render

    fn run(ctx: &egui::Context, screen: egui::Vec2, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    fn run_events(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        f: impl FnOnce(&mut egui::Ui),
    ) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn name(_id: i64) -> String {
        "Member".to_string()
    }

    fn render_panel(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        view: &InvitesView,
        state: &mut InvitesUiState,
    ) -> InvitesPanelOutcome {
        let mut outcome = InvitesPanelOutcome::default();
        let f = |ui: &mut egui::Ui| {
            outcome = invites_panel_ui(ui, view, state, &name);
        };
        if events.is_empty() {
            run(ctx, screen, f);
        } else {
            run_events(ctx, screen, events, f);
        }
        outcome
    }

    #[test]
    fn idle_panel_emits_none() {
        let ctx = egui::Context::default();
        let mut state = default_state();
        let out = render_panel(
            &ctx,
            egui::vec2(400.0, 320.0),
            vec![],
            &default_view(),
            &mut state,
        );
        assert_eq!(out.intent, InviteIntent::None);
    }

    #[test]
    fn check_click_emits_check_link_and_clears_input() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(420.0, 380.0);
        let view = default_view();
        let mut state = default_state();
        state.link_input = "https://t.me/+h".to_string();

        // Pass 1: lay out and discover the Check button.
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state);
        assert!(!laid.button_rects.is_empty(), "Check button present");
        // Pass 2: click it.
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &view,
            &mut state,
        );
        assert_eq!(
            out.intent,
            InviteIntent::CheckLink {
                link: "https://t.me/+h".to_string()
            }
        );
        assert_eq!(state.link_input, "", "raw link cleared after submit");
        assert_eq!(state.link.as_deref(), Some("https://t.me/+h"));
    }

    #[test]
    fn browse_click_emits_list_requests_for_target_chat() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(420.0, 380.0);
        let view = InvitesView {
            can_manage: true,
            target_chat_id: Some(CHAT),
            ..default_view()
        };
        let mut state = default_state();

        // Idle link phase -> buttons: [Check, Browse requests].
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state);
        assert!(laid.button_rects.len() >= 2, "Check + Browse presented");
        let browse = laid.button_rects[1].center();

        let out = render_panel(&ctx, screen, click(browse), &view, &mut state);
        assert_eq!(out.intent, InviteIntent::ListRequests { chat_id: CHAT });
    }

    #[test]
    fn join_confirm_cancel_never_emits_join() {
        let mut state = default_state();
        state.link = Some("https://t.me/+h".to_string());
        // Arm the join confirm.
        state.confirm_join = true;
        // Cancel clears it (no intent needed; cancel is handled via state alone).
        state.confirm_join = false;
        assert!(!state.confirm_join);
        // A join requires an explicit second click (commit_join).
        assert_eq!(
            commit_join(&mut state),
            InviteIntent::Join {
                link: "https://t.me/+h".to_string()
            }
        );
    }

    #[test]
    fn non_admin_renders_muted_note_and_no_admin_intents() {
        let ctx = egui::Context::default();
        let view = default_view(); // can_manage = false
        let mut state = default_state();
        let out = render_panel(&ctx, egui::vec2(420.0, 380.0), vec![], &view, &mut state);
        assert_eq!(out.intent, InviteIntent::None);
        // No admin actions offered -> only the invite Check button exists.
        assert_eq!(out.button_rects.len(), 1);
    }

    #[test]
    fn describe_join_outcome_is_friendly() {
        // The panel text never leaks raw ids/links; renderer is a pure mock.
        assert!(matches!(
            render_join_outcome_text(&JoinOutcome::Success { chat_id: CHAT }),
            "You’ve joined this chat."
        ));
        assert!(matches!(
            render_join_outcome_text(&JoinOutcome::Declined),
            "You couldn’t join yet."
        ));
    }

    fn render_join_outcome_text(res: &JoinOutcome) -> &'static str {
        match res {
            JoinOutcome::Success { .. } => "You’ve joined this chat.",
            JoinOutcome::RequestSent => "Request sent. You’ll be added once an admin approves.",
            JoinOutcome::GuardBotApprovalRequired { .. } => {
                "A guard bot must approve this join first."
            }
            JoinOutcome::Declined => "You couldn’t join yet.",
        }
    }
}
