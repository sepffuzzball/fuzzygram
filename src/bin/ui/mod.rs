//! Drag-and-drop UI support for the fuzzygram prototype.
//!
//! This module owns the typed drag payload, the drop-target model, drop
//! validation/dispatch, the sample-chat media set, and the drop-zone widget.
//! It deliberately contains no application state; the `fuzzygram` binary calls
//! into it. Keeping this here separates the new DnD surface from the pre-existing
//! catalog-management UI so the binary stays maintainable.

use std::sync::Arc;

use eframe::egui;
use fuzzygram::{AnimationRef, Catalog, FolderId, FolderKind, StickerRef};

/// App window/tray icon rendering with unread badge.
pub mod app_icon;
/// Appearance preferences: density, bubble shape/width, font size/family, wallpaper choice.
pub mod appearance;
pub mod emoji;
/// System font discovery and font installation.
pub mod fonts;
/// Icon export for packaging: writes the app icon at each size and an ICO file.
pub mod icon_export;
/// Linux Unity LauncherEntry taskbar/dock unread badge (D-Bus signal).
pub mod launcher_badge;
pub mod media_folders;
pub mod theme;
pub mod toolbar;
/// Linux system tray icon (StatusNotifierItem).
pub mod tray;
/// Wallpaper presets, user images and painting.
pub mod wallpaper;

/// The typed drag payload. Only single items can be dragged: an animation (GIF)
/// or an individual sticker ref. Packs are not draggable.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DragPayload {
    Gif(AnimationRef),
    Sticker(StickerRef),
}

/// A location a media item can be dropped onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTarget {
    GifRoot,
    StickerRoot,
    Folder(FolderId),
}

/// The media kind a payload represents.
#[must_use]
pub fn payload_kind(payload: &DragPayload) -> FolderKind {
    match payload {
        DragPayload::Gif(_) => FolderKind::Gif,
        DragPayload::Sticker(_) => FolderKind::Sticker,
    }
}

/// The media kind a drop target represents.
pub fn target_kind(cat: &Catalog, target: DropTarget) -> Result<FolderKind, String> {
    match target {
        DropTarget::GifRoot => Ok(FolderKind::Gif),
        DropTarget::StickerRoot => Ok(FolderKind::Sticker),
        DropTarget::Folder(id) => {
            let folder = cat.folder(id).map_err(|e| e.to_string())?;
            Ok(folder.kind)
        }
    }
}

/// Whether a payload can legally be dropped on a target (same media kind).
#[must_use]
pub fn can_accept(cat: &Catalog, payload: &DragPayload, target: DropTarget) -> bool {
    match target_kind(cat, target) {
        Ok(kind) => payload_kind(payload) == kind,
        Err(_) => false,
    }
}

/// Validate and apply a drop. Wrong-kind targets return `Err` and write nothing;
/// valid drops are idempotent (membership is only ever added, never removed).
pub fn dispatch_drop(
    cat: &Catalog,
    payload: &DragPayload,
    target: DropTarget,
) -> Result<(), String> {
    match (payload, target) {
        (DragPayload::Gif(anim), DropTarget::GifRoot) => {
            cat.save_gif(anim).map_err(|e| e.to_string())
        }
        (DragPayload::Gif(anim), DropTarget::Folder(id)) => {
            let kind = cat.folder(id).map_err(|e| e.to_string())?.kind;
            if kind != FolderKind::Gif {
                return Err(format!(
                    "GIF can't be stored in a {} folder",
                    kind_label(kind)
                ));
            }
            cat.file_gif(id, anim).map_err(|e| e.to_string())
        }
        (DragPayload::Sticker(ref_), DropTarget::StickerRoot) => {
            cat.save_sticker(ref_).map_err(|e| e.to_string())
        }
        (DragPayload::Sticker(ref_), DropTarget::Folder(id)) => {
            let kind = cat.folder(id).map_err(|e| e.to_string())?.kind;
            if kind != FolderKind::Sticker {
                return Err(format!(
                    "sticker can't be stored in a {} folder",
                    kind_label(kind)
                ));
            }
            cat.file_sticker_to_folder(id, ref_)
                .map_err(|e| e.to_string())
        }
        (DragPayload::Gif(_), DropTarget::StickerRoot) => {
            Err("GIF can't be stored at the sticker root".to_string())
        }
        (DragPayload::Sticker(_), DropTarget::GifRoot) => {
            Err("sticker can't be stored at the GIF root".to_string())
        }
    }
}

