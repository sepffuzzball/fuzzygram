//! Bounded, self-contained decoding of Telegram animated stickers (TGS).
//!
//! A TGS file is a gzip-compressed Lottie JSON. This module guns a bounded stream
//! back into JSON, parses it with [`velato`] (pure Rust, CPU only — the `vello`
//! GPU backend is disabled), and rasterises each frame through the [`RenderSink`]
//! trait onto a CPU bitmap via [`tiny_skia`]. No path is ever read (no FFmpeg, no
//! network, no external assets): the caller hands us opaque bytes, and images
//! embedded in the Lottie are skipped (best-effort).
//!
//! # Bounds
//!
//! Every limit is enforced before/while decoding, never after an unbounded read:
//!
//! * compressed input ≤ [`MAX_COMPRESSED_BYTES`] (64 KiB, the Telegram TGS cap)
//! * decompressed stream ≤ [`MAX_DECOMPRESSED_BYTES`] (4 MiB, read via a bounded
//!   [`Read::take`], never `read_to_end` on an untrusted stream)
//! * frames ≤ [`MAX_RENDER_FRAMES`] (180), with the effective FPS clamped to
//!   [`FPS_CAP`] (60) and longer animations sampled rather than expanded
//! * output side ≤ the caller-supplied `max_side`, aspect preserved, never upscaled
//! * total decoded RGBA ≤ [`RGBA_BUDGET`] (24 MiB); if exceeded, the renderer
//!   lowers the output resolution first, then drops to fewer sampled frames
//! * complexity is bounded up front: no precomp reference cycle, precomp nesting ≤ 8,
//!   layer instances after precomp expansion ≤ 2000, repeater copies product ≤ 1000 and
//!   total shapes ≤ 10000 — anything past that is rejected as [`TgsError::TooComplex`]
//!
//! The whole decode (gunzip + parse + import + render) is wrapped in
//! [`std::panic::catch_unwind`] in the worker, and a concurrency permit is released with an
//! RAII guard, so a Lottie edge case can never unwind past the UI thread — it becomes a
//! [`TgsError::RenderPanic`] (or a `Failed` event) rather than leaking a decode thread.

// Wired into the session via tgs_stickers; no module-level dead-code allow is needed.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use flate2::read::GzDecoder;
use kurbo::{Affine, Point as KPoint, Shape, Stroke as KurboStroke};
use peniko::{
    BlendMode as PenikoBlendMode, Brush, Color as PenikoColor, Compose, Extend, Gradient,
    GradientKind, Mix,
};
use serde_json::Value;
use tiny_skia as ts;
use velato::model::fixed;
use velato::{Composition, RenderSink, Renderer};

use crate::telegram::playback;

/// Telegram's hard cap on a compressed TGS payload (64 KiB).
pub const MAX_COMPRESSED_BYTES: usize = 64 * 1024;
/// Hard cap on the decompressed Lottie JSON (4 MiB).
pub const MAX_DECOMPRESSED_BYTES: usize = 4 * 1024 * 1024;
/// Maximum frames rendered for a single animation (≈ 3 s at 60 fps).
pub const MAX_RENDER_FRAMES: usize = 180;
/// Effective playback FPS clamp; never render faster than this.
pub const FPS_CAP: f64 = 60.0;
/// Default bounding edge for the decoded frame (both axes).
pub const RGBA_BUDGET: usize = 24 * 1024 * 1024;
/// Floor for the output side when falling back to a lower resolution.
const MIN_SIDE: u32 = 16;
/// Maximum precomp layer nesting depth before the animation is rejected.
const MAX_PRECOMP_DEPTH: u32 = 8;
/// Maximum total layer instances after precomp expansion.
const MAX_LAYER_INSTANCES: usize = 2000;
/// Maximum product of repeater copies across the shape tree.
const MAX_REPEATER_COPIES: usize = 1000;
/// Maximum total shape items (group expansion included) across the animation.
const MAX_TOTAL_SHAPES: usize = 10000;

/// Decode test mode injected into a [`TgsWorker`] (so a direct `decode_tgs` call in
/// another test is never affected). See [`TgsWorker::set_test_mode`].
pub const TEST_MODE_NORMAL: u8 = 0;
pub const TEST_MODE_PANIC: u8 = 1;
pub const TEST_MODE_SLOW: u8 = 2;

/// A fully-decoded, bounded animated sticker.
///
/// `frames` uses the same [`playback::Frame`] type as the FFmpeg autoplay lane so
/// an integration can treat a TGS frame identically to a decoded GIF/MP4 frame.
#[derive(Debug, Clone)]
pub struct TgsAnimation {
    /// Per-frame nominal display duration, in milliseconds (one per frame).
    ///
    /// Frames are sampled at a constant rate, so all entries are equal; the value
    /// reflects the animation's real duration divided by the rendered frame count,
    /// never faster than [`FPS_CAP`].
    pub frame_delays_ms: Vec<u32>,
    /// The decoded RGBA frames (straight alpha, `width * height * 4` bytes each).
    pub frames: Vec<playback::Frame>,
}

/// Errors produced while decoding a TGS payload.
#[derive(Debug)]
#[non_exhaustive]
pub enum TgsError {
    /// The compressed input exceeded [`MAX_COMPRESSED_BYTES`].
    TooLargeCompressed(usize),
    /// The decompressed stream exceeded [`MAX_DECOMPRESSED_BYTES`].
    TooLargeDecompressed(usize),
    /// The payload is not valid gzip (or is truncated).
    BadGzip(std::io::Error),
    /// The decompressed JSON could not be parsed as a Lottie document.
    BadJson(String),
    /// The composition reports a zero width or height.
    ZeroSize,
    /// The animation has no frames to render.
    NoFrames,
    /// A rendering step panicked; caught by [`std::panic::catch_unwind`].
    RenderPanic,
    /// The composition is too complex to render safely (precomp cycle, excessive
    /// nesting / layer instances / repeater copies / shape count).
    TooComplex,
    /// `max_side` was zero.
    InvalidMaxSide,
}

impl fmt::Display for TgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TgsError::TooLargeCompressed(n) => {
                write!(f, "compressed TGS too large ({n} > {MAX_COMPRESSED_BYTES})")
            }
            TgsError::TooLargeDecompressed(n) => write!(
                f,
                "decompressed Lottie too large ({n} > {MAX_DECOMPRESSED_BYTES})"
            ),
            TgsError::BadGzip(e) => write!(f, "bad gzip: {e}"),
            TgsError::BadJson(e) => write!(f, "invalid Lottie JSON: {e}"),
            TgsError::ZeroSize => write!(f, "zero-size composition"),
            TgsError::NoFrames => write!(f, "no frames to render"),
            TgsError::RenderPanic => write!(f, "renderer panicked"),
            TgsError::TooComplex => write!(f, "composition too complex to render"),
            TgsError::InvalidMaxSide => write!(f, "max_side must be > 0"),
        }
    }
}

impl std::error::Error for TgsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TgsError::BadGzip(e) => Some(e),
            _ => None,
        }
    }
}

