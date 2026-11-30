//! Compact egui controls for **forum-topic administration**: create, rename, close and reopen.
//!
//! This is the *presentation* half of [`super::forum_admin`]: the host passes an exact snapshot of
//! the currently selected forum chat + topic and the live permissions, and the panel returns a
//! single typed [`AdminAction`] only when the user explicitly confirms a control. The host then
//! feeds that action (and the same permissions) to
//! [`super::forum_admin::ForumAdmin::submit`] — nothing is re-derived here.
//!
//! # Contract
//!
//! * **Exact snapshot** — the host supplies `chat_id` and, when a topic is selected, the real
//!   `topic_id` / `name` / `is_closed` plus the live `can_manage` / `can_create` flags every frame.
//!   The panel mirrors the snapshot; it never caches or guesses the scope.
//! * **Explicit controls** — nothing is submitted automatically. Clicking Create / Rename / Close /
//!   Reopen arms a confirmation; confirming returns the [`AdminAction`]; cancelling discards it.
//! * **Fail-closed on change** — if the chat, the selected topic, `is_closed`, or either permission
//!   flag changes while a confirmation is armed (or the rename draft is being edited), the panel
//!   clears the confirmation and resyncs the draft to the new topic's name. It never applies a stale
//!   action to a different topic, and never submits to a scope it no longer represents.
//! * **No delete** — deleting a forum topic is out of scope, so there is no delete control.
//!
//! The panel holds only transient UI state (the two name drafts and an armed confirmation). It has no
//! notion of pending requests, outcomes, or the topic list; the coordinator owns those.

#![allow(dead_code)]

use super::forum_admin::{AdminAction, is_valid_topic_name};
use eframe::egui;

/// The exact snapshot the host supplies for the currently selected forum chat + topic, plus the live
/// permission flags. Supplied every frame; never inferred or cached by the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelSnapshot {
    /// The currently selected forum chat id (`int53`; forum supergroup chats are negative).
    pub chat_id: i64,
    /// The currently selected topic, or `None` when no topic is open (only Create is then offered).
    pub selected: Option<TopicState>,
    /// Live "may rename/close/reopen" right, as computed by the host this frame.
    pub can_manage: bool,
    /// Live "may create a topic" right, as computed by the host this frame.
    pub can_create: bool,
    /// True while the host has a correlated admin request in flight (disables the action buttons).
    pub busy: bool,
}

/// The snapshot of the selected topic the panel acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicState {
    /// Positive topic id (the panel refuses zero/negative ids by trusting the host's selection).
    pub topic_id: i32,
    /// Current topic name (used to prefill the rename draft).
    pub name: String,
    /// Whether the topic is currently closed.
    pub is_closed: bool,
}

/// Compact egui panel that renders create / rename / close / reopen controls.
///
/// It keeps two drafts (a new-topic name and the rename name) and, at most, one armed confirmation.
/// [`Self::show`] returns `Some(action)` only when the user confirms; the host then calls
/// [`super::forum_admin::ForumAdmin::submit`].
#[derive(Default)]
pub struct ForumAdminPanel {
    create_name: String,
    rename_draft: String,
    pending: Option<AdminAction>,
    prev_scope: Option<ScopeKey>,
    prev_topic_key: Option<(i32, String)>,
}

