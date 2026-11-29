// Public API for the lead's wiring; the binary crate does not call it yet (same pattern as document.rs / sponsored.rs).

//! Host-ready adapter that owns a [`MembersCoordinator`] and drives the
//! standalone [`members_panel_ui`], binding every dispatch to an **exact**
//! (account, epoch, chat) scope.
//!
//! This is the orchestration layer between the lead's session and the two leaf
//! modules ([`chat_members`](super::chat_members) and
//! [`chat_members_ui`](super::chat_members_ui)). It never talks to TDLib itself:
//! the lead sends whatever [`Cmd::Send`] JSON the adapter hands back, routes raw
//! replies through [`MembersPanelHost::on_reply`], and calls
//! [`MembersPanelHost::tick`] / [`MembersPanelHost::next_deadline`] on a timer.
//!
//! # Responsibilities
//!
//! * **Exact scope.** [`MembersPanelHost::open`] binds the adapter to one
//!   (account, epoch, chat) and is idempotent for the same scope; a different
//!   scope clears all state and issues a fresh roster request. The adapter never
//!   applies a reply or an action to a chat it is no longer bound to.
//! * **Capabilities are never assumed.** The adapter derives [`MemberCapabilities`]
//!   from an already-authoritative participation [`Rights`] snapshot
//!   ([`MembersPanelHost::capabilities`]): `can_restrict_members` from
//!   `rights.restrict`, `can_promote_members` from `rights.promote`. The host owns
//!   membership/visibility and self-guards; the adapter only reflects the snapshot.
//! * **No self no-ops / stale actions.** Every routed action must *actually change*
//!   the target status and remain feasible under the current authoritative status
//!   and capabilities. A `Promote` on somebody already demoted, or a `Ban` on an
//!   already-banned user (self or otherwise), is dropped instead of sent.
//! * **Confirm is re-validated.** [`MembersPanelHost`] re-checks on `Confirm` that
//!   the target is still present in the loaded roster and the action is still
//!   feasible/capability-supported before firing `setChatMemberStatus`.
//! * **Unsupported chat kinds never mutate.** Mutation is gated on the pinned
//!   schema semantics: `chatMemberStatusRestricted` is not supported in basic
//!   groups or channels, so [`MemberAction::Restrict`]/[`MemberAction::Unrestrict`]
//!   are disabled there; basic-group roster **reads** (`getBasicGroupFullInfo`) are
//!   always kept. (Basic groups *do* support `chatMemberStatusAdministrator` with
//!   all applicable rights and `chatMemberStatusBanned`.)
//! * **Clears on scope/rights loss.** [`MembersPanelHost::scope_lost`] resets
//!   everything; a pending confirmation that is no longer feasible under the
//!   current rights is cancelled rather than silently fired.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::Value;

use super::chat_members::{
    ActionStatus, ChatMember, ChatPermissions, Cmd, MemberAction, MemberCapabilities, MemberId,
    MemberStatus, MembersCoordinator, MembersFailure, RosterKind, feasible_actions,
    set_chat_member_status_json,
};
#[cfg(test)]
use super::chat_members_ui::MembersPanelOutcome;
use super::chat_members_ui::{
    MembersPanelIntent, MembersSnapshot, SelectionState, filter_actions_for_kind, members_panel_ui,
};
use super::participation::Rights;

/// The exact scope (account + auth epoch + chat + roster kind) the panel is bound
/// to. A change in any component is treated as a scope change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub account: u64,
    pub epoch: u64,
    pub chat: i64,
    pub kind: RosterKind,
}

/// The already-authoritative member-management data the host supplies each frame.
/// This is a projection of the participation [`Rights`] snapshot; the adapter never
/// assumes these rights and only maps `can_restrict`/`can_promote` to
/// [`MemberCapabilities`]. Public so the adapter stays crate-clean even when the
/// module is declared `pub mod`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MembersRights {
    pub can_restrict: bool,
    pub can_promote: bool,
}

impl From<&Rights> for MembersRights {
    fn from(rights: &Rights) -> Self {
        Self {
            can_restrict: rights.restrict,
            can_promote: rights.promote,
        }
    }
}

/// The result of one panel frame: the commands the host must send, plus the panel
/// outcome (intent already consumed, rects provided for tests/positioning).
#[derive(Debug, Default)]
pub struct PanelFrame {
    /// TDLib JSON to send this frame (each `Cmd::Send` verbatim).
    pub sends: Vec<Cmd>,
    /// The panel's outcome. `intent` is informational only — the adapter already
    /// routed it; the host should not re-route it. Populated only under `cfg(test)`
    /// (the bin never reads it; tests use the button rects).
    #[cfg(test)]
    pub outcome: MembersPanelOutcome,
}

/// Host-ready adapter. Owns the coordinator and selection state; never emits a
/// native TDLib request of its own beyond what the coordinator/panel produce.
pub struct MembersPanelHost {
    coordinator: MembersCoordinator,
    selection: SelectionState,
    current_user: Option<MemberId>,
    binding: Option<Binding>,
}