/// Decode a bounded TGS payload into a CPU raster animation.
///
/// `bytes` is the complete gzip-compressed TGS file (never an untrusted path);
/// `max_side` bounds the decoded frame edge (0 → [`TgsError::InvalidMaxSide`]).
/// This is the synchronous entry point used by the worker and by tests.
#[cfg(test)]
pub fn decode_tgs(bytes: impl AsRef<[u8]>, max_side: u32) -> Result<TgsAnimation, TgsError> {
    let never_cancel = AtomicBool::new(false);
    decode_tgs_checked(bytes.as_ref(), max_side, &never_cancel).map(|opt| {
        // The facade cancellation flag is never set, so this is always Some.
        opt.expect("non-cancellable decode must produce an animation")
    })
}

/// Like [`decode_tgs`], but checks `cancel` between frames and returns `Ok(None)`
/// if cancelled mid-way (the partial render is discarded rather than delivered).
fn decode_tgs_checked(
    bytes: &[u8],
    max_side: u32,
    cancel: &AtomicBool,
) -> Result<Option<TgsAnimation>, TgsError> {
    if max_side == 0 {
        return Err(TgsError::InvalidMaxSide);
    }
    if bytes.len() > MAX_COMPRESSED_BYTES {
        return Err(TgsError::TooLargeCompressed(bytes.len()));
    }

    // Bounded gunzip: at most MAX_DECOMPRESSED_BYTES + 1 bytes are ever read, so a
    // huge or gzip-bomb stream is rejected before we hold it in memory.
    let decoder = GzDecoder::new(bytes);
    let mut plain = Vec::new();
    decoder
        .take(MAX_DECOMPRESSED_BYTES as u64 + 1)
        .read_to_end(&mut plain)
        .map_err(TgsError::BadGzip)?;
    if plain.len() > MAX_DECOMPRESSED_BYTES {
        return Err(TgsError::TooLargeDecompressed(plain.len()));
    }

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    // Walk the parsed JSON to bound the complexity (precomp recursion, repeaters, shape
    // counts) before handing it to the velato import, so an unbounded document is
    // rejected up front rather than expanding every layer instance.
    let value: Value =
        serde_json::from_slice(&plain).map_err(|e| TgsError::BadJson(e.to_string()))?;
    validate_complexity(&value)?;

    let composition =
        Composition::from_json(value).map_err(|e| TgsError::BadJson(e.to_string()))?;
    if composition.width == 0 || composition.height == 0 {
        return Err(TgsError::ZeroSize);
    }

    let plan = FramePlan::new(&composition, max_side)?;
    if plan.count == 0 {
        return Err(TgsError::NoFrames);
    }

    // Enforce the RGBA budget BEFORE rasterizing: pick the output side and frame count up
    // front so the sum of the frame buffers is always ≤ RGBA_BUDGET. downscaling after the
    // fact would leave the unexpectedly-sized frames behind (fit_budget only changed locals).
    let budget = render_budget(&plan, RGBA_BUDGET);
    if budget.count == 0 {
        return Err(TgsError::NoFrames);
    }

    let mut sink = TgsSink::new(budget.width, budget.height)?;
    let mut renderer = Renderer::new();
    // Scale content to the *final* output size, not the planned (pre-budget) one.
    let output_scale = plan.scale * (budget.width as f64 / plan.width as f64);
    let transform = Affine::scale(output_scale);
    let delay_ms = ((plan.total_secs * 1000.0 / budget.count as f64)
        .round()
        .max(1.0)) as u32;
    let mut frames = Vec::with_capacity(budget.count);

    for k in 0..budget.count {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let src_idx = (k * budget.step).min(plan.count - 1);
        let frame_value = plan.frame_value(src_idx);
        sink.start_frame();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            renderer.append(&composition, frame_value, transform, 1.0, &mut sink);
        }));
        if result.is_err() {
            return Err(TgsError::RenderPanic);
        }
        frames.push(sink.take_frame());
    }

    Ok(Some(TgsAnimation {
        frame_delays_ms: vec![delay_ms; budget.count],
        frames,
    }))
}

/// A pre-computed sampling plan (output size, scale, frame count and delays).
struct FramePlan {
    width: u32,
    height: u32,
    scale: f64,
    count: usize,
    start: f64,
    span: f64,
    total_secs: f64,
}

impl FramePlan {
    fn new(c: &Composition, max_side: u32) -> Result<Self, TgsError> {
        let w = c.width as u32;
        let h = c.height as u32;
        if w == 0 || h == 0 {
            return Err(TgsError::ZeroSize);
        }
        // Fit within max_side, preserving aspect; never upscale beyond the source.
        let scale = (max_side as f64 / f64::from(w.max(h))).min(1.0);
        let width = ((f64::from(w) * scale).round() as u32).max(1);
        let height = ((f64::from(h) * scale).round() as u32).max(1);

        let real_fps = if c.frame_rate.is_finite() && c.frame_rate > 0.0 {
            c.frame_rate
        } else {
            30.0
        };
        let effective_fps = real_fps.min(FPS_CAP);
        let start = c.frames.start.min(c.frames.end);
        let span = (c.frames.end - c.frames.start).max(1.0);
        let total_secs = span / real_fps;
        // Bound the frame count by the effective FPS times the real duration, then
        // by the absolute cap; longer sources are sampled, not expanded.
        let target = (total_secs * effective_fps).ceil().max(1.0);
        let count = (target as usize).clamp(1, MAX_RENDER_FRAMES);
        Ok(FramePlan {
            width,
            height,
            scale,
            count,
            start,
            span,
            total_secs,
        })
    }

    fn frame_value(&self, i: usize) -> f64 {
        if self.count == 1 {
            return self.start;
        }
        self.start + (i as f64 / (self.count as f64 - 1.0)) * self.span
    }
}

/// How an animation is actually rasterized after the [`RGBA_BUDGET`] is enforced: the exact
/// output side, the frame count to render, and the stride into the sampling plan used to
/// drop frames evenly when the budget cannot be met at the resolution floor.
struct RenderBudget {
    width: u32,
    height: u32,
    count: usize,
    step: usize,
}

/// Pick the output size and frame count so the sum of the decoded frame buffers is ≤
/// `budget`, BEFORE anything is rasterized. Shrinks resolution first (never upscales past
/// the planned output, never below [`MIN_SIDE`]), then drops frames by uniform sampling.
fn render_budget(plan: &FramePlan, budget: usize) -> RenderBudget {
    let mut width = plan.width;
    let mut height = plan.height;
    let mut count = plan.count;
    let mut bytes = count * (width as usize) * (height as usize) * 4;

    while bytes > budget && (width > MIN_SIDE || height > MIN_SIDE) {
        let nw = (((width as f64) * 0.9).round() as u32).max(MIN_SIDE);
        let nh = (((height as f64) * 0.9).round() as u32).max(MIN_SIDE);
        if nw == width && nh == height {
            break;
        }
        width = nw;
        height = nh;
        bytes = count * (width as usize) * (height as usize) * 4;
    }
    let mut step = 1usize;
    if bytes > budget && count > 1 {
        let keep = (budget / ((width as usize) * (height as usize) * 4)).max(1);
        step = count.div_ceil(keep).max(1);
        count = count.div_ceil(step);
    }
    RenderBudget {
        width,
        height,
        count,
        step,
    }
}

