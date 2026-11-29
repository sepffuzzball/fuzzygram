# Custom emoji resolution — module + integration note (read-only)

Status: **wired.** `parse.rs` routes `fzce` replies to `TgEvent::CustomEmoji` and
records `textEntityTypeCustomEmoji` spans as byte ranges on each message.
`session.rs` renders messages that have custom emoji through a `LayoutJob` galley
with texture overlays (static WebP directly, TGS at 48 px via the shared TGS
controller, animated WebM/VP9 through a bounded inline FFmpeg player at 48 px
that keeps the alpha plane, WebM/other via the thumbnail), falls back to the
literal text when an emoji can't be loaded, and clears all emoji state on
account or media-epoch reset. Animated WebM emoji are capped at 4 concurrent
players, only play while their glyph is on screen, and fall back to the static
thumbnail when their download fails, times out, or FFmpeg/`libvpx-vp9` is
missing. The sections below are the original integration note.

The module lives in [`src/bin/telegram/custom_emoji.rs`](../src/bin/telegram/custom_emoji.rs)
and is registered as `pub mod custom_emoji;` in `src/bin/telegram/mod.rs`.

Its job is **metadata resolution only**: turn a set of `custom_emoji_id`s into the
media ids (sticker file, thumbnail file), format, size and fallback text needed to
render a custom emoji, via the pinned TDLib function `getCustomEmojiStickers
custom_emoji_ids:vector<int64> = Stickers`. It never renders and never reads paths.

## Public API (summary)

- `is_custom_emoji_extra(&str) -> bool` — strict `@extra` matcher (`fzce<decimal u64>`).
- `get_custom_emoji_stickers_json(extra, ids) -> String` — request builder; int64 ids
  are sent as **JSON strings**.
- `parse_stickers_reply(&Value) -> Vec<(i64, CustomEmojiMeta)>` — maps a `Stickers`
  reply by `stickerFullTypeCustomEmoji.custom_emoji_id`.
- `CustomEmojiMeta { sticker_file_id, format: StickerFormat, thumbnail_file_id, width,
  height, emoji }` + `StickerFormat { Webp, Tgs, Webm, Other }`.
- `custom_emoji_spans(&Value) -> Vec<EmojiSpan>` (UTF-16 offsets),
  `span_to_byte_range(text, span) -> Option<Range<usize>>`, `emoji_byte_spans(text,
  &Value) -> Vec<(Range<usize>, i64)>` — span extraction + UTF-16→byte conversion,
  robust to invalid offsets (skips them, never splits a surrogate pair).
- `EmojiGlyph` + `span_glyph(meta, fallback)` and `CustomEmojiCoordinator::glyph(id,
  fallback)` — per-span "render texture vs fallback text" decision.
- `CustomEmojiCoordinator` — `enqueue`, `build_requests -> Vec<String>`,
  `on_reply(extra, reply, now) -> Vec<i64>`, `expire(now) -> Vec<i64>`, `resolve(id)`,
  `cached(id)`, `is_negative(id)`, `set_epoch`/`set_auth_ready`/`set_auth_not_ready`,
  `has_pending`/`is_busy`/`next_deadline`. Bounded LRU (default `MAX_CACHE` 2048),
  in-flight dedupe, `@extra` correlation, negative-cache with bounded retry
  (`MAX_RETRIES`), per-batch cap `MAX_BATCH` 200.

## The two problems it solves (anchors)

Today a custom emoji is only ever rendered as the *literal text* in the message — there
is **no** fetch of the sticker and **no** resolution of its file ids. The host has no
place to even look up "which file renders this emoji". This module supplies that lookup.

The two hooks the host must use:

1. **Where spans come from** — TDLib delivers message text as `formattedText` with a
   `text:string` and `entities:vector<textEntity>`. A custom emoji is a `textEntity`
   whose `type` is `textEntityTypeCustomEmoji` carrying `custom_emoji_id:int64`
   (offsets/lengths are UTF-16 code units). The host reads this from the message content
   (e.g. `content.text.entities` for a `messageText`, and analogous fields for
   captions). Call `custom_emoji_spans(&formatted)` and `emoji_byte_spans(text,
   &formatted)` to get the ids and the exact byte ranges to fall back to.

2. **Routing in `parse.rs`** — the reply pump classifies inbound objects by `@extra`.
   A new branch must be added beside the existing coordinated ones (e.g. the
   `fzra`/`reactions` branch at `src/bin/telegram/parse.rs:150-158`):

   ```rust
   if !kind.starts_with("update")
       && v.get("@extra").and_then(serde_json::Value::as_str)
           .is_some_and(super::custom_emoji::is_custom_emoji_extra)
   {
       return Some(TgEvent::CustomEmoji(raw.to_string())); // or call parse directly
   }
   ```

   The session then routes that event to
   `custom_emoji_coordinator.on_reply(extra, &value, now)` (extract the `@extra`
   string from the raw JSON; it is echoed back by TDLib). Because this module exposes a
   `pub fn is_custom_emoji_extra`, no other `fz*` lane is ever mis-routed.

## Minimal wiring (advisory — the host lane owns the gate)

