use super::inline_bots::{InlineBotCoordinator, MAX_QUERY_LEN, MAX_USERNAME_LEN, Status};
use eframe::egui;
use std::time::Instant;

#[derive(Default)]
pub(super) struct InlineBotPanel {
    username: String,
    query: String,
    selected_result: Option<String>,
}

pub(super) enum Intent {
    Lookup(String),
    Search(String),
    More,
    Send(String),
    Close,
}

impl InlineBotPanel {
    /// Prefill the inline-bot search query (used for a `switch_inline_query`). The host
    /// must already have scoped the panel to the same chat.
    pub(super) fn set_query(&mut self, query: String) {
        self.query = query;
        self.selected_result = None;
    }

    /// The host still revalidates the current account, chat, and result at dispatch.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        state: &InlineBotCoordinator,
        now: Instant,
    ) -> Option<Intent> {
        let mut intent = None;
        ui.horizontal(|ui| {
            ui.heading("Inline bot");
            if ui.button("Close").clicked() {
                intent = Some(Intent::Close);
            }
        });
        if intent.is_some() {
            return intent;
        }
        ui.label("Find an inline bot by username, then send a result to this chat.");
        ui.horizontal(|ui| {
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.username)
                        .hint_text("@bot_username")
                        .char_limit(MAX_USERNAME_LEN),
                )
                .changed()
            {
                self.selected_result = None;
            }
            if ui
                .add_enabled(
                    !state.loading() && !self.username.trim().is_empty(),
                    egui::Button::new("Find bot"),
                )
                .clicked()
            {
                self.selected_result = None;
                intent = Some(Intent::Lookup(self.username.clone()));
            }
        });
        if let Some(note) = state.note() {
            ui.label(note);
        }
        if state.loading() {
            ui.spinner();
        }
        if intent.is_some()
            || state.bot().is_none()
            || !state
                .username()
                .eq_ignore_ascii_case(self.username.trim().trim_start_matches('@'))
        {
            return intent;
        }
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search this bot")
                    .char_limit(MAX_QUERY_LEN),
            )
            .changed()
        {
            self.selected_result = None;
        }
        let search_clicked = ui
            .add_enabled(!state.loading(), egui::Button::new("Search"))
            .clicked();
        if search_clicked {
            self.selected_result = None;
            return Some(Intent::Search(self.query.clone()));
        }
        if state.status() != Status::Loaded || state.loaded_query() != Some(self.query.trim()) {
            return intent;
        }
        if state.is_stale(now) {
            self.selected_result = None;
            ui.label("These results expired. Search again to refresh them.");
            return intent;
        }
        if state.results().is_empty() {
            ui.label("No results.");
        }
        egui::ScrollArea::vertical()
            .id_salt("inline-bot-results")
            .max_height(260.0)
            .show(ui, |ui| {
                for item in state.results() {
                    let label = if item.title.is_empty() {
                        item.kind.label().to_owned()
                    } else {
                        format!("{} · {}", item.kind.label(), item.title)
                    };
                    ui.push_id(&item.id, |ui| {
                        if ui
                            .selectable_label(
                                self.selected_result.as_deref() == Some(item.id.as_str()),
                                label,
                            )
                            .clicked()
                        {
                            self.selected_result = Some(item.id.clone());
                        }
                    });
                }
            });
        ui.horizontal(|ui| {
            if state.next_offset().is_some() && ui.button("More results").clicked() {
                self.selected_result = None;
                intent = Some(Intent::More);
            }
            if let Some(id) = &self.selected_result
                && state.results().iter().any(|item| item.id == *id)
                && ui.button("Send selected result").clicked()
            {
                intent = Some(Intent::Send(id.clone()));
                self.selected_result = None;
            }
        });
        intent
    }
}
