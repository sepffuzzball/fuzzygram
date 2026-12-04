# SereinGram parity inventory

The [pinned SereinGram matrix][matrix] contains 194 distinct `SG-*` rows in
18 families. That includes upstream work in progress and implementation details
specific to its C++ fork; it is a scope inventory, not 194 verified behaviors.
Keep the upstream ID when tracking the corresponding user-facing behavior in
Fuzzygram. Do not count an upstream implementation or a local mock as verified.

| Family | Upstream rows | Fuzzygram acceptance track |
| --- | ---: | --- |
| `PLAT` | 12 | Platform builds, packaging, updates and release checks; the installers and release flow are committed, unverified until a real release run |
| `BRAND` | 7 | Fuzzygram identity, app IDs, disclosures and notices |
| `CORE` | 13 | Settings, persistence, localization, configuration and quality checks |
| `GHOST` | 12 | Terms review; prohibited suppression is deferred, unrelated behaviors reviewed separately |
| `HIST` | 10 | Retention and access review; no bypass of self-destruct |
| `FILTER` | 12 | Local filtering, link rules and keyword alerts |
| `PRIV` | 13 | Local privacy and device tools; defer sponsor suppression, review protected content separately |
| `APPEAR` | 15 | Appearance, presentation, notifications and typography; the notification batch is implemented (see "Notifications and desktop integration") |
| `CHATS` | 18 | Chat list, folders, navigation, search and management |
| `MSG` | 15 | Message rendering, details, and related actions |
| `COMPOSE` | 13 | Composer, shortcuts, and send options |
| `MENU` | 11 | Menus and contextual actions |
| `MEDIA` | 14 | [Per-ID media checklist](media-parity.md) |
| `TRANS` | 11 | Translation and transcription (Telegram-only, no external providers) plus local Chinese conversion; see "Translation and transcription" |
| `NET` | 9 | Network, proxy and diagnostics |
| `ACCT` | 2 | Account-related behavior |
| `ADMIN` | 4 | Group and channel administration |
| `TG` | 3 | Telegram baseline behaviors; map to the [desktop checklist](desktop-parity.md) |

For each ID selected for work, record the expected behavior and one of
**unverified**, **implemented**, **verified**, or **blocked**, with a reason
where applicable. A verification record needs a platform, test scenario, and
observable result against the reference client. Separate internal architecture
choices from externally observable behavior; Fuzzygram does not need SereinGram's
code-generation stack or branding to meet the same user needs.

## Composer and message tools

The following behaviors from the `MSG` and `COMPOSE` families are implemented on
`main` and are user-facing. They remain **unverified** until covered by an
acceptance scenario against a reference client (see the
[desktop checklist](desktop-parity.md)).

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

## Translation and transcription

The following `TRANS`-family behaviors are implemented on `main` and are
user-facing. They remain **unverified** until covered by an acceptance scenario
against a reference client (see the [desktop checklist](desktop-parity.md)).
Translation is Telegram-only (TDLib `translateText`/`translateMessageText`);
there are no external providers. Translate, the per-chat translate toggle,
draft translate, and Transcribe are hidden in secret chats; OpenCC conversion
is allowed there because it runs locally on the device.

- **Message translation (T0):** a Translate context-menu item that replaces the
  message body with the TDLib translation and offers "Show original" (in-app
  only, never sent). Hidden in secret chats.
- **Select text (T1):** a popup where part of a message can be selected and
  translated (or copied), showing the translated selection in the popup. Hidden
  in secret chats.
- **Per-chat translate (T2):** a per-chat translate toggle, an
  `isTranslatable` notice, and automatic translation capped at 4 requests per
  frame. Hidden in secret chats.
- **Draft translation (T3):** composer-draft translation with Undo, plus a
  "Translate my drafts to" setting. Hidden in secret chats.
- **Transcription (T4):** Premium-only `recognizeSpeech` for voice and video
  notes; existing transcripts are shown to all users. Hidden in secret chats.
- **Chinese conversion (T5):** OpenCC conversion for messages and drafts via the
  system `opencc` binary, with a `FUZZYGRAM_OPENCC` override; hidden when the
  binary is missing. Allowed in secret chats. When both a translation and a
  conversion are done, the translation wins the message body.

