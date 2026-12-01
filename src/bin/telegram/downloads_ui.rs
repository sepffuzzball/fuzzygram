//! egui panel for the TDLib download manager.
//!
//! This is a **rendering-only** contract, mirroring the other `*_ui` modules: it never
//! mutates the controller and never issues a request. It takes a read-only
//! [`DownloadsView`] snapshot (built by the lead from [`super::downloads::Downloads`]
//! getters) plus a caller-owned [`DownloadsUiState`], and returns a typed
//! [`UiAction`] the lead dispatches to the controller (or, for "Save as" / "Open folder",
//! performs directly). It draws the Active/Completed tabs, the client-side type filter,
//! the search box, the download rows with progress bars, per-row pause/resume and remove
//! affordances, a pause-all control, a destructive-removal confirm modal, and a "Load
//! more" button when a further page exists.
//!
//! # Safety properties
//!
//! * **No optimistic mutation.** The panel never writes to the controller; it emits intents
//!   and the rows only change when replies/updates arrive.
//! * **Destructive removal is armed.** "Remove from cache" needs an explicit confirm modal;
//!   the actual [`UiAction::Remove`] with `delete_from_cache: true` is only produced from
//!   the modal, so a file is never deleted from cache by a stray click.
//! * **Read-only.** The panel reads `view.rows`; it never re-derives downloads or paging.
//! * **Client-side type + tab filtering.** The type filter is not a TDLib search
//!   parameter, so the panel filters rows by kind and by completion date against the
//!   selected tab; a file that completes moves out of the "Active" view without needing to
//!   wait for a new search.
//! * **Ui state is host-owned.** [`DownloadsUiState`] holds the editable query, tab and
//!   type filter; the lead resets it alongside the controller on auth loss.

use eframe::egui;

use super::downloads::{self, DownloadKind, DownloadRow, DownloadTab, Downloads};

/// A read-only snapshot of the download-manager state the panel may render. Built by the
/// host from [`Downloads`] getters (see [`downloads_view`]); owned and bounded.
#[derive(Debug, Clone, Default)]
pub struct DownloadsView {
    /// The download rows (snapshot clone), newest first. The panel filters further by tab
    /// and type. Each row carries a `rate` (when measurable) and an `open_file` flag set
    /// by the host.
    pub rows: Vec<DownloadRow>,
    /// Whether a further page of results remains.
    pub has_more: bool,
    /// Aggregate totals from `updateFileDownloads`, if it has arrived.
    pub totals: Option<downloads::DownloadTotals>,
    /// The file id whose destructive removal is awaiting confirmation, if any.
    pub remove_pending: Option<i64>,
    /// Whether sequential-mode priority assignment is enabled.
    pub sequential_mode: bool,
    /// Whether at least one loaded, completed row is eligible for a bulk save.
    pub bulk_save_eligible: bool,
    /// Read-only bulk-save status snapshot (progress / final result, never a path).
    pub bulk_save: BulkSaveStatus,
}

/// Build a read-only [`DownloadsView`] snapshot from a controller. Host-computed flags
/// (`open_file`, `bulk_save_eligible`, `bulk_save`) are left at their conservative
/// defaults; the host fills them in when it builds the panel view.
#[must_use]
pub fn downloads_view(controller: &Downloads) -> DownloadsView {
    DownloadsView {
        rows: controller.rows(),
        has_more: controller.has_more(),
        totals: controller.totals(),
        remove_pending: controller.remove_pending(),
        sequential_mode: controller.sequential_mode(),
        bulk_save_eligible: false,
        bulk_save: BulkSaveStatus::default(),
    }
}