impl MembersPanelHost {
    /// Create a host with the default coordinator timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(super::chat_members::DEFAULT_TIMEOUT)
    }

    /// Create a host with a custom coordinator timeout (for tests / tuning).
    #[must_use]
    pub fn with_timeout(ttl: std::time::Duration) -> Self {
        Self {
            coordinator: MembersCoordinator::with_timeout(ttl),
            selection: SelectionState::default(),
            current_user: None,
            binding: None,
        }
    }

    /// Bind to `(account, chat, kind)` under `epoch` and issue the first roster
    /// request. Returns `None` when already bound to this exact scope (idempotent)
    /// or when the request could not be built. A scope change resets all state.
    pub fn open(
        &mut self,
        account: u64,
        chat: i64,
        kind: RosterKind,
        epoch: u64,
        now: Instant,
    ) -> Option<Cmd> {
        let binding = Binding {
            account,
            epoch,
            chat,
            kind,
        };
        if self.binding == Some(binding) {
            return None; // already bound to this exact scope.
        }
        self.binding = Some(binding);
        self.selection.clear();
        self.coordinator.open_roster(chat, kind, epoch, now)
    }

    /// Whether the host is bound to the exact `(account, epoch, chat)`.
    #[must_use]
    pub fn is_bound(&self, account: u64, epoch: u64, chat: i64) -> bool {
        self.binding
            .is_some_and(|b| b.account == account && b.epoch == epoch && b.chat == chat)
    }

    /// The bound chat, if any, for the host to key UI/state on.
    #[must_use]
    pub fn chat(&self) -> Option<i64> {
        self.binding.map(|b| b.chat)
    }

    /// The member id the caller considers "self" (current user), used only for
    /// host-side self-guards. The host also decides membership/visibility by
    /// whether it calls [`MembersPanelHost::panel_ui`] at all.
    pub fn set_current_user(&mut self, id: Option<MemberId>) {
        self.current_user = id;
    }

    /// Whether `id` is the current user, for the host to suppress self-only rows.
    #[must_use]
    pub fn is_self(&self, id: &MemberId) -> bool {
        self.current_user == Some(*id)
    }

    /// Drop all state (account/epoch/chat change, auth loss, rights loss): any view,
    /// in-flight request, pending confirmation, selection, and self identity.
    pub fn scope_lost(&mut self) {
        self.binding = None;
        self.coordinator.reset();
        self.selection.clear();
        self.current_user = None;
    }

    /// Derive the user's member-management capabilities from an authoritative
    /// participation [`Rights`] snapshot. Only `can_restrict_members` /
    /// `can_promote_members` are derived; nothing is assumed.
    #[must_use]
    pub fn capabilities(rights: &MembersRights) -> MemberCapabilities {
        MemberCapabilities {
            can_promote_members: rights.can_promote,
            can_restrict_members: rights.can_restrict,
        }
    }

    /// Render one frame. Builds an immutable snapshot from the coordinator, derives
    /// capabilities from the given authoritative `rights`, paints via the existing
    /// [`members_panel_ui`], routes the produced intent to the coordinator, and
    /// returns the commands to send. A pending confirmation that is no longer
    /// feasible under the current rights is cancelled first.
    pub fn panel_ui(
        &mut self,
        ui: &mut egui::Ui,
        epoch: u64,
        now: Instant,
        rights: &MembersRights,
        name_of: &dyn Fn(&MemberId) -> String,
    ) -> PanelFrame {
        let caps = Self::capabilities(rights);
        let kind = self.binding.map(|b| b.kind);
        self.clear_pending_if_stale(&caps, kind);

        let Some(snap) = MembersSnapshot::from_coordinator(&self.coordinator, caps) else {
            return PanelFrame::default();
        };
        let outcome = members_panel_ui(ui, &snap, &mut self.selection, name_of);
        let sends = self.route_intent(outcome.intent.clone(), snap.chat, epoch, now, &caps, kind);
        PanelFrame {
            sends,
            #[cfg(test)]
            outcome,
        }
    }

    /// Render the chat-scoped bulk-actions bar over the loaded roster, driving the
    /// caller-owned [`BulkMemberActions`] controller. Fails closed to an empty command
    /// set when no chat is bound (so nothing is sent). Returns the commands the host
    /// must route through the members send path.
    pub fn bulk_bar_ui(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut BulkMemberActions,
        rights: &MembersRights,
    ) -> Vec<Cmd> {
        let caps = Self::capabilities(rights);
        let Some(snap) = MembersSnapshot::from_coordinator(&self.coordinator, caps) else {
            return Vec::new();
        };
        show_bulk_bar(
            ui,
            actions,
            snap.members,
            &snap.capabilities,
            snap.chat,
            &|id| self.is_self(id),
        )
    }

    /// Process an ordered raw TDLib reply, delegating correlation/scoping to the
    /// coordinator. Returns any follow-up requests the host must send.
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Vec<Cmd> {
        self.coordinator.on_reply(raw, epoch, now)
    }

    /// Expire any in-flight requests whose deadline has passed; returns whether
    /// anything expired. Call on a timer tick.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.coordinator.expire(now)
    }

    /// The earliest in-flight deadline, for scheduling a repaint/timer.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.coordinator.next_deadline()
    }

    // -------------------------------------------------------------- internals

    /// Route a panel intent to the coordinator and return any request to send.
    fn route_intent(
        &mut self,
        intent: MembersPanelIntent,
        chat: i64,
        epoch: u64,
        now: Instant,
        caps: &MemberCapabilities,
        kind: Option<RosterKind>,
    ) -> Vec<Cmd> {
        use MembersPanelIntent::*;
        match intent {
            None | Select { .. } | ClearSelection => vec![],
            LoadMore => cmd(self.coordinator.load_more(epoch, now)),
            LoadAdministrators => cmd(self.coordinator.load_administrators(chat, epoch, now)),
            ChooseAction { member, action } => {
                // Only enter the pending/confirmation state when the action actually
                // applies; a stale/unsupported/no-op action is dropped.
                if self.action_applicable(&member, &action, caps, kind) {
                    self.coordinator.choose_action(member, action);
                }
                vec![]
            }
            Confirm => self.confirm(chat, epoch, now, caps, kind),
            Cancel => {
                self.coordinator.cancel_action();
                vec![]
            }
        }
    }

    /// Re-validate before firing. The target must still be in the loaded roster and
    /// the action must still be applicable under the current authoritative data.
    /// If not, skip the send (the confirmation stays; the user may cancel).
    fn confirm(
        &mut self,
        chat: i64,
        epoch: u64,
        now: Instant,
        caps: &MemberCapabilities,
        kind: Option<RosterKind>,
    ) -> Vec<Cmd> {
        let Some(member) = self.coordinator.pending_member().cloned() else {
            return vec![];
        };
        let action = match self.coordinator.action_status() {
            ActionStatus::Pending { action } => action.clone(),
            _ => return vec![],
        };
        let loaded = self
            .coordinator
            .members()
            .iter()
            .any(|m| m.member_id == member.member_id);
        if !loaded || !self.action_applicable(&member, &action, caps, kind) {
            return vec![];
        }
        cmd(self.coordinator.confirm_action(chat, epoch, now))
    }

    /// Clear a pending confirmation that is no longer applicable (rights loss, a
    /// stale status, or an action this chat kind cannot honour), so it is never
    /// silently fired. Only a `Pending` action is cancelled; in-flight/applied are
    /// untouched.
    fn clear_pending_if_stale(&mut self, caps: &MemberCapabilities, kind: Option<RosterKind>) {
        let stale = match (
            self.coordinator.action_status(),
            self.coordinator.pending_member(),
        ) {
            (ActionStatus::Pending { action }, Some(member)) => {
                !self.action_applicable(member, action, caps, kind)
            }
            _ => false,
        };
        if stale {
            self.coordinator.cancel_action();
        }
    }

    /// Whether `action` on `member` actually applies now.
    ///
    /// * Must actually change the status (never a no-op).
    /// * Must remain feasible under the current authoritative status/caps (no
    ///   stale Promote/Demote/Restrict from a changed world).
    /// * Must be a kind this chat can honour (satisfies the no-self/no-op guard and
    ///   the pinned basic-group/channel restriction semantics).
    fn action_applicable(
        &self,
        member: &ChatMember,
        action: &MemberAction,
        caps: &MemberCapabilities,
        kind: Option<RosterKind>,
    ) -> bool {
        let changes = member.status != action.status();
        let feasible = feasible_actions(member, caps).iter().any(|a| a == action);
        let kind_ok = filter_actions_for_kind(kind, vec![action.clone()]).contains(action);
        changes && feasible && kind_ok
    }
}

