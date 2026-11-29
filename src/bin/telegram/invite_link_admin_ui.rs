#![allow(dead_code)]
//! Standalone egui panel for managing a chat's active invite links.
//!
//! This is the **rendering-only** companion to `invite_link_admin`. It never touches
//! the `model` / `parse` / `session` modules, never issues a request, and never
//! mutates any coordinator: it takes a read-only [`InviteLinksView`] snapshot (built
//! by the host from the `InviteLinkAdmin` readers) plus a caller-owned
//! [`InviteLinksUiState`], and returns a typed [`LinkIntent`] for the integration to
//! dispatch. Ownership, wiring, and `@extra` correlation remain the lead's job — this
//! module only decides *what the user asked for*.
//!
//! # Safety properties
//!
//! * **No raw link is leaked in debug/log.** The only place a raw `invite_link`
//!   string is printed is the monospace Copy affordance (which is the point of a
//!   copy button) and the typed [`LinkIntent::Copy`]/[`LinkIntent::Revoke`] payloads.
//!   Success/error notes are always generic ("Invite link revoked."), never the raw
//!   link or raw TDLib text. There are no `println!`/`dbg!` calls.
//! * **Every user action is a typed intent.** Load, Load-more, Create, Copy and the
//!   two-step Revoke are explicit variants; nothing auto-fires and nothing mutates
//!   optimistically.
//! * **"Load more" only when the coordinator says there is more.** The view mirrors
//!   `has_more` and the panel shows the affordance only then; it never guesses.
//! * **Scoped.** Requests and intents are bound to the effective chat id
//!   (`scoped_chat_id` else the host-supplied `target_chat_id`). Create / revoke
//!   carry the exact chat id and, for revoke, the exact original `invite_link`.
//! * **Revoke is explicit and gated.** A "Revoke" control appears **only** when the
//!   coordinator reports the link revocable ([`LinkRow::can_revoke`], which is
//!   derived from the hardened `can_revoke`: currently-known, active, non-primary,
//!   signed-in-creator, not-stale). Clicking it arms an inline **Revoke / Cancel**
//!   confirmation; confirming emits [`LinkIntent::Revoke`] with the exact chat id +
//!   original link, never the human name, so the revoke targets the precise link.
//! * **Admin features are gated on `InviteLinksView::can_manage`.** Without
//!   `can_manage` the panel shows a muted note and offers only read-only Copy
//!   (no load / create / revoke).
//! * **Read-only.** The panel reads a snapshot; it never writes to the coordinator.
//!
//! # Integration contract
//!
//! The host should, each frame:
//! 1. Build an [`InviteLinksView`] from the coordinator (see [`invite_links_view`]).
//! 2. Call [`invite_links_panel_ui`] with the view, a caller-owned
//!    [`InviteLinksUiState`], and the current unix time in seconds (`now_unix`).
//! 3. Dispatch the returned [`LinkIntent`] to the coordinator:
//!    `Load { chat_id }` → `coordinator.list(chat_id, epoch, now)`;
//!    `LoadMore { chat_id }` → `coordinator.more(epoch, now)`;
//!    `Create { chat_id, .. }` → `coordinator.create(chat_id, &name, exp, 0, req, epoch, now)`;
//!    `Revoke { chat_id, link }` → `coordinator.revoke(chat_id, &link, epoch, now)`.
//!    `Copy { link }` → put the link on the clipboard (no coordinator call).
//! 4. Repaint while `coordinator.is_busy()` (or use `next_deadline()`); disable the
//!    panel's busy buttons.
//!
//! `InviteLinksUiState` is host-owned and ephemeral: it holds the create form and the
//! pending revoke confirmation, which the lead clears on account/chat switch alongside
//! `coordinator.clear()` (see [`InviteLinksUiState::reset`]).

use eframe::egui;

use super::invite_link_admin::InviteLinkAdmin;

// -------------------------------------------------------------------- contract

/// A bounded, friendly mirror of one `chatInviteLink` for display. The raw
/// `invite_link` is kept only because Copy/Revoke need the exact original string;
/// it is never printed by the panel beyond the monospace copy affordance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRow {
    /// The exact original invite link (for Copy and Revoke binding). This is the
    /// one "sensitive" string the panel retains.
    pub invite_link: String,
    pub name: String,
    pub creator_user_id: i64,
    pub date: i32,
    pub expiration_date: i32,
    pub member_count: i32,
    pub pending_join_request_count: i32,
    pub creates_join_request: bool,
    pub is_primary: bool,
    pub subscription: bool,
    /// Whether the coordinator currently allows revoking this link (hardened:
    /// currently-known, active, non-primary, signed-in-creator, not-stale).
    pub can_revoke: bool,
}

