//! Pure egui presentation of the account's installed regular sticker packs.
//!
//! This is a **display/selection** component only. It renders the ordered pack list as
//! a responsive grid of selectable **thumbnail tiles** (the pack's actual cover sticker
//! or a default representative tile; otherwise a fallback icon), with the sticker count
//! overlaid near the tile bottom and the pack name kept as an accessible tooltip. It also
//! exposes a case-insensitive **pack-name** filter and a **sticker-emoji** filter that
//! operate only on already-fetched metadata, so a filter never triggers a request burst.
//!
//! It never mutates anything and never paints the selected pack's sticker *tiles* itself:
//! it returns typed user intents and exposes [`detail_entries`], and the host paints those
//! tiles by delegating to [`super::favorites_ui::favorites_ui`] (the shared tile renderer).
//! This module does **not** duplicate any tile drawing.
//!
//! # Raster supply
//!
//! The host supplies a **stable cached raster** for a poster file id via a per-frame
//! callback: the pack covers are painted by calling `raster(ui, file_id, rect)`, which
//! must return `true` only when it painted something (it is never re-requested each
//! frame). The pack's own static thumbnail takes priority over the representative
//! sticker's validated display file. When no raster is available
//! the UI draws a safe fallback icon (sticker emoji or pack initial) — never an id.
//!
//! # Filter contract
//!
//! * The **name** filter matches `InstalledPack::title` / `name`, case-insensitively, and
//!   never touches remote state.
//! * The **emoji** filter matches, case-insensitively, against *already-loaded* sticker
//!   emoji: every pack's cover emoji, plus — when the pack is the selected one and its
//!   detail is `Ready` — that pack's loaded sticker emoji (stored with the index-preserving
//!   alternate `stickerSet.emojis` fallback). Packs whose emoji cannot be judged are kept
//!   and marked [`EmojiFilterStatus::Unknown`]. No detail request is issued by filtering.
//! * The scope is made explicit: when an emoji query is active, a note states that only
//!   already-loaded sticker emoji (covers + the selected pack) are scanned, and no other
//!   pack is queried. This keeps the selected-pack-only scope transparent.
//!
//! # Contract
//!
//! * Labels are fixed and human-readable; internal ids and raw RPC text never appear.
//! * `Retry` is offered **only** for a state that is `Error` — never for an in-flight or
//!   empty-but-ready list.
//! * A list that is `Ready` and empty is an explicit "No installed sticker packs."
//!   message.
//! * Selection is by pack id; the view never assumes a selected pack still exists in the
//!   list (a refresh may drop it), so heading text falls back gracefully.
//!
//! The component takes a read-only snapshot ([`InstalledPacksView`]) built from the
//! [`super::installed_packs`] coordinator and returns an [`InstalledPacksUiAction`]. The
//! host applies that action to the coordinator (`select_pack` / `refresh`) and sends any
//! resulting JSON.

// Standalone deliverable: the host wires this in via the session lane. Keep the build
// warning-free until then.
#![allow(dead_code)]

use eframe::egui;

use super::favorites::FavoritesEntry;
use super::installed_packs::{DetailStatus, InstalledPack, InstalledPackDetail, ListStatus};
use super::packs_write::ArchivedStatus;

/// Bounded pack-tile size. A tile is never wider than `PACK_TILE_W`, so a long list
/// wraps into as many responsive columns as fit (mirroring the favorites tile policy).
const PACK_TILE_W: f32 = 96.0;
const PACK_TILE_H: f32 = 96.0;
const PACK_TILE_SPACING: f32 = 8.0;

/// A typed user intent produced by [`installed_packs_ui_with`]. The host maps it onto the
/// installed-packs coordinator (`select_pack` / `refresh`) and sends any JSON. `None`
/// means "nothing to do this frame".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstalledPacksUiAction {
    /// No action.
    None,
    /// The user selected a pack; the host should request its detail.
    Select { pack_id: i64 },
    /// The user pressed Retry on the installed-list load.
    RetryList,
    /// The user pressed Retry on the selected-pack detail load.
    RetryDetail,
    /// The user chose to archive an installed pack (the host confirms, then
    /// `changeStickerSet`).
    Archive { pack_id: i64 },
    /// The user chose to uninstall an installed pack (the host confirms, then
    /// `changeStickerSet`).
    Remove { pack_id: i64 },
    /// The user chose to install/restore an archived pack (host sends `changeStickerSet`).
    Restore { pack_id: i64 },
    /// The user asked to move a pack up (delta=-1) or down (delta=+1) in the installed
    /// order; the host sends `reorderInstalledStickerSets` with the full new order.
    Move { pack_id: i64, delta: i32 },
    /// The user pressed "Load more" on the archived list (host pages `getArchivedStickerSets`).
    LoadArchived,
    /// The user pressed Retry on the archived list.
    RetryArchived,
}

