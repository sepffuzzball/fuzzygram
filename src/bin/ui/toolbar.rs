use eframe::egui::{self, Stroke, vec2};

pub enum Icon {
    Settings,
    Media,
}

pub fn icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    enabled: bool,
    selected: bool,
) -> egui::Response {
    let response = ui.add_enabled(
        enabled,
        egui::Button::new("")
            .min_size(vec2(34.0, 30.0))
            .selected(selected),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let c = response.rect.center();
    let painter = ui.painter();
    let stroke = Stroke::new(1.6_f32, ui.style().interact(&response).fg_stroke.color);
    match icon {
        Icon::Settings => {
            let points = (0..32)
                .map(|i| {
                    let angle = i as f32 * std::f32::consts::TAU / 32.0;
                    let radius = if i % 4 == 0 || i % 4 == 3 { 6.4 } else { 8.5 };
                    c + vec2(angle.cos(), angle.sin()) * radius
                })
                .collect();
            painter.add(egui::Shape::closed_line(points, stroke));
            painter.circle_stroke(c, 2.7, stroke);
        }
        Icon::Media => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, vec2(17.0, 14.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    c + vec2(-2.3, -3.6),
                    c + vec2(4.0, 0.0),
                    c + vec2(-2.3, 3.6),
                ],
                stroke.color,
                Stroke::NONE,
            ));
        }
    }
    response.on_hover_text(label)
}

/// Glyphs used by the compact header icon buttons. Every glyph must exist in the
/// bundled fonts (egui defaults plus the Noto emoji fallback); see the test below.
pub mod glyph {
    pub const SAVED: &str = "🔖";
    pub const ARCHIVE: &str = "📦";
    pub const DISCOVER: &str = "🌐";
    pub const SEARCH: &str = "🔍";
    pub const MEMBERS: &str = "👥";
    pub const MEDIA: &str = "🖼";
    pub const MORE: &str = "…";
    pub const SETTINGS: &str = "⚙";
    /// The chat-level "Translate chat" header toggle.
    pub const TRANSLATE: &str = "\u{1F524}";
    #[cfg(test)]
    pub const ALL: [&str; 9] = [
        SAVED, ARCHIVE, DISCOVER, SEARCH, MEMBERS, MEDIA, MORE, SETTINGS, TRANSLATE,
    ];
}

/// The one size every compact glyph button (and glyph menu button) uses.
pub const GLYPH_BUTTON_SIZE: egui::Vec2 = vec2(28.0, 26.0);

fn glyph_widget(glyph: &str, selected: bool) -> egui::Button<'_> {
    egui::Button::new(glyph)
        .min_size(GLYPH_BUTTON_SIZE)
        .corner_radius(super::appearance::control_radius())
        .frame_when_inactive(selected)
        .selected(selected)
}

/// A compact, frameless-until-hovered glyph button with hover text and an
/// accessible label. `selected` shows the toggled-on state.
pub fn glyph_button(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    enabled: bool,
    selected: bool,
) -> egui::Response {
    let response = ui.add_enabled(enabled, glyph_widget(glyph, selected));
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, label)
    });
    response.on_hover_text(label).on_disabled_hover_text(label)
}

/// A glyph button (same size as [`glyph_button`]) that opens a dropdown menu.
pub fn glyph_menu_button<R>(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::Response {
    let (response, _) = egui::containers::menu::MenuButton::from_button(glyph_widget(glyph, false))
        .ui(ui, add_contents);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response.on_hover_text(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_have_separate_right_aligned_targets() {
        let ctx = egui::Context::default();
        let mut positions = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let settings = icon_button(ui, Icon::Settings, "Settings", true, false);
                    let media = icon_button(ui, Icon::Media, "Saved media", true, false);
                    positions = Some((settings.rect, media.rect));
                });
            });
        });
        let (settings, media) = positions.unwrap();
        assert!(settings.left() > media.right());
        assert!(settings.width() >= 34.0 && media.width() >= 34.0);
        assert_eq!(settings.center().y, media.center().y);
    }

    #[test]
    fn header_glyphs_exist_in_bundled_fonts() {
        let ctx = egui::Context::default();
        crate::ui::emoji::install(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                let id = egui::FontId::proportional(14.0);
                for g in glyph::ALL {
                    assert!(fonts.has_glyphs(&id, g), "missing glyph {g:?}");
                }
            });
        });
    }

    #[test]
    fn glyph_buttons_share_one_size() {
        let ctx = egui::Context::default();
        crate::ui::emoji::install(&ctx);
        let mut rects = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for g in glyph::ALL {
                        rects.push(glyph_button(ui, g, "x", true, false).rect);
                    }
                    rects.push(glyph_menu_button(ui, glyph::MORE, "More", |_| ()).rect);
                });
            });
        });
        let first = rects[0].size();
        assert!(first.x >= GLYPH_BUTTON_SIZE.x && first.y >= GLYPH_BUTTON_SIZE.y);
        for r in &rects {
            assert_eq!(r.size(), first);
        }
    }
}