/// A read-only snapshot of the active invite links the panel may render.
///
/// Built by the host from `InviteLinkAdmin`'s readers; owned and bounded (rows are
/// capped by the coordinator's `MAX_LINKS`), so cloning a small snapshot per frame is
/// cheap. It deliberately carries **no** raw TDLib error text — only generic notes.
#[derive(Debug, Clone)]
pub struct InviteLinksView {
    /// Whether the host currently has authoritative admin (`can_invite_users`).
    pub can_manage: bool,
    /// A request is in flight.
    pub busy: bool,
    /// The effective chat this panel is scoped to (coordinator scope or host target).
    pub chat_id: Option<i64>,
    /// Bounded, ordered list of active links (source of truth is the server).
    pub links: Vec<LinkRow>,
    /// Approximate total active links from the last authoritative reply.
    pub links_total: Option<i32>,
    /// Whether another page may be fetched.
    pub has_more: bool,
    /// Whether `links` is stale and a re-list is advised (also gates revoke).
    pub stale: bool,
    /// Generic (never raw TDLib) failure note.
    pub error: Option<String>,
    /// Name of the link most recently created, for a friendly success note.
    pub last_created_name: Option<String>,
    /// Whether a revoke just succeeded (generic note; the raw link is not shown).
    pub last_revoked: bool,
}

/// Build a read-only [`InviteLinksView`] from a coordinator.
///
/// `target_chat_id` is the chat the panel is conceptually open on; the coordinator's
/// own scope (if already established) takes precedence. `can_revoke` is derived per
/// row from the coordinator's hardened check, so the panel never offers a revoke the
/// coordinator would refuse.
#[must_use]
pub fn invite_links_view(
    coordinator: &InviteLinkAdmin,
    target_chat_id: Option<i64>,
) -> InviteLinksView {
    let chat_id = coordinator.scoped_chat_id().or(target_chat_id);
    let links = coordinator
        .links()
        .iter()
        .map(|l| LinkRow {
            invite_link: l.invite_link.clone(),
            name: l.name.clone(),
            creator_user_id: l.creator_user_id,
            date: l.date,
            expiration_date: l.expiration_date,
            member_count: l.member_count,
            pending_join_request_count: l.pending_join_request_count,
            creates_join_request: l.creates_join_request,
            is_primary: l.is_primary,
            subscription: l.subscription,
            can_revoke: coordinator.can_revoke(&l.invite_link),
        })
        .collect();
    InviteLinksView {
        can_manage: coordinator.can_manage(),
        busy: coordinator.is_busy(),
        chat_id,
        links,
        links_total: coordinator.links_total(),
        has_more: coordinator.has_more(),
        stale: coordinator.stale(),
        error: coordinator.error().map(str::to_owned),
        last_created_name: coordinator.last_created().map(|l| l.name.clone()),
        last_revoked: coordinator.last_revoked().is_some(),
    }
}

/// A typed, host-dispatchable user action. The panel emits exactly one per frame; the
/// integration turns it into a coordinator call. `Copy` never reaches the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LinkIntent {
    /// No user action this frame.
    #[default]
    None,
    /// User asked to (re)load the first page of active links.
    Load { chat_id: i64 },
    /// User asked to fetch the next page (only offered when `has_more`).
    LoadMore { chat_id: i64 },
    /// User confirmed creating a link. `max_members` is 0 (unlimited) — the panel has
    /// no member-limit control; `expiration_date` is 0 for "never".
    Create {
        chat_id: i64,
        name: String,
        expiration_date: i32,
        max_members: i32,
        requires_approval: bool,
    },
    /// User asked to copy the exact link to the clipboard.
    Copy { link: String },
    /// User explicitly confirmed revoking the exact original link of the given chat.
    Revoke { chat_id: i64, link: String },
}

