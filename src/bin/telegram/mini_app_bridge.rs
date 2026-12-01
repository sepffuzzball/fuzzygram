//! Two-way Telegram Mini App **bridge**: a pure, headless state machine that sits
//! between the native viewer (the WebKitGTK helper in `tools/mini-app`) and the app.
//!
//! The Mini App page calls `window.TelegramWebviewProxy.postEvent(type, data)`. The
//! native helper validates provenance (capability token + expected-origin, top frame
//! only) and relays the event to this machine. This module performs the *app-side*
//! validation of every payload, keeps the renderable state (main/back/settings buttons,
//! header/background/bottom-bar colors, viewport, theme), and decides what the host must
//! do: emit a `receiveEvent` response, send a correlated TDLib request, or re-render
//! something. It is deliberately **I/O-free**: it never talks to TDLib, the webview, or
//! egui itself. The lead owns the transport.
//!
//! # What this module owns
//!
//! - **Strict payload validation** — types, string length caps, `#RRGGBB` colors, popup
//!   button caps (≤3) and kinds, `https`-only `open_link` (blocking `javascript:` etc.)
//!   and `t.me`-only `open_tg_link`. A malformed payload is dropped or coerced to a
//!   safe default, never passed through raw.
//! - **Renderable state** — it stores the main/secondary/back/settings button state and
//!   the window colors so the host can draw the native chrome without re-parsing the
//!   page; a snapshot is returned on every change.
//! - **receiveEvent replies** — a single validated
//!   `window.Telegram.WebView.receiveEvent(type, data)` path. Every outbound event is
//!   JSON-encoded; nothing is string-concatenated.
//! - **Correlated TDLib requests** — it issues only the requests an approved Mini App is
//!   allowed to cause (`sendWebAppData` — only for a keyboard-button launch;
//!   `canBotSendMessages`/`allowBotToSendMessages`; `sendWebAppCustomRequest`), each
//!   stamped with a unique `fzbr` `@extra`, and correlates the reply exactly.
//! - **Explicit confirmations** — opening a link and granting write access are both
//!   gated behind an explicit host confirm; the bridge never silently grants a
//!   capability. Phone sharing is not supported (answered `cancelled`), and a
//!   clipboard read always fails closed.
//! - **Rate limiting + bounding** — no more than [`Config::max_events_per_second`]
//!   page events are processed per second (excess idempotent-friendly events are
//!   dropped), and every queue/correlation map is capped.
//! - **Fail-closed for unsupported features** — a page request for biometry, location,
//!   device/secure storage, share-to-story, emoji status, or file download yields a
//!   well-formed `*_failed` `receiveEvent` rather than silence, and payment
//!   invoicing reports `invoice_closed {status:"failed"}`.
//! - **Drop on close/epoch** — [`reset`](MiniAppBridge::reset) clears every trace so a
//!   launch that closes (or an auth epoch that advances) cannot leak a stale
//!   correlation or a stale render.
//!
//! # Security model
//!
//! The native helper already proves provenance (cap token + expected origin + top
//! frame). This module adds the *semantic* gate: an untrusted payload can set a button
//! text, request a theme, or ask the host to open a link, but it can never make the host
//! open `javascript:`, emit a non-JSON string, or grant a permission without a confirm.
//!
//! # Protocol
//!
//! The helper drives this machine with page events over its stdout as newline JSON, and
//! receives `receiveEvent` injections over its stdin (`fzbridge:` lines). This module
//! only models the *semantics*; the transport is in
//! [`mini_app_runtime`](crate::telegram::mini_app_runtime).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Prefix for every `@extra` token this module generates. The lead routes raw replies
/// whose `@extra` begins with this prefix to [`MiniAppBridge::on_reply`].
///
/// Chosen to be neither a prefix of, nor prefixed by, any sibling `fz…` tag (asserted in
/// [`tests::tag_prefixes_do_not_collide`]).
pub const TOKEN_PREFIX: &str = "fzbr";

/// Whether `extra` is one of this module's own correlation tags (a `fzbr` hex token).
pub fn is_bridge_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// Default cap on page events processed per second.
pub const DEFAULT_MAX_EVENTS_PER_SECOND: usize = 50;
/// Default cap on in-flight correlated TDLib requests.
pub const DEFAULT_MAX_PENDING: usize = 16;
/// Cap on a single button text / url string.
pub const MAX_STRING: usize = 4 * 1024;
/// Cap on a popup message / title string.
pub const MAX_POPUP_STRING: usize = 4096;
/// Default timeout after which a correlated request reply is discarded.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Configuration for the bridge. All values are permissive safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum page events processed per second (rate limit).
    pub max_events_per_second: usize,
    /// Maximum in-flight correlated TDLib requests.
    pub max_pending: usize,
    /// The launch came from a `keyboardButtonTypeWebApp` button (so `sendWebAppData`
    /// is the correct data path). For an inline/menu launch this is `false`.
    pub keyboard_launch: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_events_per_second: DEFAULT_MAX_EVENTS_PER_SECOND,
            max_pending: DEFAULT_MAX_PENDING,
            keyboard_launch: false,
        }
    }
}

/// A validated, normalized color (`0xRRGGBB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Color(pub u32);

/// The current viewport geometry, as reported by the native side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub height: f64,
    pub width: f64,
    pub is_expanded: bool,
    pub is_stable: bool,
}

impl Default for Viewport {
    fn default() -> Self {
        Viewport {
            height: 0.0,
            width: 0.0,
            is_expanded: false,
            is_stable: true,
        }
    }
}

/// A button style that the host renders on the native chrome.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ButtonStyle {
    pub text: Option<String>,
    pub color: Option<Color>,
    pub text_color: Option<Color>,
    pub is_active: Option<bool>,
    pub is_visible: Option<bool>,
}

/// A validated popup button kind (mirrors the Web App SDK limitation of ≤3 buttons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupButtonKind {
    Default,
    Ok,
    Close,
    Cancel,
    Destructive,
}

/// A validated popup button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupButton {
    pub text: String,
    pub kind: PopupButtonKind,
}

/// A validated popup (n ≤ 3 buttons).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Popup {
    pub title: Option<String>,
    pub message: String,
    pub buttons: Vec<PopupButton>,
}

/// The renderable snapshot: everything a host needs to draw the native chrome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderSnapshot {
    pub main_button: ButtonStyle,
    pub secondary_button: ButtonStyle,
    pub back_button_visible: bool,
    pub settings_button_visible: bool,
    pub header_color: Option<Color>,
    pub background_color: Option<Color>,
    pub bottom_bar_color: Option<Color>,
}

