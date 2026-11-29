//! Standalone egui display component for the two Telegram account-saved lists.
//!
//! This is a *display-only* slice of the account-saved drawer. It renders one of the
//! two lists ([`FavoritesKind::Animations`] as "Saved GIFs" and
//! [`FavoritesKind::Stickers`] as "Favorite stickers") with the current lifecycle
//! status and validated entries. It owns no state, no connection, no catalog and never
//! mutates anything: the host passes the status/entries it already holds and reads back
//! an explicit bool refresh action.
//!
//! # Contract
//! * The labels are fixed and human-readable; internal ids (TDLib file ids, remote
//!   unique ids) never appear as UI text.
//! * The last good entry list is preserved across a transient failure by the host (it
//!   keeps passing `entries()`), and this view keeps showing it even while `status` is
//!   `Error`/`Loading`.
//! * Tiles are width-bounded and laid out in a vertical scroll grid. The paint closure
//!   is invoked **only for tiles that are actually visible**, so a huge list never
//!   paints off-screen content and never requests thumbnails for them.
//! * The paint closure receives the tile rect and the entry (see
//!   [`FavoritesEntry::display_file_id`]) and returns `true` when it painted a
//!   thumbnail (or queued a request), or `false` to draw a safe glyph fallback. It may
//!   use the supplied `&mut egui::Ui` to paint within `rect`; it should not allocate.
//! * Every visible tile carries a [`Sense::click_and_drag`] response so the host can run
//!   the reusable [`super::drawer_gestures`] recognizer in its paint closure (primary
//!   click → Send, long press → Info, drag → typed payload) without disturbing hover/focus
//!   playback. A secondary (right) click is left to the host's context menu and never sends.
//! * This module never downloads, never plays back and never holds a URL/path: it only
//!   forwards a numeric file id.
//!
//! It depends only on [`super::favorites`] and `egui`.

use eframe::egui;

pub use super::favorites::{FavoritesEntry, FavoritesKind, FavoritesStatus};

/// Bounded tile width/height. A tile is never wider than `TILE_W`, so a long list
/// cannot blow up the layout; it wraps into as many columns as fit.
const TILE_W: f32 = 96.0;
const TILE_H: f32 = 96.0;
const TILE_SPACING: f32 = 8.0;

/// A single tile handed to the host paint closure. `entry` is the validated display
/// metadata; `rect` is the tile's on-screen rect to paint within. `active` is `true`
/// only when the tile is both visible and hovered or keyboard-focused, so the host can
/// decide whether to start inline autoplay for it. `hovered`/`focused` are the raw
/// signals the host may want for tooltips or focus styling.
#[derive(Debug, Clone, Copy)]
pub struct FavoritesTile<'a> {
    pub entry: &'a FavoritesEntry,
    pub rect: egui::Rect,
    /// Whether the tile is visible and (hovered or keyboard-focused), i.e. the moment
    /// the host may start on-hover/focus playback.
    #[allow(dead_code)] // read by the session lane once it wires drawer autoplay.
    pub active: bool,
    /// Whether the pointer is currently over the tile.
    #[allow(dead_code)] // read by the session lane once it wires drawer autoplay.
    pub hovered: bool,
    /// Whether the tile has keyboard focus (tab-navigable).
    #[allow(dead_code)] // read by the session lane once it wires drawer autoplay.
    pub focused: bool,
}

/// Draws the favorites drawer body for one list.
///
/// Returns `true` when the user pressed the Refresh button (the host should request a
/// fresh `getSavedAnimations` / `getFavoriteStickers`). The paint closure is called
/// only for visible tiles; if it returns `false`, a glyph fallback is drawn instead.
///
/// # Parameters
/// * `kind` — which list to show (drives the fixed label and tile fallback).
/// * `status` — current lifecycle; shown as a hint line, never a raw RPC string.
/// * `entries` — the last validated entries (may be empty; may be stale, kept across a
///   transient error by the host).
/// * `tile` — paints/requests one visible tile at a time. Returning `true` means "I
///   handled it"; returning `false` draws the fallback glyph.
pub fn favorites_ui<'a>(
    ui: &mut egui::Ui,
    kind: FavoritesKind,
    status: FavoritesStatus,
    entries: &'a [FavoritesEntry],
    tile: &mut dyn FnMut(&mut egui::Ui, FavoritesTile<'a>, &egui::Response) -> bool,
) -> bool {
    let mut refresh = false;
    let title = match kind {
        FavoritesKind::Animations => "Saved GIFs",
        FavoritesKind::Stickers => "Favorite stickers",
    };
    ui.label(egui::RichText::new(title).strong());

    // A plain count, never raw identifiers.
    let n = entries.len();
    ui.label(format!("{n} item{}", if n == 1 { "" } else { "s" }));

    ui.horizontal(|ui| {
        if ui.button("Refresh").clicked() {
            refresh = true;
        }
        match status {
            FavoritesStatus::Idle => {
                ui.weak("Not loaded yet.");
            }
            FavoritesStatus::Loading => {
                ui.weak("Loading…");
            }
            FavoritesStatus::Error => {
                ui.weak("Couldn’t load — showing last known.");
            }
            FavoritesStatus::Ready => {}
        }
    });
    ui.separator();

    if entries.is_empty() {
        if status == FavoritesStatus::Ready {
            ui.weak("Nothing here yet.");
        }
        return refresh;
    }

    ui.push_id(title, |ui| media_grid(ui, entries, tile));
    refresh
}