## Calls, stories, media notes, and chat export

The following behaviors are implemented on `main` and are user-facing. They
remain **unverified** until covered by an acceptance scenario against a
reference client (see the [desktop checklist](desktop-parity.md)). Calls
require the runtime NTgCalls shared library (see
[tdlib-testing.md](tdlib-testing.md)); without it the call affordances are
hidden.

- **Voice and video notes:** record and send voice notes (microphone, ffmpeg
  Opus/OGG, waveform) and round video notes (ffmpeg H.264/AAC, round preview).
- **Stories:** view active stories (strip, viewer, mark read on open, like,
  replies) and post stories (privacy, active period), with own-story viewers,
  delete and the story archive. Captions are plain text.
- **Chat export:** chat history export to a Desktop-compatible `result.json` and
  a simple HTML view, with media and cancellation.
- **1:1 voice and video calls:** TDLib signalling with NTgCalls media; call
  windows, camera, remote video and camera toggle. No real call has been
  placed; there is no camera on the development host, and screen sharing has
  only been exercised locally through the library (no remote peer). The camera
  is capped at 1280x720.
- **Group voice/video chats and screen sharing:** join/start/leave/end,
  participants, mute; own camera and participant video tiles (at most 4 camera
  tiles plus 1 screen tile, 8 video endpoints); screen sharing in group video
  chats.

## Notifications and desktop integration

The following `APPEAR`-family behaviors are implemented on `main` and are
user-facing. They remain **unverified** until covered by an acceptance scenario
against a reference client (see the [desktop checklist](desktop-parity.md)).

- **Background notification service:** toasts are decided and dispatched on a
  background service, so they also arrive while the window is hidden or
  minimized; reading the chat elsewhere closes the toast.
- **Toast actions:** Open, Mark as read and Reply (inline only where the daemon
  advertises `inline-reply`; otherwise Reply opens the chat with the composer
  focused), with a spoofing guard that accepts only signals from
  `org.freedesktop.Notifications`.
- **Mention/reaction counts and jump:** unread mention and reaction badges, jump
  buttons, and mark-all-read for a chat and a forum topic.
- **Per-chat and scope notification settings:** per-chat toggles, per-scope
  defaults, an exceptions list (Reset, Refresh, "No exceptions") and a confirmed
  Reset all.
- **Keyword alert:** a keyword alert in a muted chat toasts exactly once.
- **Unread badge:** a mute-aware count (unmuted chats only) in the window title,
  the Unity LauncherEntry taskbar badge and the tray icon/tooltip; turning the
  setting off clears all three.

## Platform builds and release checks

The following `PLAT`-family behavior is implemented on `main` and is user-facing
for the installers. It remains **unverified** until a real release run confirms
an installed-package launch and self-check on each platform (see
[releasing.md](releasing.md)).

- **Installers:** a Debian `.deb`, an Arch `.pkg.tar.zst`, and a Windows Inno
  Setup installer are built from the committed `packaging/` scripts (staged
  layouts, pinned TDLib / NTgCalls / LGPL FFmpeg, ELF and PE dependency checks).
  macOS is not built.
- **Release flow:** `.github/workflows/release.yml` builds TDLib (cached), the
  app and the three installers, smoke-tests each installed package with
  `fuzzygram --self-check`, and publishes a GitHub Release on a `v*` tag. A
  manual dispatch runs the same builds without publishing.
- **Update check:** an in-app daily check against GitHub Releases via the system
  `curl` (Settings > Advanced, Check now, dismissible notice;
  `FUZZYGRAM_DISABLE_UPDATE_CHECK` disables it). Unverified against a published
  release.
- **Credential handling:** build-time API credentials are baked in via
  `FUZZYGRAM_BUILD_API_ID` / `FUZZYGRAM_BUILD_API_HASH`, so the installed
  packages need no sign-in fields.

[matrix]: https://github.com/eltavine/SereinGram/blob/f4c2cfe2af865c08f8f4e6e82d282ca0b65a3c12/docs/serein/features.md
