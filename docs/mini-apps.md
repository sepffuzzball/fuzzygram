# Telegram Mini Apps: desktop support

Mini Apps are third-party web apps with a Telegram bridge — not ordinary links.
TDLib returns a **signed launch URL** that can embed account and chat context
(`tgWebAppData`, init-data with a hash). Treat that URL as a secret: never print
it, never put it on `argv` (where `ps`/logs would leak it), never persist it with
settings, and never copy it into a diagnostic report. The desktop runtime passes it
to the native viewer **exclusively on stdin**.

## What exists today

The desktop Mini App support is split into modules that deliberately separate
*lifecycle*, *semantics* and *transport*, each of which fails closed on its own:

| File | Role |
|------|------|
| `src/bin/telegram/mini_apps.rs` | Launch lifecycle: consent-gated `openWebApp`, pending/close/consent tracking, `@extra` correlation (`fzma`), auth-epoch reset, and the launch-parameters builder (`open_parameters_json` / `theme_parameters_json`, `application_name:"Fuzzygram"`). Also the authoritative launch-URL validator (`validate_launch_url`) and origin policy (`WebAppUrl::permits_origin_of`). |
| `src/bin/telegram/bot_menu.rs` | Per-bot **menu button** (`botMenuButton`) discovery and launch. Fetches the bot's full info on demand (`getUserFullInfo`), caches the Web App menu, resolves a non-HTTPS menu URL with `getWebAppUrl`, and emits a ready `OpenRequest`. Own tag `fzbm`. |
| `src/bin/telegram/mini_app_bridge.rs` | The **two-way bridge semantics** — a pure, I/O-free state machine that validates every page→native payload and produces `HostCommand`s (render, open link, popup, write-access consent, phone-answered-cancelled, fail-closed clipboard, TDLib sends, `receiveEvent` replies). Own tag `fzbr`. |
| `src/bin/telegram/mini_app_runtime.rs` | **Transport only.** Spawns the native viewer, sends the signed URL on stdin, reads protocol lines, keeps the child's stdin open for `fzbridge:` `receiveEvent` injections, and never re-sends the URL. No auth, no rendering. |
| `tools/mini-app/webkit_viewer.c` | The native helper: a GTK3/WebKitGTK 4.1 window that enforces the strict origin, keeps the main frame only, denies popups/downloads/permissions, provides the guarded `TelegramWebviewProxy` shim, applies Telegram chrome colours, and injects native→page `receiveEvent`s. |

**Status:** the verification is in the modules above (unit tests and the viewer
`--self-check`), and the shared launch path is in `mini_apps`. Wiring into the live
session loop (`session.rs`) / input parsing (`parse.rs`) is listed step by step in
[`mini-apps-integration.md`](mini-apps-integration.md). Until that wiring lands,
the launch is opt-in and driven by explicit in-chat **Web App** buttons.

## Security model

- **Provenance before semantics.** The native helper only honours a page→native
  message when it carries an unguessable per-launch capability token *and* the
  top-level document is provably on the expected origin. A frame name is not proof
  of frame identity, and an untrusted iframe does not know the token.
- **Fail-closed policy.** Navigation/response decisions and permission requests deny
  by default; downloads are cancelled; popups never open a sibling window. Phone
  share is not supported (answered `phone_requested {status:"cancelled"}`); write
  access is granted only when the user confirms (`grant_write_access` /
  `deny_write_access`); an open link requires an explicit confirm. A stale clipboard
  read is never handed to a page — it always fails closed.
- **Semantic gate.** Even a proven message cannot make the host open
  `javascript:`/`mailto:` (only `https` for `open_link`, and only `t.me` for
  `open_tg_link`), emit a non-JSON `receiveEvent` (always re-serialised), or set a
  malformed `#RRGGBB` colour (validated before it reaches CSS).
- **Bounded work.** Page events are rate-limited (≤ 50/s), the pending TDLib
  queue is bounded, every queued request has a deadline, and a launch that closes
  or an auth epoch that advances resets all correlation and render state.
- **Transport hardening.** The URL is on stdin only; the viewer is killed on
  account/auth cancellation; an unparseable or cross-origin `READY` is reported as
  a mismatch, never as a silent success.

## Supported vs. not supported