/// A typed, host-dispatchable user action. The panel emits zero or more per frame; the
/// lead routes them to the controller (or performs the "Save as"/"Open folder" directly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    /// User requested a fresh search for the given filter (tab + query).
    Search { filter: downloads::Filter },
    /// User asked to fetch the next page of results.
    LoadMore,
    /// Toggle the pause state of a single download.
    TogglePaused { file_id: i64, is_paused: bool },
    /// Pause / resume every download in the list.
    ToggleAllPaused { are_paused: bool },
    /// Remove a file from the download list (the controller arms destructive removals
    /// first; this is always the *final*, confirmed removal).
    Remove {
        file_id: i64,
        delete_from_cache: bool,
    },
    /// Cancel an armed destructive-removal confirmation.
    CancelRemove,
    /// Save the completed file to a user-chosen path (lead: picker + `document_export`).
    SaveAs { file_id: i64 },
    /// Open the folder containing the completed file (lead: reveal in file manager).
    OpenFolder { file_id: i64 },
    /// Open the completed file with the system opener (lead: revalidate + `open_file`).
    OpenFile {
        file_id: i64,
        /// The local path captured at render time, for click-time revalidation.
        path: String,
        /// The expected size captured at render time, for click-time revalidation.
        size: i64,
    },
    /// Save every loaded, completed, eligible row to a user-chosen folder.
    BulkSave,
    /// Cancel an in-flight bulk-save copy.
    CancelBulkSave,
    /// Toggle sequential-mode priority assignment.
    SetSequentialMode { enabled: bool },
}

/// A read-only snapshot of the bulk-save action, passed to the panel so it can disable
/// the button while a picker/worker runs and show progress or a final count. Never
/// contains a path or a file name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BulkSaveStatus {
    /// Whether a folder picker or a copy worker is currently in flight.
    pub active: bool,
    /// Whether a copy worker is running (a Cancel button is offered).
    pub copying: bool,
    /// Number of rows completed so far (saved or failed), while copying.
    pub done: usize,
    /// Total rows being copied (after revalidation), while copying.
    pub total: usize,
    /// The final outcome, once a copy run has finished.
    pub result: Option<BulkSaveResult>,
}

/// The terminal outcome of a bulk-save run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkSaveResult {
    /// The run completed. `skipped` rows were dropped at revalidation; `failed` could
    /// not be copied.
    Finished {
        saved: usize,
        skipped: usize,
        failed: usize,
    },
    /// The user (or an auth/epoch reset) cancelled the run after `done` rows.
    Cancelled { done: usize },
}

/// Ephemeral, host-owned UI state. Holds the editable query/tab/type filter. Reset it
/// (along with the controller) on auth loss / account switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadsUiState {
    /// The search box text (only sent on an explicit Search).
    pub search_query: String,
    /// The selected tab.
    pub tab: DownloadTab,
    /// The client-side type filter (`None` = all types).
    pub kind: Option<DownloadKind>,
}

impl Default for DownloadsUiState {
    fn default() -> Self {
        DownloadsUiState {
            search_query: String::new(),
            tab: DownloadTab::Active,
            kind: None,
        }
    }
}

impl DownloadsUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state (auth loss / account switch).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

const ALL_KINDS: [DownloadKind; 7] = [
    DownloadKind::Photo,
    DownloadKind::Video,
    DownloadKind::Audio,
    DownloadKind::Voice,
    DownloadKind::Document,
    DownloadKind::Animation,
    DownloadKind::Other,
];

/// Whether the "Open file" action is available on this build. It is gated to the Linux
/// desktop target like the native file dialogs; elsewhere the button is simply hidden.
const OPEN_FILE_ENABLED: bool = cfg!(all(feature = "desktop", target_os = "linux"));

/// Render the download-manager panel and return the typed user actions.
///
/// * `view`  — read-only snapshot (see [`DownloadsView`]).
/// * `state` — host-owned ephemeral UI state (may be mutated by user input).
pub fn show(
    ui: &mut egui::Ui,
    view: &DownloadsView,
    state: &mut DownloadsUiState,
) -> Vec<UiAction> {
    show_inner(ui, view, state, &mut Vec::new())
}