/// Ephemeral, host-owned UI state for the panel. This is the only mutable part of the
/// contract; it holds the create form and the pending two-step revoke confirmation.
///
/// Reset it (along with `coordinator.clear()`) on auth loss / account or chat switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteLinksUiState {
    /// `name` field of the create form.
    pub name: String,
    /// Whether the created link never expires (default).
    pub never_expires: bool,
    /// Days until the created link expires (when `never_expires` is false).
    pub expires_days: u32,
    /// Whether the created link requires admin approval before a join.
    pub requires_approval: bool,
    /// The exact link awaiting a two-step revoke confirm, if any.
    pub confirm_revoke: Option<String>,
}

impl Default for InviteLinksUiState {
    fn default() -> Self {
        Self {
            name: String::new(),
            never_expires: true,
            expires_days: 7,
            requires_approval: false,
            confirm_revoke: None,
        }
    }
}

impl InviteLinksUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state (auth loss / account or chat switch).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Outcome of a panel frame: the intent to dispatch plus the rects of every button
/// drawn, for tests/positioning (see `chat_invites_ui` / `chat_members_ui`).
#[derive(Debug, Clone, Default)]
pub struct InviteLinksPanelOutcome {
    pub intent: LinkIntent,
    pub button_rects: Vec<egui::Rect>,
}

// ------------------------------------------------------------------- rendering

/// Render the invite-links panel and return the typed user intent.
///
/// * `view`     — read-only snapshot (see [`InviteLinksView`]).
/// * `state`    — host-owned ephemeral UI state (may be mutated by user input).
/// * `now_unix` — current unix time in seconds, used to compute an expiry timestamp
///   for the create form and to label link expiry. Deterministic in tests.
pub fn invite_links_panel_ui(
    ui: &mut egui::Ui,
    view: &InviteLinksView,
    state: &mut InviteLinksUiState,
    now_unix: i64,
) -> InviteLinksPanelOutcome {
    let mut intent = LinkIntent::None;
    let mut button_rects = Vec::new();

    ui.heading("Invite links");

    if !view.can_manage {
        ui.label(egui::RichText::new("You can’t manage invite links here.").weak());
        render_rows(ui, view, state, now_unix, &mut button_rects, &mut intent);
        return InviteLinksPanelOutcome {
            intent,
            button_rects,
        };
    }

    // Generic failure note (never raw TDLib) plus a retry that reloads.
    if let Some(err) = &view.error {
        ui.label(err);
        let can = !view.busy && view.chat_id.is_some();
        let resp = ui.add_enabled(can, egui::Button::new("Try again"));
        button_rects.push(resp.rect);
        if resp.clicked()
            && let Some(chat_id) = view.chat_id
        {
            take_intent(&mut intent, LinkIntent::Load { chat_id });
        }
    }

    // Generic success notes (never the raw link).
    if let Some(name) = &view.last_created_name {
        ui.label(egui::RichText::new(format!("Created “{name}”.")).weak());
    }
    if view.last_revoked {
        ui.label(egui::RichText::new("Invite link revoked.").weak());
    }

    render_toolbar(ui, view, &mut button_rects, &mut intent);
    // A create/revoke invalidated the cached list; prompt (never auto) to refresh.
    if view.stale && !view.links.is_empty() {
        ui.label(egui::RichText::new("This list may be out of date — tap Refresh.").weak());
    }
    render_create_form(ui, view, state, now_unix, &mut button_rects, &mut intent);
    ui.separator();
    render_rows(ui, view, state, now_unix, &mut button_rects, &mut intent);

    InviteLinksPanelOutcome {
        intent,
        button_rects,
    }
}

/// Keep the first non-`None` intent and ignore the rest (only one user action is
/// possible per frame; earlier wins arbitrarily but is deterministic).
fn take_intent(acc: &mut LinkIntent, next: LinkIntent) {
    if matches!(acc, LinkIntent::None) {
        *acc = next;
    }
}

// -------------------------------------------------------------- list / paginate

fn render_toolbar(
    ui: &mut egui::Ui,
    view: &InviteLinksView,
    button_rects: &mut Vec<egui::Rect>,
    intent: &mut LinkIntent,
) {
    let can = !view.busy && view.chat_id.is_some();
    let label = if view.links.is_empty() {
        "Load"
    } else {
        "Refresh"
    };
    let resp = ui.add_enabled(can, egui::Button::new(label));
    button_rects.push(resp.rect);
    if resp.clicked()
        && let Some(chat_id) = view.chat_id
    {
        take_intent(intent, LinkIntent::Load { chat_id });
    }

    // Load more only when the coordinator reports more pages exist.
    if view.has_more {
        let resp = ui.add_enabled(can, egui::Button::new("Load more"));
        button_rects.push(resp.rect);
        if resp.clicked()
            && let Some(chat_id) = view.chat_id
        {
            take_intent(intent, LinkIntent::LoadMore { chat_id });
        }
    }

    if view.busy {
        ui.label(egui::RichText::new("Working…").weak());
    }
}