- **Ownership:** add a `custom_emoji: crate::telegram::custom_emoji::CustomEmojiCoordinator`
  field to `TelegramSession`, owned on the UI thread (it is not thread-safe). Draining
  requests and replying must happen on the same thread or via a bounded queue. It can
  share the existing `tgs::TgsWorker` for the TGS format (see below) — do not duplicate.
- **Requesting:** on rendering a message (or on new spans), call
  `coordinator.enqueue(spans.iter().map(|s| s.custom_emoji_id), now)`, then each frame
  `for req in coordinator.build_requests(now) { client.send(req); }`.
- **Replying:** route `TgEvent::CustomEmoji` → `coordinator.on_reply(extra, &value, now)`;
  the returned ids that became `Ready` trigger a re-render of those spans.
- **Timers:** call `coordinator.expire(now)` on a timer (expires stale batches, marks
  ids failed); re-render those spans as fallback text. `next_deadline()` tells you when.
- **Auth/epoch:** `coordinator.set_auth_ready()` / `set_auth_not_ready()` (or
  `set_epoch(epoch)` on the same epoch the other coordinators use) on account change.
- **Per-span render (`decide glyph`):**
  ```rust
  match coordinator.resolve(id) {
      Resolution::Ready(m) => /* m.format decides the raster source */,
      _ /* Unknown/InFlight/Negative */ => EmojiGlyph::FallbackText(text_slice),
  }
  ```

## Cache / texture keys

The host owns the texture cache. Key textures by the *resolved media file id*, not by the
custom-emoji id or by the epoch, so a texture persists across re-renders and is reused if
the same emoji appears twice. A stable key is:

```
ce:{custom_emoji_id}:{sticker_file_id}
```

Because the same custom emoji id may be re-pointed to a new file id after the server
refreshes it, including the `sticker_file_id` in the key avoids texturing a stale file.
For TGS animations, key the *frame planes* separately from the texture upload (e.g. a
`ce:{file_id}:frame` if you keep decoded planes) but keep the texture key as above and
just call `texture.set(...)` with the next decoded frame.

## Rendering by `StickerFormat`

The resolved `CustomEmojiMeta.format` (from `EmojiGlyph::Texture { format, .. }`) drives
the raster source:

- **`Webp`** — decode/upload the sticker file directly (existing WebP path).
- **`Tgs`** — animated vector. Reuse the existing
  [`crate::telegram::tgs`](../src/bin/telegram/tgs.rs) worker: fetch the sticker file
  bytes, then `tgs::TgsWorker::request(key, bytes, TGS_MAX_SIDE)` (or
  `tgs::decode_tgs(&bytes, tgs::custom_emoji::TGS_MAX_SIDE)`). Use the small
  [`TGS_MAX_SIDE`](../src/bin/telegram/custom_emoji.rs) (48) — inline emoji are tiny and
  this keeps the render budget/frame count minimal. Advance frames on a
  `frame_delays_ms` timer and re-texture the same texture handle.
- **`Webm`** — animated video with an alpha plane. Play it through the shared FFmpeg
  streaming player pinned to the `libvpx-vp9` decoder so the alpha is preserved
  (FFmpeg's native `vp9` decoder drops it), decoded off the UI thread. A small
  bounded internal controller caps WebM emoji at **4 concurrent players** at a
  **48 px** output box, only plays glyphs that are actually on screen (an emoji
  that scrolls out pauses its player; the completed file is retained so
  re-entering resumes without re-downloading), and falls back to the static
  `thumbnail_file_id` (decode/upload the thumbnail) when the download fails,
  times out, or FFmpeg/`libvpx-vp9` is missing — so a WebM emoji never spins a
  child for an unplayable glyph.
- **`Other`** — unknown; fall back to the thumbnail, or to the literal span text.

The literal text slice (from `emoji_byte_spans`) is always available as the fallback, and
`CustomEmojiMeta.emoji` is a second fallback source if you prefer the sticker's
representative glyph.

## Bounds enforced by the module

| resource | bound |
|---|---|
| ids per `getCustomEmojiStickers` | ≤ 200 (`MAX_BATCH`) |
| resolved-metadata LRU | ≤ 2048 entries (`MAX_CACHE`) |
| request timeout | 20 s (`REQUEST_TTL`) |
| negative-cache TTL | 30 s (`NEGATIVE_TTL`) |
| retries | `MAX_RETRIES` (then permanently negative) |
| batch concurrency | unbounded (host-driven) |

## Tests

15 tests, all green, covering: `@extra` non-collision with all existing `fz*` prefixes
and strict matcher; request builder sends int64 ids as strings; reply parser maps by
custom_emoji_id and ignores non-custom entries; span extraction (skips invalid/zero-id/
non-custom entities); UTF-16→byte range (BMP + surrogate/astral emoji, bad-offset
clamping); coordinated batch/dedupe (`≤200`/batch, no duplicate ids); reply correlation
+ negative-caching of absent ids; foreign/stale reply rejection; timeout expiry;
bounded retry; LRU eviction; and auth-change clearing.

Run:

```
cargo fmt && cargo test --locked --features desktop --quiet custom_emoji
```