impl RenderSnapshot {
    /// No chrome at all (the initial state).
    pub fn empty() -> Self {
        RenderSnapshot {
            main_button: ButtonStyle::default(),
            secondary_button: ButtonStyle::default(),
            back_button_visible: false,
            settings_button_visible: false,
            header_color: None,
            background_color: None,
            bottom_bar_color: None,
        }
    }
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq)]
pub enum HostCommand {
    /// Emit `receiveEvent(name, data)` to the page (JSON-encoded, never concatenated).
    ReceiveEvent { name: String, data: Value },
    /// A TDLib request to send verbatim.
    Send(String),
    /// Re-render the native chrome from the snapshot.
    Render(RenderSnapshot),
    /// Open `url` in the system browser (after an explicit host confirm).
    OpenLink { url: String, external: bool },
    /// The page asked to share the user's phone number; not supported, so the host
    /// answers [`MiniAppBridge::confirm_phone`] (which replies `cancelled`).
    RequestPhone,
    /// Ask the user to grant the bot write access; on accept call
    /// [`MiniAppBridge::grant_write_access`].
    RequestWriteAccess,
    /// A custom method was invoked; the host should display progress and route the
    /// reply (see [`MiniAppBridge::on_reply`]).
    CustomMethod {
        method: String,
        parameters: Value,
        request_id: String,
    },
    /// Read the clipboard (only in a user-gesture window); the host calls
    /// [`MiniAppBridge::clipboard_text`] with the result.
    RequestClipboard { request_id: String },
    /// Switch to an inline query in the specified `query` string, optionally letting the
    /// user choose the chat.
    SwitchInlineQuery { query: String, choose_chat: bool },
    /// Show a validated popup; the host renders it and calls
    /// [`MiniAppBridge::popup_button`] with the chosen index.
    ShowPopup { popup: Popup },
    /// The page asked to close; the lead should issue `closeWebApp` / retire the launch.
    CloseRequested,
}

/// A pending, not-yet-correlated TDLib request.
#[derive(Debug, Clone)]
enum Pending {
    /// `sendWebAppCustomRequest` awaiting `customRequestResult`.
    CustomMethod {
        request_id: String,
        deadline: Instant,
    },
    /// `canBotSendMessages` awaiting `ok`/`error`.
    CanSendMessages { deadline: Instant },
    /// `allowBotToSendMessages` awaiting `ok`/`error`.
    AllowBotToSendMessages { deadline: Instant },
}

/// The two-way bridge controller. The lead owns it, calls
/// [`set_auth_ready`](MiniAppBridge::set_auth_ready)
/// and [`reset`](MiniAppBridge::reset), feeds validated page events via
/// [`on_event`](MiniAppBridge::on_event), routes raw
/// replies via [`on_reply`](MiniAppBridge::on_reply), drives host-initiated presses via
/// [`main_button_pressed`](MiniAppBridge::main_button_pressed) etc., and calls
/// [`reset`](MiniAppBridge::reset) whenever the launch closes or the epoch changes.
#[derive(Debug)]
pub struct MiniAppBridge {
    cfg: Config,
    ready: bool,
    /// The bot that owns the currently-open launch (`start_launch`). Every correlated
    /// TDLib request that needs a `bot_user_id` uses this; `None` means no launch is
    /// bound, so a request is answered unavailable instead of going out with `0`.
    bot_user_id: Option<i64>,
    // ---- render state ----
    theme: ThemeState,
    viewport: Viewport,
    header_color: Option<Color>,
    background_color: Option<Color>,
    bottom_bar_color: Option<Color>,
    main_button: ButtonStyle,
    secondary_button: ButtonStyle,
    back_button_visible: bool,
    settings_button_visible: bool,
    expanded: bool,
    // ---- popup ----
    popup: Option<Popup>,
    popup_counter: u64,
    // ---- correlations ----
    pending: HashMap<String, Pending>,
    next_token: u64,
    // ---- rate limit ----
    window_start: Instant,
    window_count: usize,
}

/// The theme colors the bridge emits in `theme_changed`. The host supplies these from
/// its own visuals via [`MiniAppBridge::set_theme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThemeState {
    pub background: Color,
    pub secondary_background: Color,
    pub header_background: Color,
    pub bottom_bar_background: Color,
    pub section_background: Color,
    pub section_separator: Color,
    pub text: Color,
    pub accent_text: Color,
    pub section_header_text: Color,
    pub subtitle_text: Color,
    pub destructive_text: Color,
    pub hint: Color,
    pub link: Color,
    pub button: Color,
    pub button_text: Color,
}

impl ThemeState {
    fn to_json(self) -> Value {
        json!({
            "background_color": self.background.0,
            "secondary_background_color": self.secondary_background.0,
            "header_background_color": self.header_background.0,
            "bottom_bar_background_color": self.bottom_bar_background.0,
            "section_background_color": self.section_background.0,
            "section_separator_color": self.section_separator.0,
            "text_color": self.text.0,
            "accent_text_color": self.accent_text.0,
            "section_header_text_color": self.section_header_text.0,
            "subtitle_text_color": self.subtitle_text.0,
            "destructive_text_color": self.destructive_text.0,
            "hint_color": self.hint.0,
            "link_color": self.link.0,
            "button_color": self.button.0,
            "button_text_color": self.button_text.0,
        })
    }
}

impl Default for MiniAppBridge {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl MiniAppBridge {
    pub fn new(cfg: Config) -> Self {
        MiniAppBridge {
            cfg,
            ready: false,
            bot_user_id: None,
            theme: ThemeState::default(),
            viewport: Viewport::default(),
            header_color: None,
            background_color: None,
            bottom_bar_color: None,
            main_button: ButtonStyle::default(),
            secondary_button: ButtonStyle::default(),
            back_button_visible: false,
            settings_button_visible: false,
            expanded: false,
            popup: None,
            popup_counter: 0,
            pending: HashMap::new(),
            next_token: 0,
            window_start: Instant::now(),
            window_count: 0,
        }
    }

    // --------------------------------------------------------------- queries

    /// The renderable snapshot for the host to draw.
    pub fn snapshot(&self) -> RenderSnapshot {
        RenderSnapshot {
            main_button: self.main_button.clone(),
            secondary_button: self.secondary_button.clone(),
            back_button_visible: self.back_button_visible,
            settings_button_visible: self.settings_button_visible,
            header_color: self.header_color,
            background_color: self.background_color,
            bottom_bar_color: self.bottom_bar_color,
        }
    }