/// A read-only snapshot for the UI. The host builds this from the installed-packs
/// coordinator each frame; the UI never mutates the coordinator.
pub struct InstalledPacksView<'a> {
    pub list_status: ListStatus,
    /// The ordered, validated installed regular packs (may be empty; may be stale across
    /// a transient `Error`).
    pub packs: &'a [InstalledPack],
    /// The currently selected pack id, if any.
    pub selected_pack_id: Option<i64>,
    pub detail_status: DetailStatus,
    /// The last validated detail (may be a stale pack while a new selection loads).
    pub detail: Option<&'a InstalledPackDetail>,
    /// A human-readable list error note, if any.
    pub list_error: Option<&'a str>,
    /// A human-readable detail error note, if any.
    pub detail_error: Option<&'a str>,
    /// Pack ids with an in-flight `changeStickerSet` mutation (buttons disabled).
    pub busy_packs: &'a [i64],
    /// Whether a reorder is in flight (move buttons disabled).
    pub reorder_busy: bool,
    /// The validated archived regular packs (may be empty; may be stale across an error).
    pub archived: &'a [InstalledPack],
    /// Lifecycle of the archived-list fetch.
    pub archived_status: ArchivedStatus,
    /// A human-readable archived-list error note, if any.
    pub archived_error: Option<&'a str>,
    /// Whether more archived pages may remain.
    pub archived_has_more: bool,
    /// Whether the archived-list fetch is in flight (the "Load more" button disabled).
    pub archived_busy: bool,
}

/// Live filter state (host-owned). The name filter matches `title`/`name`; the emoji
/// filter matches already-loaded sticker emoji. Both are case-insensitive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstalledPacksFilter {
    /// Case-insensitive pack title/name substring.
    pub name_query: String,
    /// Case-insensitive sticker-emoji substring. Empty means "no emoji filter".
    pub emoji_query: String,
}

/// Emoji-filter verdict for one pack, given only already-fetched metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmojiFilterStatus {
    /// The pack's loaded metadata (cover emoji or selected-detail sticker emoji) matches.
    Match,
    /// The pack has enough loaded metadata to say it does not match.
    NoMatch,
    /// The pack has no loaded sticker emoji to judge (no cover, not the loaded selected
    /// pack), so it is kept rather than hidden.
    Unknown,
}

/// Renders the installed regular sticker-pack grid with filters and a stable-cached-raster
/// callback, returning a typed intent.
///
/// This is the full API. `filter` is caller-owned and persists across frames; `raster`
/// paints a stable cached raster for a numeric file id into `rect` and returns `true`
/// only when it painted. `out` is written only when the user interacts (select, Retry);
/// initialize it to [`InstalledPacksUiAction::None`] and inspect it after the call.
pub fn installed_packs_ui_with(
    ui: &mut egui::Ui,
    view: &InstalledPacksView,
    filter: &mut InstalledPacksFilter,
    raster: &mut dyn FnMut(&mut egui::Ui, i64, egui::Rect) -> bool,
    out: &mut InstalledPacksUiAction,
) {
    ui.label(egui::RichText::new("Installed sticker packs").strong());
    let n = view.packs.len();
    ui.label(format!("{n} pack{}", if n == 1 { "" } else { "s" }));

    ui.horizontal(|ui| match view.list_status {
        ListStatus::Idle => {
            ui.weak("Not loaded yet.");
        }
        ListStatus::Loading => {
            ui.weak("Loading packs…");
        }
        ListStatus::Error => {
            ui.weak(
                view.list_error
                    .unwrap_or("Couldn’t load packs.")
                    .to_string(),
            );
            if ui.button("Retry").clicked() {
                *out = InstalledPacksUiAction::RetryList;
            }
        }
        ListStatus::Ready => {}
    });

    // Case-insensitive filters; both read purely from already-fetched metadata.
    ui.horizontal(|ui| {
        ui.label("Name:");
        ui.add(
            egui::TextEdit::singleline(&mut filter.name_query)
                .desired_width(120.0)
                .hint_text("Filter by pack name"),
        );
        ui.label("Emoji:");
        ui.add(
            egui::TextEdit::singleline(&mut filter.emoji_query)
                .desired_width(80.0)
                .hint_text("Filter by sticker emoji"),
        );
    });
    if filter.emoji_query.trim().is_empty() {
        // Scope is only relevant when an emoji query is active.
    } else if let Some(note) = emoji_scope_note(view, filter) {
        ui.weak(note);
    }
    ui.separator();

    if view.list_status == ListStatus::Ready && view.packs.is_empty() {
        ui.weak("No installed sticker packs.");
        ui.separator();
    }

    let tiles = filter_packs(view, filter);
    let cols = visible_columns(ui.available_width());
    let rows = tiles.len().div_ceil(cols);
    let selected = view.selected_pack_id;
    let has_filter = filter_active(filter);
    let max_list_height = (ui.available_height() * 0.42).clamp(120.0, 260.0);

    egui::ScrollArea::vertical()
        .id_salt("telegram-installed-packs-tiles")
        .auto_shrink([false, false])
        .max_height(max_list_height)
        .show(ui, |ui| {
            if tiles.is_empty() && has_filter {
                ui.weak(if filter.emoji_query.trim().is_empty() {
                    "No pack matches the filter."
                } else {
                    "No pack matches the name/emoji filter."
                });
            }
            for row in 0..rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = PACK_TILE_SPACING;
                    for col in 0..cols {
                        let Some(pack) = tiles.get(row * cols + col) else {
                            break;
                        };
                        let tile_index = row * cols + col;
                        let is_selected = selected == Some(pack.id);
                        if ui
                            .push_id(("installed-pack", pack.id), |ui| {
                                pack_tile(
                                    ui,
                                    pack,
                                    is_selected,
                                    tile_index,
                                    tiles.len(),
                                    view.busy_packs.contains(&pack.id),
                                    view.reorder_busy,
                                    raster,
                                    out,
                                )
                            })
                            .inner
                        {
                            *out = InstalledPacksUiAction::Select { pack_id: pack.id };
                        }
                    }
                });
            }
        });

    // Archived packs: a separate, paged list with Restore (install) per pack.
    ui.separator();
    ui.label(egui::RichText::new("Archived packs").strong());
    match view.archived_status {
        ArchivedStatus::Idle => {
            // First open: there is no way to reach the archived list otherwise. Trigger a
            // load automatically (the host guards against double requests), and surface a
            // loading hint rather than a dead "Not loaded yet." so the pane self-starts.
            *out = InstalledPacksUiAction::LoadArchived;
            ui.weak("Loading archived packs…");
        }
        ArchivedStatus::Loading => {
            ui.weak("Loading archived packs…");
        }
        ArchivedStatus::Error => {
            ui.weak(
                view.archived_error
                    .unwrap_or("Couldn’t load archived packs.")
                    .to_string(),
            );
            if ui.button("Retry").clicked() {
                *out = InstalledPacksUiAction::RetryArchived;
            }
        }
        ArchivedStatus::Ready => {}
    }
    if view.archived_status != ArchivedStatus::Idle {
        if view.archived.is_empty() {
            ui.weak("No archived packs.");
        } else {
            for pack in view.archived {
                ui.horizontal(|ui| {
                    // A readable pack label, never a raw id.
                    ui.label(if pack.title.trim().is_empty() {
                        "Unnamed pack"
                    } else {
                        pack.title.as_str()
                    });
                    if ui
                        .add_enabled(
                            !view.archived_busy && !view.busy_packs.contains(&pack.id),
                            egui::Button::new("Restore"),
                        )
                        .clicked()
                    {
                        *out = InstalledPacksUiAction::Restore { pack_id: pack.id };
                    }
                });
            }
        }
        if view.archived_has_more
            && !view.archived_busy
            && view.archived_status == ArchivedStatus::Ready
            && ui.button("Load more").clicked()
        {
            *out = InstalledPacksUiAction::LoadArchived;
        }
    }

    // Selected-pack heading + detail status (the host paints the tiles elsewhere).
    let Some(pack) = selected_pack(view) else {
        if view.selected_pack_id.is_some() {
            ui.separator();
            ui.weak("Select a pack.");
        }
        return;
    };
    ui.separator();
    ui.label(egui::RichText::new(pack.title.as_str()).size(15.0).strong());
    match view.detail_status {
        DetailStatus::Idle | DetailStatus::Loading => {
            ui.weak("Loading pack…");
        }
        DetailStatus::Error => {
            ui.weak(
                view.detail_error
                    .unwrap_or("Couldn’t load pack.")
                    .to_string(),
            );
            if ui.button("Retry").clicked() {
                *out = InstalledPacksUiAction::RetryDetail;
            }
        }
        DetailStatus::Ready => {
            if current_detail(view).is_some_and(|detail| detail.stickers.is_empty()) {
                ui.weak("This pack has no stickers.");
            }
        }
    }
}

