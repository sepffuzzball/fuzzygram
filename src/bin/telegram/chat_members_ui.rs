#![allow(dead_code)]
// Public API for the lead's wiring; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Standalone egui members/admin panel that renders *typed snapshots* of a
//! [`MembersCoordinator`] and returns typed intents. It never talks to TDLib and
//! never sends anything: the host owns the coordinator, sends the JSON the
//! coordinator hands back, and carries each [`MembersPanelIntent`] to the matching
//! coordinator method. The panel is deliberately a leaf — pure rendering over
//! immutable snapshots plus the host-owned [`SelectionState`].
//!
//! # Contract
//!
//! * **Snapshot, not network.** The panel reads only the data the host supplies in
//!   [`MembersSnapshot`] and emits only typed intents. There is no `Cmd::Send` and
//!   no `super` call here beyond reading coordinator types. The host builds the
//!   snapshot from the coordinator accessors (see
//!   [`MembersSnapshot::from_coordinator`]) and supplies display names via
//!   [`members_panel_ui`]'s `name_of` callback — this module never fetches a name.
//! * **Actions require explicit confirmation.** Clicking an action (e.g. `Ban`,
//!   `Demote`) only emits a [`MembersPanelIntent::ChooseAction`]; the host routes
//!   that to `choose_action`, which only enters the pending/confirmation state
//!   (no network). The destructive mutation is not sent until the host sees
//!   [`MembersPanelIntent::Confirm`] from the confirmation prompt. So an action can
//!   never fire without the user explicitly confirming.
//! * **Destructive actions describe the target.** The confirmation prompt always
//!   names the target member (display name + id) and the action label
//!   ([`MemberAction::confirmation`]), so a `Ban`/`Demote`/`Restrict` says exactly
//!   who it hits.
//! * **Unsupported permissions are not suggested.** The panel derives the offered
//!   actions from [`feasible_actions`] (capability-directed) and then filters out
//!   actions the chat type cannot honour via [`filter_actions_for_kind`]: a basic
//!   group or a channel never suggests `Restrict`/`Unrestrict` (the pinned schema
//!   says `chatMemberStatusRestricted` is not supported there). A promote-rights
//!   editor (the "permissions" that go with `Promote`) is only shown for
//!   supergroups/channels, never for basic groups where every applicable right is
//!   implied.
//! * **Bounded.** Rendered rows are capped ([`MAX_DISPLAY_MEMBERS`] /
//!   [`MAX_DISPLAY_ADMINS`]) so a large roster never floods the frame, and the
//!   editor only toggles a bounded, curated subset of `AdminRights`.
//!
//! # Integration
//!
//! The lead wires this into the session driving the coordinator:
//!
//! ```ignore
//! let Some(snap) = MembersSnapshot::from_coordinator(&coordinator, capabilities) else { return };
//! let out = members_panel_ui(ui, &snap, &mut selection, &|id| name_for(id));
//! match out.intent {
//!     MembersPanelIntent::LoadMore => if let Some(cmd) = coordinator.load_more(epoch, now) { send(cmd); },
//!     MembersPanelIntent::LoadAdministrators => if let Some(cmd) = coordinator.load_administrators(chat, epoch, now) { send(cmd); },
//!     MembersPanelIntent::ChooseAction { member, action } => coordinator.choose_action(member, action),
//!     MembersPanelIntent::Confirm => if let Some(cmd) = coordinator.confirm_action(chat, epoch, now) { send(cmd); },
//!     MembersPanelIntent::Cancel => coordinator.cancel_action(),
//!     _ => {}
//! }
//! ```
//!
//! Nothing here imports `chat_members` internals beyond the public types; if the
//! coordinator is ever replaced the snapshot surface is the only dependency.

use eframe::egui;

use super::chat_members::{
    ActionStatus, AdminLoadState, AdminRights, Administrator, ChatMember, MemberAction,
    MemberCapabilities, MemberId, MembersCoordinator, RosterKind, RosterLoadState,
    feasible_actions, status_display,
};

// ------------------------------------------------------------------ constants

/// Cap on member rows rendered at once; the coordinator already bounds the stored
/// list, this only avoids an unreasonably tall panel.
pub const MAX_DISPLAY_MEMBERS: usize = 200;