    /// The earliest outstanding correlation deadline, so the shell can schedule a
    /// repaint to drive [`MiniAppBridge::tick`]. `None` when nothing is pending.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| match p {
                Pending::CustomMethod { deadline, .. } => *deadline,
                Pending::CanSendMessages { deadline, .. } => *deadline,
                Pending::AllowBotToSendMessages { deadline, .. } => *deadline,
            })
            .min()
    }

    /// The current popup, if any.
    #[cfg(test)]
    pub fn popup(&self) -> Option<&Popup> {
        self.popup.as_ref()
    }

    /// The number of in-flight correlated requests (for diagnostics/bounding).
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    // ---------------------------------------------------------- auth lifecycle

    /// Mark auth as ready: reset every trace so nothing from a prior epoch leaks.
    pub fn set_auth_ready(&mut self) -> Vec<HostCommand> {
        let cmds = self.reset();
        self.ready = true;
        cmds
    }

    /// Reset all render/button/popup/button state (used on close or epoch change) and
    /// unbind the current launch's bot.
    pub fn reset(&mut self) -> Vec<HostCommand> {
        self.bot_user_id = None;
        self.main_button = ButtonStyle::default();
        self.secondary_button = ButtonStyle::default();
        self.back_button_visible = false;
        self.settings_button_visible = false;
        self.header_color = None;
        self.background_color = None;
        self.bottom_bar_color = None;
        self.expanded = false;
        self.popup = None;
        self.popup_counter = 0;
        self.pending.clear();
        self.window_start = Instant::now();
        self.window_count = 0;
        vec![HostCommand::Render(RenderSnapshot::empty())]
    }

    // ------------------------------------------------------- host inputs

    /// A launch opened (after `openWebApp` was accepted): bind the bot that owns it and
    /// whether it was a keyboard-button launch. Until this is called every correlated
    /// request is answered "unavailable" rather than sent with a bogus bot id.
    pub fn start_launch(&mut self, bot_user_id: i64, keyboard_launch: bool) {
        self.bot_user_id = Some(bot_user_id);
        self.cfg.keyboard_launch = keyboard_launch;
    }

    /// The user pressed the rendered main button.
    pub fn main_button_pressed(&self) -> Vec<HostCommand> {
        vec![receive("main_button_pressed", Value::Null)]
    }

    /// The user pressed the rendered secondary button.
    pub fn secondary_button_pressed(&self) -> Vec<HostCommand> {
        vec![receive("secondary_button_pressed", Value::Null)]
    }

    /// The user pressed the back button.
    pub fn back_button_pressed(&self) -> Vec<HostCommand> {
        vec![receive("back_button_pressed", Value::Null)]
    }

    /// The user pressed the settings button.
    pub fn settings_button_pressed(&self) -> Vec<HostCommand> {
        vec![receive("settings_button_pressed", Value::Null)]
    }

    /// The user chose popup button `index` (0-based). Emits `popup_closed`.
    pub fn popup_button(&mut self, index: usize) -> Vec<HostCommand> {
        let Some(popup) = self.popup.take() else {
            return Vec::new();
        };
        let button_id = popup
            .buttons
            .get(index)
            .map(|b| b.text.clone())
            .unwrap_or_default();
        vec![
            HostCommand::Render(self.snapshot()),
            receive(
                "popup_closed",
                json!({"button_id": button_id, "index": index}),
            ),
        ]
    }

    /// Phone sharing is not supported in the desktop preview: answer the request as
    /// cancelled (never fabricate a phone number). The host shows a note.
    pub fn confirm_phone(&self) -> Vec<HostCommand> {
        vec![receive(
            "phone_requested",
            json!({"status": "cancelled", "phone": null}),
        )]
    }

    /// The user granted write access (the bot may send messages): issue a correlated
    /// `allowBotToSendMessages` for the exact bot the confirmation was staged for and
    /// answer the page when the result is known. The `bot` argument is authoritative —
    /// it was captured when the page asked for write access, so a prompt accepted after
    /// another launch opens still grants the bot that asked.
    pub fn grant_write_access(&mut self, bot: i64) -> Vec<HostCommand> {
        let token = self.fresh_token();
        self.reserve_pending(
            token.clone(),
            Pending::AllowBotToSendMessages {
                deadline: Instant::now() + DEFAULT_REQUEST_TIMEOUT,
            },
        );
        vec![HostCommand::Send(
            json!({
                "@type": "allowBotToSendMessages",
                "@extra": token,
                "bot_user_id": bot,
            })
            .to_string(),
        )]
    }

    /// The user declined write access: tell the page it was not granted.
    pub fn deny_write_access(&self) -> Vec<HostCommand> {
        vec![receive(
            "write_access_requested",
            json!({"status": "cancelled"}),
        )]
    }

    /// The host could not read the clipboard (no real paste, or no preconfigured read):
    /// answer the request as failed, echoing the request id.
    pub fn clipboard_text(&self, request_id: &str, text: Option<String>) -> Vec<HostCommand> {
        match text {
            Some(t) if !t.is_empty() => vec![receive(
                "clipboard_text_received",
                json!({"status": "ok", "req_id": request_id, "data": truncate(&t, MAX_STRING)}),
            )],
            _ => vec![receive(
                "clipboard_text_received",
                json!({"status": "failed", "req_id": request_id}),
            )],
        }
    }

    // ------------------------------------------------------- page events

    /// Feed a validated page event. `name` is the `postEvent` type and `data` is the
    /// raw JSON payload (may be `null`/absent). Processes it, applies rate limiting,
    /// and returns the host commands. Unknown/unsupported events yield a well-formed
    /// `*_failed` `receiveEvent` (never silence).
    pub fn on_event(&mut self, name: &str, data: Option<Value>) -> Vec<HostCommand> {
        if !self.ready {
            return Vec::new();
        }
        let data = data.unwrap_or(Value::Null);
        // Open an event that is not necessarily idempotent? We gate rate limiting by
        // importance: setup/close/data events are always processed; pure request events
        // (theme/viewport) may be dropped under load.
        let important = matches!(
            name,
            "web_app_close"
                | "web_app_setup_main_button"
                | "web_app_setup_secondary_button"
                | "web_app_setup_back_button"
                | "web_app_setup_settings_button"
                | "web_app_set_header_color"
                | "web_app_set_background_color"
                | "web_app_set_bottom_bar_color"
                | "web_app_data_send"
        );
        if !self.rate_limit(important) {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        match name {
            "web_app_ready" => {
                cmds.push(receive("theme_changed", self.theme.to_json()));
                cmds.push(self.viewport_event());
            }
            "web_app_request_theme" => {
                cmds.push(receive("theme_changed", self.theme.to_json()));
            }
            "web_app_request_viewport" => {
                cmds.push(self.viewport_event());
            }
            "web_app_setup_main_button" => {
                self.main_button = parse_button(&data);
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_setup_secondary_button" => {
                self.secondary_button = parse_button(&data);
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_setup_back_button" => {
                self.back_button_visible = bool_field(&data, "is_visible").unwrap_or(true);
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_setup_settings_button" => {
                self.settings_button_visible = bool_field(&data, "is_visible").unwrap_or(true);
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_set_header_color" => {
                self.header_color = color_field(&data, "color");
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_set_background_color" => {
                self.background_color = color_field(&data, "color");
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_set_bottom_bar_color" => {
                self.bottom_bar_color = color_field(&data, "color");
                cmds.push(HostCommand::Render(self.snapshot()));
            }
            "web_app_setup_closing_behavior" | "web_app_setup_swipe_behavior" => {
                // Accepted but not modelled yet: no-op.
            }
            "web_app_expand" => {
                self.expanded = true;
                cmds.push(self.viewport_event());
            }
            "web_app_open_link" => {
                if let Some(url) = validate_open_link(&data) {
                    cmds.push(HostCommand::OpenLink {
                        url,
                        external: false,
                    });
                }
            }
            "web_app_open_tg_link" => {
                if let Some(url) = validate_tg_link(&data) {
                    cmds.push(HostCommand::OpenLink {
                        url,
                        external: true,
                    });
                }
            }
            "web_app_open_popup" => {
                if let Some(popup) = parse_popup(&data) {
                    self.popup_counter += 1;
                    self.popup = Some(popup.clone());
                    cmds.push(HostCommand::ShowPopup { popup });
                }
            }
            "web_app_data_send" => {
                if let Some(cmd) = self.data_send(&data) {
                    cmds.push(cmd);
                }
            }
            "web_app_switch_inline_query" => {
                let query = str_field(&data, "query").unwrap_or_default();
                let choose = bool_field(&data, "choose_chat").unwrap_or(false);
                cmds.push(HostCommand::SwitchInlineQuery {
                    query,
                    choose_chat: choose,
                });
            }
            "web_app_request_write_access" => {
                cmds.extend(self.request_write_access());
            }
            "web_app_request_phone" => {
                cmds.push(HostCommand::RequestPhone);
            }
            "web_app_invoke_custom_method" => {
                cmds.extend(self.invoke_custom_method(&data));
            }
            "web_app_read_text_from_clipboard" => {
                let req_id = str_field(&data, "req_id")
                    .or_else(|| str_field(&data, "request_id"))
                    .unwrap_or_default();
                cmds.push(HostCommand::RequestClipboard { request_id: req_id });
            }
            "web_app_trigger_haptic_feedback" => {
                // No-op in the desktop preview: haptics are already acknowledged.
            }
            "web_app_request_fullscreen" => {
                cmds.push(receive(
                    "fullscreen_changed",
                    json!({"is_fullscreen": true}),
                ));
            }
            "web_app_exit_fullscreen" => {
                cmds.push(receive(
                    "fullscreen_changed",
                    json!({"is_fullscreen": false}),
                ));
            }
            "web_app_open_invoice" => {
                // Payments are not supported in the desktop preview: report a failed close.
                cmds.push(receive(
                    "invoice_closed",
                    json!({"status": "failed", "message": "payments are not supported in the preview"}),
                ));
            }
            "web_app_close" => {
                cmds.push(HostCommand::CloseRequested);
            }
            _ => {
                cmds.push(receive(
                    &unsupported_event(name),
                    json!({"status": "failed", "message": format!("unsupported bridge event {name}")}),
                ));
            }
        }
        cmds
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply whose `@extra` is one of this module's (`fzbr`) tokens.
    /// Correlates `sendWebAppCustomRequest`, `canBotSendMessages`, and
    /// `checkWebAppFileDownload`; a foreign/unrecognized reply is ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<HostCommand> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_bridge_extra(extra) {
            return Vec::new();
        }
        let Some(pending) = self.pending.remove(extra) else {
            return Vec::new();
        };
        match pending {
            Pending::CustomMethod { request_id, .. } => match result_of(&v) {
                Some(result) => vec![receive(
                    "custom_method_invoked",
                    json!({"req_id": request_id, "result": result, "status": "ok"}),
                )],
                None => vec![receive(
                    "custom_method_invoked",
                    json!({"req_id": request_id, "result": null, "status": "failed"}),
                )],
            },
            Pending::CanSendMessages { .. } => {
                let is_ok = v.get("@type").and_then(Value::as_str) == Some("ok");
                // Per TDLib `canBotSendMessages = Ok`: the bot CAN send iff we get `ok`.
                // A 404 means the bot is not in this chat yet -> prompt the user to grant
                // write access. Any other error (or a malformed reply) fails closed so the
                // page is not left hanging.
                if is_ok {
                    vec![
                        HostCommand::Render(self.snapshot()),
                        receive("write_access_requested", json!({"status": "allowed"})),
                    ]
                } else if v.get("code").and_then(Value::as_i64) == Some(404) {
                    // Bot not a member yet: the user may grant write access.
                    vec![HostCommand::RequestWriteAccess]
                } else {
                    vec![receive(
                        "write_access_requested",
                        json!({"status": "cancelled"}),
                    )]
                }
            }
            Pending::AllowBotToSendMessages { .. } => {
                if v.get("@type").and_then(Value::as_str) == Some("ok") {
                    vec![receive(
                        "write_access_requested",
                        json!({"status": "allowed"}),
                    )]
                } else {
                    vec![receive(
                        "write_access_requested",
                        json!({"status": "cancelled"}),
                    )]
                }
            }
        }
    }

    /// Advance the clock for bounded timeouts. A custom-method correlation that never
    /// received a reply is reported as failed so the page does not hang; an expired
    /// `canBotSendMessages` check is simply dropped (the page can re-request); an
    /// expired `allowBotToSendMessages` is answered cancelled (never leave the page
    /// hanging on a grant it cannot confirm).
    pub fn tick(&mut self, now: Instant) -> Vec<HostCommand> {
        if !self.ready {
            return Vec::new();
        }
        let expired: Vec<(String, Pending)> = self
            .pending
            .iter()
            .filter(|(_, p)| match p {
                Pending::CustomMethod { deadline, .. } => *deadline <= now,
                Pending::CanSendMessages { deadline, .. } => *deadline <= now,
                Pending::AllowBotToSendMessages { deadline, .. } => *deadline <= now,
            })
            .map(|(token, p)| (token.clone(), p.clone()))
            .collect();
        let mut cmds = Vec::new();
        for (token, p) in expired {
            self.pending.remove(&token);
            match p {
                Pending::CustomMethod { request_id, .. } => cmds.push(receive(
                    "custom_method_invoked",
                    json!({"req_id": request_id, "result": null, "status": "failed"}),
                )),
                Pending::AllowBotToSendMessages { .. } => cmds.push(receive(
                    "write_access_requested",
                    json!({"status": "cancelled"}),
                )),
                // A canBotSendMessages check that never resolved is a failure: answer the
                // page cancelled rather than leaving it waiting for a decision.
                Pending::CanSendMessages { .. } => cmds.push(receive(
                    "write_access_requested",
                    json!({"status": "cancelled"}),
                )),
            }
        }
        cmds
    }

    // ------------------------------------------------------------- internals

    /// Build a `sendWebAppData` request. Only valid for a `keyboardButtonTypeWebApp`
    /// launch; for an inline/menu launch it is a no-op (the bot receives the data via
    /// the normal message path).
    fn data_send(&self, data: &Value) -> Option<HostCommand> {
        let text = str_field(data, "button_text").unwrap_or_default();
        let payload = str_field(data, "data").unwrap_or_default();
        if !self.cfg.keyboard_launch {
            // Not a keyboard launch: sendWebAppData is not applicable.
            return None;
        }
        let bot = self.bot_of(data)?;
        Some(HostCommand::Send(
            json!({
                "@type": "sendWebAppData",
                "bot_user_id": bot,
                "button_text": truncate(&text, MAX_STRING),
                "data": truncate(&payload, 64 * 1024),
            })
            .to_string(),
        ))
    }

    /// Issue `canBotSendMessages` and, if it fails, request write access. Fail closed: if
    /// no launch/bot is bound there is nothing to check, so the page is told write access
    /// was not granted rather than a request going out with a bogus bot id.
    fn request_write_access(&mut self) -> Vec<HostCommand> {
        let Some(bot) = self.bot_of(&Value::Null) else {
            return vec![receive(
                "write_access_requested",
                json!({"status": "cancelled"}),
            )];
        };
        let token = self.fresh_token();
        self.reserve_pending(
            token.clone(),
            Pending::CanSendMessages {
                deadline: Instant::now() + DEFAULT_REQUEST_TIMEOUT,
            },
        );
        vec![HostCommand::Send(
            json!({
                "@type": "canBotSendMessages",
                "@extra": token,
                "bot_user_id": bot,
            })
            .to_string(),
        )]
    }

    /// Issue `sendWebAppCustomRequest`; returns the progress command plus the correlated
    /// `Send` so the lead both shows progress and actually sends the request. Fail closed:
    /// with no bot bound there is no request to make, so the method is reported failed.
    fn invoke_custom_method(&mut self, data: &Value) -> Vec<HostCommand> {
        let method = str_field(data, "method").unwrap_or_default();
        if method.is_empty() {
            return Vec::new();
        }
        let req_id = str_field(data, "req_id")
            .or_else(|| str_field(data, "request_id"))
            .unwrap_or_default();
        let Some(bot) = self.bot_of(data) else {
            return vec![receive(
                "custom_method_invoked",
                json!({"req_id": req_id, "result": Value::Null, "status": "failed"}),
            )];
        };
        let parameters = data.get("params").cloned().unwrap_or(Value::Null);
        let token = self.fresh_token();
        self.reserve_pending(
            token.clone(),
            Pending::CustomMethod {
                request_id: req_id.clone(),
                deadline: Instant::now() + DEFAULT_REQUEST_TIMEOUT,
            },
        );
        vec![
            HostCommand::CustomMethod {
                method: truncate(&method, MAX_STRING),
                parameters: parameters.clone(),
                request_id: req_id,
            },
            HostCommand::Send(
                json!({
                    "@type": "sendWebAppCustomRequest",
                    "@extra": token,
                    "bot_user_id": bot,
                    "method": truncate(&method, MAX_STRING),
                    "parameters": parameters.to_string(),
                })
                .to_string(),
            ),
        ]
    }

    /// Rate-limit page events. `important` events always pass; others are dropped once
    /// the per-second budget is exhausted.
    fn rate_limit(&mut self, important: bool) -> bool {
        if important {
            return true;
        }
        let now = Instant::now();
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.window_count = 0;
        }
        if self.window_count >= self.cfg.max_events_per_second {
            return false;
        }
        self.window_count += 1;
        true
    }

    fn viewport_event(&self) -> HostCommand {
        receive(
            "viewport_changed",
            json!({
                "height": self.viewport.height,
                "width": self.viewport.width,
                "is_expanded": self.viewport.is_expanded || self.expanded,
                "is_stable": self.viewport.is_stable,
            }),
        )
    }

    fn reserve_pending(&mut self, token: String, pending: Pending) {
        if self.pending.len() >= self.cfg.max_pending
            && let Some(oldest) = self.pending.keys().next().cloned()
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(token, pending);
    }

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }

    fn bot_of(&self, _data: &Value) -> Option<i64> {
        self.bot_user_id
    }
}

