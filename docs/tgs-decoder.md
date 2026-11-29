# TGS animated-sticker decoder — module + integration note

Status: **wired.** The decoder in
[`src/bin/telegram/tgs.rs`](../src/bin/telegram/tgs.rs) is driven by the
[`tgs_stickers.rs`](../src/bin/telegram/tgs_stickers.rs) controller (`fztg`
download correlation, 2 workers, 8 queued, 96 slots, 45 s timeout, negative
cache). `session.rs` plays TGS in drawer tiles and visible timeline stickers and
at 48 px for custom emoji; work is cancelled when a tile leaves view and cleared
on account or media-epoch reset. The sections below are the original
integration note and describe the pre-wiring anchors.

---

## 1. What it does

Decodes a Telegram **TGS** sticker — a gzip-compressed Lottie JSON — into bounded CPU
RGBA frames, entirely off the UI thread, with **no** vello/GPU and **no** external
process or network. It never reads an arbitrary path (it takes `&[u8]`), so it never
touches FFmpeg.

Libraries: `velato 0.12` (`default-features = false`, vello backend dropped) parses
the Lottie; `tiny-skia 0.12` is the CPU rasterizer via velato's `RenderSink` trait;
`flate2` gunzips. `kurbo`/`peniko` are pinned to velato's exact versions (they are
the sink's argument types). All are optional deps enabled only by the `desktop`
feature.

## 2. Public API (`crate::telegram::tgs`)

Constants (bounds, all enforced before/while decoding — never after an unbounded read):

