# Media acceptance checklist

This is the first part of the parity audit, not a claim that any of these
desktop scenarios work yet. IDs refer to the pinned SereinGram matrix in
[the roadmap](roadmap.md). Compare baseline behaviors against Telegram Desktop
v7.4.6. For each scenario, record the build,
OS, expected observation, and result. Verify on both Windows and Arch before
marking a desktop feature complete.

| Reference | Scenario to verify | Status |
| --- | --- | --- |
| Fuzzygram: GIF folders | File the same Telegram animation in `Memes/Pokémon/Pikachu` and `Office/Tableflip`. Remove it from one; it remains in the other after restart. | Offline workflow; connected filing implemented, live unverified |
| Fuzzygram: individual stickers | Save an eligible chat sticker to the sticker root while the drawer is closed, then drag it into a nested folder. An ineligible sticker or a drop onto a GIF folder writes nothing. | Connected filing implemented, live unverified |
| Fuzzygram: local sticker packs | File both a Telegram pack and a local pack under `SFW` and `Memes`. Build an ordered `Eevee` pack from several sources without installing or publishing a new Telegram pack. | Offline organizer only |
| Fuzzygram: hidden stickers | Hide a sticker in its source pack, then verify it still renders in chat and in the curated pack. Restore it after restart; no server-side pack changes occur. | Offline organizer only |
| Fuzzygram: cloud favorites | Show Telegram-saved animations and favorite stickers separately from local folders. Changes from another client refresh the right list without importing, removing, or moving local entries. | Read-only drawer implemented; live unverified |
| Fuzzygram: media rendering and sending | Preview and send static WebP, animated TGS, video WebM with transparency, and Telegram animations. Restart, clear disposable media cache, and send again; confirm the result in an official client. | Unverified |
| SG-MEDIA-01 | Verify sticker sizing, timestamp visibility, recents limit, and controls for group, suggested and greeting stickers. | Unverified |
| SG-MEDIA-02 | Verify video autoplay and GIF playback settings independently, including keyboard controls and reduced motion. Built-in full-size viewer implements keyboard controls (Space play/pause, ←/→ ±5 s, M mute, Esc close) and muted autoplay for sub-cap GIF/MP4; per-format autoplay switches, an autoplay size limit, and media size controls are separate options; video notes never autoplay and autoplay-disabled media shows a play-once badge; reduced motion is not yet a separate option. | Implemented; live-account verification pending |
| SG-MEDIA-03 | Send an MP4 as a file, not as compressed video; verify that it still gets a video preview. The composer's per-item **as file** toggle uploads a photo/video as an `inputMessageDocument`; whether Telegram still supplies a video preview is a live check. | Implemented; live-account verification pending |
| SG-MEDIA-04 | Export and reimport a Telegram pack list. Pack export/import covers sticker and custom emoji packs (JSON and t.me links) with a preview and never reorders, archives, or removes existing packs; it does not yet produce a distinct versioned backup for local folders, curated packs and hidden entries. | Partially implemented; live-account verification pending |
| SG-MEDIA-05 | Open an author profile when resolvable. Review the optional third-party lookup separately; disclose what leaves the device and do not send lookups by default. | Unverified |
| SG-MEDIA-06 | Download a document and preserve the original safe filename; verify how conflicts and invalid platform characters are handled. Saving preserves the original filename and auto-renames an existing name to name (1).ext (bound 999); files up to 4 GiB. | Implemented; live-account verification pending |
| SG-MEDIA-07 | Favorite a single sticker without installing its pack. Repeat and verify that Telegram favorites do not duplicate it and are separate from local organization. | Unverified |
| SG-MEDIA-08 | Check noise reduction in actual calls and optional local noise reduction in recorded voice messages. | Unverified |
| SG-MEDIA-09 | Switch available emoji graphics without changing message contents or implying support for arbitrary third-party resource packs. | Unverified |
| SG-MEDIA-10 | Save and remove profile music; verify synchronization with another Telegram client. | Unverified |
| SG-MEDIA-11 | Publish, edit and repost eligible stories. Verify audience, expiration, sharing protections, account/channel permissions, media preparation, and upload progress. | Unverified |
| SG-MEDIA-12 | Start an all-media export in an eligible chat; verify configurable destination and format, without exposing the action where export is unavailable. "Export this tab to folder..." in Shared media (up to 2,000 items, original attachments only; cancel stops only downloads the export started) covers the export; output format is not configurable and a partway tab load is reported as "over the 2,000 limit". | Partially implemented; live-account verification pending |
| SG-MEDIA-13 | Expand player artwork and controls, open or save available cover art, and check optional spacebar control and resume position. | Unverified |
| SG-MEDIA-14 | Open the downloads view; verify account and file-type filters and the optional per-account sequential save queue. The **Downloads** panel (chat header toolbar) implements Active/Completed tabs, a type filter, search, per-file and pause-all controls, paged rows (200 max), a sequential download mode, per-file speed and ETA, "Open file" (Linux desktop builds only, allowlisted file types), and "Save loaded completed items to folder...". | Implemented; live-account verification pending |
| SG-APPEAR-10, SG-APPEAR-13 | Verify optional rounded stickers across all three formats; test optional Force Touch media preview on supported macOS hardware. | Unverified |