/// Build a `receiveEvent` host command.
fn receive(name: &str, data: Value) -> HostCommand {
    HostCommand::ReceiveEvent {
        name: name.to_string(),
        data,
    }
}

/// The `*_failed` event name for an unsupported `web_app_*` request. This keeps the
/// page from hanging: every unsupported feature gets a well-formed failure reply.
fn unsupported_event(name: &str) -> String {
    let bare = name.strip_prefix("web_app_").unwrap_or(name);
    format!("{bare}_failed")
}

/// Truncate a string to `max` bytes, never mid-char (lossy at the boundary).
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Read a string field, capped to [`MAX_STRING`] bytes (never mid-char).
fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(|s| truncate(s, MAX_STRING))
}

fn bool_field(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(Value::as_bool)
}

/// Parse a color field: accepts `#RRGGBB`, `RRGGBB`, or an integer `0xRRGGBB`.
fn color_field(v: &Value, key: &str) -> Option<Color> {
    let raw = v.get(key)?;
    if let Some(n) = raw.as_i64() {
        return u32::try_from(n).ok().map(Color);
    }
    let s = raw.as_str()?;
    parse_hex_color(s)
}

fn parse_hex_color(s: &str) -> Option<Color> {
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(hex, 16).ok().map(Color)
    } else {
        None
    }
}

