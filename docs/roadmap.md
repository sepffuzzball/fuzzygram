# Fuzzygram roadmap

## Parity is a release goal, not a property of the transport

Use [Telegram Desktop v7.4.6][desktop] as the baseline for desktop behavior and the
[SereinGram feature matrix][serein] for enhancements. SereinGram is a C++/Qt
fork of Telegram Desktop; a Rust implementation does not inherit either
client's UI or feature coverage. The matrix includes work in progress as well
as implemented features. Before claiming parity, track individual upstream
feature IDs (or acceptance scenarios for Telegram
Desktop), and mark each as unverified, implemented, verified, or blocked with
a reason. Keep the upstream IDs when a feature has to be redesigned. This
roadmap groups the work. Start the audit with the
[desktop acceptance checklist](desktop-parity.md), the
[SereinGram family inventory](serein-parity.md), and the
[media acceptance checklist](media-parity.md).

The app should use its own Telegram API credentials and branding, and should
not read or import another client's live session. [Telegram's API terms][terms]
expressly prohibit ghost mode, suppressing typing or presence, preventing
self-destructing content from disappearing, and interfering with sponsored
channel messages. Those behaviors cannot be shipped as-is in a compliant
client and are deferred; they are not part of current development or milestone
acceptance. In the audit, flag the receipt and presence suppression in
`SG-GHOST`, the expired-media behavior in `SG-HIST-09`, and sponsored-channel
message suppression in `SG-PRIV-05`. Evaluate standalone behaviors such as
silent sending independently of ghost mode. Review deleted-message
retention, protected-content handling, and
external AI, translation and transcription integrations separately before
implementation. Being off by default does not resolve a terms conflict.

## Desktop architecture to validate

- **Rust application and UI.** Keep the catalog independent of UI and
  transport. Evaluate a desktop toolkit using an actual scrollable chat and
  animated-picker prototype, not a static mockup. Include IME, accessibility,
  keyboard navigation, drag-and-drop, high DPI, and Wayland in that test.
  Use a Telegram-style chat list and timeline as the home screen. Open the
  resizable media drawer on demand from the composer or chat toolbar; allow
  pinning it open. Saving to a library root must also work with the drawer
  closed. On narrow windows, offer a save action even when drag and drop is
  impractical.
  Use OpenChamber-style color roles rather than hard-coded widget colors.
  Start with neutral light/dark, Monokai, Tokyo Night, and Catppuccin palettes;
  keep UI density and message shape separate from palette choice.
- **Telegram service boundary.** Evaluate official [TDLib][tdlib] first for
  authentication, ordered updates, and file transfers. It is a native C++
  dependency of a Rust application, not an all-Rust stack. Prove that it can
  support the required flows on Windows and Arch before committing to it;
  explicitly audit calls, group calls, stories, proxies, and desktop data
  export rather than assuming TDLib covers them end to end. For example, TDLib
  exposes call state and signaling, but that isn't an audio/video engine.
  [Telegram Desktop uses a separate call engine and WebRTC integration][desktop-deps];
  validate those dependencies, permissions, and screen capture on each target.
  Do not implement protocol cryptography from scratch. Keep session keys out of
  the catalog, source, and logs.
- **Media pipeline.** Decode [static WebP, animated TGS/Lottie, and VP9 WebM
  stickers][stickers], and Telegram animations (often MP4, not
  literal GIF). Check alpha, loops, pause/reduced-motion behavior, visible-only
  playback, bounded decode/cache costs, and safe handling of malformed media.
  Verify dependencies, codecs, and licensing on each target.

## Media-library contract

- **Save from chat:** drag an eligible item to a matching folder, or use the
  message's context menu to save it at the root of its media type. The root
  shows saved items alongside the folder hierarchy; it is not a folder the
  user has to create. Adding a membership never removes another membership or
  changes Telegram favorites. Start with GIFs and stickers; each additional
  media type needs its own eligibility and send checks.
- **GIFs:** allow `Memes → Pokémon → Pikachu` and `Office → Tableflip` in the
  same library; one saved animation can belong to both without downloading it
  twice. GTK/Qt-style tree navigation is not a requirement; keyboard and
  pointer users should both be able to browse and file from the picker.
- **Stickers:** put Telegram packs and local curated packs in folders like
  `SFW` and `Memes`. These are user-created organizational labels, not automatic
  content classification. A folder can also hold individual stickers saved
  directly from chat. Curated packs (for example, `SFW → Eevee`) are separate
  and do not install or publish a duplicate Telegram pack.
- **Hiding:** hide or restore a sticker in the source pack picker without
  changing incoming messages, a curated pack, or the server-side pack.