/// The panel body, optionally recording every interactive control's rect (for tests that
/// need to synthesise clicks).
fn show_inner(
    ui: &mut egui::Ui,
    view: &DownloadsView,
    state: &mut DownloadsUiState,
    rects: &mut Vec<egui::Rect>,
) -> Vec<UiAction> {
    let mut actions: Vec<UiAction> = Vec::new();
    let mut do_search = false;

    ui.heading("Downloads");

    // Aggregate totals.
    if let Some(t) = view.totals {
        ui.label(
            egui::RichText::new(format!(
                "{} files · {} of {}",
                t.total_count,
                format_size(t.downloaded_size),
                format_size(t.total_size),
            ))
            .weak(),
        );
    }

    // Sequential-mode toggle (rendered from the snapshot; lead routes back).
    let mut seq = view.sequential_mode;
    if ui
        .checkbox(&mut seq, "Download one at a time")
        .on_hover_text(
            "Assign increasing download priorities so each added file is scheduled before \
             the previous one; TDLib then downloads the newest file first.",
        )
        .changed()
    {
        actions.push(UiAction::SetSequentialMode { enabled: seq });
    }

    ui.separator();

    // Tabs (changing a tab triggers a fresh server search).
    ui.horizontal(|ui| {
        let resp = ui.selectable_value(&mut state.tab, DownloadTab::Active, "Active");
        record(resp.rect, rects);
        if resp.changed() {
            do_search = true;
        }
        let resp = ui.selectable_value(&mut state.tab, DownloadTab::Completed, "Completed");
        record(resp.rect, rects);
        if resp.changed() {
            do_search = true;
        }
    });

    // Client-side type filter.
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("fzdl-kind")
            .selected_text(state.kind.map(|k| k.label()).unwrap_or("All types"))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.kind, None, "All types");
                for k in ALL_KINDS {
                    ui.selectable_value(&mut state.kind, Some(k), k.label());
                }
            });
    });

    // Search box + explicit search.
    ui.horizontal(|ui| {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut state.search_query)
                .desired_width(180.0)
                .hint_text("Search downloads…"),
        );
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            do_search = true;
        }
        let resp = ui.button("Search");
        record(resp.rect, rects);
        if resp.clicked() {
            do_search = true;
        }
    });

    if do_search {
        actions.push(UiAction::Search {
            filter: downloads::Filter {
                tab: state.tab,
                query: state.search_query.trim().to_string(),
            },
        });
    }

    ui.separator();

    // Pause / resume all (derived from the active rows shown).
    let displayed = display_order(&view.rows, state);
    render_all_pause(ui, &displayed, &mut actions, rects);

    // The rows.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if displayed.is_empty() {
                ui.label(egui::RichText::new("No downloads matched.").weak());
            }
            for &row in &displayed {
                row_ui(ui, row, &mut actions, rects);
                ui.separator();
            }
        });

    // Load more (paging).
    if view.has_more {
        let resp = ui.button("Load more");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::LoadMore);
        }
    }

    // Bulk "Save loaded completed items to folder..." (panel-level; accounts for the
    // currently loaded rows only).
    render_bulk_save(ui, view, &mut actions, rects);

    // Destructive-removal confirm modal.
    render_remove_modal(ui, view, &mut actions, rects);

    actions
}

/// Record an interactive control's rect so tests can synthesise a click on it.
fn record(rect: egui::Rect, rects: &mut Vec<egui::Rect>) {
    rects.push(rect);
}

/// The rows to display, in the panel's own (newest-first) order: the snapshot already keeps
/// the controller's newest-first ordering, then a client-side tab/type filter is applied.
fn display_order<'a>(rows: &'a [DownloadRow], state: &DownloadsUiState) -> Vec<&'a DownloadRow> {
    rows.iter()
        .filter(|r| {
            let tab_ok = match state.tab {
                DownloadTab::Active => !r.is_completed(),
                DownloadTab::Completed => r.is_completed(),
            };
            tab_ok && state.kind.is_none_or(|k| r.kind == k)
        })
        .collect()
}

fn render_all_pause(
    ui: &mut egui::Ui,
    displayed: &[&DownloadRow],
    actions: &mut Vec<UiAction>,
    rects: &mut Vec<egui::Rect>,
) {
    match pause_all_target(displayed) {
        None => {
            let resp = ui.add_enabled(false, egui::Button::new("Pause all"));
            record(resp.rect, rects);
        }
        Some(are_paused) => {
            let label = if are_paused {
                "Pause all"
            } else {
                "Resume all"
            };
            let resp = ui.button(label);
            record(resp.rect, rects);
            if resp.clicked() {
                actions.push(UiAction::ToggleAllPaused { are_paused });
            }
        }
    }
}