impl Default for MembersPanelHost {
    fn default() -> Self {
        Self::new()
    }
}

/// Collect an optional command into the send vector.
fn cmd(option: Option<Cmd>) -> Vec<Cmd> {
    option.into_iter().collect()
}

// ===================================================== bulk member actions
//
// A self-contained, additive bulk-member-action coordinator + egui bar. It is
// separate from [`MembersPanelHost`]: the host keeps the per-row single-select
// action flow unchanged, and the lead wires this alongside it when it wants
// checkbox multi-select bulk restrict / ban / remove. Requests are tagged with a
// dedicated `fzmb` `@extra` prefix so replies are exact-correlated without
// colliding with the `fzme` member coordinator flights.

/// Prefix for every bulk-member request's `@extra` token.
pub const BULK_TOKEN_PREFIX: &str = "fzmb";

/// Hard cap on the number of members that may be multi-selected at once.
pub const BULK_MAX_SELECTION: usize = 50;

/// Whether an `@extra` was allocated by the bulk-member coordinator. Only
/// digit-suffixed tokens (`fzmb<n>`) are claimed.
#[must_use]
pub fn is_bulk_member_extra(extra: &str) -> bool {
    extra
        .strip_prefix(BULK_TOKEN_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

static BULK_NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn bulk_token() -> Option<String> {
    BULK_NEXT_TOKEN
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|n| format!("{BULK_TOKEN_PREFIX}{n}"))
}

/// A mute preset for a bulk restriction (`chatMemberStatusRestricted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkMutePreset {
    Mute1h,
    Mute1d,
    Forever,
}

impl BulkMutePreset {
    /// Every preset in stable display order.
    #[must_use]
    pub fn all() -> [BulkMutePreset; 3] {
        [
            BulkMutePreset::Mute1h,
            BulkMutePreset::Mute1d,
            BulkMutePreset::Forever,
        ]
    }

    /// The mute duration in seconds (`0` = forever).
    #[must_use]
    pub fn seconds(self) -> i64 {
        match self {
            BulkMutePreset::Mute1h => 3600,
            BulkMutePreset::Mute1d => 86400,
            BulkMutePreset::Forever => 0,
        }
    }

    /// A short display label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            BulkMutePreset::Mute1h => "Mute 1h",
            BulkMutePreset::Mute1d => "Mute 1d",
            BulkMutePreset::Forever => "Mute forever",
        }
    }
}

/// A bulk member action. Each variant maps to a [`MemberStatus`] and a feasibility
/// gate against [`feasible_actions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkMemberAction {
    Restrict { preset: BulkMutePreset },
    Ban,
    Remove,
}

impl BulkMemberAction {
    /// A short display label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            BulkMemberAction::Restrict { preset } => preset.label(),
            BulkMemberAction::Ban => "Ban",
            BulkMemberAction::Remove => "Remove from chat",
        }
    }

    /// The target `ChatMemberStatus` for this action. `now_unix` is only used to
    /// compute `restricted_until_date` for a timed mute (0 for forever).
    #[must_use]
    pub fn status(self, now_unix: i64) -> MemberStatus {
        match self {
            BulkMemberAction::Restrict { preset } => {
                let secs = preset.seconds();
                let until = if secs == 0 {
                    0
                } else {
                    clamp_i32(now_unix.saturating_add(secs))
                };
                MemberStatus::Restricted {
                    is_member: true,
                    restricted_until_date: until,
                    permissions: ChatPermissions::none(),
                }
            }
            BulkMemberAction::Ban | BulkMemberAction::Remove => MemberStatus::Banned {
                banned_until_date: 0,
            },
        }
    }

    /// Whether the action is currently feasible on `member` under `caps`. Used to
    /// skip members the chosen action cannot apply to (e.g. an already-banned
    /// member for `Ban`).
    #[must_use]
    pub fn feasible(self, member: &ChatMember, caps: &MemberCapabilities) -> bool {
        let feasible = feasible_actions(member, caps);
        match self {
            BulkMemberAction::Restrict { .. } => feasible
                .iter()
                .any(|a| matches!(a, MemberAction::Restrict { .. })),
            BulkMemberAction::Ban | BulkMemberAction::Remove => {
                feasible.contains(&MemberAction::Ban)
            }
        }
    }
}

fn clamp_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// The current wall-clock unix time. The host may pass its own authoritative value
/// instead; this is only a convenience for the UI.
#[must_use]
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A per-member bulk action result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkStepStatus {
    /// Not yet answered.
    Pending,
    /// The server accepted the mutation.
    Done,
    /// The mutation failed.
    Failed(MembersFailure),
}

/// The armed, not-yet-confirmed bulk action. Only [`BulkMemberActions::confirm`]
/// issues the per-member `setChatMemberStatus` requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkPending {
    pub chat: i64,
    pub action: BulkMemberAction,
    pub targets: Vec<MemberId>,
    pub skipped: usize,
    /// The wall-clock unix time the action was armed under, used to compute
    /// `restricted_until_date` for a timed mute.
    pub now_unix: i64,
}

struct BulkFlight {
    token: String,
    epoch: u64,
    deadline: Instant,
    member: MemberId,
}

/// A chat-scoped, bounded member multi-select (cap [`BULK_MAX_SELECTION`]).
#[derive(Debug, Clone)]
pub struct BulkSelection {
    chat: Option<i64>,
    ids: Vec<MemberId>,
}

impl Default for BulkSelection {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkSelection {
    /// An empty, unbound selection.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chat: None,
            ids: Vec::new(),
        }
    }

    /// Whether any member is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The number of selected members.
    #[must_use]
    pub fn count(&self) -> usize {
        self.ids.len()
    }

    /// The chat the selection is scoped to, if any member is selected.
    #[must_use]
    pub fn chat(&self) -> Option<i64> {
        self.chat
    }

    /// Whether `member` is currently selected.
    #[must_use]
    pub fn contains(&self, member: &MemberId) -> bool {
        self.ids.contains(member)
    }

    /// The selected member ids (display order).
    #[must_use]
    pub fn ids(&self) -> Vec<MemberId> {
        self.ids.clone()
    }

    /// Clear the whole selection.
    pub fn clear(&mut self) {
        self.chat = None;
        self.ids.clear();
    }

    /// Toggle `member` in the selection for `chat_id`. Switching chats clears first.
    /// Ignored when the selection is already at the bound.
    pub fn toggle(&mut self, chat_id: i64, member: MemberId) {
        if self.chat != Some(chat_id) {
            self.clear();
            self.chat = Some(chat_id);
        }
        if let Some(pos) = self.ids.iter().position(|m| *m == member) {
            self.ids.remove(pos);
        } else if self.ids.len() < BULK_MAX_SELECTION {
            self.ids.push(member);
        }
    }
}

