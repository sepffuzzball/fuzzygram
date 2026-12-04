# Fuzzygram

Fuzzygram is a Rust project for an unofficial Telegram desktop client with a
first-class GIF and sticker library. Windows and Arch Linux come first; other
Linux distributions and macOS are also targets.

**Current status: offline organizer and experimental Telegram preview.**
The native transport starts and shuts down on an Arch-family system. A tester
reported successful live sign-in and sending. Two-way delivery, reconnect,
session restore, and Windows still need verification.
In regular private chats, right-click a timeline message to reply, edit
your own plain-text message, or confirm deletion for yourself or everyone
when Telegram permits that scope. Search results are display-only.
The connected preview shows chat and sender avatars when available, group
sender names, inline photos, static WebP stickers, and still covers for
supported animated media. Click an inline photo to view it at window size,
then use **Close** or **Esc** to return to chat. In the message composer,
**Enter** sends and **Shift+Enter** inserts a newline. Standard Unicode emoji have
an expanded font fallback. Telegram custom emoji in message text render
inline: animated TGS emoji play at small size, and animated WebM custom emoji
play too (decoded through FFmpeg with the alpha plane kept, capped at a few
concurrent glyphs at a tiny size); an emoji that can't be loaded falls back to
its text, and full sequence shaping is not implemented. The connected media
drawer shows available thumbnails in local folders and Telegram favorites.
Hover or keyboard-focus a tile to play supported GIF, MP4, or WebM media.
Animated TGS stickers play in the drawer and in visible chat messages, decoded
off the UI thread with size and frame limits; a TGS file that is too large or
fails to decode shows its static thumbnail instead. Animated WebM (VP9 with an
alpha plane) stickers also play in chat messages while the row is on screen,
decoded through FFmpeg pinned to the `libvpx-vp9` decoder so their alpha is
preserved; a WebM sticker whose download fails, times out, or whose decoder is
missing falls back to its static thumbnail.
Use **Send** next to a locally saved animation
or sticker, at the root or in a folder.
Resend is available in regular private chats and rechecks the original message
before sending. If a source is definitively unavailable, the client can check
another saved source without removing the library entry. Live saving, preview,
and resend still need account testing. Installers are now available (see
[Install](#install)).

The catalog persists nested GIF and sticker folders, memberships in multiple
folders, and ordered local sticker packs made from several Telegram packs.
Hiding a sticker in an original pack is a local preference; it doesn't remove
the sticker from a curated pack or change the original pack on Telegram.

## Install

Prebuilt packages are published on the
[GitHub Releases page](https://github.com/sepffuzzball/fuzzygram/releases) for
each `v*` tag. The release workflow builds TDLib (cached), the app, and the
Arch, Debian and Windows installers from the packaging scripts in `packaging/`,
then smoke-tests each **installed** package with `fuzzygram --self-check`. See
[releasing.md](docs/releasing.md) for the release process.

- **Debian / Ubuntu:** download `fuzzygram_<version>_amd64.deb` and install with
  `sudo apt install ./fuzzygram_<version>_amd64.deb`. The package depends on
  FFmpeg and the other runtime libraries that `apt` pulls in automatically. To
  upgrade, install the newer `.deb` the same way.
- **Arch Linux:** download `fuzzygram-<version>-1-x86_64.pkg.tar.zst` and install
  with `sudo pacman -U fuzzygram-<version>-1-x86_64.pkg.tar.zst`. Upgrade in
  place with `pacman -U` on the new package; the package manager keeps the rest
  of the system consistent.
- **Windows:** run `fuzzygram-<version>-windows-x64-setup.exe`. The installer
  places TDLib, NTgCalls and FFmpeg next to the application. Windows SmartScreen
  may warn that the app and the installer are unsigned (choose "More info" then
  "Run anyway"); Fuzzygram is not code-signed yet.
- **macOS:** not yet available (see [Distribution](docs/roadmap.md)).

On an installed package, running `fuzzygram` with no arguments connects to
Telegram using built-in defaults (see
[Try the Telegram developer preview](#try-the-telegram-developer-preview)). The
app checks GitHub Releases for a newer version once a day and shows a notice;
turn the check off under Settings > Advanced, or set
`FUZZYGRAM_DISABLE_UPDATE_CHECK` to a non-empty value.

## Try the organizer

In a graphical session, run:

```bash
cargo run --locked --features desktop --bin fuzzygram -- --demo
```

Demo changes reset when you exit. To start an empty catalog and save changes
to disk instead, pass `--db organizer.sqlite` in place of `--demo`. This
prototype edits reference strings only; it does not import media files.
Drag GIFs or stickers from the sample chat into a matching media drawer
folder, or right-click an item to save it directly to its library root.
See the [local organizer smoke test](docs/local-organizer.md) for workflows.

## Try the Telegram developer preview

Build the pinned TDLib library and configure a dedicated test session using
the [native setup guide](docs/tdlib-testing.md). With no arguments the app
connects to Telegram using built-in defaults: it loads a bundled `libtdjson`
found next to the executable (or the documented sibling locations), uses the
per-user data directory (below) for the session, and uses the API credentials
compiled in at build time (release builds include them). To point the app at a
specific TDLib and test session instead of the defaults, pass `--telegram` and
override them with the flags or environment variables below (the paths are
placeholders):

```bash
cargo run --locked --features desktop --bin fuzzygram -- \
  --telegram --tdlib /absolute/path/to/libtdjson.so \
  --session-dir /absolute/path/to/test-session
```

The environment overrides are `FUZZYGRAM_TDLIB`, `FUZZYGRAM_SESSION_DIR`,
`FUZZYGRAM_API_ID`, `FUZZYGRAM_API_HASH`, and `FUZZYGRAM_TDLIB_DB_KEY` (see
[tdlib-testing.md](docs/tdlib-testing.md)); the command-line flags `--tdlib` and
`--session-dir` take precedence over the corresponding variables and both
require `--telegram`. No CLI or environment value is required for a normal run.

The per-user data directory is used when no session directory is given: on
Linux `$XDG_DATA_HOME/fuzzygram` (falling back to
`$HOME/.local/share/fuzzygram`), on macOS
`$HOME/Library/Application Support/Fuzzygram`, and on Windows
`%APPDATA%\Fuzzygram`.

The TDLib local database key comes from `FUZZYGRAM_TDLIB_DB_KEY` when it is set,
else from a `tdlib_db_key` file in the session directory, else - when the session
directory holds no existing database (no `tdlib/`, `accounts/`, or
`accounts.json`) - a random key is generated and saved there on first run. If a
database already exists but there is no key file, the app stops and asks you to
set `FUZZYGRAM_TDLIB_DB_KEY`. Sessions created before this change used a
user-supplied key through the environment variable, so keep setting
`FUZZYGRAM_TDLIB_DB_KEY` for them, or write that key into the `tdlib_db_key`
file.

Open **Settings** to change the theme or adjust the entire interface from
75% to 200%. Scaling applies to text, images, and controls together.
Fuzzygram remembers both settings between launches. Scroll to the top of a
conversation to load older messages automatically. If the request fails,
choose **Retry** at the top of the timeline. The text preview also includes
per-chat drafts while the app is open and pending/failed send indicators.
In a regular private chat, **Send options** offers **Send silently** and
one-time scheduling in 5 minutes, 30 minutes, 1 hour, or 24 hours. Scheduled
messages stay out of the timeline until delivered. Open **Scheduled** in
the chat header to review the queue, cancel a scheduled send, **Send now**,
**Reschedule…** (a date and time in your Telegram time zone, up to a year
ahead), or **Edit…** the text of a scheduled text message. The queue changes
only after Telegram confirms, and one action at a time runs per message.
The **Saved Messages** shortcut in the sidebar opens your Telegram self-chat.
In-chat search can filter **Photos & videos**, **Files**, **Links**, or
**Voice & audio**. Leave the text box blank to browse by type alone.
In-chat search results offer **Jump to message** to reopen the result in
its surrounding conversation.
Right-click a chat in the sidebar to **Mark as unread** or clear the manual
mark without changing its actual unread-message count. **Pin chat** and
**Unpin chat** apply to the list you're viewing: Main or Archived chats.
Right-click a timeline message and choose **React…** to see the non-paid
reactions Telegram allows on that message. Reaction chips show server counts;
click a selected chip to remove your reaction. Existing polls support voting
and, where permitted, withdrawal. Use **Poll** beside the composer to
create a regular poll in a group that allows polls or in Saved Messages.
The newest pin appears above the conversation. **Jump** to a distant pin
requests roughly 20 messages on either side when available. History loads in
the background near the scroll edges, in either direction from a pin jump.
Use the message context menu to request a new pin.
Use **Forward…** in the message context menu to choose a supported existing
chat and confirm an attributed forward. Telegram's forwarding restrictions
still apply.
Choose **Select** in the message context menu to pick up to 100 messages in
the current chat; click messages to toggle them and press Esc to leave. The
selection bar can **Forward**, **Copy** the text, or **Delete**. Before the
delete prompt, Fuzzygram asks Telegram what each selected message allows: it
deletes for everyone only when every message permits that, otherwise for you
only, and the prompt says which. Nothing is deleted until you confirm.
Messages show Telegram formatting: bold, italic, underline, strikethrough,
code, code blocks, quotes, links, and spoilers you click to reveal. In the
composer, use Ctrl+B, Ctrl+I, Ctrl+U, Ctrl+Shift+X (strikethrough),
Ctrl+Shift+P (spoiler), Ctrl+Shift+M (code) and Ctrl+K (link), or the **Aa** menu; markers
such as `**bold**`, `||spoiler||` and `[text](https://…)` work too. A message
without markup is sent exactly as typed. Links open only after an **Open
link?** confirmation, and only `http`, `https` and `tg` links are offered.
The connected preview checks group membership and current posting permissions
before sending text. Where Telegram reports that a group or channel can be
joined or left, use **Join** or **Leave** at the top of the chat and confirm.
Forum supergroups show a separate topic list. An open topic uses the same
timeline as any other chat (stickers, GIFs, media, names and avatars), with a
composer that can reply inside the topic where you have permission to post.
Each topic keeps its own draft while the app is open.
Use **Manage topics** to create topics, or to rename, close, and reopen a
selected topic when Telegram grants the corresponding permission.
In a group or channel you belong to, use **Members** to open the available
roster and administrator list. Moderation actions require current Telegram
permissions and explicit confirmation.
Use **Join by invite link** in the sidebar to check a private Telegram invite
before joining or requesting access. Administrators with invitation rights can
use **Invites and join requests** to manage pending requests and list, create,
or revoke their own non-primary links.
In a writable chat, choose **Inline bot** by the composer to find a bot by
username, search its results, and explicitly send a selected result with its
bot attribution intact. Location is not shared with the bot.
In a supported private bot chat, text reply keyboards and inline callback or
HTTPS link buttons can appear as the bot sends or updates them. Inline Web App
buttons can launch the [opt-in Linux Mini App preview](docs/mini-apps.md) via a
preconfigured helper (set `FUZZYGRAM_MINI_APP_VIEWER` to the helper's absolute
path; if it is missing, launches are refused with no browser fallback). A private
bot chat also shows the bot's **menu** button (text from `botMenuButton`): a
verified bot enables it and, after a once-per-bot consent, opens the app through
the same flow as an inline button (carrying `application_name:"Fuzzygram"` and
the current desktop theme); a restricted bot shows a disabled button with a
reason. The two-way bridge is wired: the main/secondary/back/settings buttons,
popups, and theme/background colors render natively, and every correlated TDLib
request that needs a bot id carries the launch's actual bot (never a placeholder
`0`). `openLink` and granting write access each require an explicit confirmation
before anything happens; declining write access answers the page so it does not
hang. Phone sharing is not supported in this preview, so a `phone_requested` is
answered as cancelled (no fabricated number) with a note. A clipboard read always
fails closed: the page is answered `clipboard_text_received {status:"failed"}`
with its request id, rather than being handed some unrelated text pasted in the
app. `switchInlineQuery` prefills the inline-bot query in the current chat only,
and a request to close closes the app. Custom methods, the invoice flow, and
similar bridge operations that are not modelled fail closed (noted, never
assumed). All of this is Linux-only and opt-in; the browser-level Mini App exit
path is covered by the module tests but has not been exercised against a live
account yet.
Bot and channel history opens when Telegram confirms there are no sponsored
messages or Fuzzygram can display every sponsored card. If a chat row offers
**Prepare sponsor media…**, select it to load the full media. Text, photos, and
supported animations and videos are handled; motion media requires FFmpeg. A
thumbnail alone, a failed lookup, or an ad that cannot be rendered does not
unlock the chat.

Filter the main chat list by name, or select **Search Telegram** in the sidebar
to find conversations and public chats that aren't loaded in the list.
Browsing results doesn't join chats or mark messages read. Use **Search** in a conversation to
query Telegram for messages beyond the loaded history. Search results stay
separate from the timeline and do not mark messages as read. **Clear** returns
to the conversation.
Turn on **All chats** in the chat-list search box to search messages across
every chat. The search runs shortly after you stop typing, groups results by
chat, can filter by chat type and include archived chats, and offers **Load
more**. Click a result to open its chat (and topic) at that message.
Choose **Shared media** in the chat header to browse a chat's or topic's
photos and videos, videos, files, links, music, voice messages and GIFs, with
counts per tab. Previews appear only for media that is safe to show; spoiler,
self-destructing and protected media stays a label and is never revealed or
downloaded automatically. Spoiler text is masked in search and shared-media
snippets. Click an item to jump to it.

In a regular private chat, choose **Profile** in the header to see the
contact’s Telegram usernames, bio, and number of groups in common when
available.

Right-click an eligible document message and choose **Download…**. Enter an
absolute destination path. Fuzzygram checks Telegram's current save permission
before downloading and never overwrites a file at the chosen destination.
To upload media in a supported chat, choose **Attach file** beside the composer,
drag files from the desktop onto the open chat, or press **Ctrl+V** with the
composer focused to paste a clipboard image (saved as PNG in a private 0700 temp
folder that is cleaned up). The draft holds up to 10 items
(photo/video/audio/document); each can be removed individually, sent **as file**,
or flagged **spoiler**. A single item sends as a message; 2–10 send as an album
following Telegram's mixing rules (photos+videos together, audio-only,
documents-only), while GIFs are always sent as their own messages, never in an
album. Non-UTF-8 paths are rejected. File-type checks use the extension plus a
magic-byte sniff and run off the UI thread with a "Checking files…" indicator;
an optional ffprobe (2 s timeout, local files only) reads video metadata. The
size limit follows Telegram: 2000 MiB, or 4000 MiB for Premium accounts (unknown
→ 2000 MiB). Uploads show per-message progress bars and an album aggregate, with
**Cancel** (confirmed; deletes the pending message) and **Retry**
(`resendMessages`) for failed sends.

Open the **Downloads** panel from the chat header toolbar to browse the download
list: Active/Completed tabs, a type filter, search, per-file and pause-all
controls, **Remove** (removing from the cache asks for confirmation), **Save
As** (exports the real local file), and **Open Folder**; an optional sequential
download mode serializes the queue. The list is paged (200 rows max).

Click a playable video or animation to open the built-in full-size viewer, which
plays audio through cpal and is muted by default (mute is session-only), with
volume, play/pause (Space), a seek bar and ←/→ ±5 s, up to 1920×1080. It needs
the full file downloaded first (a **Download** button opens the viewer on
completion); voice notes, audio, and video notes get a compact row instead.
Self-destructing, expiring, ephemeral, secret, or protected (can't be saved)
media is never played or exported. With no audio device it plays silently with a
notice. It needs FFmpeg (`FUZZYGRAM_FFMPEG` or `/usr/bin/ffmpeg`) with libvpx
for VP9.

Visible GIFs (including Telegram's MP4-backed GIFs) and eligible MP4 videos
smaller than 30 MB autoplay once, muted, when FFmpeg is available. After
playback ends, the last frame stays visible. Use **Replay** or enable **Loop**
on the media to keep it playing.
Playback is optional: on Linux the preview looks for `/usr/bin/ffmpeg`, or
you can set `FUZZYGRAM_FFMPEG` to the absolute path to a trusted installation
on your platform. Photos and still covers work without FFmpeg. TGS
stickers use a built-in decoder and don't need FFmpeg; WebM (animated VP9)
stickers and WebM custom emoji are played through FFmpeg, so they need a
`libvpx-vp9` decoder (the default build) and they only play while their row
or glyph is on screen. A WebM sticker or emoji whose file is still
downloading, its decoder is missing, or its playback fails shows its static
thumbnail instead.

Links show a preview when Telegram supplies one. Supported GIF or MP4 media
from that preview can play inline under the same size limit. Fuzzygram does
not contact the linked site to build a missing preview.
Recognized YouTube previews offer a **▶ Play** button that opens a separate
inline player window through the optional Linux WebKitGTK helper
(`FUZZYGRAM_MINI_APP_VIEWER`, the same helper as Mini Apps, in `--youtube` mode)
using the privacy-enhanced youtube-nocookie embed. Non-YouTube navigation inside
that window opens in the browser; embed-blocked videos (errors 101/150) fall
back to opening in the browser; only one player opens at a time and it closes on
a chat or account change. Not available on Windows/macOS or without the helper,
so there is a browser fallback.

In an eligible chat, right-click a GIF or sticker to save it to its library
root without opening the drawer. Open **Saved media** to browse the two roots,
create nested folders, and, in a wide window, drop eligible messages into
matching folder tiles or onto the root drop icon. In a compact window the
drawer gets its own pane; close it
to return to your conversation. Both save routes recheck the original message
and Telegram's current save permissions.

Open the **Saved media** icon at the right of the toolbar. Under
**Telegram account**, browse **Saved GIFs**, **Favorite stickers**, and
**Installed packs**. Pack covers show the sticker count. Filter packs by name,
then open a pack to filter its stickers by emoji. These views are separate
from **Local folders**. If a visible GIF has no usable thumbnail, Fuzzygram
uses FFmpeg to show a still frame when possible. Hover or focus a playable
tile to preview it in motion.

These account lists are fully manageable. Right-click a **Saved GIF** or a
**Favorite sticker** tile to add or remove it from favorites (saved GIFs use
**Save GIF** / **Remove saved GIF**); destructive removals ask for
confirmation first, and the view only updates after Telegram confirms the
change. Under **Installed packs**, right-click a pack to **Archive**, **Remove**
(confirmed), or **Move up/down** to reorder the list; open the **Archived
packs** section to **Restore** a pack, and use the **Find pack** field to
search by name and **Install** a new pack directly.

Inside a sticker folder under **Local folders**, the connected drawer offers the
same pack controls as the offline organizer: create a custom pack, create or
attach a source pack, rename a pack, or delete it after confirmation.
Right-click a saved sticker to add it to a custom pack or to **Hide** it in its
source pack. Hidden stickers leave the listing; turn on **Show hidden
stickers** to find them again and **Restore** them. These changes are local to
this device and never change your Telegram account.

In a supported private chat, click a GIF or sticker tile to send it, or hold
the tile to show its details without sending. In a wide window, you can also
drag a tile onto the conversation to send it.

Use **Archived chats** in the sidebar to browse the archive. Right-click a
sidebar chat to archive or unarchive it. Use **Notifications** in the chat
header to mute for a set duration, explicitly unmute, or restore the default.

### Accounts and security

- **Accounts:** up to three Telegram accounts stay connected at once. The
  account switcher shows each account's unread count; switching is instant.
  The account list (`accounts.json` in the session directory) stores no
  codes, passwords, or keys. Your existing session is the first account and
  cannot be removed, only logged out. Removing another account logs it out
  first and deletes its local data only after Telegram confirms; **Force
  remove** appears only after a timeout and asks again.
- **Sign-in:** phone code (resend or switch delivery method), email code,
  QR-code login, two-step password with hint and email recovery, and new
  account sign-up after accepting Telegram's terms. **Log out** asks for
  confirmation. Codes, passwords, and QR links are never logged.
- **Proxy:** in **Settings → Proxy**, add, edit, enable, disable, delete, and
  ping SOCKS5, HTTP, and MTProto proxies. Proxy passwords and secrets are
  hidden in logs. Clicking a `tg://proxy`, `t.me/proxy` or `t.me/socks` link,
  or pasting one into **Paste link**, shows the proxy and adds it only after
  you confirm; such links never open in the browser.
- **Active sessions:** **Settings → Active sessions** lists your devices and
  can end one session or all others after confirmation.
- **Secret chats:** start one from a private chat. Telegram accepts incoming
  requests automatically, so **Open** shows the chat and **Decline** closes
  and deletes it. The chat header shows a lock, the encryption key image and
  fingerprint, the self-destruct timer, and **Close**/**Delete** with
  confirmation. Screenshot and timer changes appear as notices. Media in
  secret chats is never downloaded, played, saved, or forwarded.

### Settings and admin

- **Settings:** a searchable window with sections for Appearance, Accounts,
  Notifications, Privacy & security, Proxy & network, and Advanced.
- **Presets, import and export:** built-in presets (Default, Compact, Large
  text, Dark, Light). Export copies or saves settings as JSON; it never
  includes proxy passwords, MTProto secrets, codes, or keys. Import shows a
  preview of every change and applies only after you confirm; settings missing
  from the file stay as they are.
- **Proxy and network:** **Ping all** with recent latency history, an opt-in
  auto-switch to the fastest working proxy (at most once a minute, reported
  only after Telegram confirms), and network statistics with a confirmed reset.
- **Accounts:** a custom name, color, theme, notification mute, and sound for
  each account; reorder accounts and switch with **Ctrl+1..3** (**Cmd** on
  macOS). Other accounts' new messages show a badge and an optional in-app
  sound; desktop notifications are not supported yet.
- **Moderation (admins only):** select up to 100 messages to delete or
  forward in bulk; delete all from a sender plus ban and report spam with one
  confirmation; mute presets (1 hour, 1 day, forever); bulk restrict, ban or
  remove of up to 50 members; slow mode; and approve or decline join
  requests, one at a time or all for a chosen invite link. Every action asks
  first, and nothing changes on screen until Telegram confirms it.

### Appearance and navigation

- **Layout:** a slim left rail with your Telegram chat folders (All chats,
  each folder, Archive, Hidden) and unread badges, and account avatars at the
  bottom. Narrow windows show a folder picker above the chat list instead.
  Use **New folder…** in the rail, or right-click a folder for **Edit
  folder…** and **Delete folder…** (asks first). Folders hold a title of up to
  12 characters, chat types to include, and chats to include or exclude. The
  rail changes only after Telegram confirms.
- **Density:** Compact, Comfortable (default) or Spacious spacing for the
  chat list and messages.
- **Bubbles:** rounded, slightly rounded or square; tails on or off; a maximum
  width from 40 to 90% of the chat view.
- **Wallpaper:** solid, gradient and pattern presets that follow the theme, or
  your own PNG, JPEG or WebP image (up to 25 MB). Each chat can have its own
  wallpaper from its menu.
- **Fonts:** text size from 11 to 20 pt and any installed system font. A font
  that can't be loaded is rejected and the default font stays.
- **Tray (Linux):** a tray icon with an unread badge, minimize to tray, close
  to tray and start minimized. If the desktop has no tray, the window is never
  hidden.
- **Startup:** open a chosen folder, or the last open folder and chat.
- **Local pins and hiding:** pin chats to the top or hide them on this
  computer only; nothing is sent to Telegram. The Hidden view restores them.
- **Scroll positions:** each chat reopens where you left it during this run.

## Catalog library

Run the catalog tests with Rust and a C toolchain (for bundled SQLite):

```bash
cargo test --locked
```

You can also use the catalog directly from Rust. This files an animation
using a placeholder for the future Telegram adapter's stable reference:

```rust
use fuzzygram::{AnimationRef, Catalog, FolderKind};

fn main() -> fuzzygram::Result<()> {
    let catalog = Catalog::open_in_memory()?;
    let memes = catalog.create_folder(FolderKind::Gif, "Memes", None)?;
    let pokemon = catalog.create_folder(FolderKind::Gif, "Pokémon", Some(memes))?;
    let pikachu = catalog.create_folder(FolderKind::Gif, "Pikachu", Some(pokemon))?;
    catalog.file_gif(pikachu, &AnimationRef::new("example-animation")?)?;
    Ok(())
}
```

Use `Catalog::open(path)` to persist the metadata, with a separate path for
each account. The catalog does not download, play, or send the animation.

## License

Fuzzygram is dual-licensed under [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE), at your option.

The release bundles or links third-party components (TDLib, NTgCalls, and on
Windows FFmpeg). Their licenses and the committed source revisions are listed in
[packaging/licenses/THIRD_PARTY_NOTICES.md](packaging/licenses/THIRD_PARTY_NOTICES.md).
The corresponding license texts and notices are collected into each package by
the packaging scripts (via `packaging/scripts/collect-licenses.sh`), so an
installed build carries them alongside the binaries.

See [the roadmap](docs/roadmap.md) for release milestones and platform priorities,
and the [desktop](docs/desktop-parity.md) and [media](docs/media-parity.md)
checklists for what still needs to be built and verified.