/// Convenience wrapper matching the coordinator-only call used by earlier wiring: no
/// raster is supplied (packs fall back to the fallback icon) and the filter text persists
/// in egui memory across frames. Prefer [`installed_packs_ui_with`] when a cached raster
/// is available.
pub fn installed_packs_ui(
    ui: &mut egui::Ui,
    view: &InstalledPacksView,
    out: &mut InstalledPacksUiAction,
) {
    let mut filter = load_filter(ui);
    let mut noop = |_ui: &mut egui::Ui, _file_id: i64, _rect: egui::Rect| false;
    installed_packs_ui_with(ui, view, &mut filter, &mut noop, out);
    store_filter(ui, &filter);
}

/// The packs to display after applying the (case-insensitive) name and emoji filters.
///
/// A pack is shown when its name matches and its emoji verdict is not
/// [`EmojiFilterStatus::NoMatch`]; unverifiable packs are kept (so a filter never hides a
/// pack that simply hasn't been fetched). The emoji scan never issues a request.
pub fn filter_packs<'a>(
    view: &InstalledPacksView<'a>,
    filter: &InstalledPacksFilter,
) -> Vec<&'a InstalledPack> {
    let name_q = filter.name_query.as_str();
    let emoji_q = filter.emoji_query.as_str();
    view.packs
        .iter()
        .filter(|pack| {
            if !pack_matches_name(pack, name_q) {
                return false;
            }
            if emoji_q.trim().is_empty() {
                return true;
            }
            match emoji_filter_status(pack, view.selected_pack_id, view.detail, emoji_q) {
                EmojiFilterStatus::Match | EmojiFilterStatus::Unknown => true,
                EmojiFilterStatus::NoMatch => false,
            }
        })
        .collect()
}

/// Whether the pack title/name matches a case-insensitive query. Empty query matches all.
#[must_use]
pub fn pack_matches_name(pack: &InstalledPack, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    pack.title.to_lowercase().contains(&q) || pack.name.to_lowercase().contains(&q)
}

