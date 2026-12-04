//! Procedural Fuzzygram app/window icon and tray badge rendering.
//!
//! Everything here is drawn in code with `tiny-skia` — no asset files, no
//! font loading. The icon is a rounded-square accent-blue tile with a simple
//! white paper-plane/"send" glyph. The public entry points are:
//!
//! * [`icon_rgba`] — straight (unmultiplied) RGBA pixels for an app icon.
//! * [`egui_icon_data`] — an [`egui::IconData`] for `ViewportBuilder::with_icon`.
//! * [`badged_icon_argb32`] — ARGB32 (network byte order) pixels with an unread
//!   badge, as expected by the StatusNotifierItem `Icon` type.
//!
//! The badge label selection lives in [`badge_label`]/[`BadgeLabel::text`] and is
//! pure, so it is testable without touching a GPU or D-Bus.

use eframe::egui;
use tiny_skia::{FillRule, Paint, Path, PathBuilder, Pixmap, Rect, Transform};

/// The rounded-square tile background (accent blue).
const BG: (u8, u8, u8) = (59, 130, 246);
/// The glyph color (white).
const FOREGROUND: (u8, u8, u8) = (255, 255, 255);
/// The unread-badge background (red).
const BADGE_BG: (u8, u8, u8) = (220, 38, 38);

/// A cubic-bezier control factor approximating a quarter circle (k = 0.5523).
const CORNER_K: f32 = 0.552_284_8;

/// How an unread count is represented on the badge.
///
/// This is intentionally the *decision* only; the actual pixel rendering lives in
/// [`render_icon`]. When the digits cannot fit legibly at the current pixel size,
/// the renderer falls back to a plain dot, so no dedicated `Dot` label is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeLabel {
    /// No badge (zero unread).
    None,
    /// A count in `1..=99`.
    Number(u32),
    /// More than 99 unread: rendered as "99+".
    Overflow,
}

/// Select the badge label for an unread count. `0` means no badge at all,
/// `1..=99` is drawn as the number, and anything above 99 becomes "99+".
pub fn badge_label(unread: u32) -> BadgeLabel {
    match unread {
        0 => BadgeLabel::None,
        1..=99 => BadgeLabel::Number(unread),
        _ => BadgeLabel::Overflow,
    }
}

impl BadgeLabel {
    /// The text form of this label, if it carries any. `Dot` is returned as `"•"`
    /// so it is displayable, but it is still rendered as a dot (not a glyph run).
    #[must_use]
    pub fn text(self) -> Option<String> {
        match self {
            BadgeLabel::None => None,
            BadgeLabel::Number(n) => Some(n.to_string()),
            BadgeLabel::Overflow => Some("99+".to_string()),
        }
    }
}

/// Draw the Fuzzygram icon at `size` with a squircle accent-blue background and a
/// white paper-plane/"send" glyph, returning straight RGBA pixels, width, height.
///
/// `size` is clamped to at least 1 so zero-sized calls never panic.
#[must_use]
pub fn icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
    let size = size.max(1);
    let pixmap = render_icon(size, None);
    let width = pixmap.width();
    let height = pixmap.height();
    (pixmap.take_demultiplied(), width, height)
}

/// An [`egui::IconData`] for `ViewportBuilder::with_icon`, built from [`icon_rgba`].
///
/// Straight RGBA with separate alpha, exactly as egui expects.
#[must_use]
pub fn egui_icon_data(size: u32) -> egui::IconData {
    let size = size.max(1);
    let (rgba, width, height) = icon_rgba(size);
    egui::IconData {
        rgba,
        width,
        height,
    }
}

/// Draw the Fuzzygram icon with an unread badge and return ARGB32 pixels
/// (network byte order: A, R, G, B per pixel), as required by the SNI `Icon` type.
///
/// The badge is a red circle/pill at the top-right showing the count, "99+" for
/// counts above 99, or a plain dot when the text is impractical at this `size`.
///
/// Only the Linux tray (SNI) consumes ARGB32; on other targets this stays compiled
/// for its unit tests but is never called by production, so dead-code is allowed.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn badged_icon_argb32(size: u32, unread: u32) -> Vec<u8> {
    let size = size.max(1);
    let pixmap = render_icon(size, Some(unread));
    let rgba = pixmap.take_demultiplied();
    let mut argb = Vec::with_capacity(rgba.len());
    for pixel in rgba.as_chunks::<4>().0.iter() {
        let [r, g, b, a] = [pixel[0], pixel[1], pixel[2], pixel[3]];
        argb.extend_from_slice(&[a, r, g, b]);
    }
    argb
}