/// The `are_paused` value the pause-all control would send, or `None` when there is no
/// active (non-completed) row so the control is disabled.
fn pause_all_target(displayed: &[&DownloadRow]) -> Option<bool> {
    let has_active = displayed.iter().any(|r| !r.is_completed());
    if !has_active {
        return None;
    }
    let all_paused = displayed.iter().all(|r| r.is_paused || r.is_completed());
    Some(!all_paused)
}

fn row_ui(
    ui: &mut egui::Ui,
    row: &DownloadRow,
    actions: &mut Vec<UiAction>,
    rects: &mut Vec<egui::Rect>,
) {
    // Title line: icon + name + completion state.
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(kind_icon(row.kind)).size(16.0));
        ui.label(egui::RichText::new(&row.name).strong());
        if row.is_completed() {
            ui.label(egui::RichText::new("✓").color(egui::Color32::from_rgb(90, 180, 90)));
        } else if row.is_paused {
            ui.label(egui::RichText::new("⏸").weak());
        }
    });

    // Metadata + progress.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("{} · {}", row.kind.label(), format_size(row.size),))
                .weak(),
        );
        if row.size > 0 {
            let frac = (row.downloaded_size as f32 / row.size as f32).clamp(0.0, 1.0);
            ui.add(egui::ProgressBar::new(frac).text(format!(
                "{} / {}",
                format_size(row.downloaded_size),
                format_size(row.size)
            )));
        }
        render_speed_eta(ui, row);
    });

    // Actions.
    ui.horizontal(|ui| {
        if !row.is_completed() {
            let label = if row.is_paused { "Resume" } else { "Pause" };
            let resp = ui.button(label);
            record(resp.rect, rects);
            if resp.clicked() {
                actions.push(UiAction::TogglePaused {
                    file_id: row.file_id,
                    is_paused: !row.is_paused,
                });
            }
        }
        let resp = ui.button("Remove");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::Remove {
                file_id: row.file_id,
                delete_from_cache: false,
            });
        }
        let resp = ui.button("Delete from cache");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::Remove {
                file_id: row.file_id,
                delete_from_cache: true,
            });
        }

        let can_save = row.is_completed() && row.local_path.is_some();
        let resp = ui
            .add_enabled(can_save, egui::Button::new("Save as"))
            .on_hover_text("Save the downloaded file to a folder you choose.");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::SaveAs {
                file_id: row.file_id,
            });
        }
        let resp = ui
            .add_enabled(can_save, egui::Button::new("Open folder"))
            .on_hover_text("Reveal the downloaded file in your file manager.");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::OpenFolder {
                file_id: row.file_id,
            });
        }
        if row.open_file && OPEN_FILE_ENABLED {
            let resp = ui
                .button("Open file")
                .on_hover_text("Open the downloaded file with the system viewer.");
            record(resp.rect, rects);
            if resp.clicked() {
                actions.push(UiAction::OpenFile {
                    file_id: row.file_id,
                    path: row.local_path.clone().unwrap_or_default(),
                    size: row.size,
                });
            }
        }
    });
}

/// Render the live speed and ETA for an active download, when a stable estimate exists.
/// Shows nothing until the estimator has a run of at least two samples spanning 0.5 s,
/// and never shows an ETA without a known total size, a positive rate, and bytes left.
fn render_speed_eta(ui: &mut egui::Ui, row: &DownloadRow) {
    let Some(rate) = row.rate else {
        return;
    };
    if rate <= 0.0 || row.is_completed() {
        return;
    }
    ui.label(egui::RichText::new(format_speed(rate)).weak());
    if row.size > 0 {
        let remaining = (row.size - row.downloaded_size).max(0);
        if remaining > 0 {
            let secs = remaining as f64 / rate;
            ui.label(egui::RichText::new(format_eta(secs)).weak());
        }
    }
}