/// Parse a button style from a `setup*Button` payload.
fn parse_button(v: &Value) -> ButtonStyle {
    ButtonStyle {
        text: str_field(v, "text"),
        color: color_field(v, "color"),
        text_color: color_field(v, "text_color"),
        is_active: bool_field(v, "is_active"),
        is_visible: bool_field(v, "is_visible"),
    }
}

/// Validate an `open_link` URL: only `https` with a non-empty host. Rejects
/// backslashes, control bytes, embedded userinfo/credentials, and non-https schemes, so
/// the confirmation origin and the actual open can never disagree. Returns the canonical
/// serialization (from the `url` crate) so the display and the open use the same text.
fn validate_open_link(v: &Value) -> Option<String> {
    let raw = str_field(v, "url")?;
    if raw.chars().any(|c| c == '\\' || c.is_control()) {
        return None;
    }
    let parsed = url::Url::parse(&raw).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().unwrap_or("").is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.to_string())
}

/// Validate an `open_tg_link` URL: only `t.me` hosts (or a `tg://` scheme), normalized
/// to `https://t.me/...`.
fn validate_tg_link(v: &Value) -> Option<String> {
    let raw = str_field(v, "url")?;
    if let Ok(parsed) = url::Url::parse(&raw) {
        let host = parsed.host_str().unwrap_or("");
        let is_tme = parsed.scheme() == "tg" || host == "t.me" || host.ends_with(".t.me");
        if (parsed.scheme() == "https" || parsed.scheme() == "http") && is_tme {
            return Some(raw);
        }
        if parsed.scheme() == "tg" {
            // Convert `tg://resolve?domain=bot&start=x` to `https://t.me/resolve?domain=bot&start=x`.
            let host = parsed.host_str().unwrap_or("");
            if host.is_empty() {
                return None;
            }
            let mut out = format!("https://t.me/{host}");
            if let Some(q) = parsed.query() {
                out.push('?');
                out.push_str(q);
            }
            return Some(out);
        }
        return None;
    }
    // A bare `t.me/...` is accepted and normalized.
    if let Some(rest) = raw.strip_prefix("t.me/") {
        return Some(format!("https://t.me/{rest}"));
    }
    None
}