For the connected prototype, also test revoked or expired media references,
unavailable source packs, account switching, and the larger sticker picker
with playback limited to visible items. Link failures to an exact scenario
rather than marking a whole feature family complete.

## Renderer acceptance

A bounded static WebP decoder has automated tests for transparent, opaque,
animated, malformed, and oversized inputs. The connected timeline offers an
on-demand preview for eligible static stickers. A synthetic desktop session
also displayed inline photos, chat and sender avatars, and static covers.
Live media testing remains open.

- Build a small fixture set with permission to redistribute it: transparent
  static WebP, looping compressed TGS, VP9 WebM with alpha, and an MP4
  animation. Include malformed data and dimensions or decompression sizes beyond
  the renderer's supported limits. Don't use real chat media as test fixtures.
- Decode off the UI thread with bounded jobs and memory. Verify thumbnail
  fallback, transparency, loop timing, cancellation, and that moving a tile out
  of view stops its animation work. No renderer should be able to fetch paths
  or remote assets named by an untrusted animation.
- For static sticker previews, start with a completed TDLib download for the
  current file and account. Reject paths outside the dedicated media cache.
  Verify that signing out or changing accounts discards in-flight results and
  clears displayed previews.
- Verify that the first static preview loads only on request, does not stall
  scrolling or typing, and can recover from a failed download without opening
  another chat. A partial, oversized, or invalid download should leave a
  placeholder rather than display a broken texture.
- Check photos, chat and sender avatars, and video or animation thumbnails
   separately. Fast scrolling should not queue downloads for unseen rows.
   A thumbnail should still identify the media as video or animation; it does
   not count as playable media. Keep covered previews covered.
- Exercise the native TDLib cache layout, not only a fixture with all files
  under `files/`. The pinned build puts profile photos, thumbnails, and
  stickers under its database directory. Verify that these media load and
  that unrelated database files cannot be opened as previews.
- TGS playback uses the pure-Rust [velato](https://crates.io/crates/velato)
  Lottie model (default features off) rasterized with tiny-skia, off the UI
  thread. Limits: 64 KiB compressed, 4 MiB decompressed JSON, 180 frames,
  60 fps, 256 px per side in the drawer and timeline (48 px for custom emoji),
  24 MiB of RGBA per animation. Oversized, malformed, or panicking decodes fall
  back to the static thumbnail. Live acceptance still needs alpha, loop timing,
  and fidelity checks against Telegram Desktop with real packs. Do not count a
  still cover or a sticker emoji as TGS playback.
- Animated WebM (VP9) stickers and WebM custom emoji are played through the
  FFmpeg streaming player, not the TGS decoder. The decoder is pinned to
  `libvpx-vp9` for the `Webm` container so the alpha plane is preserved (FFmpeg's
  native `vp9` decoder drops it), and output stays `rgba`. This also applies to
  WebM tiles in the drawer, which sniff the container and keep alpha. Playback is
  gated to rows/glyphs actually on screen: a WebM sticker row or emoji that
  scrolls out of view stops its player (the full file is retained so re-entering
  resumes without re-downloading). WebM custom emoji are capped at 4 concurrent
  players at a 48 px box; a WebM sticker or emoji whose download fails, times
  out, or whose `libvpx-vp9` decoder is missing falls back to the static
  thumbnail. Live acceptance still needs alpha, loop timing, and on-screen-only
  behavior checks against Telegram Desktop with real animated sticker sets.
  If evaluating
  [FFmpeg](https://ffmpeg.org/legal.html), verify the
  exact Windows/Linux/macOS build configuration and redistribution terms before
  bundling it. No dependency is selected by this checklist.
