//! Pure helpers for the selection-bar "Screenshot" action.
//!
//! This module is deliberately side-effect free: it computes the crop rectangle
//! from a set of on-screen bubble rects, crops a full-window [`ColorImage`] to a
//! pixel-aligned region, formats the default PNG file name, and decides whether a
//! screenshot is currently allowed. The session owns all egui/UI state (rect
//! recording, the screenshot request/reply correlation, the result modal and the
//! save/copy actions); everything here is a pure, unit-testable building block.
//!
//! # Privacy / fail-closed
//!
//! Screenshots are blocked in secret chats and for protected content, and a
//! selected message that is hidden by a privacy filter (or that is not currently
//! fully visible in the timeline) is never captured. None of these helpers ever
//! log a message or a path.

use std::path::Path;

use eframe::egui::{ColorImage, Rect, vec2};

/// How many screen points of padding to add around the union of the selected
/// bubble rects before clamping to the visible timeline area.
pub const SCREENSHOT_PAD: f32 = 8.0;

/// One selected message's screenshot eligibility inputs.
///
/// The session builds one of these per selected message from the live model and
/// the per-frame recorded rect map; the pure [`screenshot_available`] predicate
/// folds over them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotItem {
    /// The message is protected content (fail closed).
    pub protected: bool,
    /// The message passes the copy gate (not blocked by a privacy filter etc.).
    pub copy_allowed: bool,
    /// The message's on-screen bubble rect, if it was rendered this frame.
    /// `None` when the message is not currently laid out (off the loaded timeline).
    pub rect: Option<Rect>,
}

/// The union of the selected bubble rects, padded by `pad` screen points, clamped
/// to `clip` (the visible timeline area). `None` when there are no rects or the
/// padded union does not intersect the visible area at all.
#[must_use]
pub fn crop_rect(rects: &[Rect], clip: Rect, pad: f32) -> Option<Rect> {
    let first = *rects.first()?;
    let union = rects.iter().fold(first, |acc, r| acc.union(*r));
    let padded = Rect::from_min_max(union.min - vec2(pad, pad), union.max + vec2(pad, pad));
    let out = padded.intersect(clip);
    if out.is_negative() || out.width() <= 0.0 || out.height() <= 0.0 {
        None
    } else {
        Some(out)
    }
}

/// Crop `img` to the pixel-aligned region described by `rect_points` (in screen
/// points) at the given `pixels_per_point`. The min corner rounds down and the
/// max corner rounds up (expand outward, never shave), then the pixel rect is
/// clamped to the image bounds. `None` when the region is entirely empty or
/// outside the image.
#[must_use]
pub fn crop_image(
    img: &ColorImage,
    rect_points: Rect,
    pixels_per_point: f32,
) -> Option<ColorImage> {
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return None;
    }
    let [w, h] = img.size;
    let x0 = ((rect_points.min.x * pixels_per_point).floor().max(0.0) as usize).min(w);
    let y0 = ((rect_points.min.y * pixels_per_point).floor().max(0.0) as usize).min(h);
    let x1 = ((rect_points.max.x * pixels_per_point).ceil().max(0.0) as usize).min(w);
    let y1 = ((rect_points.max.y * pixels_per_point).ceil().max(0.0) as usize).min(h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut pixels = Vec::with_capacity(cw * ch);
    for row in y0..y1 {
        let src_start = row * w + x0;
        pixels.extend_from_slice(&img.pixels[src_start..src_start + cw]);
    }
    Some(ColorImage::new([cw, ch], pixels))
}

/// The default PNG file name for a screenshot taken at `now_unix` (UTC seconds)
/// with the local `utc_offset_secs`, e.g. `fuzzygram-screenshot-20261201-101530.png`.
/// The date/time are wall-clock local (derived via the civil-date helpers), so a
/// non-zero offset and a day rollover are handled correctly.
#[must_use]
pub fn default_file_name(now_unix: i64, utc_offset_secs: i64) -> String {
    let local = now_unix + utc_offset_secs;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (y, m, d) = crate::telegram::civil_date::civil_from_days(days);
    let hh = secs / 3600;
    let mm = (secs / 60) % 60;
    let ss = secs % 60;
    format!("fuzzygram-screenshot-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}.png")
}

