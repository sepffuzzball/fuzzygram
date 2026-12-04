# Testing the native Telegram transport

The Telegram transport uses [TDLib's C JSON
interface](https://core.telegram.org/tdlib/docs/td__json__client_8h.html).
Fuzzygram is written in Rust; TDLib is a separate native C++ dependency.
The offline organizer and catalog tests do not need the native library.

## Native library

Use a trusted build of TDLib targeting the same architecture as Fuzzygram.
For development, use the [official build guide](https://tdlib.github.io/td/build.html)
with the checkout pinned to
[`1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d`](https://github.com/tdlib/td/tree/1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d).
The [JSON schema at that revision](https://github.com/tdlib/td/blob/1b9efe84d6e9a2e2f6eadeeea32b0726d2b8c25d/td/generate/scheme/td_api.tl)
is the development reference. The exported C symbols alone do not guarantee
that a different build accepts the same requests. If diagnosing a schema
mismatch, compare TDLib's `getOption("version")` result against the pinned
build's version (`1.8.71`), and record the actual build revision as well.

On Arch Linux, build the `tdjson` target and locate `libtdjson.so` in the
build or install tree. From the root of the pinned TDLib checkout, with
CMake, Ninja, a C++ compiler, gperf, and the OpenSSL and zlib development
dependencies available:

```bash
cmake -S . -B build-fuzzygram -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build-fuzzygram --target tdjson --parallel 4
```

On Windows, build for x64 with the matching toolchain
and locate `tdjson.dll`; also ensure that its runtime dependencies are
available. Do not load a DLL or shared object from an untrusted source:
loading it executes native code in the client process.

For the macOS follow-up, build `libtdjson.dylib` for the same architecture
as the application and verify runtime dependency resolution on a clean
machine. A library that loads on a developer's machine is not evidence a
packaged build will load on a fresh installation.

The pinned `libtdjson.so` has been built and checked on an Arch-family Linux
host: a tagged `getAuthorizationState` returned
`authorizationStateWaitTdlibParameters`, and `close` reached
`authorizationStateClosed`. To repeat this through Fuzzygram's Rust bindings,
set `FUZZYGRAM_TDLIB` to the absolute library path and run:

```bash
cargo test --locked --features desktop tdlib_native_round_trip -- --ignored
```

This test does not send credentials or contact Telegram.

An initial user test confirmed that the connected desktop preview could sign
in and send a message. That report did not verify receipt in a second client,
reconnect, session restore, or the Windows build.

## Live test matrix

Use [project-owned Telegram API credentials](https://core.telegram.org/api/obtaining_api_id)
and two dedicated test accounts: sign in to Fuzzygram with the first and
official Telegram Desktop with the second. Use a private chat between the two
so the second account can distinguish local-only deletion from deletion for
everyone. Keep the session directory outside the source tree, separate from
Telegram Desktop, and accessible only to the current user. Don't commit
credentials, session files, or the local database key. Reuse the same key to
verify session restoration.

The connected command normally needs no inputs. With no flags or environment
variables it uses baked-in defaults: a bundled `libtdjson` next to the
executable, the per-user data directory for the session, and the API credentials
compiled in at build time. `FUZZYGRAM_API_ID` must be a positive signed 32-bit
integer and `FUZZYGRAM_API_HASH` the matching hash; they are required only when
the build did not compile them in. `FUZZYGRAM_TDLIB_DB_KEY` is required only when
the session already holds a database but no key file: the key comes from that
variable first, else a `tdlib_db_key` file in the session directory, else - when
no database exists - a random key is generated and saved there on first run. The
native library path is taken from `--tdlib` or `FUZZYGRAM_TDLIB`, and the session
directory from `--session-dir` or `FUZZYGRAM_SESSION_DIR`; otherwise the bundled
library and the per-user data directory are used.

The native database key is separate from the Telegram API hash and any
account password. Use a separate, high-entropy key for the local session.
Changing the environment variable later does not rotate the existing
database key. Never pass credentials as command-line arguments, and do not
include them or raw TDLib request/response payloads in test reports.

1. **Start clean:** Open a fresh session. Complete the phone and verification
   code flow, including two-step verification if the test account uses it.
   Verify that the password is masked and that a rejected code permits a retry
   without appearing in logs. If Telegram requests a login email address,
   enter the address first, then verify the code in the separate prompt.
2. **Exchange messages:** In a test private chat, load history and send text.
   Verify the send in an official client using the other account. Reply there
   and verify the incoming update in Fuzzygram. The conversation, not the
   chat-list preview or an unfocused window, should advance the normal read
   state. Send the same text twice; verify that each send keeps its own
   delivery state. Switch chats with a draft in the composer and verify the
   draft stays with the correct chat.
3. **Reply, edit, and delete:** Use disposable messages in a private chat.
   Reply in Fuzzygram and verify the referenced message opens in Telegram
   Desktop. Cancel a reply or edit and verify the unsent draft is unchanged.
   Edit a plain-text message and confirm both accounts see the update. Verify
   incoming messages cannot be edited and formatted messages cannot be silently
   converted to plain text. Cancel a deletion, then verify
   **Delete for me** leaves the other account's copy intact and **Delete for
   everyone** removes both copies when Telegram permits it. Switch chats while
   an action is being prepared and confirm it cannot affect the new chat.
4. **Close and restore:** Exit normally, reopen with the same session and
   database key, and verify you reach the chat list again without a code.
   Try a different key and verify the client fails without recreating or
   overwriting the old session. Confirm the local media catalog stays
   separate from TDLib's cache and only opens after the account is confirmed.
5. **Handle disruption:** Disconnect temporarily, verify the connection
   status, reconnect, and verify updates resume. Verify that pending and
   failed sends are distinguishable from delivered messages.
6. **Read the chat at a glance:** In a group with two active senders, check
     that each message is attributable and chat icons match the chat. Include
     a sender who posts as a chat, several Unicode emoji, and a chat without
     a photo. Use both a narrow and a wide window: long titles and previews
     should not push the composer or hide the selected chat. Compare photos,
     static and animated stickers, GIFs, and videos against Telegram Desktop,
     distinguishing thumbnails from playable media. Include a spoiler and
     verify that its cover isn't bypassed. Exercise a sender profile photo
     and a sticker with an empty TDLib cache and again after restart; do not
     count the initials fallback as a successful avatar download.
7. **Manage cloud favorites and packs:** Check Telegram's saved GIFs and
     favorite stickers against the connected drawer. Save or remove a favorite
     in Telegram Desktop and verify that the drawer refreshes without a restart,
     then do the reverse from Fuzzygram: right-click a Saved GIF or Favorite
     sticker tile and **Add/Remove** (or **Save/Remove saved GIF**). Destructive
     removals must show a confirmation modal, and the tile must only change after
     Telegram confirms — never optimistically. For **Installed packs**, right-click
     a pack to **Archive**, **Remove** (confirmed), or **Move up/down**; confirm
     the installed order matches Telegram Desktop. Open the **Archived packs**
     section and **Restore** a pack, and use **Find pack** to search by name and
     **Install** a new pack. Use distinguishable items in Telegram favorites, an
     installed sticker pack, and a local folder so the three sources aren't
     confused. Verify that clicking a destructive action then **Cancel** leaves
     the list unchanged, and that a blocked/offline account shows a generic
     error (never a raw id or secret). Hover and keyboard-focus GIF and sticker
     tiles; neither the image nor its tile should flash between frames or during
     ordinary scrolling. Browsing must not modify either cloud list or the local
     folders. Redact private data in any captures.
8. **Open a photo and compose with the keyboard:** Click a tall image and a
   wide image; each should fit the app window without stretching. Close
    the viewer using its button and Escape. In the composer, verify that
    Enter sends once, Shift+Enter adds a newline, and Enter while confirming
    an IME candidate does not send.
9. **Exercise media variations:** Compare GIF-encoded animations and MP4-backed
    Telegram GIFs. Scroll away and back; verify playback resumes and the static
    preview doesn't compete for the same download. Compare chat photos before
    and after moving through a long sidebar. For `fixupx.com` and
    `kkinstagram.com`, compare the same message in both clients. Record
    whether Telegram provided video, an animation, an image, text only,
    or no preview. The sender's posted link must remain in the message;
    the resolved CDN URL or signed query must not appear under the player.
     Do not count a link that only opens in a browser as inline media support.
     Let a standalone GIF and video finish. The media should keep its size and
     last frame; Replay starts from the beginning and Loop repeats until turned
     off or the message leaves view. Right-click while playing and after it
     finishes; the menu should stay open across playback frames.
10. **Exercise attachments and rich content:** Download an ordinary document
    and verify the chosen destination contains the expected bytes. Try a
    protected document, a conflicting filename, and canceling the dialog.
    Compare a rich message with headings, paragraphs, and a list against the
    official client. Distinguish supported blocks from placeholders.
11. **Verify sponsorship before enabling bot chats and channels:** Test
    a successful empty response, a failed or timed-out request, and a
    response containing sponsored media. Only a successful empty response
    means there are no sponsored messages. Check Sponsored vs. Recommended
    labels, spacing between ads, the single bottom placement when the gap is
    zero, and click and report handling. Do not display an ad before its
    media is ready or count an impression while its card is clipped or the
     window is unfocused. Repeat with a photo, an animation, and a video;
     a downloaded thumbnail alone must not count as downloaded media.
     Switch from one gated chat to another before the first response arrives
     and verify that neither its roster nor its ad actions carry over.
     Compare with Telegram Desktop.
12. **Compare pins in both clients:** Open a chat with a pinned message
     outside the loaded history. Confirm its preview is distinct from recent
     messages. Pin or unpin in the reference client and verify that the banner
     refreshes, including the transition to a chat with no pins.
13. **Compare reactions and polls:** Try reacting with an emoji allowed by
     the chat, removing it, and reacting from the other account. Check counts
     and the selected state after updates. For single-choice, multiple-choice,
     anonymous, quiz, and closed polls, verify that vote controls respect
     Telegram's restrictions and results are not exposed before allowed.
     Change chats while a reaction picker or vote is pending and verify that
      the old response does not affect the new chat. Test withdrawing a vote
      where Telegram allows it, including synchronization to the other client.
      On a photo with someone else's reaction, click the reaction chip twice:
      the first click should add your reaction and the second should remove
      only yours. Neither click should open the image viewer.
      Open the reaction picker separately. A failed request should offer
      Retry rather than stay on Loading; distinguish that from a successful
      lookup returning no allowed reactions.
14. **Check focus, avatars, and drawer previews:** Switch between chats with
    drafts and start typing without clicking the composer. Scroll a long chat
    list and check that visible avatars do not alternate between photos and
    initials. In the drawer, try a GIF or MP4 with the mouse and again with
     keyboard focus. Motion should stop when the tile is neither hovered nor
     focused, is scrolled out of view, or the drawer is closed. Repeat in
     local folders and Telegram favorites. Check static WebP, animated WebM,
     and TGS separately; record whether each shows a thumbnail, plays, or
     falls back to a placeholder. A TGS sticker should animate in the drawer
     and in a visible chat message, stop when scrolled away, and show its
     static thumbnail if decoding fails. An animated WebM sticker (VP9 with an
     alpha plane) should animate in a visible chat message **with its
     transparency preserved** (never rendered as an opaque box), stop when the
     row scrolls out of view, and show its static thumbnail if the download
     fails, times out, or FFmpeg/`libvpx-vp9` is missing; scrolling back should
     resume without re-downloading. Send a message containing Telegram
     custom emoji (static and animated); each should render inline, and an
     unavailable emoji should fall back to its text. An animated WebM custom
     emoji should also play inline (at tiny size, with alpha), only while its
     glyph is on screen, and fall back to its still thumbnail when it can't
     play; confirm no more than a handful of WebM emoji play at once. Sign out
     mid-load and confirm no emoji or TGS frames from the old account remain.
     Verify a deleted or protected local source cannot be previewed by
     reopening the drawer.
15. **Send from the media drawer:** With a disposable chat open, click a
     local GIF, a saved GIF, a favorite sticker, and a sticker from an installed
     pack. Verify each arrives once in its native format. Hold a tile to inspect
     its details without sending. Drag it over the conversation and release to
     send once; release outside it or switch chats mid-gesture to send nothing.
     Verify chat-to-drawer drag still files to the matching folder or root
     without sending. Resize the drawer and check that folder tiles wrap and
     the root drop icon remains easy to target.
16. **Browse installed packs:** Compare thumbnail and count to Telegram
     Desktop. Try a pack name and a sticker emoji, and verify that clearing
     the filter restores the displayed order. Open a pack while its cover is
     visible and scroll both grids; loaded covers should not flash back to a
     placeholder. Include a pack whose designated thumbnail can't be decoded
     but whose representative sticker has a usable image.
     Then open a sticker folder under **Local folders** while signed in. Create
     a custom pack, rename it, and add a saved sticker to it from the
     right-click menu. Hide a sticker in its source pack and confirm it leaves
     the listing; turn on **Show hidden stickers**, restore it, and confirm it
     returns. Delete the custom pack, cancel once, then confirm. Sign out and
     back in, and verify no pack selection or pending confirmation survives.
17. **Create polls:** In a group that allows polls, send a single-choice poll
     and a multiple-choice poll. Compare options and anonymity with Telegram
     Desktop, then vote from the reference client. Check Saved Messages and
     verify that a regular one-to-one chat doesn't offer poll creation.
     Switch chats before submitting and verify nothing is sent.
     With a pack open, scroll through enough sticker tiles to fill the
     thumbnail cache. The pack covers that remain visible must not flicker
     or revert to placeholders. Check packs with and without a usable
     designated cover.
17. **Check GIF still frames:** Leave the pointer away from visible GIFs
     without a supplied thumbnail, including a native GIF and a Telegram
     MP4-backed GIF. Verify each shows a still frame without autoplay when
     playback support is installed. Hover to play; move away to return to
     the still frame. Repeat in a local folder and Telegram saved GIFs.
18. **Create a regular poll:** Use a test group where the account can send
     polls and repeat in Saved Messages. Verify single-choice and
     multiple-choice creation, anonymity choice, and that the result can
     be opened in Telegram Desktop. Cancel or switch away from the dialog;
     no poll should be sent and the text draft should remain. Try a
     one-to-one human chat and a group where poll permission is revoked.

Record results separately on Windows and Arch Linux. Passing offline tests
or opening the window alone does not verify any of these flows.

For the pinned banner, verify the newest pin, a remote pin change while the
chat is open, and Jump for pins both in and far outside loaded history. For a
distant pin, check the surrounding window (target roughly 20 messages on each
side when available) and continue scrolling in both directions. Watch for
missing or duplicate messages, jumps in the visible row, and repeated requests
at the beginning or end. Change chats while a history request is in flight.
Right-click a loaded message and use **Pin…**; verify the app checks the
message's current permission before sending the pin. Check that **Unpin…**
is absent without permission, requires confirmation when available, and
neither command sends if you leave the chat before confirming.
For each scenario, record the Fuzzygram build, TDLib revision, Telegram
Desktop version, OS and session type, and the observed result on each client.
Use disposable text and omit phone numbers, codes, credentials, and session
paths from anything shared.

## Send options and chat-list flags

With a dedicated account, use **Send options → Send silently** in a regular
private chat. Verify the recipient receives the text without a notification
sound. Then schedule a second message for five minutes later; verify the
scheduled confirmation, check the queue in official Telegram, and confirm the
message enters the normal timeline only at delivery. Normal Enter-to-send
should still send immediately.

Right-click a chat to mark it unread and clear the mark. Verify the manual
unread dot is separate from the unread message count. Pin and unpin chats
from the main list and archive; confirm the correct list changes and that
Telegram's pin limits leave the prior state intact.

## Saved Messages and search navigation

- Open **Saved Messages** from the sidebar of a newly signed-in session.
  Confirm it opens your own Telegram chat and preserves the old chat's draft.
- In a regular chat, search for a message well outside the recent history and
  choose **Jump to message**. Verify that it opens in context and that older
  and newer history still page in. Simply browsing the results should not
  send a read receipt.
- With a word that appears in text and media captions, compare unfiltered
  results with individual media filters. Load a second page and verify that
  it keeps the submitted filter. Changing the filter before submitting must
  not send a request.
- Open the scheduled queue after creating two disposable messages. Confirm the
  list matches official Telegram, cancel one after confirming, and check that
  only that message disappears. Leave the chat during a refresh and verify
  that a late reply cannot open or overwrite the next chat's queue.

## Composer attachments, media, and downloads

These flows need a live account; record the Fuzzygram build, TDLib revision,
Telegram Desktop version, OS and session type, and the observed result in the
official client. This preview is verified on Arch Linux; Windows/macOS still need
their own pass.

### Composer media draft

- Use **Attach file** to add a photo, a video, an audio file, and a document.
  Confirm each is classified by extension plus magic-byte sniff; a file whose
  extension and bytes disagree falls back to a document, and a non-UTF-8 path is
  rejected with a message and never staged.
- Drag files from the desktop onto an open chat. Confirm the drop overlay
  appears and each dropped file is added to the draft.
- Copy an image and press **Ctrl+V** with the composer focused. Confirm it is
  pasted as a PNG, that the temp folder is private (0700), and that it is removed
  when the draft is cleared, sent, or the chat/account changes.
- Stage up to 10 items and confirm the 11th is refused; remove an item and
  confirm a paste/remove/paste sequence never reuses an earlier temp file.
- Toggle **as file** and **spoiler** per item: a photo/video marked **as file**
  must be sent as a document, and a spoiler only applies to photo/video.
- Send exactly one item and confirm it arrives as a single message; send 2–10
  items and confirm they arrive as an album where Telegram allows it (photos+
  videos together, audio-only, documents-only). Send a bad mix (photo+audio) and
  confirm nothing is sent and a clear mixing error is shown.
- Include a GIF in a multi-item draft; confirm it is sent as its own message and
  the remaining items stay grouped as an album.
- Check the premium size bound: confirm 4000 MiB for a Premium account and
  2000 MiB otherwise (an unknown premium status uses 2000 MiB).
- Watch the "Checking files…" indicator while large files are classified; the
  UI thread must not freeze.

### Uploads

- Send a large file and confirm a per-message progress bar; for an album confirm
  a single aggregate line (never per member).
- **Cancel** a pending upload, confirm the modal, and verify the pending message
  is deleted only on **Delete**; **Keep** must leave it queued.
- Force a failure (an `updateMessageSendFailed`) and confirm **Retry** issues a
  resend and restarts the upload progress.

### Downloads panel

- Open **Downloads** from the chat header toolbar. Confirm the Active/Completed
  tabs, the type filter, and search; confirm the list pages with **Load more**
  (200 rows max) and that no optimistic rows appear before Telegram confirms.
- Pause/resume a single file and all files. **Remove** from the list, and confirm
  deleting from the cache first asks for confirmation and is fail-closed (a stray
  click does not delete).
- **Save As** a completed file and confirm the bytes match; **Open Folder**
  reveals the real local file. Test sequential "Download one at a time" mode and
  confirm downloads serialize in the order added.

### Built-in media player

- Click a playable video or animation; confirm it downloads fully first (a
  **Download** button opens the viewer on completion) and only then opens.
- Verify play/pause (Space), the seek bar, ←/→ ±5 s, M mute, volume, and Esc.
  Confirm the viewer is muted by default and that mute is session-only.
- Confirm audio is played through cpal; with no audio device confirm it plays
  silently with a notice.
- Confirm the player needs FFmpeg (`FUZZYGRAM_FFMPEG` or `/usr/bin/ffmpeg`) and
  that a WebM VP9 source needs `libvpx-vp9`.
- Confirm self-destructing, expiring, ephemeral, secret, and protected (can't be
  saved) media is not played or exported.
- Confirm voice notes, audio, and video notes render the compact row, not the
  full viewer.

### YouTube player

- On a recognized YouTube preview, click **▶ Play**. On Linux with
  `FUZZYGRAM_MINI_APP_VIEWER` set to an absolute helper path, confirm a separate
  window opens via the youtube-nocookie embed.
- Confirm that without the helper (unset or relative), and on Windows/macOS,
  **Play** falls back to the browser.
- Confirm non-YouTube navigation inside the window opens the browser, that only
  one player opens at a time, and that the player closes on chat or account
  change.
- Test an embeddable video, a video whose owner disables embedding (errors
  101/150), and a private/deleted video (100): each must offer the browser
  rather than leave a dead window.

## Calls

Calls use TDLib only for signalling; the actual audio/video media flows through
the NTgCalls WebRTC engine, which is **not** bundled. NTgCalls v3.0.7 (LGPL-3.0)
is loaded at runtime via `libloading` and driven on a dedicated worker thread;
the library is leaked for the process lifetime so its worker threads never run
into unmapped code. The path is resolved from `FUZZYGRAM_NTGCALLS` (which must be
an absolute path), falling back to a documented default of
`/usr/local/lib/libntgcalls.so`. Without the library the call buttons (and the
group "Start video chat" entry) are hidden, never disabled. See
[ntgcalls-spike.md](ntgcalls-spike.md) for the feasibility study, the build/load
facts and the ABI mapping.

### Real-library tests (`#[ignore]`)

The `ntgcalls_*` tests are `#[ignore]`d by default because they need the real
`libntgcalls.so`. They need no network and no credentials - they only load the
library and exercise the ABI (group join payload, bad-join-response rejection,
incoming video add/remove, screen presentation, p2p protocol and camera device
enumeration). Run them with:

```bash
env FUZZYGRAM_NTGCALLS=/path/to/libntgcalls.so cargo test --locked --features desktop ntgcalls -- --ignored --nocapture
```

The filter `ntgcalls` matches the `telegram::ntgcalls` unit tests; `--ignored`
runs the `#[ignore]`d real-library tests. With `FUZZYGRAM_NTGCALLS` unset these
panic with a message naming the variable; the non-ignored resolver tests assert
that clean error instead.

### Voice/video note encode tests

The voice and video note encode tests spawn an `ffmpeg` child, so they need
`FUZZYGRAM_FFMPEG` to point at an `ffmpeg` build with `libopus` (voice,
Ogg/Opus) and `libx264` plus AAC (video, H.264/AAC). When `FUZZYGRAM_FFMPEG`
is unset the path resolver falls back to the hard-coded default
`/usr/bin/ffmpeg` (never a PATH search; see `voice_record::ffmpeg_path`).
If neither binary is present (or the build lacks the needed codec), the tests
fail with a message telling you to set `FUZZYGRAM_FFMPEG`; they do not
silently skip.

### Session call tests

The session call tests inject `calls::FakeCallEngine` (a headless `CallEngine`),
so they never load NTgCalls, never touch a device, and never sleep waiting on a
real worker. They record the dispatched ops and inject engine events directly.

### Known limits

- No real call has been placed: the call paths are exercised only through the
  session/unit tests and the `#[ignore]` real-library spikes, not against a
  live peer. There is no camera on the development host. Screen sharing has
  only been exercised locally through the library (init_presentation plus a
  synthetic join response and stop), never against a remote peer. The
  end-to-end signalling plus media path still needs a real two-account call.
- Group video layout: at most 4 camera tiles plus 1 screen tile, and the frame
  mailbox holds at most 8 video endpoints.
- The camera is capped at 1280x720 (larger frames are downscaled, never
  rejected).
- The voice note preview shows duration + waveform + Send/Discard only; it has
  no playback and no retry.
- Story captions are plain text (no formatting entities).
- Known flaky tests: `drawer_preview` (timing-sensitive playback download
  tests), `document_export::cancelling_after_staging_leaves_no_file_or_temp`,
  and the video-note `ffmpeg` timing tests.

## Accounts and security

These flows need dedicated test accounts. Never paste codes, passwords, or
proxy secrets into bug reports; confirm they are absent from logs.

### Accounts

- Add a second and third account from the account switcher. Confirm a fourth
  is refused, that all three keep receiving messages, and that each shows its
  own unread count. Switch accounts and confirm no chat, draft, media, or
  sign-in field from the previous account remains.
- Confirm `accounts.json` holds only slot ids, folders, user ids, and labels.
- Remove a non-first account. Confirm it logs out on the server (check the
  device list in an official client) before its folder is deleted. Block the
  network during removal and confirm **Force remove** only appears after the
  timeout and asks again.
- Log out of the first account and confirm the slot stays and shows sign-in.

### Sign-in

- Test phone code, **Resend code** after its countdown, email code, QR login
  from an official client, two-step password with hint, email recovery, and
  sign-up of a new number (the terms must be accepted first).

### Proxy and active sessions

- Add, edit, enable, disable, ping, and delete one SOCKS5, one HTTP, and one
  MTProto proxy. Confirm an invalid port or secret is rejected before sending
  and that the connection state updates.
- In **Active sessions**, end one other session and then all others, each after
  confirmation, and confirm the current session cannot be ended from the list.

### Secret chats

- Start a secret chat with the second account. Compare the key image and
  fingerprint in both clients. Send text once the chat is ready.
- From the other side, start a secret chat and confirm the incoming banner;
  test **Open** and **Decline** (closes and deletes once).
- Change the self-destruct timer from both sides and take a screenshot on a
  phone; confirm the notices. Send media and confirm it is not downloaded,
  played, saved, or forwarded. Close and delete the chat after confirmation.

## Settings and admin

Use test accounts and a test group or supergroup where one account is an
admin and another is not.

### Settings, presets, import and export

- Search the settings window for "proxy", "theme" and "sound" and confirm only
  matching rows and sections remain.
- Apply each built-in preset. Export to the clipboard and to a file; confirm
  the JSON holds no proxy password, MTProto secret, code, or key.
- Edit the export by hand, remove some fields, and import it. Confirm the
  preview lists exactly what changes, missing fields stay unchanged, and
  nothing changes before **Apply**. Import a malformed or oversized file and
  confirm it is rejected without echoing its contents.

### Proxy and network

- With two or more proxies, use **Ping all** and confirm latency history.
- Enable auto-switch, break the active proxy, and confirm one switch to the
  fastest working proxy within a minute, announced only after Telegram
  confirms; confirm a failed switch shows an error.
- Click a `tg://proxy`, `t.me/proxy` and `t.me/socks` link in a chat, and
  paste one into **Paste link**. Confirm the browser never opens and the proxy
  is added only after confirmation.
- Open network statistics, then reset them after confirming.

### Accounts

- Set a name, color, theme, mute, and sound per account; restart the app and
  confirm they persist. Reorder accounts and check **Ctrl+1..3** (**Cmd** on
  macOS) follow the new order and do nothing while typing in a text field.
- Send a message to an inactive account: confirm the badge and sound, then
  silence when that account is muted, the chat is muted in Telegram, or the
  sound is **None**.

### Moderation

- As admin, select several messages and bulk delete and forward them; confirm
  each asks first and secret chats cannot be bulk-forwarded.
- Use delete-all-from-sender with ban and report spam; confirm one prompt and
  per-step results. Try the mute presets (1 hour, 1 day, forever).
- In the members panel, bulk restrict, ban and remove members; confirm
  ineligible members are skipped and counted.
- Set slow mode, then approve and decline join requests one at a time and all
  for one invite link; confirm the prompt names that link.
- As a non-admin, confirm no moderation actions appear. Demote the admin
  between arming and confirming an action and confirm nothing is sent.

## Messaging and navigation

- Forum topics: open a topic that contains stickers, GIFs, photos and messages
  from several people. Confirm names, avatars and media render as in a normal
  chat, scrolling up loads older topic history, and a new message in another
  topic does not appear in the open one. Reply inside the topic and confirm the
  reply lands in that topic on another device.
- Rich text: send each style from the composer (shortcuts and the **Aa**
  menu) and confirm official Telegram shows the same formatting. Send plain
  text and a bare URL and confirm they arrive unformatted. Receive a message
  with a spoiler and custom emoji; confirm the spoiler stays hidden until
  clicked and hides again after the sender edits the message. Click a link and
  confirm **Open link?** appears first; decline and confirm nothing opens later.
- Multi-select: select messages in a private chat, a basic group and a
  supergroup, including ones from others. Confirm the delete prompt says "for
  everyone" only when Telegram allows it for every message, that cancelling
  sends nothing, and that changing the selection before confirming re-checks.
  Forward and Copy several messages; confirm order and attribution. Esc and a
  chat switch clear the selection.
- Scheduled messages: schedule two disposable messages, then Reschedule one,
  Send now the other, and Edit the text of a third. Confirm each matches
  official Telegram, past dates or dates over a year ahead are refused, the
  row stays disabled while a request is pending, and the time zone matches your
  Telegram setting (or shows "(UTC)").
- Global search: turn on **All chats**, type a word that appears in several
  chats, filter by chat type and toggle archived chats, load more, and click a
  result in a forum topic; confirm it opens that topic at the message and that
  browsing results sends no read receipts. Switch accounts mid-search and
  confirm no old results appear.
- Shared media: open **Shared media** in a chat and a topic; compare each tab's
  count with official Telegram, load more, and jump to an item. Confirm
  spoiler, self-destructing and protected-content media stay labels with no
  download in the Downloads panel.
- Chat folders: create a folder from **New folder…**, edit it, then delete it
  from its right-click menu. Confirm the delete prompt appears, cancelling sends
  nothing, and the rail and your phone change only after Telegram confirms.
- **Message details (live update):** open the **Message details** panel on a
  message, edit that message, and confirm the "edited" marker and the panel's
  details counts update live without closing and reopening it.
- **Forward to Saved Messages before it is loaded:** from a chat whose session
  has never opened Saved Messages, use **Forward to Saved Messages** and confirm
  Fuzzygram creates the Saved Messages chat (a `createPrivateChat`) and forwards
  into it instead of failing or opening a regular chat.
- **Remind me:** on a message, use **Remind me...** and schedule it (1 minute to
  1 year ahead). Confirm the scheduled copy appears in Saved Messages' scheduled
  list and nothing appears in the timeline until the time is reached.
- **Protected chat (forward, copy, screenshot):** in a protected (can't be saved)
  chat, confirm **Forward**, **Copy text** / **Copy as Markdown**, and the
  selection-bar **Screenshot** are blocked or disabled.

## Appearance and navigation

- Rail: confirm All chats, each Telegram folder, Archive and Hidden appear
  with unread badges, in the same order as on your phone. Add, rename and
  delete a folder on another device and confirm the rail follows. Narrow the
  window below 720 pt and confirm the folder picker replaces the rail.
- Account avatars at the bottom of the rail switch accounts; logging out or
  removing an account clears its local pins, hidden chats, wallpapers and last
  open chat.
- Density, bubble shape, tail and max width: change each in Settings ›
  Appearance and confirm the chat list and messages update right away. Grouped
  messages show one tail, on the last bubble.
- Wallpaper: try each preset in light and dark themes, then your own image.
  Pick a file that is not an image, or a very large one, and confirm it is
  rejected and the theme background stays. Set a wallpaper for one chat from
  its menu and confirm others keep the global one.
- Fonts: change the size and pick a system font; restart and confirm both
  persist. Pick a broken font file and confirm the default font stays.
- Tray (Linux): enable the tray, check the unread badge, minimize and close
  to tray, restore from the tray menu, and start minimized. On a desktop
  without a tray (or after stopping it) confirm the window is never hidden.
- Startup: choose a folder to open on start; then switch to last open folder
  and chat, restart, and confirm both reopen.
- Local pins and hiding: pin, reorder and hide chats from the context menu;
  confirm nothing changes on another device; restore from Hidden.
- Scroll: scroll up in a chat, open another, come back and confirm the
  position is kept; restart and confirm it starts at the bottom.

## Notifications and desktop integration

This batch is implemented on `main` and is user-facing; record the Fuzzygram
build, TDLib revision, Telegram Desktop version, OS and session type, and the
observed result for each scenario. Use disposable text and omit phone numbers,
codes, credentials, and session paths from anything shared. The notification-api
options (`notification_group_count_max` and `notification_group_size_max`) are
set at startup, so toasts come from TDLib's notification API rather than from
incoming-message heuristics.

- **Notification API enabled at startup:** open a new session and confirm the
  `notification_group_count_max` (25) and `notification_group_size_max` (10)
  options are set before any message arrives, so the notification API is the
  authoritative source.
- **Unfocus and minimization:** send a message from the second device to an
  unmuted chat in Fuzzygram while the Fuzzygram window is unfocused, then
  minimized. Confirm a toast appears in both cases. Confirm no toast appears for
  a message to the currently open, focused chat.
- **Removed elsewhere:** read the chat (or the message) from the second device or
  Telegram Desktop and confirm Fuzzygram closes the corresponding toast.
- **Toast actions:** on the toast, confirm **Open** raises and focuses Fuzzygram
  and opens that chat, and **Mark as read** clears the chat unread state. For
  **Reply**, confirm an inline reply field on a daemon that advertises
  `inline-reply` (KDE Plasma; SwayNC reported); elsewhere confirm **Reply** opens
  the chat with the composer focused and does not send on its own.
- **Spoofing guard:** confirm that a signal from a process other than
  `org.freedesktop.Notifications` does not trigger a toast action (only
  well-known-name signals are accepted), so a guessable action cannot be
  spoofed.
- **Keyword alert in a muted chat:** add a keyword rule for a word, mute the
  chat, and send that word from the second device. Confirm exactly one toast
  appears (no duplicate), and that a non-matching message in the muted chat stays
  silent.
- **Unread mentions/reactions:** confirm the unread mention and reaction counts
  appear as badges, that the jump buttons go to the oldest unread mention or
  reaction, and that mark-all-read works both from the chat context menu and from
  a forum topic context menu. A mark-all-read must never be optimistic: it clears
  only after the server replies.
- **Per-chat and scope settings:** toggle a per-chat notification setting and a
  per-scope default, then confirm the exceptions list reflects them. In the
  exceptions list, confirm the per-row **Reset**, the **Refresh** control, and
  that an all-default scope shows **"No exceptions"**. Confirm **Reset all
  notification settings** asks for confirmation and that cancelling leaves the
  settings unchanged.
- **Unread badge:** with the badge enabled, confirm the window title shows
  "(N) fuzzygram" (capped at "99+"), that the Unity LauncherEntry badge appears
  on a KDE or Ubuntu dock, and that the tray icon shows the count and tooltip.
  Confirm muted chats and muted accounts are excluded from the count, and that
  disabling the setting clears the title, launcher and tray badge at once.
  A hidden-window lag on some Wayland setups is a known limitation.

### Automated filters

The batch is covered by these automated test filters (each run separately):

```bash
cargo test --locked --features desktop notify
cargo test --locked --features desktop notification
cargo test --locked --features desktop toast_action
cargo test --locked --features desktop parse_signal
cargo test --locked --features desktop unread
cargo test --locked --features desktop jump
cargo test --locked --features desktop scope
cargo test --locked --features desktop exception
cargo test --locked --features desktop chat_mute
cargo test --locked --features desktop badge
cargo test --locked --features desktop launcher
cargo test --locked --features desktop tray
```

## Translation and language tools

Manual, account-backed checks for T0-T5. Record the Fuzzygram build, TDLib
revision, Telegram Desktop version, OS and session type, and the observed result.
For T5 use phrase pairs that clearly differ between simplified and traditional
Chinese.

- **T0 message translation:** right-click a message and choose **Translate**.
  Confirm the body is replaced with the target language and a "Show original"
  toggle appears; confirm toggling it restores the source. Confirm the item is
  hidden in a secret chat, and that Settings > Language (`telegram_language`)
  controls the default target language.
- **T1 select text:** open the Select text popup, select a fragment of the
  message, and choose **Translate**. Confirm the translated selection is shown
  in the popup with a "Translated to <code>" label, and that **Copy** copies the
  same range. Confirm the popup is hidden in a secret chat.
- **T2 per-chat translate:** toggle the per-chat translate control, confirm the
  `isTranslatable` notice, and confirm automatic translation is capped (no more
  than 4 auto requests per frame). Confirm the toggle is hidden in a secret
  chat and that a failed/pending request never overrides the bubble.
- **T3 draft translate:** on a non-empty composer draft, open the **Aa** menu
  and use **Translate draft to <code>**. Confirm the draft is replaced, a
  "Translated to <code>" line with **Undo** appears, and that **Undo** restores
  the exact original text. Confirm the item is hidden in a secret chat.
- **T4 transcription:** on a voice/video note, confirm **Transcribe** is offered
  only for a Premium account (hidden otherwise), that the request is withheld in
  a secret chat, and that a failed result offers **Retry**. Confirm a completed
  transcript is shown to everyone with a Hide transcript / Show transcript
  toggle. In streamer mode confirm a phone number in the transcript is masked.
- **T5 Chinese conversion:** with the `opencc` binary available, right-click a
  CJK message and choose **Convert Chinese**; confirm the body is replaced and a
  "Show original" toggle appears, and that the result is not shown when a T0
  body translation is on display (the translation wins). On the composer, use
  the **Aa** menu's **Convert draft (<id>)** item; confirm the draft is replaced
  and **Undo** restores it. Confirm conversion is offered in a secret chat, and
  that a failure shows a "Conversion unavailable" line with **Retry**. With
  `opencc` missing, confirm the Convert Chinese item is hidden and Settings >
  Language shows a weak "opencc not found" note.

### Automated filters

The T0-T5 batch is covered by these automated test filters (each run
separately):

```bash
cargo test --locked --features desktop translat
cargo test --locked --features desktop select_text
cargo test --locked --features desktop draft_
cargo test --locked --features desktop transcribe
cargo test --locked --features desktop speech
cargo test --locked --features desktop opencc
cargo test --locked --features desktop convert_
```
