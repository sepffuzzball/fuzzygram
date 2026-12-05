//! Wallpaper presets, user images, and painting.
//!
//! Wallpapers are theme-aware: every preset is derived from the active
//! [`Palette`] (via color blending) so the same choice stays legible in both
//! light and dark themes. User [`Wallpaper::Image`]s are decoded once, downscaled
//! to a bounded size, cached by path + mtime, and drawn cover-fit. Any load failure
//! falls back to the theme timeline and is reported through [`WallpaperCache::last_error`]
//! without leaking the filesystem path.
//!
//! This module holds no application state beyond the transient [`WallpaperCache`].
use super::theme::Palette;
use eframe::egui::{self, Shape, TextureId, epaint::WHITE_UV};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
/// A user-selectable wallpaper.
///
/// Internal tagging keeps the kind explicit and rejects unknown kinds. [`Self::Theme`]
/// is the default and simply uses the palette timeline surface.
#[derive(Clone, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Wallpaper {
    #[default]
    Theme,
    Solid {
        preset: SolidPreset,
    },
    Gradient {
        preset: GradientPreset,
    },
    Pattern {
        preset: PatternPreset,
    },
    Image {
        path: String,
    },
}
macro_rules! preset_enum {
    ($name:ident, [$($variant:ident => ($id:literal, $label:literal)),+]) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant,)+
        }
        impl $name {
            pub const ALL: [$name; count_ident!($($variant),+)] = [$($name::$variant,)+];
            #[cfg(test)]
            #[must_use]
            pub const fn id(self) -> &'static str {
                match self {
                    $($name::$variant => $id,)+
                }
            }
            #[must_use]
            pub const fn label(self) -> &'static str {
                match self {
                    $($name::$variant => $label,)+
                }
            }
            #[cfg(test)]
            #[must_use]
            pub fn parse(id: &str) -> Option<$name> {
                match id {
                    $($id => Some($name::$variant),)+
                    _ => None,
                }
            }
            /// Every preset in ALL is mutually distinct by id.
            #[cfg(test)]
            fn validate_ids() {
                let mut seen = std::collections::HashSet::new();
                for p in Self::ALL {
                    assert!(seen.insert(p.id()), "duplicate preset id");
                }
            }
        }
    };
}
macro_rules! count_ident {
    ($($v:ident),+ $(,)?) => {
        [0usize; count_ident!(@count $($v),+)].len()
    };
    (@count $($v:ident),*) => {
        <[()]>::len(&[$(count_ident!(@one $v)),*])
    };
    (@one $v:ident) => { () };
}
// Solid single-color wallpapers derived from the palette.
preset_enum!(SolidPreset, [
    Timeline => ("timeline", "Timeline"),
    Charcoal => ("charcoal", "Charcoal"),
    Slate => ("slate", "Slate"),
    Mist => ("mist", "Mist"),
    Emerald => ("emerald", "Emerald"),
    Sand => ("sand", "Sand")
]);
impl SolidPreset {
    #[must_use]
    pub fn color(self, palette: &Palette) -> egui::Color32 {
        match self {
            SolidPreset::Timeline => palette.timeline,
            SolidPreset::Charcoal => mix(palette.timeline, palette.app, 0.55),
            SolidPreset::Slate => mix(palette.timeline, palette.text, 0.10),
            SolidPreset::Mist => mix(palette.timeline, palette.panel, 0.50),
            SolidPreset::Emerald => mix(palette.timeline, palette.accent, 0.22),
            SolidPreset::Sand => mix(palette.timeline, palette.warning, 0.12),
        }
    }
}
// Two-color gradient wallpapers derived from the palette.
preset_enum!(GradientPreset, [
    Dusk => ("dusk", "Dusk"),
    Dawn => ("dawn", "Dawn"),
    Ocean => ("ocean", "Ocean"),
    Vine => ("vine", "Vine"),
    Blush => ("blush", "Blush"),
    Horizon => ("horizon", "Horizon")
]);
impl GradientPreset {
    #[must_use]
    pub fn colors(self, palette: &Palette) -> (egui::Color32, egui::Color32) {
        match self {
            GradientPreset::Dusk => (
                mix(palette.timeline, palette.text, 0.12),
                mix(palette.timeline, palette.app, 0.35),
            ),
            GradientPreset::Dawn => (
                mix(palette.timeline, palette.accent, 0.12),
                mix(palette.timeline, palette.warning, 0.10),
            ),
            GradientPreset::Ocean => (
                mix(palette.timeline, palette.accent, 0.25),
                mix(palette.timeline, palette.app, 0.30),
            ),
            GradientPreset::Vine => (
                mix(palette.timeline, palette.accent, 0.18),
                mix(palette.timeline, palette.text, 0.10),
            ),
            GradientPreset::Blush => (
                mix(palette.timeline, palette.warning, 0.20),
                mix(palette.timeline, palette.text, 0.08),
            ),
            GradientPreset::Horizon => (
                mix(palette.timeline, palette.app, 0.25),
                mix(palette.timeline, palette.panel, 0.35),
            ),
        }
    }
}
// Gradient wallpapers with a light procedural dot grid overlaid.
preset_enum!(PatternPreset, [
    Cheer => ("cheer", "Cheer"),
    Meadow => ("meadow", "Meadow"),
    Tide => ("tide", "Tide"),
    Night => ("night", "Night"),
    Petal => ("petal", "Petal"),
    Dune => ("dune", "Dune")
]);
impl PatternPreset {
    #[must_use]
    pub fn colors(self, palette: &Palette) -> (egui::Color32, egui::Color32) {
        match self {
            PatternPreset::Cheer => (
                mix(palette.timeline, palette.accent, 0.14),
                mix(palette.timeline, palette.warning, 0.12),
            ),
            PatternPreset::Meadow => (
                mix(palette.timeline, palette.accent, 0.18),
                mix(palette.timeline, palette.app, 0.22),
            ),
            PatternPreset::Tide => (
                mix(palette.timeline, palette.accent, 0.22),
                mix(palette.timeline, palette.text, 0.08),
            ),
            PatternPreset::Night => (
                mix(palette.timeline, palette.app, 0.35),
                mix(palette.timeline, palette.text, 0.12),
            ),
            PatternPreset::Petal => (
                mix(palette.timeline, palette.warning, 0.16),
                mix(palette.timeline, palette.accent, 0.12),
            ),
            PatternPreset::Dune => (
                mix(palette.timeline, palette.panel, 0.35),
                mix(palette.timeline, palette.text, 0.06),
            ),
        }
    }
}
/// Hard cap on bytes actually read from a wallpaper image file.
const MAX_WALLPAPER_BYTES: u64 = 25 * 1024 * 1024;
/// Max decoded texture resolution (downscaled from the source when larger).
const MAX_TEXTURE_SIDE: u32 = 2048;
/// Max source dimension accepted by the decoder (an image wider/taller is rejected).
const MAX_IMAGE_SIDE: u32 = 8192;
/// Bound on memory the decoder may allocate for a single image.
const MAX_IMAGE_ALLOC: u64 = 256 * 1024 * 1024;
/// Max number of decoded textures retained, LRU-evicted beyond this.
const MAX_TEXTURES: usize = 4;
/// Transient cache for decoded wallpaper image textures.
///
/// Decoded textures are LRU-capped at [`MAX_TEXTURES`]. Failures (a bad/unsupported
/// file) are cached by `(path, mtime, len)` so a bad file is not re-decoded every
/// paint, but is retried as soon as the file is replaced (mtime or length changes).
#[derive(Default)]
pub struct WallpaperCache {
    images: HashMap<PathBuf, CachedImage>,
    /// A monotonically increasing recency stamp used to order eviction, so the
    /// least-recently-used texture is evicted deterministically. An explicit counter
    /// (not filesystem mtime or the wall clock) keeps recency stable across platforms
    /// and under coarse timestamp granularity / `\\?\`-prefixed temp paths.
    order: u64,
    failures: HashMap<(PathBuf, SystemTime, u64), String>,
    last_error: Option<String>,
}
struct CachedImage {
    mtime: SystemTime,
    len: u64,
    recency: u64,
    texture: egui::TextureHandle,
}
impl WallpaperCache {
    /// The most recent wallpaper image load error, if any. Never contains a path.
    #[cfg(test)]
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
    /// Mark `path` as most-recently-used by assigning it the next recency stamp.
    fn touch(&mut self, path: &PathBuf) {
        if let Some(cached) = self.images.get_mut(path) {
            self.order = self.order.wrapping_add(1);
            cached.recency = self.order;
        }
    }
    /// Insert a decoded texture and evict the least-recently-used beyond [`MAX_TEXTURES`].
    fn insert(&mut self, path: PathBuf, mut img: CachedImage) {
        self.order = self.order.wrapping_add(1);
        img.recency = self.order;
        self.images.insert(path, img);
        self.evict_over_capacity();
    }
    /// Evict until [`images`] is at or below [`MAX_TEXTURES`], dropping the entry with
    /// the lowest recency stamp (the least recently used).
    fn evict_over_capacity(&mut self) {
        while self.images.len() > MAX_TEXTURES {
            let oldest = self
                .images
                .iter()
                .min_by_key(|(_, c)| c.recency)
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.images.remove(&oldest);
            } else {
                break;
            }
        }
    }
}
/// Paint a wallpaper into `rect`.
///
/// User images are resolved through `cache` and decoded with `ctx`; any failure
/// falls back to the theme timeline surface and records a path-free error in the
/// cache. All other variants are pure palette-derived draws.
pub fn paint(
    painter: &egui::Painter,
    rect: egui::Rect,
    wallpaper: &Wallpaper,
    palette: &Palette,
    cache: &mut WallpaperCache,
    ctx: &egui::Context,
) {
    match wallpaper {
        Wallpaper::Theme => {
            painter.rect_filled(rect, 0.0, palette.timeline);
        }
        Wallpaper::Solid { preset } => {
            painter.rect_filled(rect, 0.0, preset.color(palette));
        }
        Wallpaper::Gradient { preset } => {
            let (top, bottom) = preset.colors(palette);
            paint_gradient(painter, rect, top, bottom);
        }
        Wallpaper::Pattern { preset } => {
            let (top, bottom) = preset.colors(palette);
            paint_gradient(painter, rect, top, bottom);
            paint_dots(painter, rect, palette, top, bottom);
        }
        Wallpaper::Image { path } => match image_texture(cache, path, ctx) {
            Ok((id, size)) => paint_cover(painter, rect, id, size),
            Err(message) => {
                cache.last_error = Some(message);
                painter.rect_filled(rect, 0.0, palette.timeline);
            }
        },
    }
}
/// A small, clickable wallpaper preview used in the settings picker.
pub fn preview_swatch(
    ui: &mut egui::Ui,
    wallpaper: &Wallpaper,
    palette: &Palette,
    size: egui::Vec2,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter().with_clip_rect(rect);
    let mut cache = WallpaperCache::default();
    paint(&painter, rect, wallpaper, palette, &mut cache, ui.ctx());
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, palette.border),
        egui::StrokeKind::Inside,
    );
    response
}
/// Validate that `path` is usable as a wallpaper image: it must be a regular file
/// with a PNG/JPEG/WebP extension. Symlinks are resolved via `canonicalize`.
pub fn validate_image_path(path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|_| "wallpaper image is not found".to_string())?;
    if !canonical.is_file() {
        return Err("wallpaper image is not a regular file".to_string());
    }
    match canonical
        .extension()
        .and_then(OsStr::to_str)
        .map(|e| e.to_ascii_lowercase())
    {
        Some(ref ext) if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") => Ok(canonical),
        _ => Err("wallpaper image must be a PNG, JPEG or WebP".to_string()),
    }
}
/// Build an egui vertex-colored mesh for a smooth vertical gradient.
///
/// The mesh is a single quad (four vertices, two triangles) with no texture, so
/// the vertex color interpolates across the fill.
fn gradient_mesh(rect: egui::Rect, top: egui::Color32, bottom: egui::Color32) -> egui::Mesh {
    let mut mesh = egui::Mesh::default();
    for (pos, color) in [
        (rect.left_top(), top),
        (rect.right_top(), top),
        (rect.right_bottom(), bottom),
        (rect.left_bottom(), bottom),
    ] {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
    }
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    mesh.texture_id = TextureId::default();
    mesh
}
fn paint_gradient(
    painter: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    painter.add(Shape::mesh(gradient_mesh(rect, top, bottom)));
}
fn paint_dots(
    painter: &egui::Painter,
    rect: egui::Rect,
    palette: &Palette,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    let mid = mix(top, bottom, 0.5);
    let dot = mix(mid, palette.text, 0.06);
    let spacing = 24.0_f32;
    let radius = 1.6_f32;
    let mut y = rect.top() + spacing * 0.5;
    let mut row = 0u32;
    while y < rect.bottom() {
        let offset = if row % 2 == 1 { spacing * 0.5 } else { 0.0 };
        let mut x = rect.left() + spacing * 0.5 + offset;
        while x < rect.right() {
            painter.circle_filled(egui::pos2(x, y), radius, dot);
            x += spacing;
        }
        y += spacing;
        row += 1;
    }
}
fn image_texture(
    cache: &mut WallpaperCache,
    path: &str,
    ctx: &egui::Context,
) -> Result<(TextureId, egui::Vec2), String> {
    let pathbuf = validate_image_path(Path::new(path))?;
    let meta =
        std::fs::metadata(&pathbuf).map_err(|_| "wallpaper image is unreadable".to_string())?;
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let len = meta.len();
    // A cached failure is re-tried only once the file is replaced (mtime or length
    // changes), so a bad file is never re-decoded on every paint.
    if let Some(message) = cache.failures.get(&(pathbuf.clone(), mtime, len)) {
        return Err(message.clone());
    }
    let hit = cache
        .images
        .get(&pathbuf)
        .filter(|c| c.mtime == mtime && c.len == len)
        .map(|c| (c.texture.id(), c.texture.size_vec2()));
    if let Some((id, size)) = hit {
        cache.touch(&pathbuf);
        return Ok((id, size));
    }
    match decode_wallpaper(&pathbuf, ctx) {
        Ok(handle) => {
            cache.failures.remove(&(pathbuf.clone(), mtime, len));
            let id = handle.id();
            let size = handle.size_vec2();
            cache.insert(
                pathbuf,
                CachedImage {
                    mtime,
                    len,
                    recency: 0,
                    texture: handle,
                },
            );
            Ok((id, size))
        }
        Err(message) => {
            cache
                .failures
                .insert((pathbuf, mtime, len), message.clone());
            cache.last_error = Some(message.clone());
            Err(message)
        }
    }
}
fn decode_wallpaper(path: &Path, ctx: &egui::Context) -> Result<egui::TextureHandle, String> {
    use image::GenericImageView;
    // Bounded read: never pull more than the hard cap off disk, regardless of the
    // file's apparent size.
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| "wallpaper image is unreadable".to_string())?
        .take(MAX_WALLPAPER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "wallpaper image is unreadable".to_string())?;
    // Decode with strict limits so an oversized or memory-hungry image is rejected
    // rather than allocating unboundedly.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);
    let mut reader = image::ImageReader::new(Cursor::new(bytes));
    reader.limits(limits);
    let img = reader
        .with_guessed_format()
        .map_err(|_| "wallpaper image is unreadable".to_string())?
        .decode()
        .map_err(|_| "wallpaper image is unsupported".to_string())?;
    let (w, h) = img.dimensions();
    let rgba = if w.max(h) > MAX_TEXTURE_SIDE {
        let scale = MAX_TEXTURE_SIDE as f32 / w.max(h) as f32;
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        let src = img.to_rgba8();
        image::imageops::resize(&src, nw, nh, image::imageops::FilterType::Lanczos3)
    } else {
        img.to_rgba8()
    };
    let (iw, ih) = rgba.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([iw as usize, ih as usize], rgba.as_raw());
    Ok(ctx.load_texture("wallpaper-image", color, egui::TextureOptions::LINEAR))
}
fn paint_cover(painter: &egui::Painter, rect: egui::Rect, id: TextureId, tex_size: egui::Vec2) {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 {
        return;
    }
    let scale = (rect.width() / tex_size.x).max(rect.height() / tex_size.y);
    let dest_size = tex_size * scale;
    let dest = egui::Rect::from_center_size(rect.center(), dest_size);
    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    painter.image(id, dest, uv, egui::Color32::WHITE);
}
/// Straight sRGB blend of two palette colors.
fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    fn ch(x: u8, y: u8, t: f32) -> u8 {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t).clamp(0.0, 255.0) as u8
    }
    egui::Color32::from_rgb(
        ch(a.r(), b.r(), t),
        ch(a.g(), b.g(), t),
        ch(a.b(), b.b(), t),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    fn palette() -> Palette {
        super::super::theme::Theme::Dark.resolve(egui::Theme::Dark)
    }
    #[test]
    fn preset_ids_are_unique_and_parse_back() {
        SolidPreset::validate_ids();
        GradientPreset::validate_ids();
        PatternPreset::validate_ids();
        for p in SolidPreset::ALL {
            assert_eq!(SolidPreset::parse(p.id()), Some(p));
            assert!(!p.label().is_empty());
        }
        for p in GradientPreset::ALL {
            assert_eq!(GradientPreset::parse(p.id()), Some(p));
            assert!(!p.label().is_empty());
        }
        for p in PatternPreset::ALL {
            assert_eq!(PatternPreset::parse(p.id()), Some(p));
            assert!(!p.label().is_empty());
        }
        assert_eq!(SolidPreset::parse("nope"), None);
    }
    #[test]
    fn gradient_mesh_is_a_two_triangle_zero_texture_quad() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(320.0, 240.0));
        let mesh = gradient_mesh(rect, egui::Color32::RED, egui::Color32::BLUE);
        assert_eq!(mesh.vertices.len(), 4);
        assert_eq!(mesh.indices.len(), 6);
        // Vertex-colored, so no texture is referenced beyond the trivial white pixel.
        assert_eq!(mesh.texture_id, TextureId::default());
    }
    #[test]
    fn image_validation_rejects_bad_extension_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let png = root.join("ok.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
        assert_eq!(validate_image_path(&png), Ok(png.clone()));
        let bad = root.join("photo.gif");
        std::fs::write(&bad, b"GIF89a").unwrap();
        assert!(validate_image_path(&bad).is_err());
        let missing = root.join("nope.png");
        assert!(validate_image_path(&missing).is_err());
        assert!(validate_image_path(&root).is_err());
        assert!(!validate_image_path(&bad).unwrap_err().contains("photo.gif"));
    }
    #[test]
    fn preview_swatch_paints_styles_without_panicking() {
        let ctx = egui::Context::default();
        let pal = palette();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = preview_swatch(
                    ui,
                    &Wallpaper::Gradient {
                        preset: GradientPreset::Dusk,
                    },
                    &pal,
                    egui::vec2(96.0, 64.0),
                );
                let _ = preview_swatch(
                    ui,
                    &Wallpaper::Pattern {
                        preset: PatternPreset::Cheer,
                    },
                    &pal,
                    egui::vec2(96.0, 64.0),
                );
                let _ = preview_swatch(
                    ui,
                    &Wallpaper::Solid {
                        preset: SolidPreset::Charcoal,
                    },
                    &pal,
                    egui::vec2(96.0, 64.0),
                );
            });
        });
    }
    #[test]
    fn paint_runs_for_every_variant() {
        let ctx = egui::Context::default();
        let pal = palette();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(320.0, 240.0));
                let painter = ui.painter();
                let mut cache = WallpaperCache::default();
                for wallpaper in [
                    Wallpaper::Theme,
                    Wallpaper::Solid {
                        preset: SolidPreset::Timeline,
                    },
                    Wallpaper::Gradient {
                        preset: GradientPreset::Ocean,
                    },
                    Wallpaper::Pattern {
                        preset: PatternPreset::Tide,
                    },
                ] {
                    paint(painter, rect, &wallpaper, &pal, &mut cache, ctx);
                    ctx.request_repaint();
                }
            });
        });
    }
    #[test]
    fn user_image_fallback_records_a_path_free_error() {
        let ctx = egui::Context::default();
        let pal = palette();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(320.0, 240.0));
                let painter = ui.painter();
                let mut cache = WallpaperCache::default();
                paint(
                    painter,
                    rect,
                    &Wallpaper::Image {
                        path: "/definitely/not/here.png".to_string(),
                    },
                    &pal,
                    &mut cache,
                    ctx,
                );
                assert!(cache.last_error().is_some());
                assert!(!cache.last_error().unwrap().contains("not/here.png"));
            });
        });
    }
    /// Write a small solid black PNG at the given dimensions.
    fn write_png(path: &std::path::Path, w: u32, h: u32) {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            w,
            h,
            image::Rgba([0, 0, 0, 255]),
        ));
        img.save(path).unwrap();
    }
    #[test]
    fn oversized_dimensions_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("huge.png");
        // Wider than MAX_IMAGE_SIDE: the decode limits must reject it.
        write_png(&path, MAX_IMAGE_SIDE + 100, 2);
        let ctx = egui::Context::default();
        let mut cache = WallpaperCache::default();
        let res = image_texture(&mut cache, path.to_str().unwrap(), &ctx);
        assert!(res.is_err(), "an oversized image must be rejected");
        assert!(cache.last_error().is_some());
    }
    #[test]
    fn failure_is_cached_until_file_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A valid extension so `validate_image_path` passes; the content is still
        // not a decodable image, which exercises the decode-failure path.
        let path = dir.path().join("wp.png");
        let mut cache = WallpaperCache::default();
        let ctx = egui::Context::default();
        std::fs::write(&path, b"this is not a valid image").unwrap();
        assert!(image_texture(&mut cache, path.to_str().unwrap(), &ctx).is_err());
        assert!(cache.last_error().is_some());
        assert!(!cache.last_error().unwrap().contains("wp.png"));
        // Same file (same length) -> cached failure, still errors but not re-decoded.
        assert!(image_texture(&mut cache, path.to_str().unwrap(), &ctx).is_err());
        // Replacing the file with a real image (different length) retries and succeeds.
        write_png(&path, 4, 4);
        assert!(image_texture(&mut cache, path.to_str().unwrap(), &ctx).is_ok());
    }
    #[test]
    fn texture_cache_is_lru_capped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canonical = dir.path().canonicalize().expect("canonicalize");
        let ctx = egui::Context::default();
        let mut cache = WallpaperCache::default();
        let mut paths = Vec::new();
        for i in 0..(MAX_TEXTURES + 2) {
            let path = canonical.join(format!("wp{i}.png"));
            write_png(&path, 2, 2);
            assert!(image_texture(&mut cache, path.to_str().unwrap(), &ctx).is_ok());
            paths.push(path);
        }
        assert!(cache.images.len() <= MAX_TEXTURES);
        // The earliest-inserted (least recently used) texture is evicted.
        assert!(!cache.images.contains_key(&paths[0]));
        assert!(cache.images.contains_key(&paths[MAX_TEXTURES + 1]));
    }
}