fn kind_label(kind: FolderKind) -> &'static str {
    match kind {
        FolderKind::Gif => "GIF",
        FolderKind::Sticker => "sticker",
    }
}

/// A sample media tile shown in the offline "sample chat".
#[derive(Clone)]
pub struct SampleTile {
    pub label: &'static str,
    pub payload: DragPayload,
}

/// The fixed set of sample chat/reference tiles. These are demonstration media
/// only; they are not claimed to be live Telegram content, and they carry the
/// `demo://` prefix so they are visibly identifiable as sample keys.
pub fn sample_tiles() -> &'static [SampleTile] {
    static TILES: std::sync::OnceLock<Vec<SampleTile>> = std::sync::OnceLock::new();
    TILES.get_or_init(|| {
        let gif = |s| AnimationRef::new(s).expect("sample gif");
        let stk = |s| StickerRef::new(s).expect("sample sticker");
        vec![
            SampleTile {
                label: "GIF — pikachu",
                payload: DragPayload::Gif(gif("demo://gif/pikachu")),
            },
            SampleTile {
                label: "GIF — tableflip",
                payload: DragPayload::Gif(gif("demo://gif/tableflip")),
            },
            SampleTile {
                label: "GIF — party",
                payload: DragPayload::Gif(gif("demo://gif/party")),
            },
            SampleTile {
                label: "Sticker — pikachu",
                payload: DragPayload::Sticker(stk("demo://sticker/pikachu")),
            },
            SampleTile {
                label: "Sticker — eevee",
                payload: DragPayload::Sticker(stk("demo://sticker/eevee")),
            },
            SampleTile {
                label: "Sticker — bulbasaur",
                payload: DragPayload::Sticker(stk("demo://sticker/bulbasaur")),
            },
            SampleTile {
                label: "Sticker — raichu",
                payload: DragPayload::Sticker(stk("demo://sticker/raichu")),
            },
        ]
    })
}

/// Renders a drop zone and returns the payload released onto it this frame, if
/// any. The zone shows a green "drop here" or a red "wrong kind" while a drag is
/// hovering, and never writes to the catalog itself.
pub fn drop_zone_ui(
    ui: &mut egui::Ui,
    label: &str,
    cat: &Catalog,
    target: DropTarget,
) -> Option<Arc<DragPayload>> {
    let size = egui::vec2(ui.available_width(), 34.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let hovering = response.dnd_hover_payload::<DragPayload>();
    let released = primary_drop(&response);

    let (fill, stroke, note) = match &hovering {
        Some(payload) if can_accept(cat, payload, target) => (
            egui::Color32::from_rgb(40, 90, 50),
            egui::Color32::from_rgb(90, 200, 110),
            "✓ drop here",
        ),
        Some(_) => (
            egui::Color32::from_rgb(110, 50, 50),
            egui::Color32::from_rgb(220, 90, 90),
            "✗ wrong kind",
        ),
        None => (ui.visuals().extreme_bg_color, egui::Color32::GRAY, label),
    };

    ui.painter().rect_filled(rect, 4.0, fill);
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        note,
        egui::FontId::proportional(14.0),
        ui.visuals().text_color(),
    );
    released
}

/// Commit only on primary release, even if egui ends the drag on another button.
pub fn primary_drop(response: &egui::Response) -> Option<Arc<DragPayload>> {
    if response.ctx.input(|i| i.pointer.primary_released()) {
        response.dnd_release_payload::<DragPayload>()
    } else {
        None
    }
}