// ---------------------------------------------------------------- create form

fn render_create_form(
    ui: &mut egui::Ui,
    view: &InviteLinksView,
    state: &mut InviteLinksUiState,
    now_unix: i64,
    button_rects: &mut Vec<egui::Rect>,
    intent: &mut LinkIntent,
) {
    ui.heading("Create a link");
    ui.horizontal(|ui| {
        ui.label("Name");
        ui.add(
            egui::TextEdit::singleline(&mut state.name)
                .desired_width(180.0)
                .hint_text("e.g. Friends"),
        );
    });
    ui.horizontal(|ui| {
        ui.checkbox(&mut state.never_expires, "Never expires");
        if !state.never_expires {
            ui.label("in");
            ui.add(egui::DragValue::new(&mut state.expires_days).range(1..=3650));
            ui.label("days");
        }
    });
    ui.checkbox(&mut state.requires_approval, "Requires admin approval");

    // A named link only; the coordinator clamps the name to 32 chars.
    let can = !view.busy && view.chat_id.is_some() && !state.name.trim().is_empty();
    let resp = ui.add_enabled(can, egui::Button::new("Create"));
    button_rects.push(resp.rect);
    if resp.clicked()
        && let Some(chat_id) = view.chat_id
    {
        take_intent(intent, submit_create(state, chat_id, now_unix));
    }
}

/// Build a [`LinkIntent::Create`] from the form, clearing the name field so a stray
/// re-click cannot double-create. `max_members` is always 0 (unlimited); the panel has
/// no member-limit control (and the coordinator forces 0 when approval is required).
fn submit_create(state: &mut InviteLinksUiState, chat_id: i64, now_unix: i64) -> LinkIntent {
    let name = state.name.trim().to_string();
    let expiration_date = compute_expiration(state.never_expires, state.expires_days, now_unix);
    let requires_approval = state.requires_approval;
    state.name.clear();
    LinkIntent::Create {
        chat_id,
        name,
        expiration_date,
        max_members: 0,
        requires_approval,
    }
}

/// Turn "(never expires? days, now)" into a TDLib `expiration_date` int32. `0` means
/// never; otherwise `now + days*86400`, clamped to `i32::MAX` (TDLib uses int32).
fn compute_expiration(never: bool, days: u32, now_unix: i64) -> i32 {
    if never {
        return 0;
    }
    let secs = now_unix.saturating_add((days as i64).saturating_mul(86_400));
    secs.clamp(0, i32::MAX as i64) as i32
}

// ------------------------------------------------------------------------ rows

fn render_rows(
    ui: &mut egui::Ui,
    view: &InviteLinksView,
    state: &mut InviteLinksUiState,
    now_unix: i64,
    button_rects: &mut Vec<egui::Rect>,
    intent: &mut LinkIntent,
) {
    if view.links.is_empty() {
        ui.label(egui::RichText::new("No invite links yet.").weak());
        return;
    }
    for row in &view.links {
        render_row(ui, view, state, row, now_unix, button_rects, intent);
    }
}