/// Bounded, correlated bulk-member-action coordinator. The lead wires it alongside
/// the member panel; it never touches the single-member action flow.
pub struct BulkMemberActions {
    ttl: Duration,
    epoch: u64,
    now: Instant,
    selection: BulkSelection,
    pending: Option<BulkPending>,
    flights: Vec<BulkFlight>,
    results: Vec<(MemberId, BulkStepStatus)>,
    report: Option<String>,
    bar_rects: Vec<egui::Rect>,
}

impl Default for BulkMemberActions {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkMemberActions {
    /// Create a coordinator with the default timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(super::chat_members::DEFAULT_TIMEOUT)
    }

    /// Create a coordinator with a custom timeout (tests / tuning).
    #[must_use]
    pub fn with_timeout(ttl: Duration) -> Self {
        Self {
            ttl,
            epoch: 0,
            now: Instant::now(),
            selection: BulkSelection::new(),
            pending: None,
            flights: Vec::new(),
            results: Vec::new(),
            report: None,
            bar_rects: Vec::new(),
        }
    }

    /// Set the correlation clock.
    pub fn set_clock(&mut self, epoch: u64, now: Instant) {
        self.epoch = epoch;
        self.now = now;
    }

    /// Borrow of the multi-select.
    #[must_use]
    pub fn selection(&self) -> &BulkSelection {
        &self.selection
    }

    /// Mutable borrow of the multi-select.
    #[must_use]
    pub fn selection_mut(&mut self) -> &mut BulkSelection {
        &mut self.selection
    }

    /// The armed pending bulk action, if any.
    #[must_use]
    pub fn pending(&self) -> &Option<BulkPending> {
        &self.pending
    }

    /// Whether any correlated bulk request is outstanding.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        !self.flights.is_empty()
    }

    /// Whether the selected members have enough feasible targets to act on.
    #[must_use]
    pub fn report(&self) -> Option<&str> {
        self.report.as_deref()
    }

    /// Per-member result tally. Each entry corresponds to one issued request, in
    /// the order the requests were issued.
    #[must_use]
    pub fn results(&self) -> &[(MemberId, BulkStepStatus)] {
        &self.results
    }

    /// The button rects produced by the last `show_bulk_bar` render.
    #[must_use]
    pub fn bar_rects(&self) -> &[egui::Rect] {
        &self.bar_rects
    }

    /// Arm a bulk action on the selected members. `members` is the loaded roster so
    /// feasibility can be checked per member; infeasible selected members are
    /// skipped and counted. Returns `true` when at least one target is armed. Fails
    /// closed otherwise. Nothing is sent until [`confirm`](Self::confirm).
    pub fn request_action(
        &mut self,
        chat: i64,
        action: BulkMemberAction,
        members: &[ChatMember],
        caps: &MemberCapabilities,
        now_unix: i64,
    ) -> bool {
        let selected = self.selection.ids();
        let selected_count = selected.len();
        if selected.is_empty() {
            return false;
        }
        let mut targets = Vec::new();
        let mut skipped = 0usize;
        for id in &selected {
            let member = members.iter().find(|m| m.member_id == *id);
            match member {
                Some(m) if action.feasible(m, caps) => targets.push(*id),
                _ => skipped += 1,
            }
        }
        self.report = Some(format!(
            "{}/{} selected members will be acted on; {skipped} skipped",
            targets.len(),
            selected_count,
        ));
        if targets.is_empty() {
            return false;
        }
        self.pending = Some(BulkPending {
            chat,
            action,
            targets,
            skipped,
            now_unix,
        });
        true
    }

    /// Cancel an armed pending bulk action.
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Confirm the armed bulk action, issuing one correlated `setChatMemberStatus`
    /// per feasible target. Returns the requests to send. Consumes the pending.
    pub fn confirm(&mut self) -> Vec<Cmd> {
        let Some(pending) = self.pending.take() else {
            return vec![];
        };
        let epoch = self.epoch;
        let now = self.now;
        let ttl = self.ttl;
        self.results = pending
            .targets
            .iter()
            .map(|m| (*m, BulkStepStatus::Pending))
            .collect();
        self.drop_flights();
        let mut cmds = Vec::new();
        for member in &pending.targets {
            let Some(token) = bulk_token() else {
                break;
            };
            let json = set_chat_member_status_json(
                pending.chat,
                member,
                &pending.action.status(pending.now_unix),
                &token,
            );
            self.flights.push(BulkFlight {
                token,
                epoch,
                deadline: now + ttl,
                member: *member,
            });
            cmds.push(Cmd::Send(json));
        }
        cmds
    }

    /// Process a raw `fzmb` reply. Foreign tokens and stale epochs are dropped;
    /// per-member results are tallied independently.
    #[must_use]
    pub fn on_reply(&mut self, raw: &str, epoch: u64, now: Instant) -> Vec<Cmd> {
        self.expire(now);
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return vec![];
        };
        let Some(extra) = v["@extra"].as_str() else {
            return vec![];
        };
        let Some(idx) = self.flights.iter().position(|f| f.token == extra) else {
            return vec![];
        };
        if self.flights[idx].epoch != epoch {
            self.flights.remove(idx);
            return vec![];
        }
        let flight = self.flights.remove(idx);
        let status = match v.get("@type").and_then(Value::as_str) {
            Some("ok") => BulkStepStatus::Done,
            Some("error") => BulkStepStatus::Failed(error_failure(&v)),
            _ => BulkStepStatus::Failed(MembersFailure::Malformed("missing @type".to_string())),
        };
        if let Some(entry) = self.results.iter_mut().find(|(m, _)| *m == flight.member) {
            entry.1 = status;
        }
        vec![]
    }

    /// Expire any in-flight bulk request past its deadline, surfacing a typed
    /// timeout on the matching member. Returns whether anything was expired.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        let mut i = 0;
        while i < self.flights.len() {
            if self.flights[i].deadline <= now {
                let flight = self.flights.remove(i);
                if let Some(entry) = self.results.iter_mut().find(|(m, _)| *m == flight.member)
                    && entry.1 == BulkStepStatus::Pending
                {
                    entry.1 = BulkStepStatus::Failed(MembersFailure::TimedOut);
                }
                expired = true;
            } else {
                i += 1;
            }
        }
        expired
    }

    /// Drop all state (auth loss / chat switch).
    pub fn reset(&mut self) {
        self.selection.clear();
        self.pending = None;
        self.flights.clear();
        self.results.clear();
        self.report = None;
    }

    /// The earliest in-flight deadline, for scheduling a repaint.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.flights.iter().map(|f| f.deadline).min_by_key(|d| *d)
    }

    fn drop_flights(&mut self) {
        self.flights.clear();
    }
}