impl ForumAdminPanel {
    /// Render the panel. `snapshot` is the exact current scope + permissions. Returns the confirmed
    /// [`AdminAction`] (one) after the user explicitly confirms a control, else `None`.
    pub fn show(&mut self, ui: &mut egui::Ui, snapshot: &PanelSnapshot) -> Option<AdminAction> {
        self.sync(snapshot);
        let mut result = None;

        // The "Manage topics" section heading is drawn by the host (Chat settings >
        // Moderation).
        match &snapshot.selected {
            Some(t) => ui.label(format!(
                "{} · {}",
                t.name,
                if t.is_closed { "Closed" } else { "Open" },
            )),
            None => ui.label("No topic selected"),
        };

        self.create_section(ui, snapshot);

        match &snapshot.selected {
            Some(t) => {
                self.rename_section(ui, snapshot, t);
                self.close_reopen_section(ui, snapshot, t);
            }
            None => {
                ui.label("Select a topic to rename, close or reopen it.");
            }
        }

        // Confirmation bar (explicit second step). Only reached if a control was armed this or a
        // previous frame and the scope/permissions have not changed since.
        if let Some(action) = self.pending.clone() {
            let mut confirm = false;
            let mut cancel = false;
            ui.horizontal(|ui| {
                ui.label(format!("Confirm: {}", action.label()));
                if ui.button("Confirm").clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            if cancel {
                self.pending = None;
            }
            if confirm {
                self.pending = None;
                if matches!(action, AdminAction::Create { .. }) {
                    self.create_name.clear();
                }
                result = Some(action);
            }
        }

        result
    }

    /// Drop every transient UI state (drafts and any armed confirmation). The host should call this
    /// on auth loss / chat switch so a stale confirmation can never fire against a new scope.
    pub fn reset(&mut self) {
        self.create_name.clear();
        self.rename_draft.clear();
        self.pending = None;
        self.prev_scope = None;
        self.prev_topic_key = None;
    }

    /// Whether a confirmation is currently armed (and thus pending a Confirm/Cancel).
    pub fn is_armed(&self) -> bool {
        self.pending.is_some()
    }

    /// The currently armed confirmation, if any.
    pub fn pending(&self) -> Option<&AdminAction> {
        self.pending.as_ref()
    }

    /// React to a scope/permission change: clear any armed confirmation (fail closed) and resync the
    /// rename draft to the current topic name, so a stale action/draft never applies to a new topic.
    /// Pure state transition; no egui.
    fn sync(&mut self, s: &PanelSnapshot) {
        let scope = ScopeKey {
            chat_id: s.chat_id,
            topic_id: s.selected.as_ref().map(|t| t.topic_id),
            is_closed: s.selected.as_ref().map(|t| t.is_closed),
            can_manage: s.can_manage,
            can_create: s.can_create,
        };
        if self.prev_scope.as_ref() != Some(&scope) {
            self.pending = None;
        }
        self.prev_scope = Some(scope);

        let topic_key = s.selected.as_ref().map(|t| (t.topic_id, t.name.clone()));
        if self.prev_topic_key != topic_key {
            self.rename_draft = s
                .selected
                .as_ref()
                .map(|t| t.name.clone())
                .unwrap_or_default();
        }
        self.prev_topic_key = topic_key;
    }

    fn create_section(&mut self, ui: &mut egui::Ui, s: &PanelSnapshot) {
        let name_valid = is_valid_topic_name(self.create_name.trim());
        let enabled = s.can_create && !s.busy && name_valid;
        ui.horizontal(|ui| {
            ui.label("New topic:");
            ui.add(
                egui::TextEdit::singleline(&mut self.create_name)
                    .hint_text("Topic name")
                    .char_limit(128),
            );
            if ui
                .add_enabled(enabled, egui::Button::new("Create"))
                .clicked()
            {
                self.pending = Some(AdminAction::Create {
                    chat_id: s.chat_id,
                    name: self.create_name.trim().to_string(),
                });
            }
        });
        if !s.can_create {
            ui.label("You need create-topics rights to add a topic here.");
        }
    }

    fn rename_section(&mut self, ui: &mut egui::Ui, s: &PanelSnapshot, t: &TopicState) {
        let enabled = s.can_manage && !s.busy;
        ui.horizontal(|ui| {
            ui.label("Rename:");
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.rename_draft)
                    .hint_text("Topic name")
                    .char_limit(128),
            );
            let name_valid = is_valid_topic_name(self.rename_draft.trim());
            if ui
                .add_enabled(enabled && name_valid, egui::Button::new("Rename"))
                .clicked()
            {
                self.pending = Some(AdminAction::Rename {
                    chat_id: s.chat_id,
                    topic_id: t.topic_id,
                    new_name: self.rename_draft.trim().to_string(),
                });
            }
        });
        if !s.can_manage {
            ui.label("You need manage-topics rights to rename, close or reopen topics.");
        }
    }

    fn close_reopen_section(&mut self, ui: &mut egui::Ui, s: &PanelSnapshot, t: &TopicState) {
        let enabled = s.can_manage && !s.busy;
        let (label, action) = if t.is_closed {
            (
                "Reopen topic",
                AdminAction::Reopen {
                    chat_id: s.chat_id,
                    topic_id: t.topic_id,
                },
            )
        } else {
            (
                "Close topic",
                AdminAction::Close {
                    chat_id: s.chat_id,
                    topic_id: t.topic_id,
                },
            )
        };
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            self.pending = Some(action);
        }
        if t.is_closed {
            ui.label("This topic is closed; no new messages until it is reopened.");
        }
    }
}