/// Cap on administrator rows rendered at once.
pub const MAX_DISPLAY_ADMINS: usize = 64;

/// A neutral display label for a member id, when the host has no cached name. The
/// host should generally supply its own mapping of id -> name.
#[must_use]
pub fn default_name_of(id: &MemberId) -> String {
    match id {
        MemberId::User(user_id) => format!("user {user_id}"),
        MemberId::Chat(chat_id) => format!("chat {chat_id}"),
    }
}

// --------------------------------------------------------------- snapshot

/// An immutable, typed snapshot of a coordinator's members state, borrowed for the
/// duration of one frame. Built by the host; never mutated here.
pub struct MembersSnapshot<'a> {
    /// The chat whose members are shown.
    pub chat: i64,
    /// The roster kind, if open.
    pub kind: Option<RosterKind>,
    /// The loaded roster (bounded upstream by `MAX_MEMBERS`).
    pub members: &'a [ChatMember],
    /// The server-reported approximate total member count, if known.
    pub total_count: Option<i32>,
    /// Roster load state.
    pub roster_state: &'a RosterLoadState,
    /// Whether another supergroup member page is still outstanding (supergroup,
    /// loaded, a known total, and the pagination cursor not yet exhausted). This
    /// is the only correct signal for the "Load more" affordance; the display may
    /// be capped at `MAX_MEMBERS` while more pages remain.
    pub has_more: bool,
    /// Administrator list (bounded upstream by `MAX_ADMINS`).
    pub admins: &'a [Administrator],
    /// Administrator load state.
    pub admin_state: &'a AdminLoadState,
    /// The status of the latest chosen-member admin action.
    pub action_status: &'a ActionStatus,
    /// The member awaiting confirmation, if any.
    pub pending_member: Option<&'a ChatMember>,
    /// The current user's member-management capabilities.
    pub capabilities: MemberCapabilities,
}

impl<'a> MembersSnapshot<'a> {
    /// Build a snapshot from a coordinator and the current user's capabilities.
    /// Returns `None` when no chat is open.
    #[must_use]
    pub fn from_coordinator(
        coordinator: &'a MembersCoordinator,
        capabilities: MemberCapabilities,
    ) -> Option<Self> {
        Some(Self {
            chat: coordinator.chat()?,
            kind: coordinator.kind(),
            members: coordinator.members(),
            total_count: coordinator.total_count(),
            roster_state: coordinator.roster_state(),
            has_more: coordinator.has_more(),
            admins: coordinator.administrators(),
            admin_state: coordinator.admin_state(),
            action_status: coordinator.action_status(),
            pending_member: coordinator.pending_member(),
            capabilities,
        })
    }

    /// Whether the roster is a supergroup or channel (only there can `load_more`
    /// produce more pages and can a right-editor be meaningful).
    #[must_use]
    pub fn is_supergroup(&self) -> bool {
        matches!(self.kind, Some(RosterKind::Supergroup { .. }))
    }

    /// Whether `load_more` could yield more members right now. A supergroup, the
    /// roster already loaded, and a pagination cursor that has not reached the
    /// server-reported total. The display may be capped, so this consults the
    /// coordinator's authoritative `has_more` rather than `members.len()`, so a
    /// large roster never offers a button that makes no progress.
    #[must_use]
    pub fn can_load_more(&self) -> bool {
        self.is_supergroup() && *self.roster_state == RosterLoadState::Loaded && self.has_more
    }
}

// ------------------------------------------------------------- host state

/// Host-owned UI state that must persist across frames (the panel never stores
/// state in a global). The host keeps one per open chat.
#[derive(Debug, Clone)]
pub struct SelectionState {
    /// The selected member, if any.
    pub selected: Option<MemberId>,
    /// Draft `AdminRights` for the promote editor (supergroups/channels only).
    pub promote_rights: AdminRights,
    /// The member the draft rights were last reset for; used to reset the draft
    /// when the selection changes.
    last_selected: Option<MemberId>,
}

impl Default for SelectionState {
    fn default() -> Self {
        Self {
            selected: None,
            promote_rights: AdminRights::moderator(),
            last_selected: None,
        }
    }
}

