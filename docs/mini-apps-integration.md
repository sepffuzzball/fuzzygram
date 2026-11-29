# Mini Apps: integration wiring (session.rs / parse.rs)

This is the exact wiring the lead must add to connect the verified Mini App lane to
the live session loop. The modules are self-contained and unit-tested; the session
(`session.rs`) owns the controllers and the transport, and `parse.rs` routes raw
TDLib updates/replies by `@extra`.

All three controllers use a **prefixed `@extra` token** so replies are routed back
without ambiguity, and each is reset on auth-epoch change so a stale reply can never
leak into a new epoch.

| Tag prefix | Owned by | Purpose |
|------------|----------|---------|
| `fzma` | `mini_apps::MiniApps` | Launch lifecycle (`openWebApp` / `closeWebApp` consent, pending/close tracking). **Already wired** as `TgEvent::MiniApps`. |
| `fzbm` | `bot_menu::BotMenu` | Per-bot **menu button** discovery & launch (`getUserFullInfo` / `getWebAppUrl`). **NEW.** |
| `fzbr` | `mini_app_bridge::MiniAppBridge` | Two-way **bridge semantics** (page→native `web_app_*` events and correlated TDLib sends). **NEW.** |

## 1. Surface to wire

### `mini_apps` (launch lifecycle — mostly already in place)

- `MiniApps::new(Config)`, `set_auth_ready()` / `set_auth_not_ready()`,
  `request(OpenRequest)`, `on_consent(token)` / `on_decline(token)`,
  `close(launch_id)`, `leave_chat(chat_id)`, `on_reply(raw)`, `tick(now)`.
- `mini_apps::validate_launch_url(raw)` → `Result<WebAppUrl, UrlError>`; use
  `WebAppUrl::origin()` / `as_url()` / `permits_origin_of(candidate)`.
- `mini_apps::open_parameters_json(theme, mode)` and
  `theme_parameters_json(ThemeColors)` build the `webAppOpenParameters`
  (`application_name: "Fuzzygram"`, optional `OpenMode`, theme colours). Use
  `OpenMode` to set a compact/expanded launch.
- `mini_apps::is_mini_app_extra(extra)` guards `fzma` routing.

### `bot_menu` (menu button launch)

- `BotMenu::new(Config)`, `set_auth_ready()` / `set_auth_not_ready()`,
  `refresh(bot_user_id) -> Vec<Command>`, `launch_menu(chat_id, bot_user_id, thread, reply_to) -> Vec<Command>`,
  `on_reply(raw) -> Vec<Command>`, `tick(now) -> Vec<Command>`.
- `BotMenu::menu_button(bot) -> Option<&MenuButton>`,
  `has_no_web_app(bot) -> bool`, `pending_count()`.
- `bot_menu::is_bot_menu_extra(extra)` guards `fzbm` routing.
- `bot_menu::Command`:
  - `Send(String)` — a TDLib request to send verbatim.
  - `Launch { request: mini_apps::OpenRequest, origin: String }` — feed
    `request` to `MiniApps::request`.
  - `NoWebApp { bot_user_id }` — do not open anything; may show a note.
  - `Failed { bot_user_id }` — the menu state could not be determined.

### `mini_app_bridge` (bridge semantics)

- `MiniAppBridge::new(Config)`, `set_auth_ready()` / `reset()`,
  `on_event(name, Option<Value>) -> Vec<HostCommand>`,
  `on_reply(raw) -> Vec<HostCommand>`, `reset() -> Vec<HostCommand>`,
  `tick(now) -> Vec<HostCommand>`, `start_launch(bot_user_id, keyboard_launch)`.
- Host-initiated: `main_button_pressed()`, `secondary_button_pressed()`,
  `back_button_pressed()`, `settings_button_pressed()`, `popup_button(index)`,
  `confirm_phone()`, `grant_write_access(bot)`, `deny_write_access()`,
  `clipboard_text(request_id, Option<String>)`.
- Read-only state: `snapshot() -> RenderSnapshot`, `next_deadline() -> Option<Instant>`,
  `popup() -> Option<&Popup>`.
- `mini_app_bridge::is_bridge_extra(extra)` guards `fzbr` routing.

### `mini_app_runtime` (transport)