/// The subset of the snapshot that, when it changes, must clear an armed confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopeKey {
    chat_id: i64,
    topic_id: Option<i32>,
    is_closed: Option<bool>,
    can_manage: bool,
    can_create: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(chat_id: i64) -> PanelSnapshot {
        PanelSnapshot {
            chat_id,
            selected: None,
            can_manage: true,
            can_create: true,
            busy: false,
        }
    }

    fn with_topic(name: &str, is_closed: bool) -> TopicState {
        TopicState {
            topic_id: 8,
            name: name.to_string(),
            is_closed,
        }
    }

    #[test]
    fn scope_change_clears_armed_confirmation_but_same_scope_keeps_it() {
        let mut p = ForumAdminPanel::default();
        let s = PanelSnapshot {
            selected: Some(with_topic("A", false)),
            ..chat(-42)
        };
        p.sync(&s);
        p.pending = Some(AdminAction::Rename {
            chat_id: -42,
            topic_id: 8,
            new_name: "B".into(),
        });

        // Same scope: the confirmation is preserved.
        p.sync(&s);
        assert!(p.pending.is_some());

        // Chat change: confirmation is dropped (fail closed), never applied to another chat.
        p.sync(&PanelSnapshot {
            chat_id: -43,
            ..s.clone()
        });
        assert!(p.pending.is_none());
    }

    #[test]
    fn permission_drop_clears_armed_confirmation() {
        let mut p = ForumAdminPanel::default();
        let s = PanelSnapshot {
            selected: Some(with_topic("A", false)),
            ..chat(-42)
        };
        p.sync(&s);
        p.pending = Some(AdminAction::Close {
            chat_id: -42,
            topic_id: 8,
        });

        // can_manage flips false (e.g. the host demoted the user) -> drop the confirmation.
        p.sync(&PanelSnapshot {
            can_manage: false,
            ..s
        });
        assert!(p.pending.is_none());
    }

    #[test]
    fn topic_change_resyncs_rename_draft() {
        let mut p = ForumAdminPanel::default();
        p.sync(&PanelSnapshot {
            selected: Some(with_topic("Alpha", false)),
            ..chat(-42)
        });
        p.rename_draft = "edited".to_string();

        // Different topic identity -> draft is reset to that topic's name.
        p.sync(&PanelSnapshot {
            selected: Some(with_topic("Beta", true)),
            ..chat(-42)
        });
        assert_eq!(p.rename_draft, "Beta");

        // Same topic name (and id) -> the user's edits are preserved.
        p.rename_draft = "edited".to_string();
        p.sync(&PanelSnapshot {
            selected: Some(with_topic("Beta", true)),
            ..chat(-42)
        });
        assert_eq!(p.rename_draft, "edited");
    }

    #[test]
    fn rename_draft_clears_when_no_topic_is_selected() {
        let mut p = ForumAdminPanel::default();
        p.sync(&PanelSnapshot {
            selected: Some(with_topic("Alpha", false)),
            ..chat(-42)
        });
        p.rename_draft = "kept".to_string();

        p.sync(&chat(-42));
        assert_eq!(p.rename_draft, "");
    }

    #[test]
    fn reset_drops_every_transient_state() {
        let mut p = ForumAdminPanel::default();
        p.sync(&PanelSnapshot {
            selected: Some(with_topic("Alpha", false)),
            ..chat(-42)
        });
        p.create_name = "new".into();
        p.rename_draft = "renamed".into();
        p.pending = Some(AdminAction::Reopen {
            chat_id: -42,
            topic_id: 8,
        });
        p.reset();
        assert_eq!(p.create_name, "");
        assert_eq!(p.rename_draft, "");
        assert!(p.pending.is_none());
        assert!(!p.is_armed());
    }

    #[test]
    fn create_only_offered_when_no_topic_and_valid_name_gates() {
        // No selected topic -> rename/close/reopen absent, but creation still reachable;
        // the enable/disable happens in show(); here we only verify the validity helper the
        // button relies on matches the coordinator's hard gate.
        assert!(is_valid_topic_name("x"));
        assert!(!is_valid_topic_name(""));
        assert!(!is_valid_topic_name(&"z".repeat(129)));
    }
}