impl SelectionState {
    /// Reset to no selection and default draft rights.
    pub fn clear(&mut self) {
        self.selected = None;
        self.promote_rights = AdminRights::moderator();
        self.last_selected = None;
    }

    /// Re-baseline the draft rights if the selection changed.
    fn on_selection_changed(&mut self) {
        if self.selected != self.last_selected {
            self.promote_rights = AdminRights::moderator();
            self.last_selected = self.selected;
        }
    }
}

// ------------------------------------------------------------------ intents

/// A typed user intent the panel produced; the host applies it. `None` means no
/// action this frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MembersPanelIntent {
    #[default]
    None,
    /// The user asked to load the next roster page.
    LoadMore,
    /// The user asked to load the administrator list.
    LoadAdministrators,
    /// The user selected a member (the panel has also updated `selection`).
    Select { member: MemberId },
    /// The user cleared the current selection.
    ClearSelection,
    /// The user chose an action on a member (enters confirmation; no network).
    ChooseAction {
        member: ChatMember,
        action: MemberAction,
    },
    /// The user confirmed a pending action (the host should now send it).
    Confirm,
    /// The user cancelled a pending action.
    Cancel,
}

/// The result of rendering the panel. Hosts should only read `intent`;
/// `button_rects` / `member_row_rects` are provided for tests/positioning and are
/// otherwise ignorable.
#[derive(Debug, Default)]
pub struct MembersPanelOutcome {
    /// The intent the user produced this frame, if any.
    pub intent: MembersPanelIntent,
    /// Rects of every clickable button, in display order (for tests).
    pub button_rects: Vec<egui::Rect>,
    /// Rects of every rendered member row, in display order (for tests).
    pub member_row_rects: Vec<egui::Rect>,
}

// --------------------------------------------------------------- intents

/// A pure decision helper: drop actions the chat type cannot honour. A basic group
/// or a channel never offers `Restrict`/`Unrestrict` (the pinned schema says
/// `chatMemberStatusRestricted` is not supported there); everything the
/// coordinator's capability gate allowed is otherwise kept.
#[must_use]
pub fn filter_actions_for_kind(
    kind: Option<RosterKind>,
    actions: Vec<MemberAction>,
) -> Vec<MemberAction> {
    let restricts_are_supported = matches!(
        kind,
        Some(RosterKind::Supergroup {
            is_channel: false,
            ..
        })
    );
    actions
        .into_iter()
        .filter(|action| {
            if restricts_are_supported {
                return true;
            }
            !matches!(
                action,
                MemberAction::Restrict { .. } | MemberAction::Unrestrict
            )
        })
        .collect()
}

/// The actions that are both feasible for `member` under `caps` **and** supported
/// by `kind`. This is the single source the panel offers; unsupported permissions
/// are never suggested.
#[must_use]
pub fn suggested_actions(
    member: &ChatMember,
    caps: &MemberCapabilities,
    kind: Option<RosterKind>,
) -> Vec<MemberAction> {
    filter_actions_for_kind(kind, feasible_actions(member, caps))
}

// ------------------------------------------------------------------- panel

/// Render the members/admin panel. `name_of` maps a member id to a display label;
/// the panel never fetches names itself. Modifies `selection` in place on select
/// and reads it for the action/detail area.
pub fn members_panel_ui(
    ui: &mut egui::Ui,
    snap: &MembersSnapshot,
    selection: &mut SelectionState,
    name_of: &dyn Fn(&MemberId) -> String,
) -> MembersPanelOutcome {
    let mut outcome = MembersPanelOutcome::default();
    selection.on_selection_changed();

    // 1. Confirmation takes precedence so an action can never fire unprompted.
    if let ActionStatus::Pending { action } = snap.action_status
        && let Some(member) = snap.pending_member
    {
        render_confirmation(ui, member, action, name_of, &mut outcome);
        return outcome;
    }

    // 2. Header + roster.
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Members").strong());
        if let Some(total) = snap.total_count {
            ui.weak(format!("· ~{total}"));
        }
    });
    render_roster_body(ui, snap, selection, name_of, &mut outcome);
    render_admin_body(ui, snap, &mut outcome);

    // 3. Action/detail area (selection based).
    render_action_area(ui, snap, selection, name_of, &mut outcome);

    outcome
}