- `MiniAppRuntime::spawn(id, url, Origin)` / `spawn_with(...)`,
  `pump() -> Vec<RuntimeEvent>` (call each frame; never blocks),
  `receive_event(name, Option<&str>) -> io::Result<()>` (writes an `fzbridge:` line),
  `last_bridge_message() -> Option<&BridgeMessage>`, `last_bridge_event()`,
  `close()`, `kill()`, `is_working()`, `failure()`.
- `mini_app_runtime::viewer_binary() -> Option<PathBuf>` resolves only the
  `FUZZYGRAM_MINI_APP_VIEWER` absolute path. Do not launch without it.

## 2. `parse.rs` routing

Insert two guards **above** the existing `fzma` guard (same shape), carrying raw JSON
so the controllers can exact-correlate by `@extra` and revalidate:

```rust
// fzbm: correlated bot-menu replies (userFullInfo / webAppUrl / updateUserFullInfo).
if kind == "updateUserFullInfo"
    || (!kind.starts_with("update")
        && v.get("@extra")
            .and_then(Value::as_str)
            .is_some_and(super::bot_menu::is_bot_menu_extra))
{
    return Some(TgEvent::BotMenu(raw.to_string()));
}

// fzbr: correlated bridge replies (customRequestResult / ok / error / webAppDataSend).
if !kind.starts_with("update")
    && v.get("@extra")
        .and_then(Value::as_str)
        .is_some_and(super::mini_app_bridge::is_bridge_extra)
{
    return Some(TgEvent::Bridge(raw.to_string()));
}
```

Add matching variants to `TgEvent` (`model.rs`), documented as raw JSON retained for
exact correlation:

```rust
/// A correlated bot-menu reply (`fzbm` `@extra`: `userFullInfo` / `getWebAppUrl`
/// `webAppUrl` / `updateUserFullInfo`). Raw JSON is retained for exact correlation.
BotMenu(String),
/// A correlated bridge reply (`fzbr` `@extra`: `customRequestResult`, an `ok`/`error`,
/// or a `sendWebAppData`/`allowBotToSendMessages` result). Raw JSON is retained for
/// exact correlation and revalidation.
Bridge(String),
```

Do **not** route bridge/menu updates to the mini-app lane. `updateUserFullInfo` and
`updateWebAppDataSend` must reach `bot_menu` / `mini_app_bridge` directly, never be
swallowed.

## 3. `session.rs` ownership, state, and order

Hold the three controllers and any active runtime as session fields, created once per
account and reset on epoch change:

```rust
mini_app_runtime: Option<MiniAppRuntime>,        // transport (per launch)
mini_apps: mini_apps::MiniApps,                  // launch lifecycle
menu: bot_menu::BotMenu,                         // per-bot menu
bridge: mini_app_bridge::MiniAppBridge,          // bridge semantics
```

### Per-frame order (in the update loop)

1. `mini_apps.tick(now)` then route its `Vec<mini_apps::Command>` (send TDLib,
   close/retire launches, show consent UI). Defer to the same tick-entry style used
   for other controllers.
2. `menu.tick(now)` / `bridge.tick(now)` and route their commands (timeouts, failed
   pending requests; the bridge rate-limit and pending-queue deadlines are enforced
   here).
3. If a runtime is active: `runtime.pump()`. For each `RuntimeEvent`:
   - `RuntimeEvent::BridgeMessage(msg)` → `bridge.on_event(&msg.event, msg.data)`.
     (The legacy `BridgeEvent`/`Bridge` fixed-token form can be dropped; prefer the
     JSON form.)
   - `RuntimeEvent::Ready { origin_ok, .. }` → only proceed if `origin_ok`; otherwise
     retire the launch.
   - `RuntimeEvent::Crash` / `Timeout` / `ViewerError` / `ExitFailure` → fail the
     launch.
   - `RuntimeEvent::Exited` → close/retire the launch exactly once.
4. Route the resulting `Vec<mini_app_bridge::HostCommand>` (see §4).

### Commands to the TDLib `client.send`

Every `Send(String)` from any controller is forwarded verbatim. Send with the
controller's `@extra` token already embedded — do not re-wrap.

Outbound on the **page** channel = runtime `receive_event(name, Some(json))`; this is
the only channel into the web page. A `HostCommand::ReceiveEvent { name, data }` is
emitted by the bridge and must be turned into `runtime.receive_event(&name, Some(&data.to_string()))`.

### Reset points (must be wired)

Call all of these **in order** when the auth epoch advances or the active account
changes, or a launch is torn down:

