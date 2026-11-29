# YouTube player (separate-window WebKitGTK inline player)

Fuzzygram's linked YouTube previews open in the ordinary browser unless the
opt-in inline player is configured. This doc covers that **inline** player, which
plays the video in a separate child window through the existing GUI helper,
without requesting the playback stream or loading YouTube resources before a
user action.

## Overview

The inline player is Linux-only and opt-in. It reuses the guarded WebKitGTK helper
(`tools/mini-app/webkit_viewer.c`) with a `--youtube` mode, which opens its own GTK3
top-level window and embeds the video via the [official YouTube IFrame API](https://developers.google.com/youtube/iframe_api_reference)
with `autoplay=0`. The Rust controller is `src/bin/telegram/youtube_player.rs` (`YoutubePlayer`),
and the validated video id lives in `src/bin/telegram/youtube.rs` (`youtube::VideoId`).

It only opens when `FUZZYGRAM_MINI_APP_VIEWER` is set to an absolute path (the same helper
the Mini App runtime uses). If it is unset or relative, `YoutubePlayer::open` returns
`OpenError::Unavailable` and the caller falls back to the browser via
`VideoId::watch_url`. The player only ever reads the **embed** (privacy-enhanced
`youtube-nocookie.com`) URL; it never requests a stream for Fuzzygram's timeline autoplay
queue.

## Validation

Both the Rust and native C sides validate the video id as exactly `[A-Za-z0-9_-]{11}`
before opening a window. Anything else is rejected (the helper emits `error{code:0}` and
exits; the Rust controller never sends such an id because `youtube::parse` only produces
`VideoId` for canonical, validated ids).

## Helper protocol (`--youtube`)

The host writes one JSON object on the child's stdin:

```json
{"video_id":"abcDEF012-_"}
```

The helper loads a fixed built-in HTML document with `base_uri` `https://fuzzygram.app/`
that embeds:

```
https://www.youtube-nocookie.com/embed/<id>?autoplay=0&origin=https://fuzzygram.app
```

through the IFrame API (`enablejsapi` is implicit; `origin` is the required client
identity). The helper then speaks only typed JSON envelopes on stdout, one per line:

```text
{"type":"ready","data":null}
{"type":"error","data":{"code":101}}
{"type":"open_external","data":{"url":"https://…"}}
{"type":"closed","data":null}
```

| envelope | meaning |
|---|---|
| `ready` | the embed page finished loading (window is up). |
| `error{code}` | an IFrame `onError` code, or `0` for a rejected id. |
| `open_external{url}` | a top-level navigation / new-window request was denied; offer the system browser. |
| `closed` | the window closed (user close, SIGTERM, or web-process termination). |

### Fallback mapping

`YoutubePlayer` maps the IFrame `onError` codes that mean "cannot play inline" to an
[`Event::Fallback`] instead of a generic error:

- `101`, `150` — the video's owner disabled embedding;
- `2` — invalid parameter;
- `5` — HTML5 player error;
- `100` — video not found / private / deleted.

For any of these the host should offer **Open in YouTube** via
`VideoId::watch_url` rather than leaving a dead window. Every other code is surfaced as
`Event::Error { code }`.

### Navigation allow-list

Top-level navigation and new-window requests are denied by default. Only https URLs whose
host is one of the following (subdomains allowed) are followed inside the window:

`youtube-nocookie.com`, `youtube.com`, `ytimg.com`, `googlevideo.com`, `google.com`,
`gstatic.com`, plus the player's own document origin `fuzzygram.app`. Anything else is
denied and reported as `open_external`. The pure-Rust mirror of this list
(`youtube_navigation_allows`) and the native C list are kept in lockstep and covered by a
unit test and by the helper's `--self-check` respectively.

## Wiring (the lead owns the gate)

```text
let id = ... /* already validated via youtube::parse */;
let mut player = YoutubePlayer::open(&id)?;   // OpenError::Unavailable => browser fallback
for ev in player.poll() { /* route Event::Ready/Error/Fallback/OpenExternal/Closed */ }
if let Some(d) = player.next_repaint_after() { /* request_repaint_after(d) */ }
...
player.close();                                // chat change / account change / exit
```

Only one player is open at a time: the host keeps a single `Option<YoutubePlayer>` and
replaces it; dropping the previous instance kills and reaps its child. `close()` requests
a graceful SIGTERM; `Drop` SIGKILLs and reaps regardless. The controller never logs a URL
beyond the bare video id, so a log never leaks a tracking URL or an embed HTML string.

## Build and test

```bash
# Build the helper (warnings must be zero); --self-check must print SELF-CHECK PASS.
cc -std=gnu11 -O2 -Wall tools/mini-app/webkit_viewer.c \
   -o /tmp/opencode/fuzzygram-mini-app-viewer \
   $(pkg-config --cflags --libs webkit2gtk-4.1 gtk+-3.0 json-glib-1.0)
/tmp/opencode/fuzzygram-mini-app-viewer --self-check

# Rust unit tests. Note: three other lanes edit the bin concurrently, so the whole bin
# may not compile until they land; youtube_unit tests are exercised standalone meanwhile.
cargo test --locked --features desktop --quiet youtube
```

The helper's `--self-check` additionally verifies the youtube id validation and navigation
allow-list, and `YoutubePlayer` unit tests cover id validation, allow-list decisions,
event-envelope parsing, fallback mapping, single-player replacement, and `Unavailable`
when the env is unset.

## Retest

Use the same links in a clean and a warm session. Verify that scrolling, hover, window
focus, and reopening a conversation do not start playback or contact YouTube — only
interaction with the player card starts the connection. Verify that opening and closing
one preview does not start or leave playing another, and that closing a player or leaving
its chat stops playback. Test an embeddable video, a video whose owner disables embedding
(`Fallback` → Open in YouTube), and a private or deleted video (`100`). Do not publish the
player until the YouTube privacy and identity requirements are verified for the actual
integration.