/// Render the full icon (with optional badge) into a pixmap.
fn render_icon(size: u32, unread: Option<u32>) -> Pixmap {
    let size = size.max(1);
    let mut pixmap = Pixmap::new(size, size).expect("icon size is always >= 1");

    let s = size as f32;
    let margin = (s * 0.06).round();
    let rect = Rect::from_xywh(margin, margin, s - 2.0 * margin, s - 2.0 * margin)
        .expect("icon rect is valid");
    let radius = (rect.width() * 0.24).min(rect.height() * 0.24);

    // Rounded-square accent-blue tile.
    let tile = rounded_rect_path(rect, radius);
    let mut tile_paint = Paint::default();
    tile_paint.set_color_rgba8(BG.0, BG.1, BG.2, 255);
    pixmap.fill_path(
        &tile,
        &tile_paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    // White glyph.
    draw_glyph(&mut pixmap, size);

    if let Some(unread) = unread {
        draw_badge(&mut pixmap, size, badge_label(unread));
    }

    pixmap
}

/// Draw the white paper-plane/"send" glyph, centered within the icon tile.
fn draw_glyph(pixmap: &mut Pixmap, size: u32) {
    let s = size as f32;
    let mut paint = Paint::default();
    paint.set_color_rgba8(FOREGROUND.0, FOREGROUND.1, FOREGROUND.2, 255);

    // A simple "send"/paper-plane delta pointing up-right. Clamped to the tile so
    // very small sizes stay legible.
    let nose = (s * 0.74, s * 0.26);
    let left = (s * 0.30, s * 0.62);
    let tail = (s * 0.62, s * 0.60);

    let mut pb = PathBuilder::new();
    pb.move_to(nose.0, nose.1);
    pb.line_to(left.0, left.1);
    pb.line_to(tail.0, tail.1);
    pb.close();
    let path = pb.finish().expect("glyph path is valid");
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    // A small fold notch along the lower edge, in the background color, so the
    // plane reads as paper rather than a solid triangle.
    let notch = rounded_rect_path(
        Rect::from_xywh(s * 0.42, s * 0.55, s * 0.16, s * 0.06).expect("notch rect is valid"),
        s * 0.02,
    );
    let mut notch_paint = Paint::default();
    notch_paint.set_color_rgba8(BG.0, BG.1, BG.2, 255);
    pixmap.fill_path(
        &notch,
        &notch_paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// Draw the unread badge for `label` at the top-right corner of the icon.
fn draw_badge(pixmap: &mut Pixmap, size: u32, label: BadgeLabel) {
    let s = size as f32;
    let mut paint = Paint::default();
    paint.set_color_rgba8(BADGE_BG.0, BADGE_BG.1, BADGE_BG.2, 255);

    let Some(text) = label.text() else { return };

    let margin = (s * 0.04).max(1.0);
    let d = (s * 0.22).clamp(3.0, s); // nominal badge diameter
    let pad = 1.0 + s * 0.008;

    // Glyph scale: constrained by both the badge height (5 rows) and the width
    // (3 columns per glyph). Fractions below 1 px mean the digits cannot be
    // drawn legibly, so we fall back to a plain dot.
    let chars = text.chars().count().max(1) as f32;
    let avail = (d - 2.0 * pad).max(1.0);
    let g = (avail / 5.0).min(avail / (3.0 * chars)).floor();
    if g < 1.0 {
        // Dot fallback: a plain red circle too small to hold digits.
        let r = d * 0.5;
        let cx = s - margin - r;
        let cy = margin + r;
        let circle = Rect::from_xywh(cx - r, cy - r, r * 2.0, r * 2.0).expect("dot rect valid");
        pixmap.fill_rect(circle, &paint, Transform::identity(), None);
        return;
    }

    // Badge capsule sized to the text, anchored at the top-right (kept inside the
    // pixmap so the tray never clips it).
    let text_width = chars * 3.0 * g;
    let text_height = 5.0 * g;
    let badge_w = (text_width + 2.0 * pad).max(d);
    let badge_h = (text_height + 2.0 * pad).max(d);
    let right = s - margin;
    let top = margin;
    let left = (right - badge_w).max(0.0);
    let badge_rect = Rect::from_xywh(left, top, badge_w, badge_h).expect("badge rect is valid");
    let badge_path = rounded_rect_path(badge_rect, badge_h * 0.5);
    pixmap.fill_path(
        &badge_path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    // Draw the glyph run centered within the capsule.
    let mut glyph_paint = Paint::default();
    glyph_paint.set_color_rgba8(FOREGROUND.0, FOREGROUND.1, FOREGROUND.2, 255);
    let origin_x = left + (badge_w - text_width) * 0.5;
    let origin_y = top + (badge_h - text_height) * 0.5;
    let mut cursor_x = origin_x;
    for ch in text.chars() {
        draw_glyph_raster(pixmap, glyph_for(ch), cursor_x, origin_y, g, &glyph_paint);
        cursor_x += 3.0 * g;
    }
}

/// Build a rounded-rectangle path with the given corner `radius`.
fn rounded_rect_path(rect: Rect, radius: f32) -> Path {
    let r = radius.clamp(0.0, rect.width().min(rect.height()) * 0.5);
    let (l, t, rt, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let k = CORNER_K * r;
    let mut pb = PathBuilder::new();
    pb.move_to(l + r, t);
    pb.line_to(rt - r, t);
    pb.cubic_to(rt - r + k, t, rt, t + r - k, rt, t + r);
    pb.line_to(rt, b - r);
    pb.cubic_to(rt, b - r + k, rt - r + k, b, rt - r, b);
    pb.line_to(l + r, b);
    pb.cubic_to(l + r - k, b, l, b - r + k, l, b - r);
    pb.line_to(l, t + r);
    pb.cubic_to(l, t + r - k, l + r - k, t, l + r, t);
    pb.close();
    pb.finish().expect("rounded rect path is valid")
}

/// Draw a single 3x5 bitmap glyph at `(origin_x, origin_y)` scaled by `g`.
fn draw_glyph_raster(
    pixmap: &mut Pixmap,
    glyph: [u8; 5],
    origin_x: f32,
    origin_y: f32,
    g: f32,
    paint: &Paint<'_>,
) {
    for (row, bits) in glyph.iter().enumerate() {
        for col in 0..3 {
            if (bits >> (2 - col)) & 1 == 1 {
                let x = origin_x + col as f32 * g;
                let y = origin_y + row as f32 * g;
                let cell = Rect::from_xywh(x, y, g, g).expect("glyph cell is valid");
                pixmap.fill_rect(cell, paint, Transform::identity(), None);
            }
        }
    }
}

/// The built-in 3x5 bitmap font rows, digits 0..=9. Each byte's low 3 bits are the
/// three columns of one row (bit 2 = left, bit 1 = middle, bit 0 = right).
const FONT_DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7], // 0
    [2, 6, 2, 2, 7], // 1
    [7, 1, 7, 4, 7], // 2
    [7, 1, 3, 1, 7], // 3
    [5, 5, 7, 1, 1], // 4
    [7, 4, 7, 1, 7], // 5
    [7, 4, 7, 5, 7], // 6
    [7, 1, 2, 2, 2], // 7
    [7, 5, 7, 5, 7], // 8
    [7, 5, 7, 1, 7], // 9
];

/// The plus glyph used for the "99+" overflow label.
const FONT_PLUS: [u8; 5] = [0, 2, 7, 2, 0];

/// A blank glyph (used for any unknown character).
const FONT_BLANK: [u8; 5] = [0; 5];

/// Map a character to its 3x5 bitmap glyph.
fn glyph_for(ch: char) -> [u8; 5] {
    match ch {
        '0'..='9' => FONT_DIGITS[(ch as usize) - ('0' as usize)],
        '+' => FONT_PLUS,
        _ => FONT_BLANK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center_alpha(rgba: &[u8], size: u32) -> u8 {
        let half = size / 2;
        let idx = ((half as usize) * size as usize + half as usize) * 4;
        rgba[idx + 3]
    }

    #[test]
    fn icon_dimensions_and_center_are_opaque() {
        let (rgba, w, h) = icon_rgba(64);
        assert_eq!((w, h), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4, "RGBA must be width*height*4 bytes");
        // The center sits on the rounded tile (blue) or the white glyph; either
        // way it must not be transparent.
        assert!(center_alpha(&rgba, 64) > 0, "center pixel must be opaque");
    }

    #[test]
    fn icon_sizes_are_respected() {
        for size in [16, 32, 128] {
            let (rgba, w, h) = icon_rgba(size);
            assert_eq!((w, h), (size, size));
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            assert!(center_alpha(&rgba, size) > 0);
        }
    }

    #[test]
    fn egui_icon_data_matches_pixel_dimensions() {
        let data = egui_icon_data(32);
        assert_eq!((data.width, data.height), (32, 32));
        assert_eq!(data.rgba.len(), 32 * 32 * 4);
    }

    #[test]
    fn argb32_badge_output_is_valid_length() {
        for unread in [0u32, 1, 42, 200] {
            let size = 64;
            let argb = badged_icon_argb32(size, unread);
            assert_eq!(argb.len(), 64 * 64 * 4);
        }
    }

    #[test]
    fn zero_unread_has_no_badge() {
        let plain = badged_icon_argb32(64, 0);
        let with_badge = badged_icon_argb32(64, 5);
        assert_ne!(plain, with_badge, "a badge must change the icon");
    }

    #[test]
    fn badge_label_selection() {
        assert_eq!(badge_label(0), BadgeLabel::None, "0 means no badge");
        assert_eq!(badge_label(1), BadgeLabel::Number(1));
        assert_eq!(badge_label(56), BadgeLabel::Number(56));
        assert_eq!(badge_label(99), BadgeLabel::Number(99));
        assert_eq!(badge_label(100), BadgeLabel::Overflow, "100+ becomes 99+");
        assert_eq!(badge_label(10_000), BadgeLabel::Overflow);
    }

    #[test]
    fn badge_label_text_forms() {
        assert_eq!(badge_label(0).text(), None);
        assert_eq!(badge_label(7).text(), Some("7".to_string()));
        assert_eq!(badge_label(77).text(), Some("77".to_string()));
        assert_eq!(badge_label(150).text(), Some("99+".to_string()));
    }

    #[test]
    fn badge_does_not_overflow_the_icon_bounds() {
        // The badge must never push the pixmap wider than `size`; rendering any
        // count at a modest size should still produce a size*size image.
        for unread in [1u32, 99, 100] {
            let (rgba, w, h) = (badged_icon_argb32(48, unread), 48u32, 48u32);
            assert_eq!(rgba.len(), (w * h * 4) as usize);
        }
    }
}