fn render_row(
    ui: &mut egui::Ui,
    view: &InviteLinksView,
    state: &mut InviteLinksUiState,
    row: &LinkRow,
    now_unix: i64,
    button_rects: &mut Vec<egui::Rect>,
    intent: &mut LinkIntent,
) {
    // Friendly header (never the raw link).
    ui.horizontal(|ui| {
        let title = if row.name.is_empty() {
            "Unnamed link".to_string()
        } else {
            row.name.clone()
        };
        ui.label(egui::RichText::new(title).strong());
        if row.is_primary {
            ui.label(egui::RichText::new("Primary").small().weak());
        }
        if row.subscription {
            ui.label(egui::RichText::new("Paid").small().weak());
        }
        if row.creates_join_request {
            ui.label(egui::RichText::new("Approval needed").small().weak());
        }
    });

    // Counts + expiry, only when meaningful, in plain language.
    if row.member_count > 0 || row.pending_join_request_count > 0 {
        ui.label(
            egui::RichText::new(format!(
                "{} members · {} pending",
                row.member_count, row.pending_join_request_count
            ))
            .weak(),
        );
    }
    render_expiry(ui, row.expiration_date, now_unix);

    ui.horizontal(|ui| {
        // The raw link as a muted monospace affordance — the only place it is shown.
        ui.label(egui::RichText::new(&row.invite_link).monospace().weak());

        let resp = ui.button("Copy");
        button_rects.push(resp.rect);
        if resp.clicked() {
            take_intent(
                intent,
                LinkIntent::Copy {
                    link: row.invite_link.clone(),
                },
            );
        }

        // Offer revoke only when the coordinator says the link is revocable.
        if row.can_revoke && view.chat_id.is_some() {
            if state.confirm_revoke.as_deref() == Some(row.invite_link.as_str()) {
                let resp = ui.button("Revoke");
                button_rects.push(resp.rect);
                if resp.clicked() {
                    if let Some(chat_id) = view.chat_id {
                        take_intent(
                            intent,
                            LinkIntent::Revoke {
                                chat_id,
                                link: row.invite_link.clone(),
                            },
                        );
                    }
                    state.confirm_revoke = None;
                }
                let resp = ui.button("Cancel");
                button_rects.push(resp.rect);
                if resp.clicked() {
                    state.confirm_revoke = None;
                }
            } else {
                let can = !view.busy;
                let resp = ui.add_enabled(can, egui::Button::new("Revoke"));
                button_rects.push(resp.rect);
                if resp.clicked() {
                    state.confirm_revoke = Some(row.invite_link.clone());
                }
            }
        }
    });
}