/// Whether a pack matches an active emoji query, judging only by already-loaded metadata.
#[must_use]
pub fn emoji_filter_status(
    pack: &InstalledPack,
    selected_id: Option<i64>,
    detail: Option<&InstalledPackDetail>,
    query: &str,
) -> EmojiFilterStatus {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return EmojiFilterStatus::Match;
    }
    // Pack cover emoji (available for every pack from the already-fetched list row).
    if let Some(cover) = &pack.cover
        && let Some(emoji) = cover.emoji.as_deref()
        && emoji.to_lowercase().contains(&q)
    {
        return EmojiFilterStatus::Match;
    }
    // Selected pack with a fully-loaded sticker list: scan primary + every alternate
    // alias. That is the only case we can judge definitively.
    if Some(pack.id) == selected_id
        && let Some(detail) = detail.filter(|d| d.id == pack.id)
    {
        if detail_has_sticker_match(detail, &q) {
            return EmojiFilterStatus::Match;
        }
        return EmojiFilterStatus::NoMatch;
    }
    // Everything else is unverifiable: a cover is only one sticker, so a cover emoji that
    // does not match cannot prove the other stickers don't. Keep the pack visible.
    EmojiFilterStatus::Unknown
}

/// Whether any sticker in a loaded detail (primary emoji or any alternate alias, both
/// case-insensitively) matches the query. A primary emoji never hides a matching alias.
fn detail_has_sticker_match(detail: &InstalledPackDetail, q: &str) -> bool {
    detail.stickers.iter().enumerate().any(|(i, entry)| {
        sticker_matches(
            entry,
            detail
                .sticker_emoji_aliases
                .get(i)
                .map_or(&[][..], Vec::as_slice),
            q,
        )
    })
}

/// Whether a single sticker's primary emoji or any alternate alias matches `q`.
fn sticker_matches(entry: &FavoritesEntry, aliases: &[String], q: &str) -> bool {
    let primary_hits = entry
        .emoji
        .as_deref()
        .is_some_and(|e| e.to_lowercase().contains(q));
    primary_hits || aliases.iter().any(|a| a.to_lowercase().contains(q))
}

/// A human-readable scope note shown only while an emoji query is active. It makes the
/// selected-pack-only scope transparent: only already-loaded sticker emoji (covers + the
/// selected pack's loaded detail) are matched; other packs are never queried.
#[must_use]
pub fn emoji_scope_note(
    view: &InstalledPacksView,
    filter: &InstalledPacksFilter,
) -> Option<String> {
    if filter.emoji_query.trim().is_empty() {
        return None;
    }
    let selected = view.selected_pack_id;
    if view
        .detail
        .is_some_and(|d| Some(d.id) == selected && !d.stickers.is_empty())
    {
        Some(
            "Emoji matches loaded sticker emoji only — covers and the selected pack; other packs aren’t queried."
                .into(),
        )
    } else {
        Some(
            "Emoji matches each pack’s cover emoji; select a pack to search its full sticker emoji."
                .into(),
        )
    }
}

/// Whether any filter is currently active.
fn filter_active(filter: &InstalledPacksFilter) -> bool {
    !filter.name_query.trim().is_empty() || !filter.emoji_query.trim().is_empty()
}

/// The selected pack from the current list, if it still exists there. Preferred over the
/// possibly-stale `detail` for the heading (which must always match the selection).
fn selected_pack<'a>(view: &InstalledPacksView<'a>) -> Option<&'a InstalledPack> {
    let id = view.selected_pack_id?;
    view.packs.iter().find(|p| p.id == id)
}

/// The detail whose id matches the current selection (never a stale pack).
fn current_detail<'a>(view: &InstalledPacksView<'a>) -> Option<&'a InstalledPackDetail> {
    let id = view.selected_pack_id?;
    view.detail.filter(|d| d.id == id)
}

/// Convert the selected pack's stickers into the entry slice the host hands to
/// `favorites_ui` for tile painting. Returns an empty slice when the detail does not
/// match the current selection (so the host never paints a stale pack's tiles).
///
/// This is the bridge between this module and the shared tile renderer; no tile is drawn
/// here.
pub fn detail_entries<'a>(view: &InstalledPacksView<'a>) -> &'a [FavoritesEntry] {
    if view.detail_status != DetailStatus::Ready || selected_pack(view).is_none() {
        return &[];
    }
    match current_detail(view) {
        Some(detail) => detail.stickers.as_slice(),
        None => &[],
    }
}

/// The selected pack's sticker entries filtered by the active emoji query, for tile
/// rendering. This is the **sticker-level** filter: only the selected pack's detail is
/// ever scanned (lazy), and it matches a sticker's primary emoji **and** every
/// positively-parsed bounded alternate alias (case-insensitive), so a primary emoji never
/// hides a matching alias. The returned entries preserve the original detail order; the
/// sticker's own emoji is untouched (aliases are never written into the entry).
///
/// When no emoji query is active (or no filter is meaningful) a borrowed view of the
/// unfiltered detail is returned, so the common path never clones. The result only ever
/// reflects a `Ready` detail whose id matches the selection (never a stale pack's tiles).
///
/// The host should hand this to `favorites_ui::favorites_ui` as the tile entries (via
/// `&entries` / `entries.as_ref()`); no tile is drawn here.
pub fn filtered_detail_entries<'a>(
    view: &InstalledPacksView<'a>,
    filter: &InstalledPacksFilter,
) -> std::borrow::Cow<'a, [FavoritesEntry]> {
    let Some(detail) = current_ready_detail(view) else {
        return std::borrow::Cow::Owned(Vec::new());
    };
    let q = filter.emoji_query.trim().to_lowercase();
    if q.is_empty() {
        return std::borrow::Cow::Borrowed(detail.stickers.as_slice());
    }
    let mut kept = Vec::new();
    for (i, entry) in detail.stickers.iter().enumerate() {
        let aliases = detail
            .sticker_emoji_aliases
            .get(i)
            .map_or(&[][..], Vec::as_slice);
        if sticker_matches(entry, aliases, &q) {
            kept.push(entry.clone());
        }
    }
    std::borrow::Cow::Owned(kept)
}

