# Telegram Desktop acceptance checklist

This is a starting checklist for the [Telegram Desktop v7.4.6 baseline][baseline],
not an exhaustive feature inventory or evidence of parity. All scenarios below
are unverified. Keep the reference client available during testing and record
its platform, account eligibility, permissions, and observable behavior.
Extend this list when upstream exposes a behavior not covered here.

## Before switching from Telegram Desktop

Use a separate test session first. On both Windows and Arch, verify that you
can sign in, restore the session, and exchange messages with an official
client after reconnecting. Check failed sends separately from delivered
messages. Test the chat types, notifications, and media formats you rely on;
an unsupported daily workflow is a reason to keep Telegram Desktop available.
Do not count a passing fixture test or opening a window as live verification.
Use the [native test matrix](tdlib-testing.md) to record results by platform.

## Sign-in and ordinary messaging

- Sign in with QR and phone number; exercise code delivery, two-step verification,
  cancellation, and expired credentials. Restart and confirm the session is still
  usable. Switch accounts while a draft or transfer is active; verify that local
  catalogs, notifications, drafts, and cached media stay isolated.
- Receive and send formatted messages in private chats, groups, channels, Saved
  Messages, and topics as permitted. Exercise drafts, replies and quotes,
  reactions, edits, deletion, forwarding, scheduled and silent sends, and retry
  after a disconnect. Confirm both clients converge without duplicate sends.
- Verify chat and message search, pagination, jump-to-message links, pinned
  messages, archives, unread counts, mentions, and chat folders. Check that
  reading or marking a chat as read behaves normally in the reference client.
  For search, use a message older than the loaded timeline. Switch chats before
  search completes and verify that the old results do not appear in the new
  chat. Searching alone must not mark a message as read.

## Groups, channels, and integrations

- Create and join chats by supported invite links. Test public and private
  channels, comments, topic navigation, role restrictions, and applicable
  join-request and moderation flows from accounts with different permissions.
  Display Telegram's sponsored messages in channels and bot chats where
  applicable. In the pinned TDLib schema, these can include photos, videos, or
   animations; verify labels, placement, downloaded media, visible impressions,
   click routing, and reporting. Do not treat a failed sponsored-message lookup
   as an empty successful result.
  - For motion, start with an empty cache. Select **Prepare sponsor media…**
    where offered and verify that a thumbnail alone does not unlock the chat.
    Repeat with a mixed roster and an unavailable media file; the client must
    not silently drop that card. Verify that offscreen or unfocused cards do not
    generate an impression.
- Open supported inline bot results and Mini Apps. Exercise bot keyboards,
  callback buttons, trusted origin handling, and webview permission prompts.
  For inline bots, verify that looking up a bot or opening its results never
  sends a message. Send one result explicitly, confirm its attribution in the
  reference client, then switch chats during a lookup and verify that the old
  results cannot be sent in the new chat.
- Use separate owner, moderator, member, and nonmember test accounts. Verify
  that role changes take effect without restarting, text restrictions are not
  bypassed by unrelated media permissions, and only roles allowed to post can
  post in broadcasts. Test opening a public channel without joining it.
- Open two forum topics in the same chat and test drafts, history paging,
  replies, and sending in each. Verify that closed topics and lost membership
  do not leave a working composer and that old replies cannot populate a
  different topic. While a topic is open, verify that only visible incoming
  messages count as read. Test creating, renaming, closing, and reopening a
  topic from an account that has permission, then try without that permission.
- Check an invite before joining. Test a direct join, an approval-required
  request, expired/revoked links, explicit approve/decline, and permissions lost
  while a membership or moderation dialog is open. As an administrator, create
  an ordinary link and an approval-required link, then revoke one and verify
  the other still works. Keep private links out of test logs.
- Open a roster in a basic group and in a large supergroup. Compare member
  paging and administrator roles, then test a permitted role change and its
  authoritative result. Switch chats during a confirmation and verify that
  neither chat changes.
- Use disposable bots to test text and callback keyboards and paged inline
  results. Check that selecting a result is the only action that sends it.
  Replace and remove a reply keyboard while the chat is open; scrolling back
  to an old message must not restore it. Delete a message with callback
  buttons while a callback is pending, then verify that a late response does
  not act on the replacement message or show up in a different chat.
  Verify Mini App launch and close on Windows and native Wayland with an
  isolated webview; no signed launch links in logs or external browser tabs.
- Audit stories, voice/video calls, screen sharing, and group calls separately.
  Verify call permissions and devices, background and reconnect behavior, and
  behavior across clients. A successful audio-only call does not establish parity.
- Audit account, privacy, security, proxy, and active-session settings. Exercise
  contact controls, official privacy settings, and access restrictions using a
  second account rather than assuming one client's UI reflects server state.

## Everyday workflow acceptance

- **Outgoing files:** Send a small disposable file with a caption and confirm the
  name, contents, and caption in Telegram Desktop. Cancel the picker, switch
  chats before confirming, and try after document permission is revoked. None
  of those cases should send. A local path should never appear in the timeline.
- **Global chat discovery:** Search for a known conversation that isn't loaded
  in the sidebar and for a public username. Change the query while a request
  is pending. Results must belong to the newest search, and viewing results
  must not mark a chat read or join it.