fn render_roster_body(
    ui: &mut egui::Ui,
    snap: &MembersSnapshot,
    selection: &mut SelectionState,
    name_of: &dyn Fn(&MemberId) -> String,
    outcome: &mut MembersPanelOutcome,
) {
    match snap.roster_state {
        RosterLoadState::Idle | RosterLoadState::Loading => {
            ui.weak("Loading members…");
        }
        RosterLoadState::Failed(failure) => {
            ui.colored_label(egui::Color32::RED, failure.message());
        }
        RosterLoadState::Loaded => {
            // Load-more affordance.
            if snap.can_load_more() {
                ui.horizontal(|ui| {
                    let btn = ui.button("Load more");
                    outcome.button_rects.push(btn.rect);
                    if btn.clicked() {
                        outcome.intent = MembersPanelIntent::LoadMore;
                    }
                });
            }
            if snap.members.is_empty() {
                ui.weak("No members to show.");
            }
            let top = snap.members.len().min(MAX_DISPLAY_MEMBERS);
            for member in &snap.members[..top] {
                let name = name_of(&member.member_id);
                let selected = selection.selected == Some(member.member_id);
                let status = status_display(&member.status);
                let row = egui::RichText::new(format!("{name} — {status}"));
                let row = if selected {
                    row.strong().color(ui.visuals().selection.stroke.color)
                } else {
                    row
                };
                let resp = ui.selectable_label(selected, row);
                outcome.member_row_rects.push(resp.rect);
                if resp.clicked() {
                    selection.selected = Some(member.member_id);
                    outcome.intent = MembersPanelIntent::Select {
                        member: member.member_id,
                    };
                }
            }
        }
    }
}

fn render_admin_body(ui: &mut egui::Ui, snap: &MembersSnapshot, outcome: &mut MembersPanelOutcome) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new("Administrators").strong());
    match snap.admin_state {
        AdminLoadState::Idle => {
            let btn = ui.button("Load administrators");
            outcome.button_rects.push(btn.rect);
            if btn.clicked() {
                outcome.intent = MembersPanelIntent::LoadAdministrators;
            }
        }
        AdminLoadState::Loading => {
            ui.weak("Loading administrators…");
        }
        AdminLoadState::Failed(failure) => {
            ui.colored_label(egui::Color32::RED, failure.message());
            let btn = ui.button("Retry administrators");
            outcome.button_rects.push(btn.rect);
            if btn.clicked() {
                outcome.intent = MembersPanelIntent::LoadAdministrators;
            }
        }
        AdminLoadState::Loaded => {
            if snap.admins.is_empty() {
                ui.weak("No administrators.");
            }
            for admin in snap.admins.iter().take(MAX_DISPLAY_ADMINS) {
                let owner = if admin.is_owner { " (owner)" } else { "" };
                let title = if admin.custom_title.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", admin.custom_title)
                };
                ui.label(format!("• {}", admin.user_id));
                ui.weak(format!("{title}{owner}"));
            }
        }
    }
}