/// A draggable, right-clickable media tile label.
///
/// Uses an explicit `Sense::click_and_drag` so one response supports both primary
/// drag (setting the typed egui drag payload) and a secondary-click context menu.
/// (`Response::context_menu` relies on `secondary_clicked`, which needs click
/// sense; `Ui::dnd_drag_source` only senses drags and would break it.) The id is
/// made stable with `push_id`. Keep action buttons *outside* this label so they
/// never intercept the drag.
pub fn draggable_label_ui(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    text: &str,
    payload: DragPayload,
) -> egui::Response {
    ui.push_id(id_salt, |ui| {
        let label = egui::Label::new(egui::RichText::new(text).monospace())
            .sense(egui::Sense::click_and_drag());
        let response = ui.add(label);
        // Only the primary button drives drag-and-drop.
        if response.drag_started_by(egui::PointerButton::Primary) {
            response.dnd_set_drag_payload(payload);
        }
        response
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> AnimationRef {
        AnimationRef::new("demo://gif/test").unwrap()
    }

    fn s() -> StickerRef {
        StickerRef::new("demo://sticker/test").unwrap()
    }

    #[test]
    fn payload_kind_reflects_item_kind() {
        assert_eq!(payload_kind(&DragPayload::Gif(g())), FolderKind::Gif);
        assert_eq!(
            payload_kind(&DragPayload::Sticker(s())),
            FolderKind::Sticker
        );
    }

    #[test]
    fn can_accept_matches_target_kind() {
        let cat = Catalog::open_in_memory().unwrap();
        let gif_folder = cat.create_folder(FolderKind::Gif, "M", None).unwrap();
        let sticker_folder = cat.create_folder(FolderKind::Sticker, "S", None).unwrap();

        assert!(can_accept(
            &cat,
            &DragPayload::Gif(g()),
            DropTarget::GifRoot
        ));
        assert!(!can_accept(
            &cat,
            &DragPayload::Gif(g()),
            DropTarget::StickerRoot
        ));
        assert!(can_accept(
            &cat,
            &DragPayload::Sticker(s()),
            DropTarget::Folder(sticker_folder)
        ));
        assert!(!can_accept(
            &cat,
            &DragPayload::Sticker(s()),
            DropTarget::Folder(gif_folder)
        ));
    }

    #[test]
    fn dispatch_rejects_wrong_kind_without_writes() {
        let cat = Catalog::open_in_memory().unwrap();
        let gif_folder = cat.create_folder(FolderKind::Gif, "M", None).unwrap();
        let sticker_folder = cat.create_folder(FolderKind::Sticker, "S", None).unwrap();

        assert!(dispatch_drop(&cat, &DragPayload::Gif(g()), DropTarget::StickerRoot).is_err());
        assert!(
            dispatch_drop(
                &cat,
                &DragPayload::Gif(g()),
                DropTarget::Folder(sticker_folder)
            )
            .is_err()
        );
        assert_eq!(cat.gifs_in_root().unwrap().len(), 0);
        assert_eq!(cat.stickers_in_folder(sticker_folder).unwrap().len(), 0);

        assert!(dispatch_drop(&cat, &DragPayload::Sticker(s()), DropTarget::GifRoot).is_err());
        assert!(
            dispatch_drop(
                &cat,
                &DragPayload::Sticker(s()),
                DropTarget::Folder(gif_folder)
            )
            .is_err()
        );
        assert_eq!(cat.stickers_in_root().unwrap().len(), 0);
    }

    #[test]
    fn dispatch_valid_writes_membership_idempotently() {
        let cat = Catalog::open_in_memory().unwrap();
        let gif_folder = cat.create_folder(FolderKind::Gif, "M", None).unwrap();
        let sticker_folder = cat.create_folder(FolderKind::Sticker, "S", None).unwrap();

        for _ in 0..2 {
            dispatch_drop(&cat, &DragPayload::Gif(g()), DropTarget::GifRoot).unwrap();
            dispatch_drop(&cat, &DragPayload::Gif(g()), DropTarget::Folder(gif_folder)).unwrap();
            dispatch_drop(&cat, &DragPayload::Sticker(s()), DropTarget::StickerRoot).unwrap();
            dispatch_drop(
                &cat,
                &DragPayload::Sticker(s()),
                DropTarget::Folder(sticker_folder),
            )
            .unwrap();
        }
        assert_eq!(cat.gifs_in_root().unwrap().len(), 1);
        assert_eq!(cat.gifs_in_folder(gif_folder).unwrap().len(), 1);
        assert_eq!(cat.stickers_in_root().unwrap().len(), 1);
        assert_eq!(cat.stickers_in_folder(sticker_folder).unwrap().len(), 1);
    }

    // ---- dependency-free RawInput pointer smoke (egui headless frames) ---------
    mod smoke {
        use super::*;
        use std::cell::RefCell;

        struct Sim {
            ctx: egui::Context,
            time: f64,
        }

        impl Sim {
            fn new() -> Self {
                Self {
                    ctx: egui::Context::default(),
                    time: 0.0,
                }
            }

            fn frame<F: Fn(&egui::Context)>(&mut self, events: Vec<egui::Event>, f: F) {
                self.time += 1.0 / 60.0;
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(800.0, 600.0),
                    )),
                    time: Some(self.time),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                };
                let _ = self.ctx.run(raw, f);
            }
        }

        fn move_to(pos: egui::Pos2) -> egui::Event {
            egui::Event::PointerMoved(pos)
        }

        fn press(pos: egui::Pos2, button: egui::PointerButton) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }
        }

        fn release(pos: egui::Pos2, button: egui::PointerButton) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }
        }

        #[test]
        fn primary_drag_onto_matching_root_adds_membership_once() {
            let cat = Catalog::open_in_memory().unwrap();
            let mut sim = Sim::new();
            let src = RefCell::new(None::<egui::Rect>);
            let zone = RefCell::new(None::<egui::Pos2>);
            let anim = AnimationRef::new("demo://gif/drag").unwrap();
            let payload = DragPayload::Gif(anim.clone());

            let render = |ctx: &egui::Context| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = draggable_label_ui(ui, "src", anim.as_str(), payload.clone());
                    *src.borrow_mut() = Some(resp.rect);
                    // The zone is full-width directly beneath the label; approximate
                    // its center from the label geometry (drop zone can't report it).
                    *zone.borrow_mut() = Some(egui::pos2(400.0, resp.rect.bottom() + 17.0));
                    // Dispatch any drop to the catalog, mirroring what the app does.
                    if let Some(dropped) = drop_zone_ui(ui, "drop", &cat, DropTarget::GifRoot) {
                        dispatch_drop(&cat, &dropped, DropTarget::GifRoot).unwrap();
                    }
                });
            };

            sim.frame(vec![], render);
            let src_center = src.borrow().unwrap().center();
            let zone_pt = zone.borrow().unwrap();

            // Primary-drag the label to the matching GIF root zone and release.
            sim.frame(vec![move_to(src_center)], render);
            sim.frame(
                vec![press(src_center, egui::PointerButton::Primary)],
                render,
            );
            sim.frame(vec![move_to(zone_pt)], render);
            sim.frame(vec![move_to(zone_pt)], render);
            sim.frame(vec![release(zone_pt, egui::PointerButton::Primary)], render);

            // Membership is added exactly once.
            assert_eq!(cat.gifs_in_root().unwrap().len(), 1);

            // A bare release (nothing dragging) must not double-apply.
            sim.frame(vec![release(zone_pt, egui::PointerButton::Primary)], render);
            assert_eq!(cat.gifs_in_root().unwrap().len(), 1);
        }

        #[test]
        fn secondary_click_opens_menu_and_save_persists_root() {
            let cat = Catalog::open_in_memory().unwrap();
            let mut sim = Sim::new();
            let src = RefCell::new(None::<egui::Rect>);
            let item_rect = RefCell::new(None::<egui::Rect>);
            let anim = AnimationRef::new("demo://gif/menu").unwrap();
            let payload = DragPayload::Gif(anim.clone());

            let render = |ctx: &egui::Context| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = draggable_label_ui(ui, "menu", anim.as_str(), payload.clone());
                    *src.borrow_mut() = Some(resp.rect);
                    resp.context_menu(|ui| {
                        let button = ui.button("Save to GIF root");
                        *item_rect.borrow_mut() = Some(button.rect);
                        if button.clicked() {
                            cat.save_gif(&anim).unwrap();
                        }
                    });
                });
            };

            sim.frame(vec![], render);
            let src_center = src.borrow().unwrap().center();

            // Secondary click opens the context menu.
            sim.frame(vec![move_to(src_center)], render);
            sim.frame(
                vec![press(src_center, egui::PointerButton::Secondary)],
                render,
            );
            sim.frame(
                vec![release(src_center, egui::PointerButton::Secondary)],
                render,
            );
            sim.frame(vec![], render); // allow the menu to render its item
            assert!(
                item_rect.borrow().is_some(),
                "context menu should be open after a secondary click"
            );
            let item_center = item_rect.borrow().unwrap().center();

            // Clicking the menu item persists to the catalog root.
            sim.frame(vec![move_to(item_center)], render);
            sim.frame(
                vec![press(item_center, egui::PointerButton::Primary)],
                render,
            );
            sim.frame(
                vec![release(item_center, egui::PointerButton::Primary)],
                render,
            );
            assert_eq!(cat.gifs_in_root().unwrap().len(), 1);
        }
    }
}