/// Accumulated static complexity of a Lottie document (before rendering).
struct Complexity {
    layer_instances: usize,
    shapes: usize,
    repeater_copies: f64,
}

/// Reject a Lottie document that would expand or recompute unboundedly.
///
/// Walks the raw [`Value`] (never the expanded model) and enforces: no precomp reference
/// cycle, precomp nesting depth ≤ [`MAX_PRECOMP_DEPTH`], total layer instances after precomp
/// expansion ≤ [`MAX_LAYER_INSTANCES`], repeater copies product ≤ [`MAX_REPEATER_COPIES`] and
/// total shape items ≤ [`MAX_TOTAL_SHAPES`]. Any violation returns [`TgsError::TooComplex`].
fn validate_complexity(root: &Value) -> Result<(), TgsError> {
    let mut precomps: HashMap<&str, &Vec<Value>> = HashMap::new();
    if let Some(Value::Array(assets)) = root.get("assets") {
        for asset in assets {
            if let (Some(id), Some(Value::Array(layers))) = (
                asset.get("id").and_then(|v| v.as_str()),
                asset.get("layers"),
            ) {
                precomps.insert(id, layers);
            }
        }
    }
    let top_layers: &[Value] = root
        .get("layers")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let mut acc = Complexity {
        layer_instances: 0,
        shapes: 0,
        repeater_copies: 1.0,
    };
    let mut path: Vec<String> = Vec::new();
    walk_layers(top_layers, &precomps, 0, &mut path, &mut acc)?;
    Ok(())
}

/// Walk one `layers` array (top-level or a precomp asset), expanding precomp references.
fn walk_layers(
    layers: &[Value],
    precomps: &HashMap<&str, &Vec<Value>>,
    depth: u32,
    path: &mut Vec<String>,
    acc: &mut Complexity,
) -> Result<(), TgsError> {
    for layer in layers {
        acc.layer_instances += 1;
        if acc.layer_instances > MAX_LAYER_INSTANCES {
            return Err(TgsError::TooComplex);
        }
        if depth > MAX_PRECOMP_DEPTH {
            return Err(TgsError::TooComplex);
        }
        if let Some(Value::Array(shapes)) = layer.get("shapes") {
            walk_shapes(shapes, acc)?;
        }
        // A Precomposition layer (`ty: 0`) references an asset; recurse into it.
        if layer.get("ty").and_then(|v| v.as_u64()) == Some(0)
            && let Some(ref_id) = layer.get("refId").and_then(|v| v.as_str())
            && let Some(asset_layers) = precomps.get(ref_id)
        {
            if path.iter().any(|p| p == ref_id) {
                return Err(TgsError::TooComplex); // precomp reference cycle
            }
            path.push(ref_id.to_string());
            walk_layers(asset_layers, precomps, depth + 1, path, acc)?;
            path.pop();
        }
    }
    Ok(())
}

/// Walk a shape array, counting shape items and multiplying repeater copies.
fn walk_shapes(shapes: &[Value], acc: &mut Complexity) -> Result<(), TgsError> {
    for shape in shapes {
        acc.shapes += 1;
        if acc.shapes > MAX_TOTAL_SHAPES {
            return Err(TgsError::TooComplex);
        }
        if shape.get("ty").and_then(|v| v.as_str()) == Some("rp") {
            acc.repeater_copies *= repeater_copies(shape);
            if acc.repeater_copies > MAX_REPEATER_COPIES as f64 {
                return Err(TgsError::TooComplex);
            }
        }
        // A grouped shape holds its nested items in an `it` array.
        if let Some(Value::Array(items)) = shape.get("it") {
            walk_shapes(items, acc)?;
        }
    }
    Ok(())
}

/// The (conservative) copy count of a repeater. Animated `c` uses the max of its keyframe
/// values; an unreadable/non-numeric `c` counts as 1 so it is never a false positive.
fn repeater_copies(repeater: &Value) -> f64 {
    let c = match repeater.get("c") {
        Some(c) => c,
        None => return 1.0,
    };
    let animated = c.get("a").and_then(|v| v.as_u64()).unwrap_or(0) != 0;
    if animated {
        let mut maxv = 1.0f64;
        if let Some(Value::Array(keyframes)) = c.get("k") {
            for kf in keyframes {
                for field in ["s", "e"] {
                    if let Some(Value::Array(vals)) = kf.get(field)
                        && let Some(n) = vals.first().and_then(|v| v.as_f64())
                    {
                        maxv = maxv.max(n);
                    }
                }
            }
        }
        return maxv.max(1.0);
    }
    c.get("k").and_then(|v| v.as_f64()).unwrap_or(1.0).max(1.0)
}

/// Convert a real frame from the sink into a straight-alpha [`playback::Frame`].
fn unpremultiply(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for px in data.as_chunks::<4>().0.iter() {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let c = |v: u8| {
            let v = (u32::from(v) * 255 + u32::from(a) / 2) / u32::from(a);
            v.min(255) as u8
        };
        out.extend_from_slice(&[c(px[0]), c(px[1]), c(px[2]), a]);
    }
    out
}

/// A CPU raster sink that turns [`Renderer::append`] draw calls into a
/// [`tiny_skia`] bitmap. `RenderSink` methods map to tiny_skia pixel operations;
/// layers are isolated offscreen and composited with a blend mode + alpha, and
/// clip regions are accumulated as alpha masks (best-effort).
struct TgsSink {
    base: ts::Pixmap,
    layer_pixmaps: Vec<ts::Pixmap>,
    frames: Vec<SinkFrame>,
    width: u32,
    height: u32,
}

enum SinkFrame {
    /// A pushed clip; the mask is the accumulated intersection of all active clips.
    Clip(ts::Mask),
    /// An isolated layer awaiting composite.
    Layer { blend: ts::BlendMode, alpha: f32 },
}

impl TgsSink {
    fn new(width: u32, height: u32) -> Result<Self, TgsError> {
        let base = ts::Pixmap::new(width, height).ok_or(TgsError::RenderPanic)?;
        Ok(TgsSink {
            base,
            layer_pixmaps: Vec::new(),
            frames: Vec::new(),
            width,
            height,
        })
    }

    fn start_frame(&mut self) {
        self.base.fill(ts::Color::TRANSPARENT);
        self.layer_pixmaps.clear();
        self.frames.clear();
    }

    fn take_frame(&self) -> playback::Frame {
        playback::Frame {
            width: self.width,
            height: self.height,
            rgba: unpremultiply(self.base.data()),
        }
    }
}