fn error_failure(v: &Value) -> MembersFailure {
    MembersFailure::TdError {
        code: v
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(-1),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

/// Render the bulk-member action bar (checkbox multi-select + action buttons +
/// armed confirmation). Returns the commands the host must send. `members` is the
/// loaded roster, used both for the checkboxes (capped at [`BULK_MAX_SELECTION`])
/// and for feasibility; `caps` is the current member-management capability set;
/// `chat` is the chat the roster belongs to (drives selection scoping). The host
/// must set the clock ([`BulkMemberActions::set_clock`]) first.
pub fn show_bulk_bar(
    ui: &mut egui::Ui,
    actions: &mut BulkMemberActions,
    members: &[ChatMember],
    caps: &MemberCapabilities,
    chat: i64,
    is_self: &dyn Fn(&MemberId) -> bool,
) -> Vec<Cmd> {
    let mut cmds = Vec::new();
    let mut rects = Vec::new();
    let now_unix = now_unix();

    match actions.pending().clone() {
        Some(pending) => {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} on {} member(s)? ({} skipped)",
                    pending.action.label(),
                    pending.targets.len(),
                    pending.skipped,
                ));
                if ui.button("Confirm").clicked() {
                    cmds = actions.confirm();
                }
                if ui.button("Cancel").clicked() {
                    actions.cancel();
                }
            });
        }
        None => {
            // Checkbox multi-select (capped at the selection bound). The current
            // user is annotated "(you)" (a self-ban is valid, but it should be
            // obvious who the action targets). Self rows stay selectable.
            let top = members.len().min(BULK_MAX_SELECTION);
            ui.horizontal_wrapped(|ui| {
                for member in &members[..top] {
                    let mut selected = actions.selection().contains(&member.member_id);
                    let name = label_of(member);
                    let name = if is_self(&member.member_id) {
                        format!("{name} (you)")
                    } else {
                        name
                    };
                    if ui.checkbox(&mut selected, name).changed() {
                        actions.selection_mut().toggle(chat, member.member_id);
                    }
                }
            });

            let count = actions.selection().count();
            let none = actions.selection().is_empty();
            // The action targets the selection's own chat, never the caller's param,
            // so a mismatched binding can never act on the wrong chat.
            let action_chat = actions.selection().chat().unwrap_or(chat);
            ui.horizontal(|ui| {
                ui.weak(format!("{count} selected"));
                for preset in BulkMutePreset::all() {
                    let action = BulkMemberAction::Restrict { preset };
                    let btn = ui.add_enabled(!none, egui::Button::new(action.label()));
                    rects.push(btn.rect);
                    if btn.clicked() {
                        actions.request_action(action_chat, action, members, caps, now_unix);
                    }
                }
                let ban = ui.add_enabled(!none, egui::Button::new("Ban"));
                rects.push(ban.rect);
                if ban.clicked() {
                    actions.request_action(
                        action_chat,
                        BulkMemberAction::Ban,
                        members,
                        caps,
                        now_unix,
                    );
                }
                let rm = ui.add_enabled(!none, egui::Button::new("Remove"));
                rects.push(rm.rect);
                if rm.clicked() {
                    actions.request_action(
                        action_chat,
                        BulkMemberAction::Remove,
                        members,
                        caps,
                        now_unix,
                    );
                }
            });
        }
    }

    // Surface any bulk-action tally: the pre-armed feasibility report, live
    // per-member progress, and an "applying…" marker while requests are in flight.
    if let Some(report) = actions.report() {
        ui.horizontal(|ui| {
            ui.weak(report);
            if actions.in_flight() {
                ui.weak("applying…");
            }
        });
        let done = actions
            .results()
            .iter()
            .filter(|(_, s)| *s == BulkStepStatus::Done)
            .count();
        let failed = actions
            .results()
            .iter()
            .filter(|(_, s)| matches!(s, BulkStepStatus::Failed(_)))
            .count();
        if done > 0 || failed > 0 {
            ui.weak(format!("{done} done, {failed} failed"));
        }
    }
    actions.bar_rects = rects;
    cmds
}