- `MiniAppBridge::set_auth_not_ready()` → then, on the next epoch,
  `set_auth_ready()`.
- `BotMenu::set_auth_not_ready()` / `set_auth_ready()`.
- `MiniApps::set_auth_not_ready()` / `set_auth_ready()`.
- `mini_app_bridge::reset()` and `MiniAppRuntime::kill()` when a launch closes, on
  logout/account change, or on `Closed/Failed` so a stale launch can never leak a
  render or a correlation.
- `MiniApps::close(launch_id)` exactly once per active launch (close button,
  window-close, disconnect, timeout, account switch).

### Consent / capability gating

- `openWebApp` is **consent-gated**: on `MiniApps::request`, show the bot + launch
  action; on confirm call `on_consent(token)`, on decline `on_decline(token)`; never
  re-request without the user acting.
- Write access is confirm-gated: `HostCommand::RequestWriteAccess` must surface a
  confirm; on accept call `grant_write_access(bot)`, on decline `deny_write_access()`
  (the page is never left hanging). Phone share is *not* supported in the preview:
  `HostCommand::RequestPhone` must answer `confirm_phone()` directly — it replies
  `phone_requested {status:"cancelled"}` and never fabricates a number — and show a
  note. `HostCommand::OpenLink` shows a confirm before a system-browser open;
  `external` selects the handler.

## 4. `HostCommand` → UI mapping

| `HostCommand` | UI action |
|---------------|-----------|
| `ReceiveEvent { name, data }` | `runtime.receive_event(&name, Some(&data.to_string()))` — the page-acknowledgement channel. |
| `Send(String)` | TDLib `client.send(json)`. |
| `Render(RenderSnapshot)` | Draw the native chrome from the snapshot: header/background/bottom-bar colours, main/secondary/back/settings button presence + enabled + text, viewport, expansion. |
| `OpenLink { url, external }` | Confirm, then open in the system browser (`external` chooses the handler). |
| `RequestPhone` | No confirm; answer `confirm_phone()` (replies `phone_requested {status:"cancelled"}`), show a note. |
| `RequestWriteAccess` | Confirm dialog; on accept `grant_write_access(bot)`, on decline `deny_write_access()`. |
| `CustomMethod { method, parameters, request_id }` | Show progress; the correlated reply goes to `bridge.on_reply`. |
| `RequestClipboard { request_id }` | Always fail closed: call `clipboard_text(request_id, None)` (replies `status:"failed"` echoing the id) — the preview never hands a stale paste. |
| `SwitchInlineQuery { query, choose_chat }` | Initiate an inline switch with the query, optional chat chooser. |
| `ShowPopup { popup }` | Render the validated popup (≤3 buttons); on click call `popup_button(index)`. |
| `CloseRequested` | Issue the close / retire the launch; then `bridge.reset()`. |

## 5. Restricted bots must never launch

`UserKind::RestrictedBot` (or any bot that cannot launch a Mini App) must not produce
a launch. Gate `launch_menu` / bridge construction on the bot being launchable; for a
menu tap on a restricted bot, surface `NoWebApp`-style feedback instead of opening a
window.

## 6. Verification

Because the bin test target may include other lanes' work-in-progress, validate the
Mini App lane in isolation:

```bash
cargo build --features desktop --bin fuzzygram
cargo test --features desktop --bin fuzzygram -- bot_menu mini_app_bridge mini_app_runtime
cargo clippy --locked --features desktop --all-targets -- -D warnings
cc -std=gnu11 -O2 -Wall tools/mini-app/webkit_viewer.c \
  -o /tmp/opencode/fuzzygram-mini-app-viewer \
  $(pkg-config --cflags --libs webkit2gtk-4.1 gtk+-3.0 json-glib-1.0)
/tmp/opencode/fuzzygram-mini-app-viewer --self-check   # expect: SELF-CHECK PASS
```

Key invariants the tests pin: `fzbm`/`fzbr` never steal or are stolen by a sibling
`fz…` tag; only `https` open-link and `t.me` open-tg-link are allowed;
`#RRGGBB` colours are validated before CSS; `sendWebAppData` is only sent for keyboard
launches; unsupported features emit `*_failed` replies (never silence); a malformed
`EVENT` or `fzbridge:` line degrades fail-closed; and the signed launch URL is never
re-sent on stdin.