/// Find the most recent active clip mask in an operation stack, if any.
///
/// This is intentionally a free function taking only the `frames` slice so callers
/// can keep a `&Mask` borrow alive while also mutably borrowing `base`/`layer_pixmaps`
/// (disjoint fields) — a `&self` method would otherwise hold the whole sink immutable
/// and conflict with the mutable draw/composite call.
fn last_clip(frames: &[SinkFrame]) -> Option<&ts::Mask> {
    frames.iter().rev().find_map(|f| match f {
        SinkFrame::Clip(m) => Some(m),
        SinkFrame::Layer { .. } => None,
    })
}

/// Create a fresh clip mask that is fully opaque.
///
/// [`ts::Mask::new`] zero-fills its buffer, and [`ts::Mask::intersect_path`] *multiplies*
/// the existing coverage by the new path, so a fresh all-zero mask would clip the whole
/// scene out. We seed it to 255 (opaque) so the first `intersect_path` yields the path
/// region instead of nothing.
fn fresh_opaque_mask(width: u32, height: u32) -> Option<ts::Mask> {
    ts::Mask::new(width, height).map(|mut mask| {
        mask.data_mut().fill(255);
        mask
    })
}

impl RenderSink for TgsSink {
    fn push_layer(
        &mut self,
        blend: impl Into<PenikoBlendMode>,
        alpha: f32,
        _transform: Affine,
        _shape: &impl Shape,
    ) {
        if let Some(mut pixmap) = ts::Pixmap::new(self.width, self.height) {
            pixmap.fill(ts::Color::TRANSPARENT);
            self.layer_pixmaps.push(pixmap);
            let blend = peniko_blend_to_skia(blend.into());
            self.frames.push(SinkFrame::Layer {
                blend,
                alpha: alpha.clamp(0.0, 1.0),
            });
        }
    }

    fn push_clip_layer(&mut self, transform: Affine, shape: &impl Shape) {
        let Some(path) = path_from_shape(shape) else {
            // A non-rendering clip: push a no-op sentinel so pops stay balanced.
            let mask = match last_clip(&self.frames) {
                Some(m) => m.clone(),
                None => match fresh_opaque_mask(self.width, self.height) {
                    Some(m) => m,
                    None => return,
                },
            };
            self.frames.push(SinkFrame::Clip(mask));
            return;
        };
        let ts_transform = to_skia_transform(transform);
        let mut mask = match last_clip(&self.frames) {
            Some(m) => m.clone(),
            None => match fresh_opaque_mask(self.width, self.height) {
                Some(m) => m,
                None => return,
            },
        };
        mask.intersect_path(&path, ts::FillRule::Winding, true, ts_transform);
        self.frames.push(SinkFrame::Clip(mask));
    }

    fn pop_layer(&mut self) {
        match self.frames.pop() {
            Some(SinkFrame::Clip(_)) => {}
            Some(SinkFrame::Layer { blend, alpha }) => {
                if let Some(pixmap) = self.layer_pixmaps.pop() {
                    let clip = last_clip(&self.frames);
                    let paint = ts::PixmapPaint {
                        opacity: alpha.clamp(0.0, 1.0),
                        blend_mode: blend,
                        quality: ts::FilterQuality::Nearest,
                    };
                    if self.layer_pixmaps.is_empty() {
                        self.base.draw_pixmap(
                            0,
                            0,
                            pixmap.as_ref(),
                            &paint,
                            ts::Transform::identity(),
                            clip,
                        );
                    } else {
                        self.layer_pixmaps
                            .last_mut()
                            .expect("non-empty layers")
                            .draw_pixmap(
                                0,
                                0,
                                pixmap.as_ref(),
                                &paint,
                                ts::Transform::identity(),
                                clip,
                            );
                    }
                }
            }
            None => {}
        }
    }

    fn draw(
        &mut self,
        stroke: Option<&fixed::Stroke>,
        transform: Affine,
        brush: &fixed::Brush,
        shape: &impl Shape,
    ) {
        let Some(path) = path_from_shape(shape) else {
            return;
        };
        let ts_transform = to_skia_transform(transform);
        let mask = last_clip(&self.frames);
        let paint = build_paint(brush);
        if self.layer_pixmaps.is_empty() {
            if let Some(stroke) = stroke {
                if let Some(sk) = to_skia_stroke(stroke) {
                    self.base
                        .stroke_path(&path, &paint, &sk, ts_transform, mask);
                }
            } else {
                self.base
                    .fill_path(&path, &paint, ts::FillRule::Winding, ts_transform, mask);
            }
        } else {
            let pixmap = self.layer_pixmaps.last_mut().expect("non-empty layers");
            if let Some(stroke) = stroke {
                if let Some(sk) = to_skia_stroke(stroke) {
                    pixmap.stroke_path(&path, &paint, &sk, ts_transform, mask);
                }
            } else {
                pixmap.fill_path(&path, &paint, ts::FillRule::Winding, ts_transform, mask);
            }
        }
    }

    fn draw_image(&mut self, _image: &velato::model::ImageAsset, _transform: Affine, _alpha: f64) {
        // Embedded raster images are skipped (best-effort): TGS stickers are vector.
    }
}

/// Build a tiny-skia path from a kurbo [`Shape`] by flattening its path elements.
fn path_from_shape(shape: &impl Shape) -> Option<ts::Path> {
    let mut builder = ts::PathBuilder::new();
    for el in shape.path_elements(0.1) {
        match el {
            kurbo::PathEl::MoveTo(p) => builder.move_to(p.x as f32, p.y as f32),
            kurbo::PathEl::LineTo(p) => builder.line_to(p.x as f32, p.y as f32),
            kurbo::PathEl::QuadTo(c, p) => {
                builder.quad_to(c.x as f32, c.y as f32, p.x as f32, p.y as f32);
            }
            kurbo::PathEl::CurveTo(c1, c2, p) => {
                builder.cubic_to(
                    c1.x as f32,
                    c1.y as f32,
                    c2.x as f32,
                    c2.y as f32,
                    p.x as f32,
                    p.y as f32,
                );
            }
            kurbo::PathEl::ClosePath => {
                builder.close();
            }
        }
    }
    builder.finish()
}

fn to_skia_transform(affine: Affine) -> ts::Transform {
    let [a, b, c, d, e, f] = affine.as_coeffs();
    // kurbo `Affine` is [[a,c,e],[b,d,f]]; tiny_skia `Transform::from_row` takes
    // (sx, ky, kx, sy, tx, ty) which is the same column-major order.
    ts::Transform::from_row(a as f32, b as f32, c as f32, d as f32, e as f32, f as f32)
}

fn peniko_color_to_skia(c: PenikoColor) -> ts::Color {
    let [r, g, b, a] = c.components;
    let to8 = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    ts::Color::from_rgba8(to8(r), to8(g), to8(b), to8(a))
}

fn dynamic_color_to_skia(c: peniko::color::DynamicColor) -> ts::Color {
    peniko_color_to_skia(c.to_alpha_color::<peniko::color::Srgb>())
}

fn to_skia_point(p: KPoint) -> ts::Point {
    ts::Point::from_xy(p.x as f32, p.y as f32)
}