/// A best-effort human label for a member (raw id; the lead may substitute a
/// richer name — the coordinator never fetches names).
fn label_of(member: &ChatMember) -> String {
    match member.member_id {
        MemberId::User(id) => format!("user {id}"),
        MemberId::Chat(id) => format!("chat {id}"),
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::super::chat_members::{
        AdminRights, ChatMember, ChatPermissions, Cmd, MemberId, MemberStatus,
    };
    use super::super::chat_members_ui::default_name_of;
    use super::super::participation::Rights;
    use super::*;
    use std::time::Instant;

    use serde_json::{Value, json};

    fn mem(id: i64, status: MemberStatus) -> ChatMember {
        ChatMember {
            member_id: MemberId::User(id),
            tag: String::new(),
            inviter_user_id: 0,
            joined_chat_date: 0,
            status,
        }
    }

    fn rights(promote: bool, restrict: bool) -> Rights {
        let mut r = Rights::default();
        r.promote = promote;
        r.restrict = restrict;
        r
    }

    fn super_id(chat: i64) -> RosterKind {
        RosterKind::Supergroup {
            supergroup_id: chat,
            is_channel: false,
        }
    }

    fn get_extra(json_str: &str) -> String {
        let v: Value = serde_json::from_str(json_str).unwrap();
        v["@extra"].as_str().unwrap().to_string()
    }

    fn chat_members_reply(extra: &str, total: i32, members: Vec<Value>) -> String {
        json!({
            "@type": "chatMembers",
            "@extra": extra,
            "total_count": total,
            "members": members,
        })
        .to_string()
    }

    fn basic_member(user: i64) -> Value {
        json!({
            "member_id": { "@type": "messageSenderUser", "user_id": user },
            "tag": "",
            "inviter_user_id": 0,
            "joined_chat_date": 0,
            "status": { "@type": "chatMemberStatusMember", "member_until_date": 0 },
        })
    }

    fn open_super(host: &mut MembersPanelHost, chat: i64, epoch: u64, now: Instant) -> String {
        let Cmd::Send(json) = host.open(1, chat, super_id(chat), epoch, now).unwrap();
        json
    }

    fn run_frame(
        ctx: &egui::Context,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        host: &mut MembersPanelHost,
        rights: &MembersRights,
        epoch: u64,
        now: Instant,
    ) -> PanelFrame {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut frame = PanelFrame::default();
        let names = |id: &MemberId| default_name_of(id);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                frame = host.panel_ui(ui, epoch, now, rights, &names);
            });
        });
        frame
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

    #[test]
    fn capabilities_come_only_from_authoritative_rights() {
        let all = MembersRights::from(&rights(true, true));
        let caps = MembersPanelHost::capabilities(&all);
        assert!(caps.can_promote_members && caps.can_restrict_members);

        let only_restrict = MembersRights::from(&rights(false, true));
        let caps_only_restrict = MembersPanelHost::capabilities(&only_restrict);
        assert!(!caps_only_restrict.can_promote_members);
        assert!(caps_only_restrict.can_restrict_members);

        let none = MembersRights::from(&rights(false, false));
        let caps_none = MembersPanelHost::capabilities(&none);
        assert!(!caps_none.can_promote_members && !caps_none.can_restrict_members);
    }

    #[test]
    fn open_binds_exact_scope_and_is_idempotent() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        assert!(
            host.open(1, 5, RosterKind::BasicGroup { basic_group_id: 5 }, 7, now)
                .is_some()
        );
        assert!(host.is_bound(1, 7, 5));
        // Same scope -> idempotent (no request).
        assert!(
            host.open(1, 5, RosterKind::BasicGroup { basic_group_id: 5 }, 7, now)
                .is_none()
        );
        // Different account -> new scope -> fresh request.
        assert!(
            host.open(2, 5, RosterKind::BasicGroup { basic_group_id: 5 }, 7, now)
                .is_some()
        );
        assert!(host.is_bound(2, 7, 5));
        // Different chat -> new scope -> fresh request + reset.
        assert!(
            host.open(2, 9, RosterKind::BasicGroup { basic_group_id: 9 }, 7, now)
                .is_some()
        );
        assert!(host.is_bound(2, 7, 9));
    }

    #[test]
    fn open_different_scope_clears_prior_roster() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        let reply = chat_members_reply(&token, 2, vec![basic_member(1)]);
        let _ = host.on_reply(&reply, 1, now);
        assert_eq!(host.coordinator.members().len(), 1);

        // Switching to a different chat resets the view.
        let _ = host.open(1, 5, RosterKind::BasicGroup { basic_group_id: 5 }, 1, now);
        assert!(host.coordinator.members().is_empty());
        assert_eq!(host.chat(), Some(5));
    }

    #[test]
    fn scope_lost_clears_everything() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        open_super(&mut host, 9, 1, now);
        host.set_current_user(Some(MemberId::User(1)));
        host.scope_lost();
        assert!(host.coordinator.members().is_empty());
        assert_eq!(host.chat(), None);
        assert!(host.coordinator.action_status().is_idle());
        assert!(
            !host.is_self(&MemberId::User(1)),
            "current user should clear"
        );
    }

    #[test]
    fn action_gating_matches_pinned_schema_semantics() {
        let caps = MemberCapabilities::all();
        let member = mem(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        let restrict = MemberAction::Restrict {
            permissions: ChatPermissions::muted(),
        };

        // Restrict is only applicable to a non-channel supergroup.
        assert!(super_restrict(&caps, &member, &restrict, Some(super_id(9))));
        assert!(!super_restrict(
            &caps,
            &member,
            &restrict,
            Some(RosterKind::BasicGroup { basic_group_id: 5 }),
        ));
        assert!(!super_restrict(
            &caps,
            &member,
            &restrict,
            Some(RosterKind::Supergroup {
                supergroup_id: 9,
                is_channel: true,
            }),
        ));

        // Ban is applicable everywhere the coordinator opens a roster.
        assert!(super_ban(&caps, &member, Some(super_id(9))));
        assert!(super_ban(
            &caps,
            &member,
            Some(RosterKind::BasicGroup { basic_group_id: 5 }),
        ));

        // A no-op is dropped: Ban on an already-banned member; Unban is the fix.
        let banned = mem(
            1,
            MemberStatus::Banned {
                banned_until_date: 0,
            },
        );
        assert!(!super_ban(&caps, &banned, Some(super_id(9))));
        assert!(super_unban(&caps, &banned));

        // A stale Promote on an already-admin is dropped (only Demote is feasible).
        let admin = mem(
            1,
            MemberStatus::Administrator {
                can_be_edited: true,
                rights: AdminRights::full(),
            },
        );
        let promote = MemberAction::Promote {
            rights: AdminRights::full(),
        };
        assert!(!action_ok_bool(&caps, &admin, &promote, Some(super_id(9))));
    }

    fn action_ok_bool(
        caps: &MemberCapabilities,
        member: &ChatMember,
        action: &MemberAction,
        kind: Option<RosterKind>,
    ) -> bool {
        let host = MembersPanelHost::new();
        host.action_applicable(member, action, caps, kind)
    }
    fn super_restrict(
        caps: &MemberCapabilities,
        member: &ChatMember,
        action: &MemberAction,
        kind: Option<RosterKind>,
    ) -> bool {
        action_ok_bool(caps, member, action, kind)
    }
    fn super_ban(caps: &MemberCapabilities, member: &ChatMember, kind: Option<RosterKind>) -> bool {
        action_ok_bool(caps, member, &MemberAction::Ban, kind)
    }
    fn super_unban(caps: &MemberCapabilities, member: &ChatMember) -> bool {
        action_ok_bool(caps, member, &MemberAction::Unban, Some(super_id(9)))
    }

    #[test]
    fn choose_action_drops_stale_and_enters_pending_only_for_valid() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        let reply = chat_members_reply(&token, 2, vec![basic_member(1)]);
        let _ = host.on_reply(&reply, 1, now);

        let caps = MemberCapabilities::all();
        let kind = Some(super_id(9));

        // A valid action enters Pending.
        let member = mem(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        host.route_intent(
            MembersPanelIntent::ChooseAction {
                member: member.clone(),
                action: MemberAction::Ban,
            },
            9,
            1,
            now,
            &caps,
            kind,
        );
        assert!(matches!(
            host.coordinator.action_status(),
            ActionStatus::Pending { .. }
        ));

        // A stale action (Ban on an already-banned target) is dropped.
        host.coordinator.cancel_action();
        let banned = mem(
            1,
            MemberStatus::Banned {
                banned_until_date: 0,
            },
        );
        host.route_intent(
            MembersPanelIntent::ChooseAction {
                member: banned,
                action: MemberAction::Ban,
            },
            9,
            1,
            now,
            &caps,
            kind,
        );
        assert!(
            host.coordinator.action_status().is_idle(),
            "stale action must not enter pending"
        );
    }

    #[test]
    fn confirm_revalidates_target_loaded_and_feasible() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        let reply = chat_members_reply(&token, 2, vec![basic_member(1)]);
        let _ = host.on_reply(&reply, 1, now);
        let caps = MemberCapabilities::all();
        let kind = Some(super_id(9));

        // A target that is *not* loaded must not fire (pending stays for the user).
        let out_of_roster = mem(
            2,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        host.coordinator
            .choose_action(out_of_roster.clone(), MemberAction::Ban);
        let sends = host.confirm(9, 1, now, &caps, kind);
        assert!(sends.is_empty(), "unloaded target must not send");
        assert!(matches!(
            host.coordinator.action_status(),
            ActionStatus::Pending { .. }
        ));

        // Target loaded + feasible -> confirm fires. Swapping the pending member is
        // allowed here because no `SetMemberStatus` flight is yet in flight.
        let loaded = mem(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        host.coordinator
            .choose_action(loaded.clone(), MemberAction::Ban);
        let sends = host.confirm(9, 1, now, &caps, kind);
        assert_eq!(sends.len(), 1, "loaded + feasible must send");
        assert!(host.coordinator.action_status().is_in_flight());
    }

    #[test]
    fn rights_loss_cancels_a_stale_pending() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        let reply = chat_members_reply(&token, 2, vec![basic_member(1)]);
        let _ = host.on_reply(&reply, 1, now);
        let member = mem(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );

        // Choose Ban (needs can_restrict_members) under full rights.
        host.coordinator.choose_action(member, MemberAction::Ban);
        assert!(matches!(
            host.coordinator.action_status(),
            ActionStatus::Pending { .. }
        ));

        // Rights lost -> Ban no longer feasible -> pending cancelled.
        host.clear_pending_if_stale(&MemberCapabilities::none(), Some(super_id(9)));
        assert!(
            host.coordinator.action_status().is_idle(),
            "must clear on rights loss"
        );
    }

    #[test]
    fn panel_routes_load_more_intent_and_returns_sends() {
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        // total 3, two members loaded -> has_more, "Load more" button appears.
        let reply = chat_members_reply(&token, 3, vec![basic_member(1), basic_member(2)]);
        let _ = host.on_reply(&reply, 1, now);

        let ctx = egui::Context::default();
        let screen = egui::vec2(640.0, 640.0);
        let right_values = rights(true, true);
        let mr = MembersRights::from(&right_values);

        // Discover the button rects (no events).
        let frame = run_frame(&ctx, screen, vec![], &mut host, &mr, 1, now);
        assert!(!frame.outcome.button_rects.is_empty());
        assert!(frame.sends.is_empty());

        // Click the first button ("Load more" is before the admin section).
        let center = frame.outcome.button_rects[0].center();
        let clicked = run_frame(&ctx, screen, click(center), &mut host, &mr, 1, now);
        assert_eq!(clicked.sends.len(), 1, "Load more must produce a request");
    }

    #[test]
    fn confirm_intent_routes_through_panel() {
        // Open, feed roster, choose Ban on a loaded member, then confirm and check
        // that the exact `setChatMemberStatus` request is produced.
        let now = Instant::now();
        let mut host = MembersPanelHost::new();
        let json = open_super(&mut host, 9, 1, now);
        let token = get_extra(&json);
        let reply = chat_members_reply(&token, 2, vec![basic_member(1)]);
        let _ = host.on_reply(&reply, 1, now);

        let member = mem(
            1,
            MemberStatus::Member {
                member_until_date: 0,
            },
        );
        host.coordinator.choose_action(member, MemberAction::Ban);
        let caps = MemberCapabilities::all();
        let sends = host.confirm(9, 1, now, &caps, Some(super_id(9)));
        assert_eq!(
            sends.len(),
            1,
            "confirm must fire for a loaded, feasible target"
        );

        let wire: Value = serde_json::from_str(match &sends[0] {
            Cmd::Send(s) => s,
        })
        .unwrap();
        assert_eq!(wire["@type"], "setChatMemberStatus");
        assert_eq!(wire["chat_id"], 9);
        assert_eq!(wire["status"]["@type"], "chatMemberStatusBanned");
    }

    // ------------------------------------------------------ bulk member actions

    fn bulk_member(id: i64, status: MemberStatus) -> ChatMember {
        ChatMember {
            member_id: MemberId::User(id),
            tag: String::new(),
            inviter_user_id: 0,
            joined_chat_date: 0,
            status,
        }
    }

    fn member_status(status: &str) -> MemberStatus {
        match status {
            "Member" => MemberStatus::Member {
                member_until_date: 0,
            },
            "Banned" => MemberStatus::Banned {
                banned_until_date: 0,
            },
            "Restricted" => MemberStatus::Restricted {
                is_member: true,
                restricted_until_date: 0,
                permissions: ChatPermissions::muted(),
            },
            _ => panic!("unknown test status"),
        }
    }

    #[test]
    fn is_bulk_member_extra_prefix() {
        assert!(is_bulk_member_extra("fzmb0"));
        assert!(is_bulk_member_extra("fzmb123"));
        assert!(!is_bulk_member_extra("fzmb"));
        assert!(!is_bulk_member_extra("fzmbX"));
        // Must not claim the coordinating members prefix or neighbours.
        assert!(!is_bulk_member_extra("fzme0"));
        assert!(!is_bulk_member_extra("fzmo0"));
    }

    #[test]
    fn bulk_selection_is_bounded_and_chat_scoped() {
        let mut s = BulkSelection::new();
        for i in 0..(BULK_MAX_SELECTION + 20) {
            s.toggle(5, MemberId::User(i as i64));
        }
        assert_eq!(s.count(), BULK_MAX_SELECTION);
        // Switching chat clears (chat-scoped).
        s.toggle(9, MemberId::User(999));
        assert_eq!(s.chat(), Some(9));
        assert_eq!(s.ids(), vec![MemberId::User(999)]);
        assert!(s.contains(&MemberId::User(999)));
    }

    #[test]
    fn bulk_action_status_maps_to_expected_statuses() {
        let now = 1_700_000_000_i64;
        let r = BulkMemberAction::Restrict {
            preset: BulkMutePreset::Mute1h,
        }
        .status(now);
        let MemberStatus::Restricted {
            restricted_until_date,
            permissions,
            ..
        } = r
        else {
            panic!("expected Restricted");
        };
        assert_eq!(restricted_until_date, 1_700_003_600);
        assert_eq!(permissions, ChatPermissions::none());

        let forever = BulkMemberAction::Restrict {
            preset: BulkMutePreset::Forever,
        }
        .status(now);
        let MemberStatus::Restricted {
            restricted_until_date,
            ..
        } = forever
        else {
            panic!("expected Restricted");
        };
        assert_eq!(restricted_until_date, 0);

        let ban = BulkMemberAction::Ban.status(now);
        let MemberStatus::Banned { banned_until_date } = ban else {
            panic!("expected Banned");
        };
        assert_eq!(banned_until_date, 0);
        let remove = BulkMemberAction::Remove.status(now);
        assert_eq!(
            remove,
            MemberStatus::Banned {
                banned_until_date: 0
            }
        );
    }

    #[test]
    fn bulk_request_action_skips_infeasible_and_counts() {
        let caps = MemberCapabilities::all();
        let roster = vec![
            // Two plain members → Ban feasible.
            bulk_member(1, member_status("Member")),
            bulk_member(2, member_status("Member")),
            // Already banned → Ban not feasible.
            bulk_member(3, member_status("Banned")),
            // Creator → nothing feasible.
            bulk_member(
                4,
                MemberStatus::Creator {
                    is_anonymous: false,
                    is_member: true,
                },
            ),
        ];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        b.selection_mut().toggle(5, MemberId::User(2));
        b.selection_mut().toggle(5, MemberId::User(3));
        b.selection_mut().toggle(5, MemberId::User(4));

        assert!(b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));
        let pending = b.pending().as_ref().unwrap();
        assert_eq!(pending.targets, vec![MemberId::User(1), MemberId::User(2)]);
        assert_eq!(pending.skipped, 2);
        assert!(!b.in_flight(), "armed must not send");
    }

    #[test]
    fn bulk_request_action_fails_closed_without_feasible_targets() {
        let caps = MemberCapabilities::all();
        // All selected members are already banned → Ban not feasible for any.
        let roster = vec![bulk_member(1, member_status("Banned"))];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        assert!(!b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));
        assert!(b.pending().is_none());
        // No capability → fail closed.
        let roster = vec![bulk_member(1, member_status("Member"))];
        assert!(!b.request_action(
            5,
            BulkMemberAction::Ban,
            &roster,
            &MemberCapabilities::none(),
            0
        ));
    }

    #[test]
    fn bulk_confirm_requires_explicit_confirmation_and_issues_per_member_requests() {
        let caps = MemberCapabilities::all();
        let roster = vec![
            bulk_member(1, member_status("Member")),
            bulk_member(2, member_status("Member")),
        ];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        b.selection_mut().toggle(5, MemberId::User(2));
        assert!(b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));

        // Confirm issues one correlated request per target.
        let cmds = b.confirm();
        assert_eq!(cmds.len(), 2, "one request per feasible target");
        for c in &cmds {
            let wire: Value = serde_json::from_str(match c {
                Cmd::Send(s) => s,
            })
            .unwrap();
            assert_eq!(wire["@type"], "setChatMemberStatus");
            assert_eq!(wire["chat_id"], 5);
            assert_eq!(wire["status"]["@type"], "chatMemberStatusBanned");
        }
        assert_eq!(b.results().len(), 2);
        assert!(
            b.results()
                .iter()
                .all(|(_, s)| *s == BulkStepStatus::Pending)
        );
        assert!(b.in_flight());
    }

    #[test]
    fn bulk_confirm_restrict_uses_armed_now_unix() {
        let caps = MemberCapabilities::all();
        let roster = vec![bulk_member(1, member_status("Member"))];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        let now = 1_700_000_000_i64;
        assert!(b.request_action(
            5,
            BulkMemberAction::Restrict {
                preset: BulkMutePreset::Mute1h
            },
            &roster,
            &caps,
            now,
        ));
        let cmds = b.confirm();
        let wire: Value = serde_json::from_str(match &cmds[0] {
            Cmd::Send(s) => s,
        })
        .unwrap();
        assert_eq!(wire["status"]["@type"], "chatMemberStatusRestricted");
        assert_eq!(wire["status"]["restricted_until_date"], now + 3600);
    }

    #[test]
    fn bulk_partial_failure_tallies_each_member_independently() {
        let caps = MemberCapabilities::all();
        let roster = vec![
            bulk_member(1, member_status("Member")),
            bulk_member(2, member_status("Member")),
            bulk_member(3, member_status("Member")),
        ];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        for i in 1..=3 {
            b.selection_mut().toggle(5, MemberId::User(i));
        }
        assert!(b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));
        let cmds = b.confirm();
        let tokens: Vec<String> = cmds
            .iter()
            .map(|c| {
                serde_json::from_str::<Value>(match c {
                    Cmd::Send(s) => s,
                })
                .unwrap()["@extra"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();

        let _ = b.on_reply(
            &json!({ "@type": "ok", "@extra": tokens[0] }).to_string(),
            1,
            b.now,
        );
        let _ = b.on_reply(
            &json!({ "@type": "error", "@extra": tokens[1], "code": 400, "message": "boom" })
                .to_string(),
            1,
            b.now,
        );
        let _ = b.on_reply(
            &json!({ "@type": "ok", "@extra": tokens[2] }).to_string(),
            1,
            b.now,
        );

        assert_eq!(b.results()[0].1, BulkStepStatus::Done);
        assert!(matches!(
            b.results()[1].1,
            BulkStepStatus::Failed(MembersFailure::TdError { code: 400, .. })
        ));
        assert_eq!(b.results()[2].1, BulkStepStatus::Done);
        assert!(!b.in_flight());
    }

    #[test]
    fn bulk_stale_token_and_epoch_are_dropped() {
        let caps = MemberCapabilities::all();
        let roster = vec![bulk_member(1, member_status("Member"))];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        assert!(b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));
        let cmds = b.confirm();
        let token: String = serde_json::from_str::<Value>(match &cmds[0] {
            Cmd::Send(s) => s,
        })
        .unwrap()["@extra"]
            .as_str()
            .unwrap()
            .to_string();

        // Foreign token ignored.
        let _ = b.on_reply(
            &json!({ "@type": "ok", "@extra": "fzmb999" }).to_string(),
            1,
            b.now,
        );
        assert!(b.in_flight());
        assert_eq!(b.results()[0].1, BulkStepStatus::Pending);

        // Stale epoch clears the flight without mutating results.
        let _ = b.on_reply(
            &json!({ "@type": "ok", "@extra": token }).to_string(),
            2,
            b.now,
        );
        assert!(!b.in_flight());
        assert_eq!(
            b.results()[0].1,
            BulkStepStatus::Pending,
            "stale epoch must not tally"
        );
    }

    #[test]
    fn bulk_timeout_expires_and_reset_clears() {
        let caps = MemberCapabilities::all();
        let roster = vec![bulk_member(1, member_status("Member"))];
        let mut b = BulkMemberActions::with_timeout(Duration::from_secs(1));
        b.set_clock(1, Instant::now());
        b.selection_mut().toggle(5, MemberId::User(1));
        assert!(b.request_action(5, BulkMemberAction::Ban, &roster, &caps, 0));
        let _ = b.confirm();
        let late = b.now + Duration::from_secs(2);
        assert!(b.expire(late));
        assert_eq!(
            b.results()[0].1,
            BulkStepStatus::Failed(MembersFailure::TimedOut)
        );
        assert!(!b.in_flight());

        b.reset();
        assert!(b.selection().is_empty());
        assert!(b.pending().is_none());
        assert!(b.results().is_empty());
    }

    #[test]
    fn bulk_bar_smoke_renders_without_commands() {
        let ctx = egui::Context::default();
        let screen = egui::vec2(720.0, 320.0);
        let roster = vec![bulk_member(1, member_status("Member"))];
        let mut b = BulkMemberActions::new();
        b.set_clock(1, Instant::now());
        let caps = MemberCapabilities::all();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut cmds = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                cmds = show_bulk_bar(ui, &mut b, &roster, &caps, 5, &|_| false);
            });
        });
        assert!(cmds.is_empty(), "no buttons clicked → no commands");
        assert_eq!(
            b.bar_rects().len(),
            5,
            "3 mute presets + Ban + Remove buttons"
        );
    }
}