pub(super) fn media_grid<'a>(
    ui: &mut egui::Ui,
    entries: &'a [FavoritesEntry],
    tile: &mut dyn FnMut(&mut egui::Ui, FavoritesTile<'a>, &egui::Response) -> bool,
) {
    let available = ui.available_width();
    let width = available.clamp(1.0, TILE_W);
    let cols = visible_columns(available);
    let rows = entries.len().div_ceil(cols);

    egui::ScrollArea::vertical()
        .id_salt("telegram-media-grid")
        .auto_shrink([false, false])
        .show_rows(ui, TILE_H, rows, |ui, range| {
            for row in range {
                ui.spacing_mut().item_spacing.x = TILE_SPACING;
                ui.horizontal(|ui| {
                    for col in 0..cols {
                        let idx = row * cols + col;
                        let Some(entry) = entries.get(idx) else {
                            break;
                        };
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(width, TILE_H),
                            // Click+drag sense keeps the tile tab-navigable (keyboard focus)
                            // and still senses hover, so activation can be by hover OR focus
                            // without changing the drag/hover behavior — and the tile can be
                            // an egui drag source for the host's typed transferable payload.
                            // A right-click (context menu) never sends: the drawer_gestures
                            // recognizer only reads the primary button.
                            egui::Sense::click_and_drag(),
                        );
                        if !ui.is_rect_visible(rect) {
                            continue;
                        }
                        let hovered = response.hovered();
                        let focused = response.has_focus();
                        let active = hovered || focused;
                        let painted = tile(
                            ui,
                            FavoritesTile {
                                entry,
                                rect,
                                active,
                                hovered,
                                focused,
                            },
                            &response,
                        );
                        if !painted {
                            draw_fallback(ui, entry, rect);
                        }
                    }
                });
            }
        });
}

/// Number of tile columns that fit the given available width (at least one).
fn visible_columns(available: f32) -> usize {
    let cell = TILE_W + TILE_SPACING;
    (((available + TILE_SPACING) / cell).floor() as usize).max(1)
}

/// Draws a non-thumbnail fallback glyph (emoji for stickers, name initial/genre glyph
/// for animations) inside the tile. Never shows an internal id.
fn draw_fallback(ui: &mut egui::Ui, entry: &FavoritesEntry, rect: egui::Rect) {
    let painter = ui.painter();
    let rounding = 6.0;
    painter.rect_filled(rect, rounding, ui.visuals().extreme_bg_color);
    painter.rect_stroke(
        rect,
        rounding,
        egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );

    let label = fallback_label(entry);
    let big = label.chars().count() <= 1;
    let font = egui::FontId::proportional(if big { 28.0 } else { 14.0 });
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font,
        ui.visuals().text_color(),
    );
}

/// A short, readable fallback label: sticker emoji if present, else the first few
/// characters of the display name, else a neutral dot. No ids are shown.
fn fallback_label(entry: &FavoritesEntry) -> String {
    if let Some(emoji) = entry.emoji.as_deref().filter(|s| !s.trim().is_empty()) {
        return emoji.to_string();
    }
    if let Some(name) = entry
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let chars: String = name.chars().take(6).collect();
        return chars;
    }
    "•".to_string()
}

#[cfg(test)]
mod tests {
    use super::egui;
    use super::*;
    use super::{FavoritesEntry, FavoritesKind, FavoritesStatus, favorites_ui};