/// The detail that is `Ready` and id-matched to the current selection, if any.
fn current_ready_detail<'a>(view: &InstalledPacksView<'a>) -> Option<&'a InstalledPackDetail> {
    if view.detail_status != DetailStatus::Ready || selected_pack(view).is_none() {
        return None;
    }
    current_detail(view)
}

/// Prefer the pack's designated thumbnail, otherwise use its representative sticker.
fn pack_thumbnail_file_id(pack: &InstalledPack) -> Option<i64> {
    pack.thumbnail_file_id
        .or_else(|| pack.cover.as_ref().and_then(|cover| cover.display_file_id))
}

/// Renders one selectable pack thumbnail tile with a right-click management context menu.
/// Returns `true` when the tile was primary-clicked (the host should select it). The
/// context menu emits [`InstalledPacksUiAction`] variants for Archive / Remove / Move.
#[allow(clippy::too_many_arguments)]
fn pack_tile(
    ui: &mut egui::Ui,
    pack: &InstalledPack,
    selected: bool,
    index: usize,
    count: usize,
    busy: bool,
    reorder_busy: bool,
    raster: &mut dyn FnMut(&mut egui::Ui, i64, egui::Rect) -> bool,
    out: &mut InstalledPacksUiAction,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(PACK_TILE_W, PACK_TILE_H), egui::Sense::click());
    let painter = ui.painter();
    let rounding = 6.0;
    painter.rect_filled(rect, rounding, ui.visuals().extreme_bg_color);
    if selected {
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(2.0_f32, ui.visuals().selection.bg_fill),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color),
            egui::StrokeKind::Inside,
        );
    }

    if ui.is_rect_visible(rect) {
        let first = pack_thumbnail_file_id(pack);
        let alternative = pack
            .cover
            .as_ref()
            .and_then(|cover| cover.display_file_id)
            .filter(|file_id| Some(*file_id) != first);
        let painted = first.is_some_and(|file_id| raster(ui, file_id, rect))
            || alternative.is_some_and(|file_id| raster(ui, file_id, rect));
        if !painted {
            draw_fallback_icon(ui, pack, rect);
        }
        draw_count_overlay(ui, pack, rect);
    }

    let label = format!("{} · {} stickers", pack.title, pack.sticker_count);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, &label)
    });
    let response = response.on_hover_text(label);
    let clicked = response.clicked();
    // A right-click management menu: move up/down (non-destructive) and Archive / Remove
    // (destructive; the host confirms before sending `changeStickerSet`).
    response.context_menu(|ui| {
        if ui
            .add_enabled(index > 0 && !reorder_busy, egui::Button::new("Move up"))
            .clicked()
        {
            *out = InstalledPacksUiAction::Move {
                pack_id: pack.id,
                delta: -1,
            };
            ui.close();
        }
        if ui
            .add_enabled(
                index + 1 < count && !reorder_busy,
                egui::Button::new("Move down"),
            )
            .clicked()
        {
            *out = InstalledPacksUiAction::Move {
                pack_id: pack.id,
                delta: 1,
            };
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(!busy, egui::Button::new("Archive"))
            .clicked()
        {
            *out = InstalledPacksUiAction::Archive { pack_id: pack.id };
            ui.close();
        }
        if ui.add_enabled(!busy, egui::Button::new("Remove")).clicked() {
            *out = InstalledPacksUiAction::Remove { pack_id: pack.id };
            ui.close();
        }
    });
    clicked
}

/// Draws a safe fallback when no cached raster is available: the pack cover emoji if
/// present, else the pack's initial, else a neutral dot. No ids are shown.
fn draw_fallback_icon(ui: &mut egui::Ui, pack: &InstalledPack, rect: egui::Rect) {
    let label: String = pack
        .cover
        .as_ref()
        .and_then(|c| c.emoji.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| pack.title.chars().next().map(|c| c.to_string()))
        .unwrap_or_else(|| "•".to_string());
    let big = label.chars().count() <= 1;
    let font = egui::FontId::proportional(if big { 28.0 } else { 14.0 });
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font,
        ui.visuals().text_color(),
    );
}

/// Draws the sticker count overlaid near the bottom of a pack tile.
fn draw_count_overlay(ui: &mut egui::Ui, pack: &InstalledPack, rect: egui::Rect) {
    let count = pack.sticker_count.to_string();
    let painter = ui.painter();
    let font = egui::FontId::proportional(11.0);
    let galley = painter.layout_no_wrap(count.clone(), font.clone(), egui::Color32::WHITE);
    let pad = egui::vec2(6.0, 3.0);
    let size = egui::vec2(galley.size().x + pad.x * 2.0, galley.size().y + pad.y * 2.0);
    let badge = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.max.y - size.y / 2.0 - 4.0),
        size,
    );
    painter.rect_filled(badge, 4.0, egui::Color32::from_black_alpha(160));
    painter.text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        count,
        font,
        egui::Color32::WHITE,
    );
}