/// Whether a screenshot of the current selection is allowed.
///
/// Fails closed: `false` for a secret chat, an empty selection, no visible
/// timeline clip, a selected message that is protected or fails the copy gate, or
/// a selected message whose recorded rect is missing or not fully contained in
/// `clip`. A single blocked message blocks the whole capture.
#[must_use]
pub fn screenshot_available(
    secret_chat: bool,
    clip: Option<Rect>,
    items: &[ScreenshotItem],
) -> bool {
    if secret_chat || items.is_empty() {
        return false;
    }
    let Some(clip) = clip else {
        return false;
    };
    for item in items {
        if item.protected || !item.copy_allowed {
            return false;
        }
        let Some(rect) = item.rect else {
            return false;
        };
        if rect.min.x < clip.min.x
            || rect.min.y < clip.min.y
            || rect.max.x > clip.max.x
            || rect.max.y > clip.max.y
        {
            return false;
        }
    }
    true
}

/// Encode `image` as PNG bytes (unpremultiplied sRGBA) using the already-present
/// `image` crate's PNG encoder. The screenshot is fully opaque in practice, but
/// the alpha channel is written straight (unpremultiplied) so a semi-transparent
/// pixel is not darkened on save.
///
/// Returns the encoded bytes, or the encoder error message.
pub fn encode_png(image: &ColorImage) -> Result<Vec<u8>, String> {
    use image::ExtendedColorType;
    use image::ImageEncoder;
    let [w, h] = image.size;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for px in &image.pixels {
        rgba.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&rgba, w as u32, h as u32, ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Write `image` to `path` as a PNG file. Returns `Ok(())` on success or `Err(())` on
/// an encode or filesystem-write failure (e.g. a directory that does not exist). The
/// session maps a failure to a toast; the path/error text is never surfaced.
pub fn write_png(path: &Path, image: &ColorImage) -> Result<(), ()> {
    let bytes = encode_png(image).map_err(|_| ())?;
    std::fs::write(path, bytes).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Color32;
    use eframe::egui::pos2;

    fn rect(min: (f32, f32), max: (f32, f32)) -> Rect {
        Rect::from_min_max(pos2(min.0, min.1), pos2(max.0, max.1))
    }

    fn clip() -> Rect {
        rect((0.0, 0.0), (100.0, 100.0))
    }

    fn filled(w: usize, h: usize, color: Color32) -> ColorImage {
        ColorImage::filled([w, h], color)
    }

    // ------------------------------------------------------------- crop_rect

    #[test]
    fn crop_rect_unions_and_pads() {
        let rects = vec![
            rect((10.0, 10.0), (30.0, 20.0)),
            rect((40.0, 50.0), (60.0, 70.0)),
        ];
        let out = crop_rect(&rects, rect((-1e5, -1e5), (1e5, 1e5)), 8.0).expect("crop");
        // Union: (10,10)-(60,70), padded by 8 -> (2,2)-(68,78).
        assert!((out.min.x - 2.0).abs() < 1e-3);
        assert!((out.min.y - 2.0).abs() < 1e-3);
        assert!((out.max.x - 68.0).abs() < 1e-3);
        assert!((out.max.y - 78.0).abs() < 1e-3);
    }

    #[test]
    fn crop_rect_clamps_to_clip() {
        // The union sticks out on both axes; the result is clamped to the clip.
        let rects = vec![rect((-50.0, 40.0), (200.0, 90.0))];
        let out = crop_rect(&rects, clip(), 0.0).expect("crop");
        // Clamped: min x/y come from the union's positive y and the clip's left edge.
        assert_eq!(out.min.x, clip().min.x);
        assert_eq!(out.min.y, 40.0);
        assert!((out.max.x - 100.0).abs() < 1e-3);
        assert!((out.max.y - 90.0).abs() < 1e-3);
    }

    #[test]
    fn crop_rect_empty_is_none() {
        assert!(crop_rect(&[], clip(), 8.0).is_none());
    }

    #[test]
    fn crop_rect_entirely_outside_clip_is_none() {
        let rects = vec![rect((200.0, 200.0), (250.0, 250.0))];
        // Even padded by 8 the union (192,192)-(258,258) is fully outside the clip
        // (0,0)-(100,100), so the result is None.
        assert!(crop_rect(&rects, clip(), 8.0).is_none());
        assert!(crop_rect(&rects, clip(), 0.0).is_none());
    }

    #[test]
    fn crop_rect_pad_can_bring_a_disjoint_rect_into_view() {
        // A bubble just below the clip top edge: with padding it is clamped to the
        // clip's top edge, so the result is a valid cropped strip.
        let rects = vec![rect((10.0, -4.0), (30.0, 6.0))];
        let out = crop_rect(&rects, clip(), 8.0).expect("padded crop");
        // Padded by 8, the union left edge becomes 10-8=2 (within the clip), the top
        // edge -4-8=-12 is clamped to the clip's top edge 0, and the bottom edge
        // 6+8=14 is inside the clip.
        assert_eq!(out.min, pos2(2.0, 0.0));
        assert!((out.max.y - 14.0).abs() < 1e-3);
    }

    // ------------------------------------------------------------- crop_image

    #[test]
    fn crop_image_pp1_preserves_pixels() {
        let mut img = filled(100, 100, Color32::WHITE);
        // Paint a 5x5 block starting at (20,30); the rest stays white.
        for y in 30..35 {
            for x in 20..25 {
                let idx = y * 100 + x;
                img.pixels[idx] = Color32::RED;
            }
        }
        let out = crop_image(&img, rect((20.0, 30.0), (30.0, 40.0)), 1.0).expect("crop");
        assert_eq!(out.size, [10, 10]);
        assert_eq!(out.pixels[0], Color32::RED);
        // Bottom-right of the crop is source (29,39), outside the red block.
        assert_eq!(out.pixels[99], Color32::WHITE);
    }

    #[test]
    fn crop_image_pp2_scales_by_two() {
        let img = filled(100, 100, Color32::BLUE);
        let out = crop_image(&img, rect((10.0, 10.0), (20.0, 30.0)), 2.0).expect("crop");
        // Pixel rect: (20,20)-(40,60) -> 20x40.
        assert_eq!(out.size, [20, 40]);
        assert_eq!(out.pixels[0], Color32::BLUE);
    }

    #[test]
    fn crop_image_clamps_to_image_bounds() {
        // Request a rect that extends past the right/bottom edge; it is clamped.
        let img = filled(50, 50, Color32::GREEN);
        let out = crop_image(&img, rect((40.0, 40.0), (200.0, 200.0)), 1.0).expect("crop");
        assert_eq!(out.size, [10, 10]);
        assert_eq!(out.pixels[0], Color32::GREEN);
    }

    #[test]
    fn crop_image_empty_region_is_none() {
        let img = filled(50, 50, Color32::GREEN);
        assert!(crop_image(&img, rect((60.0, 0.0), (70.0, 10.0)), 1.0).is_none());
        assert!(crop_image(&img, rect((0.0, 0.0), (0.0, 10.0)), 1.0).is_none());
        assert!(crop_image(&img, rect((0.0, 0.0), (10.0, 10.0)), 0.0).is_none());
    }

    // ------------------------------------------------------- default file name

    #[test]
    fn default_file_name_formats_local_wall_clock() {
        assert_eq!(
            default_file_name(0, 0),
            "fuzzygram-screenshot-19700101-000000.png"
        );
        // UTC+1 at the epoch -> 01:00:00 on the same day.
        assert_eq!(
            default_file_name(0, 3600),
            "fuzzygram-screenshot-19700101-010000.png"
        );
        // UTC-1 at the epoch -> 23:00:00 on the prior day.
        assert_eq!(
            default_file_name(0, -3600),
            "fuzzygram-screenshot-19691231-230000.png"
        );
    }

    #[test]
    fn default_file_name_handles_day_rollover() {
        // 23:59:59 UTC on 1970-01-01, with UTC+1 -> 00:59:59 on 1970-01-02.
        assert_eq!(
            default_file_name(86_399, 3600),
            "fuzzygram-screenshot-19700102-005959.png"
        );
    }

    #[test]
    fn default_file_name_uses_padded_fields() {
        assert_eq!(
            default_file_name(1_700_000_000, 0),
            "fuzzygram-screenshot-20231114-221320.png"
        );
    }

    // -------------------------------------------------------- availability gate

    fn item(
        protected: bool,
        copy_allowed: bool,
        rect_opt: Option<(f32, f32, f32, f32)>,
    ) -> ScreenshotItem {
        ScreenshotItem {
            protected,
            copy_allowed,
            rect: rect_opt.map(|(a, b, c, d)| rect((a, b), (c, d))),
        }
    }

    #[test]
    fn availability_false_for_empty_selection() {
        assert!(!screenshot_available(false, Some(clip()), &[]));
    }

    #[test]
    fn availability_false_for_secret_chat() {
        let items = vec![item(false, true, Some((10.0, 10.0, 20.0, 20.0)))];
        assert!(!screenshot_available(true, Some(clip()), &items));
    }

    #[test]
    fn availability_false_for_protected_content() {
        let items = vec![item(true, true, Some((10.0, 10.0, 20.0, 20.0)))];
        assert!(!screenshot_available(false, Some(clip()), &items));
    }

    #[test]
    fn availability_false_for_gated_message() {
        let items = vec![item(false, false, Some((10.0, 10.0, 20.0, 20.0)))];
        assert!(!screenshot_available(false, Some(clip()), &items));
    }

    #[test]
    fn availability_false_for_missing_rect() {
        let items = vec![item(false, true, None)];
        assert!(!screenshot_available(false, Some(clip()), &items));
    }

    #[test]
    fn availability_false_for_partially_visible_rect() {
        let items = vec![item(false, true, Some((90.0, 90.0, 120.0, 120.0)))];
        assert!(!screenshot_available(false, Some(clip()), &items));
    }

    #[test]
    fn availability_false_for_no_clip() {
        let items = vec![item(false, true, Some((10.0, 10.0, 20.0, 20.0)))];
        assert!(!screenshot_available(false, None, &items));
    }

    #[test]
    fn availability_true_when_every_gate_passes() {
        let items = vec![
            item(false, true, Some((10.0, 10.0, 30.0, 30.0))),
            item(false, true, Some((40.0, 40.0, 90.0, 90.0))),
        ];
        assert!(screenshot_available(false, Some(clip()), &items));
    }

    // --------------------------------------------------------------- encode_png

    #[test]
    fn encode_png_produces_a_magic_header() {
        let img = filled(4, 4, Color32::from_rgba_unmultiplied(1, 2, 3, 255));
        let bytes = encode_png(&img).expect("encode");
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        );
    }

    // -------------------------------------------------------------- write_png

    #[test]
    fn write_png_writes_a_file_and_missing_dir_fails() {
        let img = filled(4, 4, Color32::from_rgba_unmultiplied(1, 2, 3, 255));
        let dir = std::env::temp_dir().join(format!("fz-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("t.png");
        assert!(write_png(&path, &img).is_ok());
        assert!(path.exists());
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
        // A path whose parent directory does not exist must fail (never panic).
        let missing = std::env::temp_dir()
            .join("fz-shot-nonexistent-xyz")
            .join("t.png");
        assert!(write_png(&missing, &img).is_err());
    }
}