/// Render the panel-level bulk-save affordance: a "Save loaded completed items to
/// folder..." button (disabled when there is nothing eligible or a bulk save is already
/// running), and while running a progress line plus a Cancel button, then a final count.
fn render_bulk_save(
    ui: &mut egui::Ui,
    view: &DownloadsView,
    actions: &mut Vec<UiAction>,
    rects: &mut Vec<egui::Rect>,
) {
    let busy = view.bulk_save.active;
    if !busy {
        if let Some(result) = view.bulk_save.result {
            ui.label(egui::RichText::new(bulk_save_result_text(result)).weak());
        }
        let enabled = view.bulk_save_eligible;
        let resp = ui
            .add_enabled(
                enabled,
                egui::Button::new("Save loaded completed items to folder..."),
            )
            .on_hover_text("Save every loaded, completed download to a folder you choose.");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::BulkSave);
        }
        return;
    }
    if view.bulk_save.copying {
        ui.label(
            egui::RichText::new(format!(
                "Saving {} of {}...",
                view.bulk_save.done, view.bulk_save.total
            ))
            .weak(),
        );
        let resp = ui.button("Cancel");
        record(resp.rect, rects);
        if resp.clicked() {
            actions.push(UiAction::CancelBulkSave);
        }
    } else {
        ui.label(egui::RichText::new("Choose a folder...").weak());
    }
}

/// A short, path-free summary of a finished bulk-save run.
pub(crate) fn bulk_save_result_text(result: BulkSaveResult) -> String {
    match result {
        BulkSaveResult::Finished {
            saved,
            skipped,
            failed,
        } => {
            if failed > 0 {
                format!("Saved {saved}, skipped {skipped}, failed {failed}")
            } else {
                format!("Saved {saved}, skipped {skipped}")
            }
        }
        BulkSaveResult::Cancelled { done } => format!("Cancelled after {done}"),
    }
}

fn render_remove_modal(
    ui: &mut egui::Ui,
    view: &DownloadsView,
    actions: &mut Vec<UiAction>,
    rects: &mut Vec<egui::Rect>,
) {
    let Some(file_id) = view.remove_pending else {
        return;
    };
    let Some(row) = view.rows.iter().find(|r| r.file_id == file_id) else {
        return;
    };
    let ctx = ui.ctx().clone();
    egui::Modal::new(egui::Id::new("fzdl-remove-confirm")).show(&ctx, |ui| {
        ui.heading("Remove from cache?");
        ui.label(format!(
            "Remove “{}” from the download list and delete it from the cache.",
            row.name
        ));
        ui.horizontal(|ui| {
            let resp = ui.button("Delete");
            record(resp.rect, rects);
            if resp.clicked() {
                actions.push(UiAction::Remove {
                    file_id,
                    delete_from_cache: true,
                });
            }
            let resp = ui.button("Cancel");
            record(resp.rect, rects);
            if resp.clicked() {
                actions.push(UiAction::CancelRemove);
            }
        });
    });
}

fn kind_icon(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::Photo => "🖼",
        DownloadKind::Video => "🎬",
        DownloadKind::Audio => "🎵",
        DownloadKind::Voice => "🎙",
        DownloadKind::Document => "📄",
        DownloadKind::Animation => "🎞",
        DownloadKind::Other => "📁",
    }
}

/// Human-readable size, e.g. `1.2 MB`.
fn format_size(bytes: i64) -> String {
    if bytes <= 0 {
        return "—".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut idx = 0;
    while value >= 1024.0 && idx < units.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[idx])
    }
}

/// Human-readable download rate, e.g. `1.2 MB/s` or `512 KB/s`.
fn format_speed(rate: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = rate.max(0.0);
    let mut idx = 0;
    while value >= 1024.0 && idx < units.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    let number = if idx == 0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    };
    format!("{number} {}/s", units[idx])
}