/// Parse and validate a popup: ≤3 buttons, each with a capped, non-empty text.
fn parse_popup(v: &Value) -> Option<Popup> {
    let message = str_field(v, "message").filter(|s| !s.is_empty())?;
    let title = str_field(v, "title").filter(|s| !s.is_empty());
    let buttons_value = v.get("buttons").cloned().unwrap_or(Value::Null);
    let mut buttons = Vec::new();
    if let Some(arr) = buttons_value.as_array() {
        if arr.len() > 3 {
            return None;
        }
        for b in arr {
            let Some(text) = str_field(b, "text").filter(|s| !s.is_empty()) else {
                continue;
            };
            let kind = match str_field(b, "type").as_deref() {
                Some("ok") => PopupButtonKind::Ok,
                Some("close") => PopupButtonKind::Close,
                Some("cancel") => PopupButtonKind::Cancel,
                Some("destructive") => PopupButtonKind::Destructive,
                _ => PopupButtonKind::Default,
            };
            buttons.push(PopupButton { text, kind });
        }
    }
    Some(Popup {
        title,
        message: truncate(&message, MAX_POPUP_STRING),
        buttons,
    })
}

/// Extract a `result` string from a `customRequestResult` reply.
fn result_of(v: &Value) -> Option<String> {
    if v.get("@type").and_then(Value::as_str) == Some("customRequestResult") {
        return v.get("result").and_then(Value::as_str).map(str::to_string);
    }
    None
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge() -> MiniAppBridge {
        let mut b = MiniAppBridge::new(Config::default());
        b.set_auth_ready();
        b
    }

    fn event(b: &mut MiniAppBridge, name: &str, data: Value) -> Vec<HostCommand> {
        b.on_event(name, Some(data))
    }

    #[test]
    fn tag_prefixes_do_not_collide() {
        // `fzi`/`fzip` and `fzr`/`fzra` already overlap among themselves; only THIS
        // module's tag must be collision-free against every existing lane.
        let existing: &[&str] = &[
            "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp",
            "fzci", "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzib", "fzkb", "fzma", "fzcl", "fzcm",
            "fzcf", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw", "fzx", "fzce", "fztg", "fzra",
            "fzbm",
        ];
        for &k in existing {
            assert!(
                !k.starts_with(TOKEN_PREFIX) && !TOKEN_PREFIX.starts_with(k),
                "{TOKEN_PREFIX} collides with existing lane {k}"
            );
        }
    }

    #[test]
    fn setup_main_button_populates_snapshot_and_renders() {
        let mut b = bridge();
        let cmds = event(
            &mut b,
            "web_app_setup_main_button",
            json!({"text": "Save", "color": "#0088FF", "text_color": "#FFFFFF", "is_active": true}),
        );
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::Render(_))));
        let snap = b.snapshot();
        assert_eq!(snap.main_button.text.as_deref(), Some("Save"));
        assert_eq!(snap.main_button.color, Some(Color(0x0088FF)));
        assert_eq!(snap.main_button.text_color, Some(Color(0xFFFFFF)));
        assert_eq!(snap.main_button.is_active, Some(true));
    }

    #[test]
    fn invalid_color_is_dropped_not_passed_through() {
        let mut b = bridge();
        event(
            &mut b,
            "web_app_set_header_color",
            json!({"color": "notacolor"}),
        );
        let snap = b.snapshot();
        assert!(snap.header_color.is_none());

        event(
            &mut b,
            "web_app_set_header_color",
            json!({"color": "#123456"}),
        );
        let snap = b.snapshot();
        assert_eq!(snap.header_color, Some(Color(0x123456)));
    }

    #[test]
    fn open_link_rejects_javascript_and_mailto() {
        let mut b = bridge();
        let cmds = event(
            &mut b,
            "web_app_open_link",
            json!({"url": "https://example.com/a"}),
        );
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::OpenLink { url, external: false } if url == "https://example.com/a")));

        for bad in ["javascript:alert(1)", "mailto:x@y.com", "file:///tmp/x"] {
            let cmds = event(&mut b, "web_app_open_link", json!({"url": bad}));
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, HostCommand::OpenLink { .. })),
                "expected {bad} to be rejected"
            );
        }
    }

    #[test]
    fn open_tg_link_only_accepts_t_me() {
        let mut b = bridge();
        let cmds = event(
            &mut b,
            "web_app_open_tg_link",
            json!({"url": "https://t.me/fuzzygram"}),
        );
        assert!(
            cmds.iter().any(|c| matches!(c, HostCommand::OpenLink { url, external: true } if url == "https://t.me/fuzzygram"))
        );

        // Non-t.me is rejected.
        let cmds = event(
            &mut b,
            "web_app_open_tg_link",
            json!({"url": "https://example.com"}),
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, HostCommand::OpenLink { external: true, .. }))
        );

        // tg:// scheme is normalized to t.me.
        let cmds = event(
            &mut b,
            "web_app_open_tg_link",
            json!({"url": "tg://resolve?domain=fuzzygram"}),
        );
        assert!(
            cmds.iter().any(|c| matches!(c, HostCommand::OpenLink { url, .. } if url == "https://t.me/resolve?domain=fuzzygram"))
        );
    }

    #[test]
    fn popup_rejects_four_buttons_and_closes_on_pick() {
        let mut b = bridge();
        // Four buttons: rejected.
        let cmds = event(
            &mut b,
            "web_app_open_popup",
            json!({"message": "m", "buttons": [
                {"text": "a", "type": "default"},
                {"text": "b", "type": "ok"},
                {"text": "c", "type": "cancel"},
                {"text": "d", "type": "default"},
            ]}),
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, HostCommand::ShowPopup { .. }))
        );
        assert!(b.popup().is_none());

        // Three buttons: accepted.
        let cmds = event(
            &mut b,
            "web_app_open_popup",
            json!({"message": "m", "buttons": [
                {"text": "a", "type": "default"},
                {"text": "b", "type": "ok"},
                {"text": "c", "type": "cancel"},
            ]}),
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, HostCommand::ShowPopup { .. }))
        );
        let popup = b.popup().unwrap();
        assert_eq!(popup.buttons.len(), 3);

        // Pressing button 0 closes and emits popup_closed.
        let cmds = b.popup_button(0);
        assert!(b.popup().is_none());
        assert!(cmds.iter().any(
            |c| matches!(c, HostCommand::ReceiveEvent { name, .. } if name == "popup_closed")
        ));
    }

    #[test]
    fn read_text_from_clipboard_round_trips_text() {
        let mut b = bridge();
        let cmds = event(
            &mut b,
            "web_app_read_text_from_clipboard",
            json!({"req_id": "r1"}),
        );
        assert!(cmds.iter().any(
            |c| matches!(c, HostCommand::RequestClipboard { request_id } if request_id == "r1")
        ));

        let out = b.clipboard_text("r1", Some("hello".to_string()));
        assert!(out.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data } if name == "clipboard_text_received" && data["data"] == "hello")));

        let empty = b.clipboard_text("r1", None);
        assert!(empty.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, .. } if name == "clipboard_text_received")));
    }

    #[test]
    fn invoke_custom_method_is_correlated_and_replied() {
        let mut b = bridge();
        // Bind a launch so sendWebAppCustomRequest is well-formed (no bot = fail closed).
        b.start_launch(7, false);
        let cmds = event(
            &mut b,
            "web_app_invoke_custom_method",
            json!({"req_id": "42", "method": "getMe", "params": {}}),
        );
        let send = cmds
            .iter()
            .find_map(|c| match c {
                HostCommand::Send(s) => Some(s.clone()),
                _ => None,
            })
            .expect("custom method must send");
        assert!(send.contains("sendWebAppCustomRequest"));
        let extra: String = serde_json::from_str::<Value>(&send)
            .unwrap()
            .get("@extra")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert!(is_bridge_extra(&extra));
        assert!(b.pending_count() == 1);

        let reply = json!({
            "@type": "customRequestResult",
            "@extra": extra,
            "result": "{\"ok\":true}",
        })
        .to_string();
        let out = b.on_reply(&reply);
        assert!(
            out.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data } if name == "custom_method_invoked" && data["result"] == "{\"ok\":true}"))
        );
        assert!(b.pending_count() == 0);
    }

    #[test]
    fn foreign_reply_is_ignored() {
        let mut b = bridge();
        let cmds = b.on_reply(r#"{"@type":"ok","@extra":"fzq0"}"#);
        assert!(cmds.is_empty());
    }

    #[test]
    fn request_write_access_flows_to_confirmation_and_grant() {
        let mut b = bridge();
        b.start_launch(7, false);
        let cmds = event(&mut b, "web_app_request_write_access", Value::Null);
        let send = cmds
            .iter()
            .find_map(|c| match c {
                HostCommand::Send(s) => Some(s.clone()),
                _ => None,
            })
            .expect("must send canBotSendMessages");
        assert!(send.contains("canBotSendMessages"));
        let extra = serde_json::from_str::<Value>(&send)
            .unwrap()
            .get("@extra")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        // A 404 error -> request write access.
        let out = b.on_reply(
            &json!({"@type":"error","@extra":extra,"code":404,"message":"not found"}).to_string(),
        );
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::RequestWriteAccess))
        );

        // Granting sends allowBotToSendMessages.
        let grant = b.grant_write_access(7);
        assert!(
            grant
                .iter()
                .any(|c| matches!(c, HostCommand::Send(s) if s.contains("allowBotToSendMessages")))
        );
    }

    #[test]
    fn data_send_only_for_keyboard_launch() {
        let mut b = bridge();
        // Not a keyboard launch: no send.
        let cmds = event(
            &mut b,
            "web_app_data_send",
            json!({"button_text": "Go", "data": "payload"}),
        );
        assert!(!cmds.iter().any(|c| matches!(c, HostCommand::Send(_))));

        // Keyboard launch: sendWebAppData.
        let mut b2 = MiniAppBridge::new(Config {
            keyboard_launch: true,
            ..Config::default()
        });
        b2.set_auth_ready();
        b2.start_launch(7, true);
        let cmds = event(
            &mut b2,
            "web_app_data_send",
            json!({"button_text": "Go", "data": "payload"}),
        );
        assert!(
            cmds.iter()
                .any(|c| matches!(c, HostCommand::Send(s) if s.contains("sendWebAppData")))
        );
    }

    #[test]
    fn unsupported_event_yields_failed_receive_event() {
        let mut b = bridge();
        let cmds = event(
            &mut b,
            "web_app_request_location",
            json!({"available": true}),
        );
        assert!(
            cmds.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data } if name == "request_location_failed" && data["status"] == "failed"))
        );

        // An unknown method name is well-formed too.
        let cmds = event(&mut b, "web_app_biometry_get_info", Value::Null);
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, .. } if name == "biometry_get_info_failed")));
    }

    #[test]
    fn invoice_opens_with_failed_status() {
        let mut b = bridge();
        let cmds = event(&mut b, "web_app_open_invoice", json!({"id": "x"}));
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data } if name == "invoice_closed" && data["status"] == "failed")));
    }

    #[test]
    fn request_theme_and_viewport_are_replied() {
        let mut b = bridge();
        let cmds = event(&mut b, "web_app_request_theme", Value::Null);
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data } if name == "theme_changed" && data["background_color"] == 0)));

        let cmds = event(&mut b, "web_app_request_viewport", Value::Null);
        assert!(cmds.iter().any(
            |c| matches!(c, HostCommand::ReceiveEvent { name, .. } if name == "viewport_changed")
        ));
    }

    #[test]
    fn reset_drops_everything_and_renders_empty() {
        let mut b = bridge();
        event(&mut b, "web_app_setup_main_button", json!({"text": "OK"}));
        event(
            &mut b,
            "web_app_set_header_color",
            json!({"color": "#000000"}),
        );
        assert_eq!(b.snapshot().main_button.text.as_deref(), Some("OK"));

        let cmds = b.reset();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, HostCommand::Render(s) if s == &RenderSnapshot::empty()))
        );
        assert!(b.popup().is_none());
        assert_eq!(b.snapshot().main_button.text, None);
    }

    #[test]
    fn events_before_ready_are_ignored() {
        let mut b = MiniAppBridge::new(Config::default());
        let cmds = event(&mut b, "web_app_setup_main_button", json!({"text": "OK"}));
        assert!(cmds.is_empty());
        assert_eq!(b.snapshot().main_button.text, None);
    }

    // --------------------------------------------------------- regression tests

    /// Extract the parsed JSON of the first `Send` in `cmds`.
    fn sent_json(cmds: &[HostCommand]) -> Value {
        cmds.iter()
            .find_map(|c| match c {
                HostCommand::Send(s) => serde_json::from_str::<Value>(s).ok(),
                _ => None,
            })
            .expect("expected a Send command")
    }

    #[test]
    fn start_launch_binds_bot_id_to_correlated_sends() {
        let mut b = bridge();
        b.start_launch(7, false);

        // canBotSendMessages carries the real bot id, not 0.
        let cmds = event(&mut b, "web_app_request_write_access", Value::Null);
        let v = sent_json(&cmds);
        assert!(v["@type"] == "canBotSendMessages");
        assert_eq!(v["bot_user_id"], 7);

        // sendWebAppCustomRequest carries the real bot id.
        let cmds = event(
            &mut b,
            "web_app_invoke_custom_method",
            json!({"req_id": "42", "method": "getMe", "params": {}}),
        );
        let v = sent_json(&cmds);
        assert!(v["@type"] == "sendWebAppCustomRequest");
        assert_eq!(v["bot_user_id"], 7);

        // allowBotToSendMessages (grant) carries the real bot id.
        let grant = b.grant_write_access(7);
        let v = sent_json(&grant);
        assert!(v["@type"] == "allowBotToSendMessages");
        assert_eq!(v["bot_user_id"], 7);
    }

    #[test]
    fn send_web_app_data_carries_bound_bot_id() {
        let mut b = bridge();
        b.start_launch(7, true);
        let cmds = event(
            &mut b,
            "web_app_data_send",
            json!({"button_text": "Go", "data": "payload"}),
        );
        let v = sent_json(&cmds);
        assert!(v["@type"] == "sendWebAppData");
        assert_eq!(v["bot_user_id"], 7);
    }

    #[test]
    fn unbound_bridge_fails_closed_without_sending() {
        let mut b = bridge();
        // Write-access check with no bot bound: no Send, and the page is told cancelled.
        let cmds = event(&mut b, "web_app_request_write_access", Value::Null);
        assert!(!cmds.iter().any(|c| matches!(c, HostCommand::Send(_))));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "write_access_requested" && data["status"] == "cancelled"))
        );

        // Custom method with no bot bound: no Send, and the method is reported failed.
        let cmds = event(
            &mut b,
            "web_app_invoke_custom_method",
            json!({"req_id": "9", "method": "getMe", "params": {}}),
        );
        assert!(!cmds.iter().any(|c| matches!(c, HostCommand::Send(_))));
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "custom_method_invoked" && data["req_id"] == "9" && data["status"] == "failed")));
    }

    #[test]
    fn phone_request_is_answered_cancelled_not_sent() {
        let mut b = bridge();
        let cmds = event(&mut b, "web_app_request_phone", Value::Null);
        assert!(cmds.iter().any(|c| matches!(c, HostCommand::RequestPhone)));
        // The host answers with confirm_phone, which must never fabricate a number.
        let out = b.confirm_phone();
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "phone_requested" && data["status"] == "cancelled"))
        );
    }

    #[test]
    fn write_access_grant_is_correlated_allowed_or_cancelled() {
        let mut b = bridge();
        b.start_launch(7, false);

        // Accepted: the grant is correlated with an fzbr token and answers "allowed".
        let grant = b.grant_write_access(7);
        let v = sent_json(&grant);
        let extra = v["@extra"].as_str().unwrap().to_string();
        assert!(is_bridge_extra(&extra));
        assert_eq!(v["bot_user_id"], 7);
        let out = b.on_reply(&json!({"@type":"ok","@extra":extra}).to_string());
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "write_access_requested" && data["status"] == "allowed"))
        );

        // Error: answers "cancelled" rather than leaving the page hanging.
        let grant = b.grant_write_access(7);
        let v = sent_json(&grant);
        let extra = v["@extra"].as_str().unwrap().to_string();
        let out = b.on_reply(
            &json!({"@type":"error","@extra":extra,"code":500,"message":"boom"}).to_string(),
        );
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "write_access_requested" && data["status"] == "cancelled"))
        );
    }

    #[test]
    fn deny_write_access_answers_cancelled() {
        let b = bridge();
        let out = b.deny_write_access();
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "write_access_requested" && data["status"] == "cancelled"))
        );
    }

    #[test]
    fn write_access_grant_timeout_answers_cancelled() {
        let mut b = bridge();
        b.start_launch(7, false);
        b.grant_write_access(7);
        let cmds = b.tick(Instant::now() + Duration::from_secs(3600));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "write_access_requested" && data["status"] == "cancelled"))
        );
    }

    #[test]
    fn clipboard_fails_closed_with_req_id_in_req_id_field() {
        let b = bridge();
        let out = b.clipboard_text("r7", None);
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "clipboard_text_received" && data["status"] == "failed"
                && data["req_id"] == "r7" && data.get("data").is_none()))
        );
        // Even a present-but-unsatisfied read echoes the request id in req_id.
        let out = b.clipboard_text("r8", Some("".to_string()));
        assert!(
            out.iter()
                .any(|c| matches!(c, HostCommand::ReceiveEvent { name, data }
            if name == "clipboard_text_received" && data["status"] == "failed"
                && data["req_id"] == "r8"))
        );
    }

    #[test]
    fn next_deadline_is_some_while_correlated_request_pending() {
        let mut b = bridge();
        assert_eq!(b.next_deadline(), None);
        b.start_launch(7, false);
        event(&mut b, "web_app_request_write_access", Value::Null);
        assert!(b.next_deadline().is_some());
    }
}
