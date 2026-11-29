//! Pure widgets for local drawer navigation and drop surfaces.

use eframe::egui::{self, Rect, Stroke, StrokeKind, pos2, vec2};

pub fn folder_grid(
    ui: &mut egui::Ui,
    count: usize,
    mut tile: impl FnMut(&mut egui::Ui, usize, f32),
) {
    let available = ui.available_width().max(1.0);
    let gap = ui.spacing().item_spacing.x.max(0.0);
    let columns = (((available + gap) / (112.0 + gap)).floor() as usize).max(1);
    let width = (available - (columns - 1) as f32 * gap) / columns as f32;
    for start in (0..count).step_by(columns) {
        ui.horizontal(|ui| {
            for index in start..start.saturating_add(columns).min(count) {
                ui.push_id(index, |ui| tile(ui, index, width));
            }
        });
    }
}

pub fn folder_tile(ui: &mut egui::Ui, title: &str, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 65.0), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title));
    let visuals = ui.style().interact(&response);
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        8.0,
        visuals.weak_bg_fill,
        visuals.bg_stroke,
        StrokeKind::Inside,
    );
    let c = pos2(rect.center().x, rect.top() + 24.0);
    let stroke = Stroke::new(1.7_f32, visuals.fg_stroke.color);
    painter.add(egui::Shape::closed_line(
        [
            (-15.0, 10.0),
            (-15.0, -10.0),
            (-3.0, -10.0),
            (1.0, -6.0),
            (15.0, -6.0),
            (15.0, 10.0),
        ]
        .map(|(x, y)| c + vec2(x, y))
        .to_vec(),
        stroke,
    ));
    let label = ui.painter().layout_job({
        let mut job = egui::text::LayoutJob::simple_singleline(
            title.to_owned(),
            egui::TextStyle::Body.resolve(ui.style()),
            stroke.color,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width((width - 12.0).max(1.0));
        job
    });
    painter.galley(
        pos2(rect.center().x - label.size().x * 0.5, rect.top() + 42.0),
        label,
        stroke.color,
    );
    response.on_hover_text(title)
}

/// The caller attaches the same primary-only typed drop validation as a folder.
pub fn root_drop_tile(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width().max(1.0), 56.0),
        egui::Sense::hover(),
    );
    let hovered = response.contains_pointer();
    let visuals = if hovered {
        &ui.visuals().widgets.hovered
    } else {
        &ui.visuals().widgets.inactive
    };
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        8.0,
        visuals.weak_bg_fill,
        visuals.bg_stroke,
        StrokeKind::Inside,
    );
    let c = rect.center();
    let stroke = Stroke::new(1.8_f32, visuals.fg_stroke.color);
    let tray = Rect::from_center_size(c + vec2(0.0, 5.0), vec2(26.0, 14.0));
    painter.line_segment([tray.left_top(), tray.left_bottom()], stroke);
    painter.line_segment([tray.left_bottom(), tray.right_bottom()], stroke);
    painter.line_segment([tray.right_bottom(), tray.right_top()], stroke);
    painter.line_segment([c + vec2(0.0, -14.0), c + vec2(0.0, 3.0)], stroke);
    painter.line_segment([c + vec2(-5.0, -2.0), c + vec2(0.0, 3.0)], stroke);
    painter.line_segment([c + vec2(0.0, 3.0), c + vec2(5.0, -2.0)], stroke);
    response.on_hover_text(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_folders_and_reserves_a_large_drop_target() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(276.0, 400.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(260.0);
                let drop = root_drop_tile(ui, "Save to GIF root");
                let mut tiles = Vec::new();
                folder_grid(ui, 3, |ui, i, width| {
                    tiles.push(folder_tile(ui, &i.to_string(), width).rect)
                });
                assert!(drop.rect.height() >= 56.0);
                assert_eq!(tiles[0].top(), tiles[1].top());
                assert!(tiles[2].top() >= tiles[0].bottom());
            });
        });
    }
}