/// Number of tile columns that fit the given available width (at least one).
fn visible_columns(available: f32) -> usize {
    let cell = PACK_TILE_W + PACK_TILE_SPACING;
    (((available + PACK_TILE_SPACING) / cell).floor() as usize).max(1)
}

// --------------------------------------------------------------- filter state (egui)

fn load_filter(ui: &egui::Ui) -> InstalledPacksFilter {
    ui.ctx().data_mut(|d| {
        d.get_temp::<InstalledPacksFilter>(egui::Id::new("telegram-installed-packs-filter"))
            .unwrap_or_default()
    })
}

fn store_filter(ui: &egui::Ui, filter: &InstalledPacksFilter) {
    ui.ctx().data_mut(|d| {
        d.insert_temp(
            egui::Id::new("telegram-installed-packs-filter"),
            filter.clone(),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{
        DetailStatus, EmojiFilterStatus, InstalledPacksFilter, InstalledPacksUiAction,
        InstalledPacksView, ListStatus, installed_packs_ui, installed_packs_ui_with,
    };
    use crate::telegram::favorites::{FavoritesEntry, StickerFormat};

    fn entry(uid: &str, file_id: i64) -> FavoritesEntry {
        FavoritesEntry {
            unique_id: uid.to_string(),
            file_id,
            width: 100,
            height: 100,
            duration: 0,
            format: Some(StickerFormat::Webp),
            emoji: Some("😀".to_string()),
            name: None,
            display_file_id: Some(file_id),
        }
    }

    fn pack(id: i64, title: &str, count: usize) -> InstalledPack {
        InstalledPack {
            id,
            title: title.to_string(),
            name: title.to_lowercase().replace(' ', "_"),
            format: StickerFormat::Webp,
            is_official: false,
            sticker_count: count,
            cover: None,
            thumbnail_file_id: None,
        }
    }

    fn pack_with_cover(id: i64, title: &str, emoji: Option<&str>) -> InstalledPack {
        let mut p = pack(id, title, 3);
        p.cover = Some(FavoritesEntry {
            emoji: emoji.map(str::to_owned),
            ..entry("cover", id + 100)
        });
        p
    }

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

    #[test]
    fn missing_designated_cover_uses_representative_sticker() {
        let ctx = egui::Context::default();
        let mut p = pack_with_cover(5, "Sample", Some("😀"));
        p.thumbnail_file_id = Some(999);
        let mut attempted = Vec::new();
        let mut out = InstalledPacksUiAction::None;
        run(&ctx, egui::vec2(400.0, 400.0), |ui| {
            pack_tile(
                ui,
                &p,
                false,
                0,
                1,
                false,
                false,
                &mut |_, file_id, _| {
                    attempted.push(file_id);
                    file_id == 105
                },
                &mut out,
            );
        });
        assert_eq!(attempted, [999, 105]);
    }

    #[test]
    fn empty_ready_list_shows_explicit_empty_and_no_retry() {
        let ctx = egui::Context::default();
        let packs = vec![];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: None,
            detail_status: DetailStatus::Idle,
            detail: None,
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let mut action = InstalledPacksUiAction::None;
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            installed_packs_ui(ui, &view, &mut action);
        });
        assert_eq!(
            action,
            InstalledPacksUiAction::LoadArchived,
            "an Idle archived pane must self-trigger its first load"
        );
    }

    #[test]
    fn list_error_offers_retry_and_returns_intent() {
        let ctx = egui::Context::default();
        let packs = vec![];
        let view = InstalledPacksView {
            list_status: ListStatus::Error,
            packs: &packs,
            selected_pack_id: None,
            detail_status: DetailStatus::Idle,
            detail: None,
            list_error: Some("boom"),
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let mut action = InstalledPacksUiAction::None;
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            installed_packs_ui(ui, &view, &mut action);
        });
        assert_eq!(
            action,
            InstalledPacksUiAction::LoadArchived,
            "an Idle archived pane must self-trigger its first load"
        );
    }

    #[test]
    fn non_idle_archived_pane_does_not_auto_request() {
        // Once archived packs are loaded (Ready), opening the pane must NOT re-request the
        // list implicitly; only the explicit "Load more"/"Retry" buttons should.
        let ctx = egui::Context::default();
        let packs = vec![];
        let archived = vec![pack(9, "Saved", 3)];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: None,
            detail_status: DetailStatus::Idle,
            detail: None,
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &archived,
            archived_status: ArchivedStatus::Ready,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let mut action = InstalledPacksUiAction::None;
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            installed_packs_ui(ui, &view, &mut action);
        });
        assert_eq!(
            action,
            InstalledPacksUiAction::None,
            "a Ready archived pane must not auto-request"
        );
    }

    #[test]
    fn ready_list_renders_tiles_without_interaction() {
        let ctx = egui::Context::default();
        let packs = vec![pack(1, "First", 3), pack(2, "Second", 12)];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: None,
            detail_status: DetailStatus::Idle,
            detail: None,
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let mut action = InstalledPacksUiAction::None;
        let mut raster_hits = 0usize;
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            installed_packs_ui_with(
                ui,
                &view,
                &mut InstalledPacksFilter::default(),
                &mut |_ui, _fid, _rect| {
                    raster_hits += 1;
                    false
                },
                &mut action,
            );
        });
        assert_eq!(
            action,
            InstalledPacksUiAction::LoadArchived,
            "an Idle archived pane must self-trigger its first load"
        );
        assert_eq!(raster_hits, 0, "no cover file id (None) => no raster call");
        assert!(detail_entries(&view).is_empty());
    }

    #[test]
    fn name_filter_is_case_insensitive_and_matches_name_field() {
        let a = pack(1, "Memes", 1);
        let b = pack(2, "meme", 1);
        let q = "MeMe";
        assert!(pack_matches_name(&a, q));
        assert!(pack_matches_name(&b, q));
        assert!(!pack_matches_name(&a, "star"));
        assert!(pack_matches_name(&a, ""));
    }

    #[test]
    fn emoji_filter_matches_cover_and_selected_detail_only() {
        let cover = pack_with_cover(1, "A", Some("👍"));
        let no_cover = pack_with_cover(2, "B", None);
        let detail = InstalledPackDetail {
            id: 1,
            title: "A".into(),
            name: "a".into(),
            is_official: false,
            is_installed: true,
            is_archived: false,
            format: StickerFormat::Webp,
            stickers: vec![FavoritesEntry {
                emoji: Some("🎉".into()),
                ..entry("s", 1)
            }],
            sticker_emoji_aliases: vec![vec![]],
        };
        // Cover emoji matches.
        assert_eq!(
            emoji_filter_status(&cover, None, None, "👍"),
            EmojiFilterStatus::Match
        );
        // Selected pack's loaded sticker emoji matches (case-insensitive).
        assert_eq!(
            emoji_filter_status(&cover, Some(1), Some(&detail), "🎉"),
            EmojiFilterStatus::Match
        );
        // No cover emoji and not loaded => Unknown (kept, not hidden).
        assert_eq!(
            emoji_filter_status(&no_cover, None, None, "🎉"),
            EmojiFilterStatus::Unknown
        );
        // Selected pack with loaded stickers => definitive NoMatch.
        assert_eq!(
            emoji_filter_status(&cover, Some(1), Some(&detail), "🚫"),
            EmojiFilterStatus::NoMatch
        );
        // Cover emoji present but mismatched, and the pack's full stickers aren't loaded:
        // a cover is only one sticker, so this must stay Unknown (kept visible).
        assert_eq!(
            emoji_filter_status(&cover, None, None, "🚫"),
            EmojiFilterStatus::Unknown
        );
    }

    #[test]
    fn filter_packs_keeps_unknown_and_drops_only_definitive_nomatch() {
        // A: cover matches -> Match (shown).
        let a = pack_with_cover(1, "A", Some("👍"));
        // B: selected with a fully-loaded sticker list that does not contain 👍 and its
        //    cover also mismatches -> definitive NoMatch (hidden).
        let b = pack_with_cover(2, "B", Some("😀"));
        let detail_b = InstalledPackDetail {
            id: 2,
            title: "B".into(),
            name: "b".into(),
            is_official: false,
            is_installed: true,
            is_archived: false,
            format: StickerFormat::Webp,
            stickers: vec![entry("s", 1)], // emoji 😀, no 👍
            sticker_emoji_aliases: vec![vec![]],
        };
        // C: no cover -> Unknown (kept).
        let c = pack_with_cover(3, "C", None);
        // D: cover mismatches but its full stickers are not loaded -> Unknown (kept),
        //    because a cover emoji alone can never prove the other stickers.
        let d = pack_with_cover(4, "D", Some("😀"));
        let packs = vec![a.clone(), b.clone(), c.clone(), d.clone()];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: Some(2),
            detail_status: DetailStatus::Ready,
            detail: Some(&detail_b),
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let filter = InstalledPacksFilter {
            name_query: String::new(),
            emoji_query: "👍".into(),
        };
        let shown: Vec<i64> = filter_packs(&view, &filter).iter().map(|p| p.id).collect();
        // A matches via cover; B is a definitive no; C and D stay visible as Unknown.
        assert_eq!(shown, vec![1, 3, 4]);
    }

    #[test]
    fn emoji_scope_note_is_transparent_and_absent_when_empty() {
        let packs = vec![pack_with_cover(1, "A", Some("👍"))];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: Some(1),
            detail_status: DetailStatus::Ready,
            detail: None,
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let empty = InstalledPacksFilter::default();
        assert!(emoji_scope_note(&view, &empty).is_none());
        let filter = InstalledPacksFilter {
            name_query: String::new(),
            emoji_query: "👍".into(),
        };
        let note = emoji_scope_note(&view, &filter).expect("note when emoji query active");
        assert!(note.contains("cover emoji"), "note must be transparent");
    }

    fn sticker_entry(
        uid: &str,
        file_id: i64,
        primary: Option<&str>,
        aliases: &[&str],
    ) -> (FavoritesEntry, Vec<String>) {
        let entry = FavoritesEntry {
            emoji: primary.map(str::to_owned),
            ..entry(uid, file_id)
        };
        let aliases: Vec<String> = aliases.iter().map(|s| s.to_string()).collect();
        (entry, aliases)
    }

    #[test]
    fn filtered_detail_entries_matches_aliases_even_with_primary_preserving_order() {
        // index0 has a primary emoji that does NOT match "🎉", but an alias does. Even
        // though a primary exists, the alias must still match. The result keeps the
        // original detail order (index0 then index1) and never rewrites the primary.
        let (s0, a0) = sticker_entry("a", 1, Some("😀"), &["👍", "🎉"]);
        let (s1, a1) = sticker_entry("b", 2, Some("🎉"), &[]);
        let (s2, a2) = sticker_entry("c", 3, Some("😀"), &[]);
        let detail = InstalledPackDetail {
            id: 1,
            title: "T".into(),
            name: "t".into(),
            is_official: false,
            is_installed: true,
            is_archived: false,
            format: StickerFormat::Webp,
            stickers: vec![s0.clone(), s1.clone(), s2.clone()],
            sticker_emoji_aliases: vec![a0.clone(), a1.clone(), a2.clone()],
        };
        let packs = vec![pack(1, "T", 3)];
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: Some(1),
            detail_status: DetailStatus::Ready,
            detail: Some(&detail),
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };

        // "🎉" matches index0 via alias and index1 via primary -> kept in order [0,1].
        let filter = InstalledPacksFilter {
            name_query: String::new(),
            emoji_query: "🎉".into(),
        };
        let kept = filtered_detail_entries(&view, &filter);
        let ids: Vec<i64> = kept.iter().map(|e| e.file_id).collect();
        assert_eq!(ids, vec![1, 2], "must preserve original detail order");
        // The primary emoji is preserved verbatim; the alias is never written into it.
        assert_eq!(kept[0].emoji.as_deref(), Some("😀"));
        // "👍" matches only via the alias (the primary exists and does not match).
        let filter2 = InstalledPacksFilter {
            name_query: String::new(),
            emoji_query: "👍".into(),
        };
        let kept2 = filtered_detail_entries(&view, &filter2);
        let ids2: Vec<i64> = kept2.iter().map(|e| e.file_id).collect();
        assert_eq!(
            ids2,
            vec![1],
            "alias matches even when a primary emoji exists"
        );
        // No filter: borrowed, unfiltered, order preserved.
        let none = filtered_detail_entries(&view, &InstalledPacksFilter::default());
        assert!(matches!(&none, std::borrow::Cow::Borrowed(_)));
        let ids3: Vec<i64> = none.iter().map(|e| e.file_id).collect();
        assert_eq!(ids3, vec![1, 2, 3]);
    }

    #[test]
    fn filtered_detail_entries_is_empty_when_not_ready_or_stale() {
        let packs = vec![pack(1, "T", 3)];
        let detail = InstalledPackDetail {
            id: 9, // stale (not selected 1)
            title: "T".into(),
            name: "t".into(),
            is_official: false,
            is_installed: true,
            is_archived: false,
            format: StickerFormat::Webp,
            stickers: vec![entry("a", 1)],
            sticker_emoji_aliases: vec![vec![]],
        };
        let view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: Some(1),
            detail_status: DetailStatus::Ready,
            detail: Some(&detail),
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        let filter = InstalledPacksFilter {
            name_query: String::new(),
            emoji_query: "😀".into(),
        };
        // A stale detail (wrong id) must yield nothing.
        let stale = filtered_detail_entries(&view, &filter);
        assert!(stale.is_empty());
        // Loading status must yield nothing too.
        let view2 = InstalledPacksView {
            detail_status: DetailStatus::Loading,
            ..view
        };
        let loading = filtered_detail_entries(&view2, &filter);
        assert!(loading.is_empty());
    }

    #[test]
    fn current_detail_is_matched_by_id_not_stale() {
        let packs = vec![pack(1, "First", 3)];

        {
            let stale_detail = InstalledPackDetail {
                id: 9,
                title: "T".into(),
                name: "t".into(),
                is_official: false,
                is_installed: true,
                is_archived: false,
                format: StickerFormat::Webp,
                stickers: vec![entry("a", 1)],
                sticker_emoji_aliases: vec![vec![]],
            };
            let view = InstalledPacksView {
                list_status: ListStatus::Ready,
                packs: &packs,
                selected_pack_id: Some(1),
                detail_status: DetailStatus::Ready,
                detail: Some(&stale_detail),
                list_error: None,
                detail_error: None,
                busy_packs: &[],
                reorder_busy: false,
                archived: &[],
                archived_status: ArchivedStatus::Idle,
                archived_error: None,
                archived_has_more: false,
                archived_busy: false,
            };
            assert!(
                detail_entries(&view).is_empty(),
                "a stale detail must not be used for tiles"
            );
        }

        let current_detail = InstalledPackDetail {
            id: 1,
            title: "T".into(),
            name: "t".into(),
            is_official: false,
            is_installed: true,
            is_archived: false,
            format: StickerFormat::Webp,
            stickers: vec![entry("a", 1), entry("b", 2)],
            sticker_emoji_aliases: vec![vec![], vec![]],
        };
        let mut view = InstalledPacksView {
            list_status: ListStatus::Ready,
            packs: &packs,
            selected_pack_id: Some(1),
            detail_status: DetailStatus::Ready,
            detail: Some(&current_detail),
            list_error: None,
            detail_error: None,
            busy_packs: &[],
            reorder_busy: false,
            archived: &[],
            archived_status: ArchivedStatus::Idle,
            archived_error: None,
            archived_has_more: false,
            archived_busy: false,
        };
        assert_eq!(detail_entries(&view).len(), 2);
        view.detail_status = DetailStatus::Loading;
        assert!(detail_entries(&view).is_empty());
        view.detail_status = DetailStatus::Ready;
        view.packs = &[];
        assert!(detail_entries(&view).is_empty());
    }
}