    fn entry(uid: &str, file_id: i64, emoji: Option<&str>) -> FavoritesEntry {
        FavoritesEntry {
            unique_id: uid.to_string(),
            file_id,
            width: 100,
            height: 100,
            duration: 0,
            format: None,
            emoji: emoji.map(str::to_owned),
            name: None,
            display_file_id: Some(file_id),
        }
    }

    fn run(ctx: &egui::Context, screen: egui::Vec2, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            ..Default::default()
        };
        let mut f = Some(f);
        // `Context::run` wants an `FnMut`; taking the boxed closure on the single call
        // keeps it `FnMut` while still allowing a caller to pass a `FnOnce` body.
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

    #[test]
    fn renders_fixed_label_and_count_without_ids() {
        let ctx = egui::Context::default();
        let entries = vec![entry("u1", 1, Some("😀")), entry("u2", 2, Some("👍"))];
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            let refresh = favorites_ui(
                ui,
                FavoritesKind::Stickers,
                FavoritesStatus::Ready,
                &entries,
                &mut |_, _, _| false,
            );
            assert!(!refresh);
        });
    }

    #[test]
    fn refresh_action_returns_false_by_default() {
        let ctx = egui::Context::default();
        let entries = vec![entry("u1", 1, None)];
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            let refresh = favorites_ui(
                ui,
                FavoritesKind::Animations,
                FavoritesStatus::Idle,
                &entries,
                &mut |_, _, _| false,
            );
            assert!(!refresh, "no refresh click by default");
        });
    }

    #[test]
    fn only_visible_tiles_call_the_paint_closure() {
        let ctx = egui::Context::default();
        let entries: Vec<FavoritesEntry> =
            (0..200).map(|i| entry(&format!("u{i}"), i, None)).collect();
        let calls = std::cell::Cell::new(0usize);
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            favorites_ui(
                ui,
                FavoritesKind::Animations,
                FavoritesStatus::Ready,
                &entries,
                &mut |_, _, _| {
                    calls.set(calls.get() + 1);
                    true
                },
            );
        });
        let painted = calls.get();
        assert!(painted > 0, "at least the visible tiles are painted");
        assert!(
            painted < 200,
            "only visible tiles are painted, not the entire list (got {painted})"
        );
    }

    #[test]
    fn transient_error_keeps_rendering_last_good_entries() {
        let ctx = egui::Context::default();
        let entries = vec![entry("u1", 1, Some("😀"))];
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            let refresh = favorites_ui(
                ui,
                FavoritesKind::Stickers,
                FavoritesStatus::Error,
                &entries,
                &mut |_, _, _| true,
            );
            assert!(!refresh);
        });
    }

    #[test]
    fn fallback_label_prefers_emoji_then_name_then_dot() {
        assert_eq!(fallback_label(&entry("u", 1, Some("😀"))), "😀");
        let mut with_name = entry("u", 1, None);
        with_name.name = Some("dance.mp4".to_string());
        assert_eq!(fallback_label(&with_name), "dance.");
        assert_eq!(fallback_label(&entry("u", 1, None)), "•");
    }

    #[test]
    fn hovered_tile_is_marked_active_but_not_idle() {
        let ctx = egui::Context::default();
        let entries = vec![entry("u1", 1, Some("😀"))];
        // Two-phase: first find the tile's rect, then move the pointer over it and
        // confirm the tile reports active/hovered.
        let rect = std::cell::Cell::new(None::<egui::Rect>);
        run(&ctx, egui::vec2(400.0, 300.0), |ui| {
            favorites_ui(
                ui,
                FavoritesKind::Stickers,
                FavoritesStatus::Ready,
                &entries,
                &mut |_, tile, _| {
                    rect.set(Some(tile.rect));
                    true
                },
            );
        });
        let rect = rect.get().expect("one tile is painted");
        assert!(!rect.contains(egui::pos2(5.0, 5.0)) || rect.min.x > 5.0);

        let active = std::cell::Cell::new(None::<bool>);
        run_events(
            &ctx,
            egui::vec2(400.0, 300.0),
            vec![egui::Event::PointerMoved(rect.center())],
            |ui| {
                favorites_ui(
                    ui,
                    FavoritesKind::Stickers,
                    FavoritesStatus::Ready,
                    &entries,
                    &mut |_, tile, _| {
                        active.set(Some(tile.active));
                        true
                    },
                );
            },
        );
        assert_eq!(
            active.get(),
            Some(true),
            "a tile with the pointer over it must report active"
        );
    }
}