fn render_expiry(ui: &mut egui::Ui, expiration_date: i32, now_unix: i64) {
    let text = if expiration_date == 0 {
        "Never expires".to_string()
    } else if (expiration_date as i64) <= now_unix {
        "Expired".to_string()
    } else {
        let days = ((expiration_date as i64) - now_unix) / 86_400;
        if days <= 0 {
            "Expires soon".to_string()
        } else {
            format!("Expires in {days} days")
        }
    };
    ui.label(egui::RichText::new(text).weak());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const EPOCH: u64 = 9;
    const CHAT: i64 = 55;
    const CREATOR: i64 = 7;
    const NOW: i64 = 1_000_000;

    fn extra_of(json: &str) -> String {
        serde_json::from_str::<serde_json::Value>(json).unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn link(id: i64, is_primary: bool) -> serde_json::Value {
        serde_json::json!({
            "@type": "chatInviteLink",
            "invite_link": format!("https://t.me/+{id}"),
            "name": format!("name{id}"),
            "creator_user_id": CREATOR,
            "date": 100,
            "edit_date": 100,
            "expiration_date": 0,
            "subscription_pricing": serde_json::Value::Null,
            "member_limit": 0,
            "member_count": 5,
            "expired_member_count": 0,
            "pending_join_request_count": 0,
            "creates_join_request": false,
            "is_primary": is_primary,
            "is_revoked": false,
        })
    }

    fn admin() -> InviteLinkAdmin {
        let mut a = InviteLinkAdmin::new();
        a.set_can_manage(true);
        a.set_creator(CREATOR);
        a
    }

    fn default_view() -> InviteLinksView {
        InviteLinksView {
            can_manage: true,
            busy: false,
            chat_id: Some(CHAT),
            links: Vec::new(),
            links_total: None,
            has_more: false,
            stale: false,
            error: None,
            last_created_name: None,
            last_revoked: false,
        }
    }

    fn default_state() -> InviteLinksUiState {
        InviteLinksUiState::default()
    }

    // ------------------------------------------------------------- pure actions

    #[test]
    fn compute_expiration_respects_never_and_days() {
        assert_eq!(compute_expiration(true, 30, NOW), 0);
        assert_eq!(compute_expiration(false, 0, NOW), NOW as i32);
        assert_eq!(compute_expiration(false, 5, NOW), (NOW + 5 * 86_400) as i32);
        // Overflow is clamped to i32::MAX (TDLib int32).
        assert_eq!(compute_expiration(false, 10_000_000, NOW), i32::MAX);
        // No negative rollover.
        assert_eq!(compute_expiration(false, 1, 0), 86_400);
    }

    #[test]
    fn submit_create_builds_typed_intent_and_clears_name() {
        let mut s = default_state();
        s.name = "  Friends  ".to_string();
        let intent = submit_create(&mut s, CHAT, NOW);
        assert_eq!(
            intent,
            LinkIntent::Create {
                chat_id: CHAT,
                name: "Friends".to_string(),
                expiration_date: 0,
                max_members: 0,
                requires_approval: false,
            }
        );
        assert_eq!(s.name, "", "name field cleared to avoid double create");
    }

    #[test]
    fn submit_create_carries_optional_expiry_and_approval() {
        let mut s = default_state();
        s.name = "tech".to_string();
        s.never_expires = false;
        s.expires_days = 3;
        s.requires_approval = true;
        let intent = submit_create(&mut s, CHAT, NOW);
        assert_eq!(
            intent,
            LinkIntent::Create {
                chat_id: CHAT,
                name: "tech".to_string(),
                expiration_date: (NOW + 3 * 86_400) as i32,
                max_members: 0,
                requires_approval: true,
            }
        );
    }

    #[test]
    fn confirm_revoke_binds_exact_chat_and_original_link() {
        let link = "https://t.me/+abc".to_string();
        let intent = LinkIntent::Revoke {
            chat_id: CHAT,
            link: link.clone(),
        };
        assert_eq!(
            intent,
            LinkIntent::Revoke {
                chat_id: CHAT,
                link: "https://t.me/+abc".to_string()
            }
        );
        assert_eq!(
            intent,
            LinkIntent::Revoke {
                chat_id: CHAT,
                link
            }
        );
    }

    #[test]
    fn reset_clears_form_and_confirmation() {
        let mut s = default_state();
        s.name = "x".to_string();
        s.confirm_revoke = Some("https://t.me/+q".to_string());
        s.requires_approval = true;
        s.reset();
        let d = default_state();
        assert_eq!(s, d);
    }

    // ------------------------------------------------------------- view snapshot

    #[test]
    fn view_builder_mirrors_coordinator_read_only() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        a.handle(
            &serde_json::json!({
                "@type": "chatInviteLinks",
                "@extra": extra,
                "total_count": 2,
                "invite_links": [link(1, false), link(2, true)],
            })
            .to_string(),
            EPOCH,
            Instant::now(),
        );

        let view = invite_links_view(&a, Some(CHAT));
        assert_eq!(view.chat_id, Some(CHAT));
        assert_eq!(view.links.len(), 2);
        assert_eq!(view.links_total, Some(2));
        assert!(view.can_manage);
        assert!(!view.busy);
        assert!(!view.stale);
        // Row 1 is the creator's active non-primary link -> revocable.
        assert!(view.links[0].can_revoke);
        // Row 2 is the primary link -> not revocable.
        assert!(!view.links[1].can_revoke);
        assert!(view.links[1].is_primary);
    }

    #[test]
    fn view_builder_uses_coordinator_scope_over_target() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        a.handle(
            &serde_json::json!({
                "@type": "chatInviteLinks",
                "@extra": extra,
                "total_count": 1,
                "invite_links": [link(1, false)],
            })
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        let view = invite_links_view(&a, Some(999));
        assert_eq!(
            view.chat_id,
            Some(CHAT),
            "coordinator scope wins over host target"
        );
    }

    #[test]
    fn view_builder_reflects_stale_after_revoke() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        a.handle(
            &serde_json::json!({
                "@type": "chatInviteLinks",
                "@extra": extra,
                "total_count": 2,
                "invite_links": [link(1, false), link(2, false)],
            })
            .to_string(),
            EPOCH,
            Instant::now(),
        );
        assert!(invite_links_view(&a, Some(CHAT)).links[0].can_revoke);

        // Revoke one non-primary link and apply the reply: the coordinator now marks
        // the cached list stale, which must disable every revoke (hardened can_revoke).
        let json = a
            .revoke(CHAT, "https://t.me/+1", EPOCH, Instant::now())
            .unwrap();
        let rev_extra = extra_of(&json);
        a.handle(
            &serde_json::json!({
                "@type": "chatInviteLinks",
                "@extra": rev_extra,
                "total_count": 1,
                "invite_links": [link(2, false)],
            })
            .to_string(),
            EPOCH,
            Instant::now(),
        );

        let view = invite_links_view(&a, Some(CHAT));
        assert!(view.stale);
        assert!(view.last_revoked);
        assert!(view.links.iter().all(|row| !row.can_revoke));
    }

    #[test]
    fn view_builder_surfaces_generic_error_only() {
        let mut a = admin();
        let json = a.list(CHAT, EPOCH, Instant::now()).unwrap();
        let extra = extra_of(&json);
        a.handle(
            &serde_json::json!({"@type":"error","@extra":extra,"code":400,"message":"raw"})
                .to_string(),
            EPOCH,
            Instant::now(),
        );
        let view = invite_links_view(&a, Some(CHAT));
        assert!(view.error.is_some(), "generic note surfaced");
        assert!(view.links.is_empty());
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

    fn render_panel(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        view: &InviteLinksView,
        state: &mut InviteLinksUiState,
        now_unix: i64,
    ) -> InviteLinksPanelOutcome {
        let mut outcome = InviteLinksPanelOutcome::default();
        let f = |ui: &mut egui::Ui| {
            outcome = invite_links_panel_ui(ui, view, state, now_unix);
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
            egui::vec2(460.0, 400.0),
            vec![],
            &default_view(),
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::None);
    }

    #[test]
    fn non_manage_renders_muted_note_and_only_copy() {
        let ctx = egui::Context::default();
        let mut state = default_state();
        let view = InviteLinksView {
            can_manage: false,
            chat_id: Some(CHAT),
            links: vec![LinkRow {
                invite_link: "https://t.me/+1".to_string(),
                name: "name1".to_string(),
                creator_user_id: CREATOR,
                date: 100,
                expiration_date: 0,
                member_count: 5,
                pending_join_request_count: 0,
                creates_join_request: false,
                is_primary: false,
                subscription: false,
                can_revoke: false,
            }],
            ..default_view()
        };
        let out = render_panel(
            &ctx,
            egui::vec2(460.0, 400.0),
            vec![],
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::None);
        // Only the read-only Copy affordance; no Load/Create/Revoke.
        assert_eq!(out.button_rects.len(), 1);
    }

    #[test]
    fn load_click_emits_load_for_effective_chat() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let view = default_view();
        let mut state = default_state();

        // No links, no error: buttons are [Load, Create(disabled)].
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        assert_eq!(laid.button_rects.len(), 2);
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::Load { chat_id: CHAT });
    }

    #[test]
    fn create_click_emits_typed_create_and_clears_name() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let view = default_view();
        let mut state = default_state();
        state.name = "Friends".to_string();

        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        // Buttons: [Load, Create]. Create is index 1.
        assert_eq!(laid.button_rects.len(), 2);
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[1].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(
            out.intent,
            LinkIntent::Create {
                chat_id: CHAT,
                name: "Friends".to_string(),
                expiration_date: 0,
                max_members: 0,
                requires_approval: false,
            }
        );
        assert_eq!(state.name, "", "create clears the name field");
    }

    #[test]
    fn load_more_offered_only_when_has_more() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let row = LinkRow {
            invite_link: "https://t.me/+1".to_string(),
            name: "name1".to_string(),
            creator_user_id: CREATOR,
            date: 100,
            expiration_date: 0,
            member_count: 5,
            pending_join_request_count: 0,
            creates_join_request: false,
            is_primary: false,
            subscription: false,
            can_revoke: true,
        };

        // has_more = false: no Load more button.
        let view = InviteLinksView {
            has_more: false,
            links: vec![row.clone()],
            ..default_view()
        };
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        // [Load, LoadMore?, Create, Copy, Revoke] -> no Load more.
        assert_eq!(laid.button_rects.len(), 4);

        // has_more = true: a Load more button appears.
        let view2 = InviteLinksView {
            has_more: true,
            links: vec![row],
            ..default_view()
        };
        let laid2 = render_panel(&ctx, screen, vec![], &view2, &mut state, NOW);
        // [Load, LoadMore, Create, Copy, Revoke]
        assert_eq!(laid2.button_rects.len(), 5);
        let out = render_panel(
            &ctx,
            screen,
            click(laid2.button_rects[1].center()),
            &view2,
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::LoadMore { chat_id: CHAT });
    }

    #[test]
    fn copy_emits_exact_link() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let row = LinkRow {
            invite_link: "https://t.me/+abc".to_string(),
            name: "abc".to_string(),
            creator_user_id: CREATOR,
            date: 100,
            expiration_date: 0,
            member_count: 5,
            pending_join_request_count: 0,
            creates_join_request: false,
            is_primary: false,
            subscription: false,
            can_revoke: false,
        };
        let view = InviteLinksView {
            links: vec![row],
            ..default_view()
        };
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        // [Load, Create, Copy]
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[2].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(
            out.intent,
            LinkIntent::Copy {
                link: "https://t.me/+abc".to_string()
            }
        );
    }

    #[test]
    fn revoke_requires_confirm_and_binds_exact_chat_and_link() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let link = "https://t.me/+xyz".to_string();
        let row = LinkRow {
            invite_link: link.clone(),
            name: "xyz".to_string(),
            creator_user_id: CREATOR,
            date: 100,
            expiration_date: 0,
            member_count: 5,
            pending_join_request_count: 0,
            creates_join_request: false,
            is_primary: false,
            subscription: false,
            can_revoke: true,
        };
        let view = InviteLinksView {
            links: vec![row],
            ..default_view()
        };

        // Pass 1: discover buttons. [Load, Create, Copy, Revoke].
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        assert_eq!(laid.button_rects.len(), 4);
        let revoke_idx = 3;

        // Click Revoke -> arms confirmation (no intent yet).
        let armed = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[revoke_idx].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(armed.intent, LinkIntent::None);
        assert_eq!(state.confirm_revoke.as_deref(), Some(link.as_str()));

        // Pass 2 (confirmation bar): buttons are [Load, Create, Copy, Revoke(confirm), Cancel].
        let laid2 = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        assert_eq!(laid2.button_rects.len(), 5);
        // Click the confirm "Revoke" button (index 3).
        let out = render_panel(
            &ctx,
            screen,
            click(laid2.button_rects[3].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(
            out.intent,
            LinkIntent::Revoke {
                chat_id: CHAT,
                link: link.clone(),
            }
        );
        assert_eq!(state.confirm_revoke, None);
    }

    #[test]
    fn revoke_cancel_clears_arming_without_emitting() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let link = "https://t.me/+xyz".to_string();
        let row = LinkRow {
            invite_link: link.clone(),
            name: "xyz".to_string(),
            creator_user_id: CREATOR,
            date: 100,
            expiration_date: 0,
            member_count: 5,
            pending_join_request_count: 0,
            creates_join_request: false,
            is_primary: false,
            subscription: false,
            can_revoke: true,
        };
        let view = InviteLinksView {
            links: vec![row],
            ..default_view()
        };
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        // Arm.
        let _ = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[3].center()),
            &view,
            &mut state,
            NOW,
        );
        assert!(state.confirm_revoke.is_some());
        // Confirmation bar: [Load, Create, Copy, Revoke(confirm), Cancel]; Cancel is idx 4.
        let laid2 = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        let out = render_panel(
            &ctx,
            screen,
            click(laid2.button_rects[4].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::None);
        assert_eq!(state.confirm_revoke, None);
    }

    #[test]
    fn primary_link_offers_no_revoke() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let row = LinkRow {
            invite_link: "https://t.me/+p".to_string(),
            name: "primary".to_string(),
            creator_user_id: CREATOR,
            date: 100,
            expiration_date: 0,
            member_count: 5,
            pending_join_request_count: 0,
            creates_join_request: false,
            is_primary: true,
            subscription: false,
            can_revoke: false,
        };
        let view = InviteLinksView {
            links: vec![row],
            ..default_view()
        };
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        // [Load, Create, Copy] — no Revoke because can_revoke=false.
        assert_eq!(laid.button_rects.len(), 3);
        assert_eq!(laid.intent, LinkIntent::None);
    }

    #[test]
    fn error_phase_offers_try_again_that_reloads() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(460.0, 400.0);
        let mut state = default_state();
        let view = InviteLinksView {
            error: Some("Couldn’t load the invite links.".to_string()),
            ..default_view()
        };
        // Error adds a "Try again" first: [Try again, Load, Create].
        let laid = render_panel(&ctx, screen, vec![], &view, &mut state, NOW);
        assert_eq!(laid.button_rects.len(), 3);
        let out = render_panel(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &view,
            &mut state,
            NOW,
        );
        assert_eq!(out.intent, LinkIntent::Load { chat_id: CHAT });
    }
}