- **Archive:** Move a chat in and out of the archive from each client and check
  the other client. Test a long archive, an empty archive, and a failed move.
- **Chat list state:** Pin and unpin in both the main list and the archive.
  Mark a chat unread even if its unread message count is zero, then clear
  the manual mark. Check that both clients reflect the same server state.
- **Send options:** Compare immediate, silent, and scheduled text delivery.
  A scheduled message should remain out of the normal timeline until it is
  delivered.
- **Mute:** Mute for a finite duration, then restore the default. Verify that
  message preview, sound, and other unrelated notification settings don't
  change. Test a failed request and a chat switch during the settings lookup.
  Per-chat toggles, per-scope defaults, an exceptions list (Reset, Refresh,
  "No exceptions") and a confirmed Reset all are implemented; the Mute flows
  above are to be verified against the reference client.
- **Contact profile:** Open a regular user's profile and compare the display
  name, public username, and bio where visible. Switch chats during the lookup
  and verify the old profile doesn't appear in the new chat.

## Media and desktop integration

- Send and receive photos, albums, video, audio, voice notes, files, stickers,
  custom emoji, and animations. Check previews, seeking, thumbnails, saving,
  size limits, and download cancellation/eviction. The
  [media checklist](media-parity.md) covers the additional Fuzzygram and
  SereinGram workflows; it does not replace these baseline tests.
- Audit standard chat and account exports against the reference client.
  Keep exports separate from local library metadata backups and app sessions.
- Check notifications, keyboard shortcuts, drag-and-drop, clipboard, `tg://`
  and web links, tray and dock behavior, screen readers, IME, scaling, and
  reduced motion. Test Windows and Arch Linux (including Wayland) first, then
  validate the supported packages on other Linux distributions and macOS.

### Notifications and desktop integration

The notification batch is implemented on `main` and is user-facing: toasts are
decided and dispatched on a background service (so they also arrive while the
window is hidden or minimized), driven by the TDLib notification API, with Open,
Mark as read and Reply actions (Reply only as an inline reply where the daemon
advertises `inline-reply`; otherwise it opens the chat with the composer focused).
Signals are accepted only from `org.freedesktop.Notifications`. Unread mention
and reaction counts carry jump buttons and mark-all-read for a chat and a forum
topic. Per-chat toggles, per-scope defaults, an exceptions list (Reset,
Refresh, "No exceptions") and a confirmed Reset all are implemented. A
mute-aware count (unmuted chats only) is surfaced in the window title, the Unity
LauncherEntry taskbar badge and the tray icon/tooltip; the setting off clears all
three. The above notifications and tray/dock scenarios are now to be verified
against the reference client.

### Translation and language tools

Translation and language tools are implemented on `main` and are user-facing.
Message translation (T0) adds a Translate context-menu item with a "Show
original" toggle (in-app only, never sent); T1 adds a Select text popup where a
selected fragment can be translated (or copied) with the translated selection
shown in the popup, hidden in secret chats; T2 adds
a per-chat translate toggle with an `isTranslatable` notice and automatic
translation capped at 4 requests per frame; T3 adds composer-draft translation
with Undo and a "Translate my drafts to" setting; T4 adds Premium-only
transcription of voice and video notes; T5 adds OpenCC Chinese conversion for
messages and drafts. Translation is Telegram-only (TDLib
`translateText`/`translateMessageText`; no external providers). Translate, the
per-chat toggle, draft translate, and Transcribe are hidden in secret chats;
transcription requires Premium; OpenCC conversion is allowed in secret chats
(it runs locally) and is hidden when the `opencc` binary is missing; when both a
translation and a conversion are available the translation wins the message
body. These scenarios are to be verified against the reference client.

Record each capability as **unverified**, **implemented**, **verified**, or
**blocked** with a reason. For verification, record the build and platform,
scenario, result, and any known difference from the reference client. Distinguish
a missing transport capability from a missing desktop implementation.

The [desktop CI workflow](../.github/workflows/desktop-ci.yml) is configured
to lint, test, and build on Windows, Arch Linux (in a container), Ubuntu, and
macOS. It does not launch the desktop app or use a Telegram account. Use
the [live test matrix](tdlib-testing.md) for transport verification.

The [release workflow](../.github/workflows/release.yml) builds TDLib (cached)
and the app, then the Debian, Arch and Windows installers from the committed
`packaging/` scripts, on a `v*` tag or a manual dispatch. Three smoke jobs
install each package and run `fuzzygram --self-check`, gating on
`api_credentials: baked` only when the run is a tag. A `publish` job (tag only)
requires exactly the three packages plus SHA256SUMS, creates a draft release,
and un-drafts it only after all uploads succeed. A manual dispatch runs the
same builds and smoke tests but does not publish. The app also runs a daily
in-app update check against GitHub Releases via the system `curl` (Settings >
Advanced toggle, Check now, dismissible notice;
`FUZZYGRAM_DISABLE_UPDATE_CHECK` disables it); it does not download or install
an update.

[baseline]: https://github.com/telegramdesktop/tdesktop/releases/tag/v7.4.6