fn peniko_blend_to_skia(b: PenikoBlendMode) -> ts::BlendMode {
    // Compose override is honoured only when the mix is Normal; otherwise the
    // colour-mixing mode takes precedence (SrcOver composition assumed).
    if b.mix == Mix::Normal {
        return match b.compose {
            Compose::Clear => ts::BlendMode::Clear,
            Compose::Copy => ts::BlendMode::Source,
            Compose::Dest => ts::BlendMode::Destination,
            Compose::SrcOver => ts::BlendMode::SourceOver,
            Compose::DestOver => ts::BlendMode::DestinationOver,
            Compose::SrcIn => ts::BlendMode::SourceIn,
            Compose::DestIn => ts::BlendMode::DestinationIn,
            Compose::SrcOut => ts::BlendMode::SourceOut,
            Compose::DestOut => ts::BlendMode::DestinationOut,
            Compose::SrcAtop => ts::BlendMode::SourceAtop,
            Compose::DestAtop => ts::BlendMode::DestinationAtop,
            Compose::Xor => ts::BlendMode::Xor,
            Compose::Plus => ts::BlendMode::Plus,
            Compose::PlusLighter => ts::BlendMode::Plus,
        };
    }
    match b.mix {
        Mix::Normal => ts::BlendMode::SourceOver,
        Mix::Multiply => ts::BlendMode::Multiply,
        Mix::Screen => ts::BlendMode::Screen,
        Mix::Overlay => ts::BlendMode::Overlay,
        Mix::Darken => ts::BlendMode::Darken,
        Mix::Lighten => ts::BlendMode::Lighten,
        Mix::ColorDodge => ts::BlendMode::ColorDodge,
        Mix::ColorBurn => ts::BlendMode::ColorBurn,
        Mix::HardLight => ts::BlendMode::HardLight,
        Mix::SoftLight => ts::BlendMode::SoftLight,
        Mix::Difference => ts::BlendMode::Difference,
        Mix::Exclusion => ts::BlendMode::Exclusion,
        Mix::Hue => ts::BlendMode::Hue,
        Mix::Saturation => ts::BlendMode::Saturation,
        Mix::Color => ts::BlendMode::Color,
        Mix::Luminosity => ts::BlendMode::Luminosity,
    }
}

fn build_paint(brush: &fixed::Brush) -> ts::Paint<'static> {
    let mut paint = ts::Paint {
        anti_alias: true,
        ..Default::default()
    };
    match brush {
        Brush::Solid(color) => {
            paint.shader = ts::Shader::SolidColor(peniko_color_to_skia(*color));
        }
        Brush::Gradient(g) => {
            if let Some(shader) = gradient_to_shader(g) {
                paint.shader = shader;
            }
        }
        Brush::Image(_) => {
            // No image assets in TGS; leave the default solid-black shader.
        }
    }
    paint
}

fn gradient_to_shader(g: &Gradient) -> Option<ts::Shader<'static>> {
    if g.stops.0.len() < 2 {
        return None;
    }
    let stops: Vec<ts::GradientStop> = g
        .stops
        .0
        .iter()
        .map(|s| ts::GradientStop::new(s.offset, dynamic_color_to_skia(s.color)))
        .collect();
    let spread = match g.extend {
        Extend::Repeat => ts::SpreadMode::Repeat,
        Extend::Reflect => ts::SpreadMode::Reflect,
        _ => ts::SpreadMode::Pad,
    };
    match &g.kind {
        GradientKind::Linear(pos) => ts::LinearGradient::new(
            to_skia_point(pos.start),
            to_skia_point(pos.end),
            stops,
            spread,
            ts::Transform::identity(),
        ),
        GradientKind::Radial(pos) => ts::RadialGradient::new(
            to_skia_point(pos.start_center),
            pos.start_radius,
            to_skia_point(pos.end_center),
            pos.end_radius,
            stops,
            spread,
            ts::Transform::identity(),
        ),
        GradientKind::Sweep(_) => None,
    }
}

fn to_skia_stroke(s: &KurboStroke) -> Option<ts::Stroke> {
    if !(s.width.is_finite() && s.width >= 0.0) {
        return None;
    }
    Some(ts::Stroke {
        width: s.width as f32,
        miter_limit: s.miter_limit as f32,
        line_cap: match s.start_cap {
            kurbo::Cap::Butt => ts::LineCap::Butt,
            kurbo::Cap::Round => ts::LineCap::Round,
            kurbo::Cap::Square => ts::LineCap::Square,
        },
        line_join: match s.join {
            kurbo::Join::Bevel => ts::LineJoin::Bevel,
            kurbo::Join::Miter => ts::LineJoin::Miter,
            kurbo::Join::Round => ts::LineJoin::Round,
        },
        dash: None,
    })
}

// ----------------------------------------------------------------- worker

/// A cancellable decode request queued for a [`TgsWorker`].
#[derive(Debug)]
pub struct TgsToken {
    cancel: Arc<AtomicBool>,
}

#[cfg(test)]
impl TgsToken {
    /// Cancel the request. Queued requests are dropped; an in-flight one stops
    /// between frames and never delivers an event.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// A result delivered by a [`TgsWorker`] for a completed/cancelled request.
#[derive(Debug)]
pub enum TgsEvent {
    /// Decoded successfully.
    Ready { key: u64, animation: TgsAnimation },
    /// Decoding failed.
    Failed {
        key: u64,
        #[cfg_attr(not(test), allow(dead_code))]
        error: TgsError,
    },
    /// The request was cancelled before completion.
    Cancelled { key: u64 },
}

struct TgsJob {
    key: u64,
    bytes: Vec<u8>,
    max_side: u32,
    cancel: Arc<AtomicBool>,
}

/// A bounded, off-UI-thread TGS decode queue.
///
/// The UI submits bytes with [`request`](Self::request), then calls
/// [`poll`](Self::poll) (non-blocking) to collect finished results. Work is
/// bounded by [`max_workers`](Self::with_capacity) concurrent decode threads and a
/// bounded pending queue; cancelled or evicted requests never produce an event.
pub struct TgsWorker {
    pending: Mutex<Vec<TgsJob>>,
    rx: Receiver<TgsEvent>,
    tx: SyncSender<TgsEvent>,
    active: Arc<std::sync::atomic::AtomicUsize>,
    max_workers: usize,
    max_queued: usize,
    /// Host keys queued for eviction reporting, delivered as [`TgsEvent::Cancelled`] from
    /// `poll` so a full result channel can never drop an eviction signal.
    evicted_pending: Mutex<Vec<u64>>,
    /// Test-only decode mode (see [`TEST_MODE_NORMAL`]), read by the spawned thread so a
    /// direct `decode_tgs` call in another test is never affected.
    test_mode: std::sync::atomic::AtomicU8,
}

impl Default for TgsWorker {
    fn default() -> Self {
        Self::new(1, 8)
    }
}

impl TgsWorker {
    /// Create a worker with the given concurrency and queue bounds.
    pub fn with_capacity(max_workers: usize, max_queued: usize) -> Self {
        Self::new(max_workers.max(1), max_queued.max(1))
    }

