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
}