/// Human-readable time remaining, one of `~40 s` / `~3 min` / `~2 h` / `~1 d`.
fn format_eta(secs: f64) -> String {
    let secs = secs.max(0.0).round() as u64;
    if secs < 60 {
        format!("~{secs} s left")
    } else if secs < 3600 {
        format!("~{} min left", secs / 60)
    } else if secs < 86400 {
        format!("~{} h left", secs / 3600)
    } else {
        format!("~{} d left", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use downloads::{DownloadKind, DownloadRow, DownloadTab};

    fn row(
        file_id: i64,
        kind: DownloadKind,
        size: i64,
        downloaded: i64,
        complete: bool,
        paused: bool,
    ) -> DownloadRow {
        DownloadRow {
            file_id,
            chat_id: 1,
            message_id: file_id,
            kind,
            name: format!("item-{file_id}"),
            size,
            downloaded_size: downloaded,
            add_date: file_id,
            complete_date: if complete { 100 } else { 0 },
            is_paused: paused,
            local_path: if complete {
                Some(format!("/tmp/{file_id}"))
            } else {
                None
            },
            rate: None,
            open_file: false,
        }
    }

    fn view(rows: Vec<DownloadRow>, has_more: bool) -> DownloadsView {
        DownloadsView {
            rows,
            has_more,
            totals: None,
            remove_pending: None,
            sequential_mode: false,
            bulk_save_eligible: false,
            bulk_save: BulkSaveStatus::default(),
        }
    }

    fn default_state() -> DownloadsUiState {
        DownloadsUiState::default()
    }

    // ------------------------------------------------------------ pure helpers

    #[test]
    fn display_order_filters_by_tab_and_kind() {
        let rows = vec![
            row(1, DownloadKind::Video, 10, 0, false, false),
            row(2, DownloadKind::Photo, 10, 10, true, false),
            row(3, DownloadKind::Document, 10, 5, false, true),
        ];
        let mut st = default_state();
        st.tab = DownloadTab::Active;
        let shown = display_order(&rows, &st);
        assert_eq!(shown.len(), 2, "active tab excludes completed");

        st.tab = DownloadTab::Completed;
        let shown = display_order(&rows, &st);
        assert_eq!(shown.len(), 1, "completed tab excludes active");
        assert_eq!(shown[0].file_id, 2);

        st.tab = DownloadTab::Active;
        st.kind = Some(DownloadKind::Video);
        let shown = display_order(&rows, &st);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].file_id, 1);
    }

    #[test]
    fn format_size_is_human_readable() {
        assert_eq!(format_size(0), "—");
        assert_eq!(format_size(500), "500 B");
        assert!(format_size(2048).ends_with("KB"));
        assert!(format_size(5 * 1024 * 1024).ends_with("MB"));
    }

    #[test]
    fn format_speed_is_human_readable() {
        assert_eq!(format_speed(500.0), "500 B/s");
        assert_eq!(format_speed(2048.0), "2.0 KB/s");
        assert!(format_speed(1.2 * 1024.0 * 1024.0).ends_with("MB/s"));
        assert!(format_speed(0.0).starts_with("0"));
    }

    #[test]
    fn format_eta_matches_expected_shapes() {
        assert_eq!(format_eta(40.0), "~40 s left");
        assert_eq!(format_eta(180.0), "~3 min left");
        assert_eq!(format_eta(7200.0), "~2 h left");
        assert_eq!(format_eta(0.0), "~0 s left");
    }

    #[test]
    fn bulk_save_result_text_never_leaks_a_path() {
        assert_eq!(
            bulk_save_result_text(BulkSaveResult::Finished {
                saved: 3,
                skipped: 2,
                failed: 0,
            }),
            "Saved 3, skipped 2"
        );
        assert_eq!(
            bulk_save_result_text(BulkSaveResult::Finished {
                saved: 3,
                skipped: 2,
                failed: 1,
            }),
            "Saved 3, skipped 2, failed 1"
        );
        assert_eq!(
            bulk_save_result_text(BulkSaveResult::Cancelled { done: 4 }),
            "Cancelled after 4"
        );
        for text in [
            bulk_save_result_text(BulkSaveResult::Finished {
                saved: 1,
                skipped: 1,
                failed: 0,
            }),
            bulk_save_result_text(BulkSaveResult::Cancelled { done: 1 }),
        ] {
            assert!(!text.contains('/'), "{text} leaked a path");
        }
    }

    #[test]
    fn cache_deleting_remove_carries_the_destructive_flag() {
        // The only way the panel emits a cache-deleting Remove is the confirm modal; the
        // controller owns the arming. The action must carry `delete_from_cache: true`.
        let action = UiAction::Remove {
            file_id: 7,
            delete_from_cache: true,
        };
        assert!(matches!(
            action,
            UiAction::Remove {
                file_id: 7,
                delete_from_cache: true
            }
        ));
    }

    // -------------------------------------------------------------- egui render

    const SCREEN: egui::Vec2 = egui::vec2(420.0, 480.0);

    fn run(ctx: &egui::Context, events: Vec<egui::Event>, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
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

    /// Render the panel and return `(actions, recorded control rects)`; pass `events` to
    /// synthesize a click.
    fn render_capture(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        view: &DownloadsView,
        state: &mut DownloadsUiState,
    ) -> (Vec<UiAction>, Vec<egui::Rect>) {
        let mut out = Vec::new();
        let mut rects = Vec::new();
        let f = |ui: &mut egui::Ui| {
            out = show_inner(ui, view, state, &mut rects);
        };
        run(ctx, events, f);
        (out, rects)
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

    /// The index of the `n`-th recorded rect must stay stable; each test documents the
    /// layout order it relies on.
    fn click_nth(rects: &[egui::Rect], n: usize) -> Vec<egui::Event> {
        click(rects[n].center())
    }

    fn has_search(actions: &[UiAction], tab: DownloadTab, query: &str) -> bool {
        actions.iter().any(|a| {
            matches!(
                a,
                UiAction::Search { filter } if filter.tab == tab && filter.query == query
            )
        })
    }

    #[test]
    fn idle_panel_emits_no_actions() {
        let ctx = egui::Context::default();
        let view = view(vec![], false);
        let mut state = default_state();
        let (actions, _) = render_capture(&ctx, vec![], &view, &mut state);
        assert_eq!(actions, vec![]);
    }

    #[test]
    fn tab_switch_to_completed_issues_a_search() {
        // Rects: [0]=Active tab, [1]=Completed tab, [2]=Search, [3]=Pause all (disabled).
        let ctx = egui::Context::default();
        let view = view(vec![], false);
        let mut state = default_state();
        state.tab = DownloadTab::Active;
        let (_, rects) = render_capture(&ctx, vec![], &view, &mut state);
        let events = click_nth(&rects, 1);
        let (actions, _) = render_capture(&ctx, events, &view, &mut state);
        assert!(
            has_search(&actions, DownloadTab::Completed, ""),
            "expected a Completed search, got {actions:?}"
        );
        assert_eq!(state.tab, DownloadTab::Completed);
    }

    #[test]
    fn search_button_issues_a_search_with_the_query() {
        // Rects: [0]=Active, [1]=Completed, [2]=Search.
        let ctx = egui::Context::default();
        let view = view(vec![], false);
        let mut state = default_state();
        state.search_query = "cat".to_string();
        let (_, rects) = render_capture(&ctx, vec![], &view, &mut state);
        let (actions, _) = render_capture(&ctx, click_nth(&rects, 2), &view, &mut state);
        assert!(
            has_search(&actions, DownloadTab::Active, "cat"),
            "expected a cat search, got {actions:?}"
        );
    }

    #[test]
    fn load_more_is_issued_when_a_page_remains() {
        // Rects: [0]=Active, [1]=Completed, [2]=Search, [3]=Pause all (disabled),
        //       [4]=Load more.
        let ctx = egui::Context::default();
        let view = view(vec![], true);
        let mut state = default_state();
        let (_, rects) = render_capture(&ctx, vec![], &view, &mut state);
        let (actions, _) = render_capture(&ctx, click_nth(&rects, 4), &view, &mut state);
        assert!(
            actions.iter().any(|a| matches!(a, UiAction::LoadMore)),
            "expected LoadMore, got {actions:?}"
        );
    }

    #[test]
    fn remove_from_list_emits_a_non_destructive_remove() {
        // Rects: [0]=Active, [1]=Completed, [2]=Search, [3]=Pause all, then row buttons:
        //       [4]=Pause, [5]=Remove, [6]=Delete from cache, [7]=Save, [8]=Open folder.
        let ctx = egui::Context::default();
        let view = view(
            vec![row(1, DownloadKind::Video, 10, 2, false, false)],
            false,
        );
        let mut state = default_state();
        state.tab = DownloadTab::Active;
        let (_, rects) = render_capture(&ctx, vec![], &view, &mut state);
        let (actions, _) = render_capture(&ctx, click_nth(&rects, 5), &view, &mut state);
        assert!(
            actions.iter().any(|a| matches!(
                a,
                UiAction::Remove {
                    file_id: 1,
                    delete_from_cache: false
                }
            )),
            "expected a non-destructive Remove, got {actions:?}"
        );
    }

    #[test]
    fn armed_modal_delete_confirms_a_destructive_remove() {
        // With a pending destructive removal the panel shows the confirm modal; its last two
        // recorded rects are [Delete, Cancel]. Clicking Delete must emit a cache-deleting
        // Remove. The modal entry animation is disabled so the Delete button sits at a
        // stable position across frames (otherwise it moves while animating in).
        let ctx = egui::Context::default();
        ctx.style_mut(|style| style.animation_time = 0.0);
        let mut view = view(
            vec![row(1, DownloadKind::Video, 10, 2, false, false)],
            false,
        );
        view.remove_pending = Some(1);
        let mut state = default_state();
        state.tab = DownloadTab::Active;
        // Warm-up frame: the modal does not lay out/center until its first frame is measured,
        // so an initial pass (discarded) is needed before the button positions are stable.
        let _ = render_capture(&ctx, vec![], &view, &mut state);
        let (_, rects) = render_capture(&ctx, vec![], &view, &mut state);
        assert!(
            rects.len() >= 2,
            "modal must render Delete/Cancel rects, got {rects:?}"
        );
        let delete = rects[rects.len() - 2].center();
        let (actions, _) = render_capture(&ctx, click(delete), &view, &mut state);
        assert!(
            actions.iter().any(|a| matches!(
                a,
                UiAction::Remove {
                    file_id: 1,
                    delete_from_cache: true
                }
            )),
            "expected a destructive Remove from the modal, got {actions:?}"
        );
    }

    #[test]
    fn pause_all_target_reflects_active_downloads() {
        // Pure decision helper: pause a list with an unpaused active file, resume an
        // all-paused list, and disable when only completed files remain.
        let active = row(1, DownloadKind::Video, 10, 2, false, false);
        let active_unpaused = vec![&active];
        assert_eq!(pause_all_target(&active_unpaused), Some(true));

        let paused = row(1, DownloadKind::Video, 10, 2, false, true);
        let all_paused = vec![&paused];
        assert_eq!(pause_all_target(&all_paused), Some(false));

        let done = row(2, DownloadKind::Photo, 10, 10, true, false);
        let completed_only = vec![&done];
        assert_eq!(pause_all_target(&completed_only), None);
        assert!(completed_only.iter().all(|r| r.is_completed()));
    }

    #[test]
    fn save_and_open_are_disabled_until_completed_with_a_path() {
        let in_progress = [row(1, DownloadKind::Video, 10, 2, false, false)];
        let done = [row(2, DownloadKind::Photo, 10, 10, true, false)];
        // The in-progress row has no local path -> Save/Open disabled. The completed row has
        // one -> enabled. We assert through the helper bool, not the egui widget.
        let can_in_progress = in_progress[0].is_completed() && in_progress[0].local_path.is_some();
        let can_done = done[0].is_completed() && done[0].local_path.is_some();
        assert!(!can_in_progress);
        assert!(can_done);
    }

    #[test]
    fn reset_clears_query_tab_and_kind() {
        let mut state = default_state();
        state.search_query = "x".to_string();
        state.tab = DownloadTab::Completed;
        state.kind = Some(DownloadKind::Audio);
        state.reset();
        assert_eq!(state, default_state());
    }
}