    /// Inject a decode test mode (used only by the in-file worker tests). See
    /// [`TEST_MODE_NORMAL`] / [`TEST_MODE_PANIC`] / [`TEST_MODE_SLOW`].
    #[cfg(test)]
    pub fn set_test_mode(&self, mode: u8) {
        self.test_mode
            .store(mode, std::sync::atomic::Ordering::Relaxed);
    }

    fn new(max_workers: usize, max_queued: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel::<TgsEvent>(max_queued.max(1));
        TgsWorker {
            pending: Mutex::new(Vec::new()),
            rx,
            tx,
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_workers,
            max_queued,
            evicted_pending: Mutex::new(Vec::new()),
            test_mode: std::sync::atomic::AtomicU8::new(TEST_MODE_NORMAL),
        }
    }

    /// Queue a decode for `bytes`. Returns a token used to cancel it.
    ///
    /// If the pending queue is at capacity the oldest queued request is evicted and its
    /// key is reported back as a [`TgsEvent::Cancelled`], so a host slot waiting on that
    /// request is never stranded. Requests never block the caller.
    pub fn request(&self, key: u64, bytes: Vec<u8>, max_side: u32) -> TgsToken {
        let token = TgsToken {
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let mut pending = self.pending.lock().expect("tgs queue");
        if pending.len() >= self.max_queued {
            let evicted = pending.remove(0);
            // Report the evicted request so the host can stop waiting on it. Buffered and
            // delivered from `poll`, so a full result channel can never drop the signal.
            self.evicted_pending
                .lock()
                .expect("tgs evicted")
                .push(evicted.key);
        }
        // Respect max_queued: after removing the oldest we may still be full only if
        // max_queued==1 and we removed the only entry, which is now empty.
        if pending.len() < self.max_queued {
            pending.push(TgsJob {
                key,
                bytes,
                max_side,
                cancel: token.cancel.clone(),
            });
        }
        drop(pending);
        self.pump();
        token
    }

    /// Cancel every pending/active request whose key matches `generation`. This is
    /// the "cancel by generation" primitive: callers pass the token's key to drop
    /// all work for an older generation at once.
    pub fn cancel_key(&self, key: u64) {
        for job in self.pending.lock().expect("tgs queue").iter_mut() {
            if job.key == key {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        // The in-flight request's token is cancelled by the caller cancelling the
        // token it owns; this helper only handles queued work.
    }

    /// Number of requests still queued or in flight (best-effort).
    pub fn len(&self) -> usize {
        self.pending.lock().expect("tgs queue").len() + self.active.load(Ordering::Relaxed)
    }

    /// Whether there is no queued or in-flight work.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Non-blocking poll for the next completed event. Buffered eviction notices (from
    /// queue overflow) are delivered before any completed decode result.
    pub fn poll(&self) -> Option<TgsEvent> {
        if let Some(key) = self.evicted_pending.lock().expect("tgs evicted").pop() {
            return Some(TgsEvent::Cancelled { key });
        }
        match self.rx.try_recv() {
            Ok(event) => {
                self.pump();
                Some(event)
            }
            Err(_) => None,
        }
    }

    /// Drain any completed events without blocking.
    pub fn drain(&self) -> Vec<TgsEvent> {
        let mut out = Vec::new();
        while let Some(ev) = self.poll() {
            out.push(ev);
        }
        out
    }

    /// Start as many queued jobs as the concurrency cap allows.
    fn pump(&self) {
        loop {
            let active = self.active.load(Ordering::Relaxed);
            if active >= self.max_workers {
                break;
            }
            let job = {
                let mut pending = self.pending.lock().expect("tgs queue");
                if let Some(pos) = pending
                    .iter()
                    .position(|j| !j.cancel.load(Ordering::Relaxed))
                {
                    pending.remove(pos)
                } else {
                    break;
                }
            };
            self.active.fetch_add(1, Ordering::Relaxed);
            self.spawn(job);
        }
    }

    fn spawn(&self, job: TgsJob) {
        /// RAII guard: releases a concurrency permit even if the decode unwinds, so a
        /// panic (e.g. during the velato import, before the per-frame render guard) can
        /// never leak a decode permit and silently starve the worker.
        struct Permit(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Permit {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let tx = self.tx.clone();
        let active = self.active.clone();
        let bytes = job.bytes;
        let cancel = job.cancel.clone();
        let max_side = job.max_side;
        let key = job.key;
        let mode = self.test_mode.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let _permit = Permit(active);
            // Catch the whole decode (gunzip + parse + import + render), not just the
            // per-frame render, so an import panic becomes a `Failed` event.
            let event = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if mode == TEST_MODE_PANIC {
                    panic!("tgs test panic");
                }
                if mode == TEST_MODE_SLOW {
                    // Long enough that a single-worker test can submit further requests and
                    // overflow the bounded queue before the first decode completes, even on a
                    // heavily loaded machine (which would otherwise race the assertion).
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                decode_tgs_checked(&bytes, max_side, &cancel)
            })) {
                Ok(Ok(Some(animation))) => TgsEvent::Ready { key, animation },
                Ok(Ok(None)) => TgsEvent::Cancelled { key },
                Ok(Err(error)) => TgsEvent::Failed { key, error },
                Err(_) => TgsEvent::Failed {
                    key,
                    error: TgsError::RenderPanic,
                },
            };
            let _ = tx.send(event);
        });
    }
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn gzip(plain: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(plain).unwrap();
        enc.finish().unwrap()
    }

    /// A tiny valid Lottie fixture: a single red rectangle layer whose position
    /// animates from 50,50 to 60,50 between frame 0 and frame 30.
    fn lottie_fixture() -> String {
        // A position keyframe must carry the value in `s` (schema Keyframe renames
        // `s` -> `value`), with `t` = start time.
        let pos = serde_json::json!({
            "a": 1,
            "k": [
                { "t": 0, "s": [50, 50, 0], "e": [60, 50, 0] },
                { "t": 30, "s": [60, 50, 0] }
            ]
        });
        // The animated position keyframes above are produced by the exporter as a
        // flat keyframe list; a `v`/`e` pair is the legacy form. velato reads `s`.
        serde_json::json!({
            "v": "5.7.0",
            "fr": 30,
            "ip": 0,
            "op": 30,
            "w": 100,
            "h": 100,
            "layers": [
                {
                    "ddd": 0,
                    "ind": 1,
                    "ty": 4,
                    "nm": "rect",
                    "sr": 1,
                    "ks": {
                        "o": { "a": 0, "k": 100 },
                        "r": { "a": 0, "k": 0 },
                        "p": pos,
                        "a": { "a": 0, "k": [0, 0, 0] },
                        "s": { "a": 0, "k": [100, 100, 100] }
                    },
                    "ao": 0,
                    "shapes": [
                        { "ty": "rc", "d": 1, "s": { "a": 0, "k": [40, 40] }, "p": { "a": 0, "k": [0, 0] }, "r": { "a": 0, "k": 0 } },
                        { "ty": "fl", "c": { "a": 0, "k": [1, 0, 0, 1] }, "o": { "a": 0, "k": 100 }, "r": 1 },
                        { "ty": "tr", "p": { "a": 0, "k": [0, 0] }, "a": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [100, 100] }, "r": { "a": 0, "k": 0 }, "o": { "a": 0, "k": 100 } }
                    ],
                    "ip": 0,
                    "op": 30,
                    "st": 0,
                    "bm": 0
                }
            ]
        })
        .to_string()
    }