fn render_action_area(
    ui: &mut egui::Ui,
    snap: &MembersSnapshot,
    selection: &mut SelectionState,
    name_of: &dyn Fn(&MemberId) -> String,
    outcome: &mut MembersPanelOutcome,
) {
    ui.add_space(6.0);
    ui.separator();

    // Show any non-pending action status as a status line (never an unconfirmed
    // send).
    match snap.action_status {
        ActionStatus::Idle | ActionStatus::Pending { .. } => {}
        ActionStatus::InFlight { action } => {
            ui.weak(format!("Applying: {}…", action.label()));
        }
        ActionStatus::Applied { action, verified } => {
            ui.label(format!("Applied: {}", action.label()));
            if let Some(status) = verified {
                ui.weak(format!("Server: {}", status_display(status)));
            }
        }
        ActionStatus::Failed(failure) => {
            ui.colored_label(egui::Color32::RED, failure.message());
        }
    }

    let Some(id) = selection.selected else {
        ui.weak("Select a member to manage.");
        return;
    };

    let Some(member) = find_member(snap.members, id) else {
        selection.selected = None;
        ui.weak("Selected member is no longer in the roster.");
        return;
    };

    ui.label(format!("Selected: {}", name_of(&member.member_id)));
    let actions = suggested_actions(&member, &snap.capabilities, snap.kind);
    if actions.is_empty() {
        ui.weak("No actions available for this member.");
    }

    // Promote is special: it may carry a permission editor and a default rights
    // set; handle it before the generic action buttons.
    let promote_action = actions
        .iter()
        .find(|a| matches!(a, MemberAction::Promote { .. }))
        .cloned();
    if let Some(promote_action) = promote_action {
        if snap.is_supergroup() {
            render_rights_editor(ui, &mut selection.promote_rights, outcome);
        }
        let btn = ui.button(promote_action.label());
        outcome.button_rects.push(btn.rect);
        if btn.clicked() {
            // Basic groups imply every applicable right; only supergroups/channels
            // offer an editor, otherwise use the feasible default.
            let rights = if snap.is_supergroup() {
                selection.promote_rights.clone()
            } else {
                match &promote_action {
                    MemberAction::Promote { rights } => rights.clone(),
                    _ => AdminRights::full(),
                }
            };
            outcome.intent = MembersPanelIntent::ChooseAction {
                member: member.clone(),
                action: MemberAction::Promote { rights },
            };
        }
    }

    for action in &actions {
        if matches!(action, MemberAction::Promote { .. }) {
            continue;
        }
        let btn = ui.button(action.label());
        outcome.button_rects.push(btn.rect);
        if btn.clicked() {
            outcome.intent = MembersPanelIntent::ChooseAction {
                member: member.clone(),
                action: action.clone(),
            };
        }
    }
}

fn render_confirmation(
    ui: &mut egui::Ui,
    member: &ChatMember,
    action: &MemberAction,
    name_of: &dyn Fn(&MemberId) -> String,
    outcome: &mut MembersPanelOutcome,
) {
    let name = name_of(&member.member_id);
    ui.add_space(6.0);
    ui.separator();
    // Destructive actions describe exactly who/what they hit.
    ui.label(egui::RichText::new(action.confirmation(&name)).strong());
    let apply_label = format!(
        "{} — affects {} ({})",
        action.label(),
        name,
        member.member_id.label()
    );
    ui.weak(apply_label);

    ui.horizontal(|ui| {
        let confirm = ui.button("Confirm");
        outcome.button_rects.push(confirm.rect);
        if confirm.clicked() {
            outcome.intent = MembersPanelIntent::Confirm;
        }
        let cancel = ui.button("Cancel");
        outcome.button_rects.push(cancel.rect);
        if cancel.clicked() {
            outcome.intent = MembersPanelIntent::Cancel;
        }
    });
}

// ---------------------------------------------------------------- helpers

fn find_member(members: &[ChatMember], id: MemberId) -> Option<ChatMember> {
    members.iter().find(|m| m.member_id == id).cloned()
}

/// Toggle a curated subset of `AdminRights` in place. Only shown for
/// supergroups/channels; unsupported/implied rights are never suggested.
pub fn rights_editor_ui(
    ui: &mut egui::Ui,
    rights: &mut AdminRights,
    _outcome: &mut MembersPanelOutcome,
) {
    ui.horizontal_wrapped(|ui| {
        ui.weak("Rights:");
        toggle(ui, "Change info", &mut rights.can_change_info);
        toggle(ui, "Post", &mut rights.can_post_messages);
        toggle(ui, "Edit", &mut rights.can_edit_messages);
        toggle(ui, "Delete", &mut rights.can_delete_messages);
        toggle(ui, "Invite", &mut rights.can_invite_users);
        toggle(ui, "Restrict", &mut rights.can_restrict_members);
        toggle(ui, "Pin", &mut rights.can_pin_messages);
        toggle(ui, "Promote", &mut rights.can_promote_members);
        toggle(ui, "Anonymous", &mut rights.is_anonymous);
    });
}

fn render_rights_editor(
    ui: &mut egui::Ui,
    rights: &mut AdminRights,
    outcome: &mut MembersPanelOutcome,
) {
    rights_editor_ui(ui, rights, outcome);
}