- **Sending and offline behavior:** resolve a saved entry to the original
  Telegram media and send it as a regular animation or sticker, readable by
  standard clients. The transport adapter must translate stable catalog keys
  to current sendable references and gracefully handle removed or inaccessible
  items. Don't use transient session file IDs as permanent catalog keys.
  If TDLib is selected, evaluate its [remote file identifiers][remote-file]:
  `unique_id` is a candidate for deduplication, not a send handle; keep
  account-scoped send references and refresh sources separately.
  Test reload and [expired file references][file-refs], including media saved
  from a chat or sticker set rather than only from Telegram's favorites.
  Cache eviction should not delete folders or memberships.
- **Persistence and privacy:** isolate each catalog by account at the app
  boundary. The initial SQLite catalog is local metadata only: it does not
  manage accounts, encrypt the metadata, download media, or sync to Telegram.
  Design explicit metadata backup and restore separately from Telegram
  favorites, pack installation, sessions, and cached media.

## Milestones and acceptance

The offline organizer and connected text preview are implemented. On an
Arch-family host, automated tests cover the session state machine and a
credential-free round trip through the pinned TDLib library. Live account
acceptance on Windows and Arch, and the connected media workflow, are still
open; the preview does not establish desktop parity.

1. **Local organizer:** test nested folders (including moving a subtree),
   multi-folder memberships, curation order, hiding independent of curation,
   and persistence across restarts. Exercise those workflows in a desktop
   prototype using sample or manually entered references, without Telegram access.
2. **[First connected desktop slice](connected-prototype.md) (Windows and Arch
   Linux):** first prove fresh sign-in, session restore, a live chat list,
   history, and text send/receive. Then save, organize, preview,
   and resend an animation and each sticker format from the composer. Confirm
   sends render normally in Telegram Desktop. Add folder editing, search,
   drag-and-drop, and bulk organization before calling the library complete.
3. **Telegram Desktop coverage:** track multi-account login, chat folders
   and archive, messages and search, groups/channels/topics and admin tools,
   notifications, media and downloads, stories, calls, bots and Mini Apps,
   exports, accessibility, and desktop integration. Test against pinned
   references with real account scenarios before claiming coverage.
4. **SereinGram coverage:** work from the feature matrix, prioritizing
   media and sticker controls, pack import/export, playback, download queue,
   presentation mode, keyboard shortcuts, then chat, appearance, filtering,
   composer, network, and other enhancements. Verify each behavior and
   record incompatible or restricted items explicitly.
5. **Distribution:** the Windows installer, the native Arch package, and the
   Debian `.deb` are built and smoke-tested by the CI release flow (see
   "Shipped: builds and installers"). macOS release is deferred: it needs an
   LGPL arm64 FFmpeg build and dylib path fixes, and Intel Macs have no NTgCalls
   build. Flatpak and `.rpm` packaging, and code signing, are still open. Keep
   codec and native dependency tests in platform CI.

If upstream code is ported, review SereinGram's GPLv3-or-later terms,
applicable exceptions, and third-party notices before distributing it. Using
upstream as a behavior reference does not require copying its code or branding.

## Shipped: media power tools

The following media tools are implemented on `main` and are user-facing:

- **Media preferences:** per-format autoplay switches, an autoplay size limit,
  and media size controls. Video notes never autoplay; media that is not
  allowed to autoplay shows a play-once badge.
- **Saving:** a native "Save as..." dialog and a quick "Save to Downloads".
  Files keep their original names; an existing name auto-renames to
  `name (1).ext` (bound 999); files up to 4 GiB.
- **Downloads window (account level):** speed and ETA; "Open file"
  (Linux desktop builds only, allowlisted file types); and "Save loaded
  completed items to folder...".
- **Shared media:** Select mode (not shown on Links); "Save selected to
  folder..."; and "Export this tab to folder..." (up to 2,000 items; original
  attachments only; cancel stops only the downloads the export started).
- **Packs:** export sticker and custom emoji packs to JSON or t.me links;
  import from JSON or pasted links with a preview (never reorders, archives,
  or removes existing packs); in-app preview for `t.me/addstickers/<name>` and
  `t.me/addemoji/<name>` links; and "Copy packs to another account..." (the
  target account re-resolves and previews).

### Deferred