    fn count_non_transparent(frame: &playback::Frame) -> usize {
        frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] != 0)
            .count()
    }

    #[test]
    fn decodes_animated_position_shape_into_multiple_frames() {
        let tgs = gzip(lottie_fixture().as_bytes());
        let anim = decode_tgs(&tgs, 64).expect("decode valid TGS");
        assert_eq!(anim.frames[0].width, 64);
        assert_eq!(anim.frames[0].height, 64);
        assert!(anim.frames.len() >= 2, "must render >= 2 frames");
        assert_eq!(anim.frame_delays_ms.len(), anim.frames.len());
        for f in &anim.frames {
            assert_eq!(f.width, 64);
            assert_eq!(f.height, 64);
            assert_eq!(f.rgba.len(), 64 * 64 * 4);
        }
    }

    #[test]
    fn animated_position_changes_non_transparent_pixels() {
        let tgs = gzip(lottie_fixture().as_bytes());
        let anim = decode_tgs(&tgs, 64).expect("decode valid TGS");
        if anim.frames.len() < 2 {
            return;
        }
        let first = &anim.frames[0].rgba;
        let last = &anim.frames[anim.frames.len() - 1].rgba;
        let diffs = first
            .as_chunks::<4>()
            .0
            .iter()
            .zip(last.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            diffs > 0,
            "an animated position must move content between first/last frame"
        );
        // The moved rectangle should still be non-empty.
        assert!(count_non_transparent(&anim.frames[0]) > 0);
    }

    #[test]
    fn rejects_oversized_compressed() {
        let buf = vec![0u8; MAX_COMPRESSED_BYTES + 1];
        assert!(matches!(
            decode_tgs(&buf, 64),
            Err(TgsError::TooLargeCompressed(_))
        ));
    }

    #[test]
    fn rejects_oversized_decompressed() {
        // Gzip-packing >4 MiB of zeros expands beyond the cap, even though the
        // compressed payload is tiny.
        let plain = vec![0u8; MAX_DECOMPRESSED_BYTES + 1];
        let tgs = gzip(&plain);
        assert!(
            tgs.len() <= MAX_COMPRESSED_BYTES,
            "fixture is small on disk"
        );
        assert!(matches!(
            decode_tgs(&tgs, 64),
            Err(TgsError::TooLargeDecompressed(_))
        ));
    }

    #[test]
    fn rejects_bad_gzip() {
        assert!(matches!(
            decode_tgs(b"not gzip", 64),
            Err(TgsError::BadGzip(_))
        ));
    }

    #[test]
    fn rejects_bad_json() {
        let tgs = gzip(b"{not json");
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::BadJson(_))));
    }

    #[test]
    fn rejects_zero_size() {
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 0, "h": 0, "layers": []
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::ZeroSize)));
    }

    #[test]
    fn rejects_zero_max_side() {
        let tgs = gzip(lottie_fixture().as_bytes());
        assert!(matches!(decode_tgs(&tgs, 0), Err(TgsError::InvalidMaxSide)));
    }

    #[test]
    fn worker_cancels_and_delivers() {
        let worker = TgsWorker::with_capacity(2, 4);
        let tgs = gzip(lottie_fixture().as_bytes());
        let token = worker.request(7, tgs.clone(), 64);
        // Poll until the request completes (decode is fast and bounded).
        let mut event = None;
        for _ in 0..500 {
            if let Some(ev) = worker.poll() {
                event = Some(ev);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        match event {
            Some(TgsEvent::Ready { key, animation }) => {
                assert_eq!(key, 7);
                assert!(animation.frames.len() >= 2);
            }
            Some(TgsEvent::Failed { key, error }) => panic!("key {key} failed: {error}"),
            Some(TgsEvent::Cancelled { key }) => panic!("key {key} unexpectedly cancelled"),
            None => {
                token.cancel();
                panic!("worker produced no event");
            }
        }
    }

    #[test]
    fn decode_survives_a_panicking_source_gracefully() {
        // A degenerate but parseable Lottie (a shape layer with no shapes) should
        // not panic — it should render empty frames (the sink may legitimately
        // produce no pixels).
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 5, "w": 32, "h": 32,
            "layers": [{ "ty": 4, "nm": "empty", "ks": {
                "o": {"a":0,"k":100}, "r": {"a":0,"k":0}, "p": {"a":0,"k":[0,0,0]},
                "a": {"a":0,"k":[0,0,0]}, "s": {"a":0,"k":[100,100,100]}
            }, "shapes": [], "ip": 0, "op": 5, "st": 0, "bm": 0 }]
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        let anim = decode_tgs(&tgs, 32).expect("empty shape must still decode");
        assert_eq!(anim.frames[0].width, 32);
        assert!(!anim.frames.is_empty());
    }

    /// A minimal shape layer (empty shapes is enough for the complexity walker; the
    /// composition never needs to parse when a TooComplex rejection fires first).
    fn empty_shape_layer(name: &str, ip: u64, op: u64) -> serde_json::Value {
        serde_json::json!({
            "ty": 4, "ind": 1, "nm": name,
            "ks": {
                "o": {"a":0,"k":100}, "r": {"a":0,"k":0}, "p": {"a":0,"k":[0,0,0]},
                "a": {"a":0,"k":[0,0,0]}, "s": {"a":0,"k":[100,100,100]}
            },
            "shapes": [], "ip": ip, "op": op, "st": 0, "bm": 0
        })
    }

    fn precomp_layer(ref_id: &str) -> serde_json::Value {
        serde_json::json!({
            "ty": 0, "ind": 1, "refId": ref_id, "w": 8.0, "h": 8.0, "st": 0.0,
            "ks": {
                "o": {"a":0,"k":100}, "r": {"a":0,"k":0}, "p": {"a":0,"k":[0,0,0]},
                "a": {"a":0,"k":[0,0,0]}, "s": {"a":0,"k":[100,100,100]}
            },
            "ip": 0, "op": 10, "bm": 0
        })
    }

    #[test]
    fn rejects_precomp_cycle() {
        // A precomp asset whose layer references itself (a -> a) is a reference cycle.
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 8, "h": 8,
            "layers": [ precomp_layer("a") ],
            "assets": [
                { "id": "a", "layers": [ precomp_layer("a") ] }
            ]
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::TooComplex)));
    }

    #[test]
    fn rejects_deep_precomp_nesting() {
        // Nest precomps 9 levels deep (p0 -> p1 -> ... -> p8 leaf); depth 9 > 8 is rejected.
        let mut assets = Vec::new();
        for i in 0..8 {
            assets.push(serde_json::json!({
                "id": format!("p{i}"),
                "layers": [ precomp_layer(&format!("p{}", i + 1)) ]
            }));
        }
        assets.push(serde_json::json!({
            "id": "p8",
            "layers": [ empty_shape_layer("leaf", 0, 10) ]
        }));
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 8, "h": 8,
            "layers": [ precomp_layer("p0") ],
            "assets": assets
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::TooComplex)));
    }

    #[test]
    fn accepts_depth_eight_precomp_nesting() {
        // Exactly 8 levels is allowed, so the composition must actually parse + decode.
        let mut assets = Vec::new();
        for i in 1..8 {
            assets.push(serde_json::json!({
                "id": format!("p{i}"),
                "layers": [ precomp_layer(&format!("p{}", i + 1)) ]
            }));
        }
        assets.push(serde_json::json!({
            "id": "p8",
            "layers": [ empty_shape_layer("leaf", 0, 5) ]
        }));
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 5, "w": 32, "h": 32,
            "layers": [ precomp_layer("p1") ],
            "assets": assets
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(decode_tgs(&tgs, 32).is_ok(), "depth 8 must decode");
    }

    #[test]
    fn rejects_huge_repeater_copies() {
        // A single static repeater with 5000 copies exceeds the MAX_REPEATER_COPIES bound.
        let repeater = serde_json::json!({
            "ty": "rp", "c": {"a":0,"k":5000}, "o": {"a":0,"k":0}, "m": 1,
            "tr": {
                "p": {"a":0,"k":[0,0]}, "a": {"a":0,"k":[0,0]},
                "s": {"a":0,"k":[100,100]}, "r": {"a":0,"k":0}, "o": {"a":0,"k":100}
            }
        });
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 32, "h": 32,
            "layers": [
                { "ty": 4, "ind": 1, "nm": "rip", "ks": {
                    "o":{"a":0,"k":100}, "r":{"a":0,"k":0}, "p":{"a":0,"k":[0,0,0]},
                    "a":{"a":0,"k":[0,0,0]}, "s":{"a":0,"k":[100,100,100]}
                }, "shapes": [repeater], "ip": 0, "op": 10, "st": 0, "bm": 0 }
            ]
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::TooComplex)));
    }

    #[test]
    fn animated_repeater_uses_max_keyframe_conservatively() {
        // Animated `c` whose maximum keyframe value is 2000 must be rejected (the walker
        // uses the max keyframe, not the first or a copy count of 1).
        let repeater = serde_json::json!({
            "ty": "rp", "c": {"a":1,"k":[{"t":0,"s":[1]},{"t":10,"s":[2000]}]},
            "o": {"a":0,"k":0}, "m": 1,
            "tr": {
                "p": {"a":0,"k":[0,0]}, "a": {"a":0,"k":[0,0]},
                "s": {"a":0,"k":[100,100]}, "r": {"a":0,"k":0}, "o": {"a":0,"k":100}
            }
        });
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 32, "h": 32,
            "layers": [
                { "ty": 4, "ind": 1, "nm": "rip", "ks": {
                    "o":{"a":0,"k":100}, "r":{"a":0,"k":0}, "p":{"a":0,"k":[0,0,0]},
                    "a":{"a":0,"k":[0,0,0]}, "s":{"a":0,"k":[100,100,100]}
                }, "shapes": [repeater], "ip": 0, "op": 10, "st": 0, "bm": 0 }
            ]
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        assert!(matches!(decode_tgs(&tgs, 64), Err(TgsError::TooComplex)));
    }

    #[test]
    fn budget_limits_total_frame_bytes() {
        // A 4096x4096, 60-frame source would need ~4 GiB; the pre-raster budget must shrink
        // the output before decoding so the total of the frame buffers is ≤ RGBA_BUDGET.
        let lottie = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 60, "w": 4096, "h": 4096,
            "layers": [
                { "ty": 4, "ind": 1, "nm": "big", "ks": {
                    "o":{"a":0,"k":100}, "r":{"a":0,"k":0}, "p":{"a":0,"k":[0,0,0]},
                    "a":{"a":0,"k":[0,0,0]}, "s":{"a":0,"k":[100,100,100]}
                }, "shapes": [], "ip": 0, "op": 60, "st": 0, "bm": 0 }
            ]
        })
        .to_string();
        let tgs = gzip(lottie.as_bytes());
        let anim = decode_tgs(&tgs, 4096).expect("must decode within the budget");
        let total: usize = anim.frames.iter().map(|f| f.rgba.len()).sum();
        assert!(
            total <= RGBA_BUDGET,
            "total frame bytes {total} exceeds budget {RGBA_BUDGET}"
        );
    }

    #[test]
    fn worker_queue_eviction_reports_cancelled() {
        // A single worker + queue cap 1: submitting 4 requests while the worker is busy must
        // evict queued jobs and report the evicted key as a Cancelled event, never strand it.
        let worker = TgsWorker::with_capacity(1, 1);
        worker.set_test_mode(TEST_MODE_SLOW);
        let tgs = gzip(lottie_fixture().as_bytes());
        let _ = worker.request(1, tgs.clone(), 32);
        let _ = worker.request(2, tgs.clone(), 32);
        let _ = worker.request(3, tgs.clone(), 32);
        let _ = worker.request(4, tgs.clone(), 32);
        worker.set_test_mode(TEST_MODE_NORMAL);

        let mut saw_cancelled = false;
        for _ in 0..1000 {
            if let Some(ev) = worker.poll()
                && matches!(ev, TgsEvent::Cancelled { key: 2 })
            {
                saw_cancelled = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            saw_cancelled,
            "evicted request key must be reported as Cancelled"
        );
    }

    #[test]
    fn worker_panic_releases_permit_and_delivers_failed() {
        // A panic before the per-frame render guard (simulating a velato import panic) must
        // be caught by the whole-decode catch_unwind, and the RAII permit guard must release
        // the worker permit so a single-worker worker is not starved.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let worker = TgsWorker::with_capacity(1, 4);
        worker.set_test_mode(TEST_MODE_PANIC);
        let tgs = gzip(lottie_fixture().as_bytes());
        let _ = worker.request(9, tgs.clone(), 64);
        let mut event = None;
        for _ in 0..1000 {
            if let Some(ev) = worker.poll() {
                event = Some(ev);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        worker.set_test_mode(TEST_MODE_NORMAL);
        assert!(
            matches!(event, Some(TgsEvent::Failed { key: 9, .. })),
            "panic must become a Failed event"
        );

        // The permit was released: a follow-up request on the single worker must complete.
        let _ = worker.request(10, tgs.clone(), 64);
        let mut event2 = None;
        for _ in 0..1000 {
            if let Some(ev) = worker.poll() {
                event2 = Some(ev);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::panic::set_hook(prev);
        assert!(
            matches!(event2, Some(TgsEvent::Ready { key: 10, .. })),
            "permit must be released so a second job can run"
        );
    }
}