| const | value |
|---|---|
| `MAX_COMPRESSED_BYTES` | 64 KiB (Telegram's TGS cap) |
| `MAX_DECOMPRESSED_BYTES` | 4 MiB (bounded `Read::take`, never `read_to_end`) |
| `MAX_RENDER_FRAMES` | 180 (~3 s × 60 fps) |
| `FPS_CAP` | 60.0 (effective fps clamp; longer sources are sampled, not expanded) |
| `DEFAULT_MAX_SIDE` | 256 |
| `RGBA_BUDGET` | 24 MiB (total decoded RGBA; res is lowered first, then frame count) |

Types and functions:

- `TgsAnimation { width: u32, height: u32, frame_delays_ms: Vec<u32>, frames: Vec<crate::telegram::playback::Frame> }` — `frames` reuses the **same `Frame` type as the FFmpeg autoplay lane** (`playback::Frame { width, height, rgba }`), so a TGS frame is a drop-in for any existing texture-upload path. `impl TgsAnimation { pub fn duration_ms(&self) -> u32 }`.
- `enum TgsError` (`#[non_exhaustive]`): `TooLargeCompressed(usize)`, `TooLargeDecompressed(usize)`, `BadGzip(std::io::Error)`, `BadJson(String)`, `ZeroSize`, `NoFrames`, `RenderPanic`, `InvalidMaxSide`. All rendering is wrapped in `std::panic::catch_unwind`, so a Lottie edge case becomes `RenderPanic`, never an unwind past the UI thread.
- `decode_tgs(bytes: impl AsRef<[u8]>, max_side: u32) -> Result<TgsAnimation, TgsError>` — synchronous; `max_side` bounds both axes (aspect preserved, never upscaled); `0` → `InvalidMaxSide`.
- Off-UI-thread worker (bounded, cancellable): `TgsWorker` + `TgsToken` + `TgsEvent`.
  - `TgsWorker::with_capacity(max_workers, max_queued)` / `Default` (1, 8). Bounded pending queue + bounded result channel. `request(&self, key: u64, bytes: Vec<u8>, max_side: u32) -> TgsToken` never blocks; an over-capacity queue evicts the oldest request (its token is cancelled, no event).
  - `TgsToken { cancel() -> (), is_cancelled() -> bool, key() -> u64 }`; cancelling a queued token drops the job, cancelling an in-flight one stops between frames and delivers `TgsEvent::Cancelled`.
  - `TgsWorker::cancel_key(key: u64)` — cancel-by-generation; the "cancel on scroll/epoch" primitive.
  - Non-blocking `poll(&self) -> Option<TgsEvent>` / `drain(&self) -> Vec<TgsEvent>`, plus `len()`/`is_empty()`.
  - `enum TgsEvent { Ready { key, animation }, Failed { key, error }, Cancelled { key } }`.

## 3. Where TGS is treated as **static** today (exact anchors)

All in the FFmpeg/thumbnail lane. These are the forks; the host never downloads or
animates a TGS file.

1. **`src/bin/telegram/drawer_preview.rs:146`** — `pub fn playable(entry)` returns
   `false` for `StickerFormat::Tgs` (`Some(Webp | Tgs | Other) => false`). Correct and
   **must stay** — the trusted FFmpeg path cannot decode Lottie, and `playable()` also
   gates the module's own test/contract.
2. **`src/bin/telegram/drawer_preview.rs:152-157`** — `pub fn media_file_id(entry)` is
   `playable(entry).then(|| i32::try_from(entry.file_id).ok())...`. Because it gates on
   `playable()`, a TGS tile yields `None`.
3. **`src/bin/telegram/drawer_preview.rs:365-366`** — `DrawerPreview::on_tile` early-returns
   `TileAction::None` when `media_file_id(entry)` is `None`, so a TGS tile never issues a
   `downloadFile` and never produces a live frame.
4. **`src/bin/telegram/session.rs:11641`** — `paint_drawer_static_thumb` is the fallback for
   tiles without a live frame and for non-playable entries; its doc comment (line 11640)
   states the raster path "never claims animated (TGS/WebP) media is playable."
5. **`src/bin/telegram/session.rs:11553-11592`** — the poster/static-thumbnail upload path
   (uses `tile.entry.display_file_id`). This is the only thing a TGS tile gets today.

The host-side fields relevant to a future TGS lane (in `TelegramSession`, session.rs):
`drawer_preview` (line 1206), `drawer_preview_textures: HashMap<String, egui::TextureHandle>`
(line 1210, keyed by `drawer_preview::tile_key`), constructed at line 1540.

## 4. Minimal wire (advisory — lead owns the gate)

Goal: a TGS tile downloads its *animation* file, decodes a bounded number of frames via
`tgs`, and feeds them through the **existing** frame→texture path, while never sending the
bytes to FFmpeg and cancelling on scroll/epoch.

Recommended, least-invasive option (keeps the FFmpeg lane and `playable()` untouched):

- **Ownership:** add `tgs_worker: crate::telegram::tgs::TgsWorker` and
  `tgs_jobs: HashMap<String, crate::telegram::tgs::TgsToken>` to `TelegramSession`
  (beside `drawer_preview`, session.rs:1206). Account-scoped; clear with
  `drawer_preview_textures` on auth/epoch change.
- **Don't animate via `on_tile` for TGS.** Because `on_tile` returns `TileAction::None`
  for TGS (anchor 3), the *host* intercepts: if `tile.entry.format == Some(StickerFormat::Tgs)`,
  treat the tile as "playable by the TGS lane" and do **not** call the FFmpeg player. The
  simplest correct boundary is to keep `playable()` false and let the host own TGS
  separately (leave drawer_preview.rs entirely unchanged).
- **Download:** for a TGS tile, issue a `downloadFile` for `entry.file_id` (the `.tgs`
  animation id, not `display_file_id`). `media_file_id()` currently returns `None` for
  TGS, so the host must request the animation id explicitly, or (if the lead prefers to
  reuse drawer_preview's internal download pump) extend `media_file_id()` at
  `drawer_preview.rs:152-157` to also return a positive id for `StickerFormat::Tgs` and
  keep `playable()` false — that is the one-line change that makes it download, but it
  would then also try `open_for`/FFmpeg on Ready, so a TGS branch is needed there.
- **Decode:** once the `.tgs` bytes are available, submit `worker.request(key, bytes,
  DEFAULT_MAX_SIDE)` under a per-tile `tile_key` (name it with a `tgs:` prefix to avoid
  colliding with the `still:`/`drawer-preview` texture keys). Non-blocking: call
  `worker.drain()` during the normal frame update, never from a download callback.
- **Publish:** on `TgsEvent::Ready { key, animation }`, for the first frame (or the
  first frame for a static poster) upload exactly like the FFmpeg lane does at
  `session.rs:11609-11610` / `11576-11579`:
  `egui::ColorImage::from_rgba_unmultiplied([width, height], &frame.rgba)` then
  `ui.ctx().load_texture(...)` / `TextureHandle::set(...)`. Because `animation.frames`
  are `playback::Frame`, they can be painted directly; keep the frame index and advance on
  a `frame_delays_ms` timer (all entries currently equal), or step on hover/focus.
  `TgsEvent::Failed`/`Cancelled` → fall through to `paint_drawer_static_thumb`
  (session.rs:11641).
- **Cancellation:** on hover-away / tile scrolled off / epoch change, call
  `tgs_worker.cancel_key(key)` (or the held `TgsToken::cancel()`), mirroring how
  `DrawerPreview::end_frame` (drawer_preview.rs:440) stops FFmpeg players for tiles not
  seen active. This is the exact generation/cancel mechanism the worker already
  implements; the host only maps `tile_key` → cancel.
- **Budget:** 24 MiB RGBA / 4 MiB JSON / 64 KiB gzip are already enforced inside the
  module — the host never needs to size-guard.

### Do nothing elsewhere

`playback.rs` is unchanged (`Frame` type is reused as-is); `session.rs`/`parse.rs`/
`favorites*`/`installed_packs*`/`favorites_write.rs`/`packs_write.rs` are not edited by
this lane.

## 5. Limits enforced (match the module constants)

| resource | bound |
|---|---|
| compressed input | ≤ 64 KiB |
| decompressed Lottie | ≤ 4 MiB (bounded reader) |
| renderable frames | ≤ 180, fps ≤ 60, sampling if longer |
| output edge | ≤ `max_side` (default 256), aspect preserved, never upscaled |
| total RGBA per animation | ≤ ~24 MiB (resolution reduced first, then frame count) |
| panic safety | every render wrapped in `catch_unwind`, becomes `TgsError::RenderPanic` |

## 6. Test plan (already implemented, 11 tests, all green)

Fixture: a hand-written Lottie JSON (single red rectangle shape layer whose position
animates 50,50 → 60,50 between frames 0 and 30), gzip-compressed in-test. Tests cover:
multiple-frame render, animated-position pixel change (content actually moves),
rejection of oversized compressed/decompressed, bad gzip, bad JSON, zero-size
composition, zero `max_side`, worker cancel/deliver, and panic-survival on degenerate
input.

Run:

```
cargo fmt && cargo test --locked --features desktop --quiet tgs
```
