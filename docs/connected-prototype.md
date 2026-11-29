# First connected desktop prototype

The first connected milestone is one complete workflow: save an animation or
sticker from Telegram, find it in the local picker after a restart, and send
it as the original media type. Verify on Windows and Arch Linux; use a
different account in Telegram Desktop to check what recipients see.

## Smallest useful UI

- Sign-in, a chat list, one chat view, and a composer with a GIF/sticker picker.
- Save from a message or pack; create a folder and subfolder without leaving
  the picker. File an animation in two folders and remove it from only one.
- Keep the media drawer available alongside chat. Drag an eligible sticker or
  animation from a message onto a matching drawer folder, or right-click it
  and save it directly to its media type's root. A sticker saved this way is
  an individual entry, not a newly created pack. Verify the menu and a
  keyboard-accessible save action as alternatives to dragging.
- Create an `Eevee` pack, add stickers from two source packs, and hide one in
  its source pack. Verify that it still appears in the curated pack and in
  chat. Restore it from a discoverable action in the source pack.
- Preview and send WebP, TGS, WebM, and an MP4-backed Telegram animation.
  Verify transparency, loops, not animating offscreen tiles, and a working
  reduced-motion mode. Confirm folders and local sets are never published.

## Connecting the media drawer

- After authorization, resolve the signed-in user with `getMe` before opening
  a connected catalog. Scope it to that account and deployment environment,
  not the active chat or a user-editable account label. Do not open an offline
  demo or manually supplied catalog as a fallback if identity is unavailable.
  Store only the remote media identity and source chat/message IDs alongside
  a filing; the local catalog does not inherit TDLib database encryption.
  Keep it in the private application-data directory, not the TDLib file cache
  or a diagnostics bundle.
- Decode Telegram animations and stickers from `messageAnimation` and
  `messageSticker`. Use a stable remote identity for local filing and a
  separate, account-scoped reference for download and send. Never use a
  session-local TDLib file ID as a saved item's identity.
- Check `getMessageProperties.can_be_saved` and the message's protection and
  expiry rules before making a reusable item available. Enforce this in the
  shared save path so a drag cannot bypass a disabled context-menu action.
- Treat a connected drag as a request to file a specific message, not as an
  offline catalog reference. Carry the chat/message identity and intended media
  kind, then re-fetch and validate the message before writing. Reject the drop
  if the account or message changed, the destination is the wrong kind, or the
  response expired. Do not accept offline sample tiles as connected messages.
  Correlate the response to the specific save action, account, chat, and message.
  Before committing, confirm the message still exists and its media identity
  is unchanged. Cancel the save on a missing, stale, or failed response.
- Keep cache eviction independent of folder membership. When a send handle
  expires, resolve the original chat message or sticker pack again if still
  accessible. A saved item may have more than one eligible source, so try
  another known source if the first becomes unavailable. Recheck permission
  and media identity before resending. If none work, leave the entry in the
  library and explain why it's unavailable rather than silently uploading it.
- The first resend test targets regular private chats. Click Send in the
  drawer, then switch chats before the source check returns: no message should
  be sent. Try again without switching and confirm the receiving client shows
  a sticker or an animation, not an uploaded document. Repeat with two
  identical sends and with a rejected send to check that status is attributed
  to the correct attempt. After a send request is submitted, do not
  automatically repeat it if confirmation is delayed.
- Keep the drawer closed by default, including on wide windows. Saving to a
  media root does not open it. When open, the drawer is a drop target without
  taking focus from the composer; on narrow windows, a menu still offers the
  save action.

## Desktop layout and themes

- At normal widths, show the chat list next to the conversation and composer.
  At narrow widths, show one at a time with a clear route back. Resizing and
  opening or closing the drawer should preserve the selected chat and draft.
- On wide windows, open the drawer from the composer or toolbar; verify that
  pinning and unpinning it does not hide the active drop target or composer.
- Switch between System, Light, Dark, Monokai, Tokyo Night, Catppuccin Latte,
  and Catppuccin Mocha without restarting. Verify normal, selected, focused,
  hover, disabled, and error states in both chat and drawer. Keep sender,
  delivery, and selection states understandable without relying on color alone.
  Restart and confirm the selected theme was restored; in System mode, verify
  that a desktop light/dark change is reflected while the app is open.

## Integration checks

1. Use project-owned Telegram API credentials and a dedicated test account.
   Keep credentials and transport sessions out of the catalog and diagnostics.
   Exercise login and restore on both platforms before committing to a transport.
2. Save media from both a pack and a chat. Restart the app and clear disposable
   thumbnails; open the catalog and resend. Test an expired send reference
   and a removed or otherwise inaccessible source separately. Refresh if
   permitted; otherwise report why sending is unavailable without dropping
   the user's entry or resending it as an unrelated file.
   Confirm drawer saves don't change Telegram favorites or installed packs.
   Protected and expiring content must follow Telegram's normal restrictions.
3. Test two concurrent accounts or sign out and switch accounts if the
   prototype is single-session. Confirm the second account cannot browse or
   send the first account's local items. Exercise reconnect and cancellation.
4. On both platforms, exercise pointer and keyboard navigation, screen
   reader labels, and text composition with an IME. On Arch, test Wayland,
   not just an X11 fallback.

## TDLib experiment

The first transport implementation targets [TDLib's JSON interface][tdlib].
See [native setup and live tests](tdlib-testing.md) for the pinned source
revision and the text-only gate before media integration. Keep a single
ordered receive loop off the UI thread; route
responses by `@extra` and apply authorization, chat, message, and file
updates before publishing state to the UI. Verify phone/code and two-step
verification with a test account. Treat a successful `sendMessage` response
as pending until the send success or failure update arrives.

Record the UI and transport versions, results by platform, and remaining
gaps. A working prototype does not establish calls, stories, desktop export,
full SereinGram parity, or installer readiness. Use the
[desktop](desktop-parity.md) and [media](media-parity.md) checklists to track
those separately.

[tdlib]: https://core.telegram.org/tdlib/getting-started