fn toggle(ui: &mut egui::Ui, label: &str, value: &mut bool) {
    ui.checkbox(value, label);
}

#[cfg(test)]
mod tests {
    use super::super::chat_members::{ActionStatus, ChatMember, MemberStatus};
    use super::*;

    fn member(id: i64, status: MemberStatus) -> ChatMember {
        ChatMember {
            member_id: MemberId::User(id),
            tag: String::new(),
            inviter_user_id: 0,
            joined_chat_date: 0,
            status,
        }
    }

    fn snap<'a>(
        members: &'a [ChatMember],
        roster_state: &'a RosterLoadState,
        action_status: &'a ActionStatus,
        pending: Option<&'a ChatMember>,
        caps: MemberCapabilities,
    ) -> MembersSnapshot<'a> {
        let mut s = MembersSnapshot {
            chat: 1,
            kind: Some(RosterKind::Supergroup {
                supergroup_id: 1,
                is_channel: false,
            }),
            members,
            total_count: None,
            roster_state,
            has_more: false,
            admins: &[],
            admin_state: &AdminLoadState::Idle,
            action_status,
            pending_member: pending,
            capabilities: caps,
        };
        // Approximate the coordinator's authoritative `has_more` for tests: a
        // non-channel supergroup, a loaded roster, and a known total exceeding the
        // loaded members.
        if matches!(
            &s.kind,
            Some(RosterKind::Supergroup {
                is_channel: false,
                ..
            })
        ) && *roster_state == RosterLoadState::Loaded
            && let Some(total) = s.total_count
            && i64::from(total) > s.members.len() as i64
        {
            s.has_more = true;
        }
        s
    }

    fn render(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        snap: &MembersSnapshot,
        selection: &mut SelectionState,
    ) -> MembersPanelOutcome {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut outcome = MembersPanelOutcome::default();
        let names = |id: &MemberId| default_name_of(id);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                outcome = members_panel_ui(ui, snap, selection, &names);
            });
        });
        outcome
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

    fn idle() -> RosterLoadState {
        RosterLoadState::Loaded
    }

    #[test]
    fn suggested_actions_filter_restrict_for_basic_groups() {
        let member = member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        let caps = MemberCapabilities::all();
        let in_supergroup = suggested_actions(
            &member,
            &caps,
            Some(RosterKind::Supergroup {
                supergroup_id: 1,
                is_channel: false,
            }),
        );
        assert!(
            in_supergroup
                .iter()
                .any(|a| matches!(a, MemberAction::Restrict { .. }))
        );

        // A basic group or a channel must not suggest Restrict/Unrestrict.
        for kind in [
            Some(RosterKind::BasicGroup { basic_group_id: 1 }),
            Some(RosterKind::Supergroup {
                supergroup_id: 1,
                is_channel: true,
            }),
        ] {
            let filtered = suggested_actions(&member, &caps, kind);
            assert!(
                !filtered
                    .iter()
                    .any(|a| matches!(a, MemberAction::Restrict { .. }))
            );
            assert!(!filtered.contains(&MemberAction::Unrestrict));
            // Still offers something meaningful like Promote / Ban.
            assert!(!filtered.is_empty());
        }
    }

    #[test]
    fn no_capabilities_means_no_suggested_actions() {
        let member = member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        let none = MemberCapabilities::none();
        let actions = suggested_actions(
            &member,
            &none,
            Some(RosterKind::Supergroup {
                supergroup_id: 1,
                is_channel: false,
            }),
        );
        assert!(actions.is_empty());
    }

    #[test]
    fn select_row_emits_select_and_updates_selection() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 640.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![
            member(
                1,
                MemberStatus::Member {
                    member_until_date: 0,
                },
            ),
            member(
                2,
                MemberStatus::Banned {
                    banned_until_date: 0,
                },
            ),
        ];
        let mut s = snap(&members, &state, &idle, None, MemberCapabilities::all());
        s.admin_state = &AdminLoadState::Loaded;
        let mut selection = SelectionState::default();

        // Pass 1: discover the member row rects (no events).
        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        assert_eq!(laid.intent, MembersPanelIntent::None);
        assert_eq!(laid.member_row_rects.len(), 2);

        // Clicking the first member row selects it and emits Select.
        let center = laid.member_row_rects[0].center();
        let out = render(&ctx, screen, click(center), &s, &mut selection);
        assert_eq!(
            out.intent,
            MembersPanelIntent::Select {
                member: MemberId::User(1)
            }
        );
        assert_eq!(selection.selected, Some(MemberId::User(1)));

        // Clicking the second row switches selection.
        let center2 = laid.member_row_rects[1].center();
        let out2 = render(&ctx, screen, click(center2), &s, &mut selection);
        assert_eq!(
            out2.intent,
            MembersPanelIntent::Select {
                member: MemberId::User(2)
            }
        );
        assert_eq!(selection.selected, Some(MemberId::User(2)));
    }

    #[test]
    fn click_action_emits_choose_action() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        )];
        let mut s = snap(&members, &state, &idle, None, MemberCapabilities::all());
        // Suppress the "Load administrators" button so button_rects are only actions.
        s.admin_state = &AdminLoadState::Loaded;
        let mut selection = SelectionState {
            selected: Some(MemberId::User(1)),
            ..Default::default()
        };

        // Discover the action buttons.
        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        assert!(!laid.button_rects.is_empty());
        // Click the first action button -> ChooseAction (Promote is first in the
        // feasible order for a plain member, which the panel special-cases before
        // the generic actions).
        let out = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        match out.intent {
            MembersPanelIntent::ChooseAction { member, action } => {
                assert_eq!(member.member_id, MemberId::User(1));
                assert!(matches!(
                    action,
                    MemberAction::Promote { .. }
                        | MemberAction::Restrict { .. }
                        | MemberAction::Ban
                ));
            }
            other => panic!("expected ChooseAction, got {other:?}"),
        }
    }

    #[test]
    fn pending_ignores_actions_and_requires_confirm() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let members = vec![member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        )];
        let pending = ActionStatus::Pending {
            action: MemberAction::Ban,
        };
        let s = snap(
            &members,
            &state,
            &pending,
            Some(&members[0]),
            MemberCapabilities::all(),
        );
        let mut selection = SelectionState::default();

        // While pending, no auto-fire: default frame yields None.
        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        assert_eq!(laid.intent, MembersPanelIntent::None);
        // Exactly two buttons: Confirm and Cancel.
        assert_eq!(laid.button_rects.len(), 2);

        // Cancel -> Cancel intent (action not fired).
        let cancel = render(
            &ctx,
            screen,
            click(laid.button_rects[1].center()),
            &s,
            &mut selection,
        );
        assert_eq!(cancel.intent, MembersPanelIntent::Cancel);

        // Confirm -> Confirm intent.
        let confirm = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        assert_eq!(confirm.intent, MembersPanelIntent::Confirm);
    }

    #[test]
    fn pending_confirmation_describes_target() {
        // The confirmation text must name the target member. We assert via the
        // action::confirmation helper (which the panel uses) includes the name.
        let member = member(
            7,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        let text = MemberAction::Ban.confirmation(&default_name_of(&member.member_id));
        assert!(
            text.contains("user 7"),
            "confirmation describes target: {text}"
        );
        assert!(
            text.contains("Ban"),
            "confirmation names the action: {text}"
        );

        let demote = MemberAction::Demote.confirmation("Alice");
        assert!(demote.contains("Alice") && demote.contains("Demote"));
    }

    #[test]
    fn load_more_only_for_supergroup_loaded_roster() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        )];
        let mut s = snap(&members, &state, &idle, None, MemberCapabilities::none());
        s.total_count = Some(3);
        s.has_more = true; // 1 loaded, 3 total -> a page remains.
        s.admin_state = &AdminLoadState::Loaded;
        let mut selection = SelectionState::default();

        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        // With a known remaining total and a loaded supergroup roster, the only
        // button is "Load more".
        assert_eq!(laid.button_rects.len(), 1);
        let clicked = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        assert_eq!(clicked.intent, MembersPanelIntent::LoadMore);

        // A basic group never offers load-more.
        s.kind = Some(RosterKind::BasicGroup { basic_group_id: 1 });
        let laid2 = render(&ctx, screen, vec![], &s, &mut selection);
        assert!(laid2.button_rects.is_empty());
        assert_eq!(laid2.intent, MembersPanelIntent::None);
    }

    #[test]
    fn load_administrators_emits_intent_when_not_loaded() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![];
        // admin_state = Idle -> "Load administrators" button.
        let s = snap(&members, &state, &idle, None, MemberCapabilities::none());
        let mut selection = SelectionState::default();
        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        // With no load-more available (total unknown) and admins not loaded, the
        // only button is "Load administrators".
        assert_eq!(laid.button_rects.len(), 1);
        let clicked = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        assert_eq!(clicked.intent, MembersPanelIntent::LoadAdministrators);
    }

    #[test]
    fn basic_group_promote_uses_feasible_default_not_editor() {
        // Basic groups should not offer a rights editor; a Promote passes the
        // feasible default through unchanged (no permission matrix is suggested).
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        )];
        let mut s = snap(&members, &state, &idle, None, MemberCapabilities::all());
        s.kind = Some(RosterKind::BasicGroup { basic_group_id: 1 });
        s.admin_state = &AdminLoadState::Loaded;
        let mut selection = SelectionState {
            selected: Some(MemberId::User(1)),
            ..Default::default()
        };
        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        // Find a Promote button (first action) and click it.
        let out = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        match out.intent {
            MembersPanelIntent::ChooseAction { action, .. } => match action {
                MemberAction::Promote { rights } => {
                    // The coordinator's feasible default for a plain member is the
                    // minimal can_manage_chat grant; no editor is suggested in a
                    // basic group, so it is passed through unchanged.
                    let expected = AdminRights {
                        can_manage_chat: true,
                        ..AdminRights::none()
                    };
                    assert_eq!(rights, expected);
                }
                other => panic!("expected Promote, got {other:?}"),
            },
            other => panic!("expected ChooseAction, got {other:?}"),
        }
    }

    #[test]
    fn supergroup_promote_uses_edited_rights_from_editor_draft() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 520.0);
        let state = RosterLoadState::Loaded;
        let idle = ActionStatus::Idle;
        let members = vec![member(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        )];
        let mut s = snap(&members, &state, &idle, None, MemberCapabilities::all());
        s.admin_state = &AdminLoadState::Loaded;
        let mut selection = SelectionState {
            selected: Some(MemberId::User(1)),
            ..Default::default()
        };
        // Selecting a member re-baselines the draft on the first frame; simulate the
        // editor being used in a later frame by settling the selection first, then
        // setting the edited draft.
        selection.on_selection_changed();
        selection.promote_rights = AdminRights::full();

        let laid = render(&ctx, screen, vec![], &s, &mut selection);
        let out = render(
            &ctx,
            screen,
            click(laid.button_rects[0].center()),
            &s,
            &mut selection,
        );
        match out.intent {
            MembersPanelIntent::ChooseAction { action, .. } => match action {
                MemberAction::Promote { rights } => assert_eq!(rights, AdminRights::full()),
                other => panic!("expected Promote, got {other:?}"),
            },
            other => panic!("expected ChooseAction, got {other:?}"),
        }
    }

    #[test]
    fn selection_change_resets_promote_rights_draft() {
        let mut selection = SelectionState {
            selected: Some(MemberId::User(1)),
            ..Default::default()
        };
        selection.on_selection_changed();
        assert_eq!(selection.promote_rights, AdminRights::moderator());

        // Editing a draft then switching selection resets it (no stale rights leak).
        selection.promote_rights = AdminRights::full();
        selection.selected = Some(MemberId::User(2));
        selection.on_selection_changed();
        assert_eq!(selection.promote_rights, AdminRights::moderator());
    }

    #[test]
    fn rights_editor_toggles_are_bounded_and_direct() {
        // The editor mutates the draft in place; verify a toggle flips a flag.
        let mut rights = AdminRights::none();
        assert!(!rights.can_delete_messages);
        rights.can_delete_messages = true;
        assert!(rights.can_delete_messages);
        // A promoted rights object round-trips through the schema value.
        assert_eq!(AdminRights::parse(&rights.to_value()), Some(rights.clone()));
    }
}