- **Noise reduction:** the call surfaces are shipped (see "Shipped: calls,
  stories, media notes, and chat export"); noise reduction remains deferred by
  decision.
- **Profile music, storage statistics, cache clearing (`optimizeStorage`):**
  the TDLib schema for pinned commit `1b9efe84` is now vendored in
  `docs/td_api.tl`, but these features remain deferred.
- **Rename-before-send:** not planned.

### Known gaps

- **"Export this tab":** if loading the tab fails partway, the uncollected
  items are reported as "over the 2,000 limit".
- A pack link clicked while signed out or during another pack transfer only
  shows its notice in the Installed packs section, which does not open in that
  case.

## Shipped: composer and message tools

The following composer and message tools are implemented on `main` and are
user-facing:

- **Timestamps:** send time and an "edited" mark in every bubble, full date on
  hover, a 12h/24h "Time format" setting, and a "Message details" panel.
- **Copy:** "Copy text" and "Copy as Markdown" (standard Markdown; underline
  dropped, spoiler as `||x||`) in the message menu and selection bar; shift-click
  range selection in Select mode; copy is blocked in secret/protected chats and
  for filter/SFW-hidden messages.
- **Forwarding and reminders:** Saved Messages, Pinned (max 10) and Recent (max
  5, in memory only) sections in the forward picker; "Forward to Saved Messages";
  and "Remind me..." which schedules a copy to Saved Messages (1 minute to 1
  year ahead); blocked for secret/protected messages.
- **Composer:** an optional formatting toolbar (off by default), Clear
  formatting, Quote, and Code block; templates (max 50, local, shared by all
  accounts); and text replacements triggered on space (max 100) with Ctrl+Z
  undo, skipped during IME.
- **Settings:** rebindable formatting shortcuts and Ctrl+1..3 account switch
  (Ctrl or Alt required; reserved keys rejected); and show/hide/reorder
  message-menu items (admin/delete items fixed at the end; hiding never bypasses
  a gate).
- **Screenshots:** a selection-bar "Screenshot" of selected messages, cropped,
  Save as PNG or Copy image; blocked in secret/protected chats, for hidden
  messages, and when the selection is off screen.

### Known limitations

- The screenshot includes the selection outline, so the crop is not pixel-clean.
- Reminders and recent forward destinations are not persisted beyond the
  server-side scheduled message / the session.
- Shortcuts cover only the formatting actions and Ctrl+1..3.

## Shipped: translation and language tools

Translation and language tools are implemented on `main` and are user-facing.
Translation is Telegram-only, running through TDLib
`translateMessageText`/`translateText` (no external providers). Chinese
conversion runs locally through the system `opencc` binary (honoring the
`FUZZYGRAM_OPENCC` override) and is hidden when the binary is missing. The
phases T0-T5 are shipped:

- **Message translation (T0):** a Translate context-menu item that replaces the
  message body with the TDLib translation and offers "Show original" (in-app
  only, never sent). The target language default is set under Settings >
  Language (`telegram_language`).
- **Select text (T1):** a popup where part of a message can be selected and
  translated (or copied), showing the translated selection in the popup. Hidden
  in secret chats.
- **Per-chat translate (T2):** a per-chat translate toggle, an
  `isTranslatable` notice, and automatic translation capped at 4 requests per
  frame.
- **Draft translation (T3):** composer-draft translation with Undo, plus a
  "Translate my drafts to" setting.
- **Transcription (T4):** Premium-only `recognizeSpeech` for voice and video
  notes; existing transcripts are shown to all users.
- **Chinese conversion (T5):** OpenCC conversion for messages and drafts via the
  system `opencc` binary, with a `FUZZYGRAM_OPENCC` override; hidden when the
  binary is missing.

Commit ids: T0 `92ce856`, T1 `4adf7b7`, T2 `1534326`, T3 `fb04a30`,
T4 `70bfaf3`, T5 `dca5c5f`.

## Shipped: calls, stories, media notes, and chat export

Calls carry signalling through TDLib and media through the NTgCalls WebRTC
engine, which is loaded at runtime from the `FUZZYGRAM_NTGCALLS` path (or the
documented default) and is not bundled; without it the call affordances are
hidden, never disabled. See [ntgcalls-spike.md](ntgcalls-spike.md) and
[tdlib-testing.md](tdlib-testing.md) for the load, run and limit details.

The following surfaces are implemented on `main` and are user-facing:

- **Voice and video notes:** record and send voice notes (cpal microphone,
  ffmpeg Opus/OGG, waveform) and round video notes (v4l2 + cpal, ffmpeg
  H.264/AAC, round preview).
- **Stories:** view active stories (strip, viewer, mark read on open, like,
  replies); post stories (privacy, active period); own-story viewers, delete
  and story archive.
- **Chat export:** export a chat history to a Desktop-compatible `result.json`
  and a simple HTML view, with media and cancellation.
- **1:1 voice and video calls:** TDLib signalling, worker-thread NTgCalls
  media, call windows, camera, remote video, frame mailbox and camera toggle.
- **Group voice chats:** join/start/leave/end, participants and mute.
- **Group video chats:** own camera and participant video tiles.
- **Screen sharing:** screen sharing in group video chats.

### Known limitations

- No real call has been placed end to end; there is no camera on the
  development host, and screen sharing has only been exercised locally through
  the library (no remote peer).
- Group video layout: at most 4 camera tiles plus 1 screen tile, and 8 video
  endpoints. The camera is capped at 1280x720.
- The voice note preview shows duration + waveform + Send/Discard only; it has
  no playback and no retry. Story captions are plain text.

## Shipped: notifications and desktop integration

Notifications and desktop integration are implemented on `main` and are
user-facing. Toasts are decided and dispatched on a background service, so they
also arrive while the window is hidden or minimized. The single count surfaced
in the window title, taskbar launcher and tray badge reflects only unmuted chats.

- **N0 Background service:** notification decisions and dispatch run on a
  background service, so toasts arrive while the window is hidden or minimized.
- **N1 TDLib notification API:** toasts are driven from the TDLib notification API
  (`notification_group_count_max` and `notification_group_size_max` are enabled at
  startup); reading the chat elsewhere closes the toast.
- **N2 Toast actions:** Open, Mark as read and Reply (inline only where the daemon
  advertises `inline-reply`; otherwise Reply opens the chat with the composer
  focused), guarded so only signals from `org.freedesktop.Notifications` are
  accepted.
- **N3 Mention/reaction counts:** unread mention and reaction counts, jump
  buttons, and mark-all-read for a chat and a forum topic.
- **N4 Notification controls:** per-chat toggles, per-scope defaults, an
  exceptions list (Reset, Refresh, "No exceptions") and a confirmed Reset all.
- **N5 Unread badge:** a mute-aware count (unmuted chats only) in the window title
  "(N) fuzzygram" (capped at "99+"), the Unity LauncherEntry taskbar badge and the
  tray icon/tooltip; the setting off clears all three.

### Deferred

- **Custom notification sounds:** uploading custom notification sounds (the TDLib
  saved-sounds API) is out of scope; the local per-account sound (none, chime,
  ping, pop) is unchanged.
- **Hidden-window refresh:** the unread badge refreshes on the next UI frame, so
  a hidden window on some Wayland setups may lag.
- **Raising the window from a notification (Wayland):** best effort; there is no
  xdg-activation token for an already open window in winit 0.30.
- **Inline reply capability:** used only where the daemon advertises
  `inline-reply` (KDE Plasma; SwayNC reported). Elsewhere Reply opens the chat
  with the composer focused.

## Shipped: builds and installers

The desktop binary now launches with no arguments using safe defaults, and the
packaging scripts and a release flow are committed on `main`. B0-B3 shipped:

- **B0 `5efc4a6`:** no-argument launch connecting to Telegram with built-in
  defaults; per-platform data-directory defaults for the session; bundled
  runtime lookup next to the executable; build-time API credentials via
  `FUZZYGRAM_BUILD_API_ID` / `FUZZYGRAM_BUILD_API_HASH`; and a generated
  `tdlib_db_key` file on first run when no key is supplied.
- **B1 `0725194`:** a daily update check against GitHub Releases via the system
  `curl`, with a Settings > Advanced toggle, a Check now action and a
  dismissible notice; a non-empty `FUZZYGRAM_DISABLE_UPDATE_CHECK` disables it.
- **B2a `88d2fac`:** MIT OR Apache-2.0 dual licensing, and the hidden
  `--export-icons` / `--self-check` modes used by packaging.
- **B2b `68b7145`:** committed `packaging/` scripts and staged layouts (Debian,
  Arch, Windows Inno Setup) with pinned TDLib, NTgCalls and LGPL FFmpeg
  downloads, license collection, and ELF / PE dependency checks.
- **B3 `e68aa63`:** `.github/workflows/release.yml` - the release workflow that
  builds TDLib (cached), the app and the Arch / Debian / Windows installers,
  smoke-tests each installed package with `fuzzygram --self-check`, and
  publishes a GitHub Release on a `v*` tag. See
  [releasing.md](releasing.md) for the process and limits.

The Windows installer is unsigned (Windows SmartScreen warns). macOS is not
built yet; see the Distribution item in the milestones above.

[desktop]: https://github.com/telegramdesktop/tdesktop/releases/tag/v7.4.6
[desktop-deps]: https://github.com/telegramdesktop/tdesktop/blob/v7.4.6/.gitmodules
[serein]: https://github.com/eltavine/SereinGram/blob/f4c2cfe2af865c08f8f4e6e82d282ca0b65a3c12/docs/serein/features.md
[terms]: https://core.telegram.org/api/terms
[tdlib]: https://core.telegram.org/tdlib
[stickers]: https://core.telegram.org/stickers
[file-refs]: https://core.telegram.org/api/file-references
[remote-file]: https://core.telegram.org/tdlib/docs/classtd_1_1td__api_1_1remote_file.html