**Supported page→native actions** (allow-listed in `mini_app_bridge` and mirrored
in `webkit_viewer.c`):
`web_app_ready`, `web_app_expand`, `web_app_close`, `web_app_data_send`,
`web_app_setup_main_button`, `web_app_setup_secondary_button`,
`web_app_setup_back_button`, `web_app_setup_settings_button`,
`web_app_setup_swipe_behavior`, `web_app_setup_closing_behavior`,
`web_app_set_header_color`, `web_app_set_background_color`,
`web_app_set_bottom_bar_color`, `web_app_open_link`, `web_app_open_tg_link`,
`web_app_open_popup`, `web_app_open_invoice`, `web_app_invoke_custom_method`,
`web_app_request_theme`, `web_app_request_viewport`,
`web_app_request_write_access`, `web_app_request_phone`,
`web_app_read_text_from_clipboard`, `web_app_switch_inline_query`,
`web_app_trigger_haptic_feedback`, and the injected back/settings button
confirmations.

**Real bot identity:** every correlated request that needs a bot id
(`canBotSendMessages`, `allowBotToSendMessages`, `sendWebAppCustomRequest`,
`sendWebAppData`) carries the launch's bound bot (set via `start_launch`) — never a
placeholder `0`. With no launch bound, no `Send` is emitted and the request is
answered `cancelled`/`failed` instead.

**Confirmed / correlated flows:** `sendWebAppData` is only sent for keyboard
launches. `canBotSendMessages` / `allowBotToSendMessages` and
`sendWebAppCustomRequest` are correlated with `@extra` tokens. A `canBotSendMessages`
reply that is an `ok` is answered `allowed`; a `code 404` (the bot is not a chat member
yet) prompts the user to grant write access; any other error or a malformed reply is
answered `cancelled` so the page is never left hanging. `allowBotToSendMessages` replies
`write_access_requested {status:"allowed"}` on `ok` and
`{status:"cancelled"}` on error/decline/timeout, so the page is never left hanging.
Custom-method round-trips are correlated and time out to a `*_failed` reply. A
clipboard read always fails closed: `clipboard_text` replies
`clipboard_text_received {status:"failed", req_id:<id>}` — the preview never hands a
stale paste to the page. Phone sharing is answered `cancelled` (never a fabricated
number).

**Not supported (each must still produce a well-formed reply, never silence):**
biometry, geolocation (`request_location`), storage, share-to-story, emoji status,
and file download. A page request for these gets a `*_failed` `receiveEvent`
(e.g. `biometry_get_info_failed`, `request_location_failed`). Payments report
`invoice_closed {"status":"failed"}`. The viewer renders the header and bottom-bar
colour it is told, but does **not** draw the main/secondary/back/settings buttons —
that chrome belongs to the host (egui) via the bridge's render snapshot.

## Build and opt-in

The viewer needs GTK 3, WebKitGTK 4.1, and json-glib development packages. On
Debian/Ubuntu:

```bash
sudo apt-get install libgtk-3-dev libwebkit2gtk-4.1-dev libjson-glib-dev
```

Build it (this is also the self-validation command):

```bash
cc -std=gnu11 -O2 -Wall tools/mini-app/webkit_viewer.c \
  -o /tmp/opencode/fuzzygram-mini-app-viewer \
  $(pkg-config --cflags --libs webkit2gtk-4.1 gtk+-3.0 json-glib-1.0)
/tmp/opencode/fuzzygram-mini-app-viewer --self-check
```

`--self-check` is display-free: it runs the origin mirror, the bridge gate, the
colour parser, and the injection parser and prints `SELF-CHECK PASS` (exit 0) or
`FAIL` (exit 5).

Set `FUZZYGRAM_MINI_APP_VIEWER` to the helper's **absolute path** before launching
Fuzzygram. Only use a helper you built or trust — it receives the signed launch
over stdin. Without an explicitly configured executable, Fuzzygram does not
request a signed launch.

## Live acceptance still required

The pure modules and self-check cover the control logic. The real client still
needs end-to-end validation: named-window navigation, redirects, and cross-origin
frames; confirming session closure with Telegram (again) for close/expand and
account-change; and the keyboard/inline/bot-menu launch paths under a real account.
Do not assume a child webview that works under X11 also works under Wayland, and
validate the host independently on Windows and native Wayland before macOS.
