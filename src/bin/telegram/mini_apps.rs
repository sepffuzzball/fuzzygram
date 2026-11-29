// Self-contained handoff API for the lead's wiring; the binary crate does not consume
// it yet (same pattern as document.rs / sponsored.rs).

//! Typed, bounded protocol for an **approved inline Web App button** in a positively
//! confirmed bot private chat.
//!
//! This module owns only the Web-Application slice of the app: deciding whether a
//! tapped inline `inlineKeyboardButtonTypeWebApp` is launchable at all (strict HTTPS,
//! parsed origin), gating the first `openWebApp` behind an explicit once-per-bot
//! consent alert, correlating the `openWebApp` reply exactly against the request
//! (auth epoch + chat + bot + thread + token), and driving the signed-int64
//! `closeWebApp` / `updateWebAppMessageSent` lifecycle — including the "stale
//! successful open" case where an open that *did* succeed is superseded and must
//! still be closed.
//!
//! It deliberately does **not** touch the session, parse dispatch, the webview, or
//! any browser: the lead sends the `Command::Send` JSON via its client, routes raw
//! replies back with [`MiniApps::on_reply`], and renders according to the
//! `Command::Opened` / `Command::CloseRequested` signals. Nothing here spawns an
//! ordinary OS browser for a non-HTTPS URL; instead a non-launchable URL is rejected
//! and the lead may show a fallback (or nothing).
//!
//! # Trust / correctness contract
//!
//! * **Explicit consent only** — [`Command::ConsentRequired`] is returned for the
//!   first open of a bot in the current auth epoch; `openWebApp` is only ever sent
//!   after the lead calls [`MiniApps::on_consent`], which also permanently records
//!   that bot as consented for the epoch. Requests issued before consent are queued
//!   (bounded) so a click is never lost or auto-opened without the prompt.
//! * **Strict HTTPS parsed origin** — the button URL must be an absolute `https://`
//!   URL with a non-empty host; anything else is [`UrlError`] and never reaches TDLib.
//!   The returned `webAppInfo.url` is re-validated the same way; if it is not
//!   launchable, the launch is still registered (TDLib expects it to be closed) but
//!   `Command::Opened` carries `url: None` so the lead can show a fallback.
//! * **No ordinary-browser fallback** — a rejected URL yields [`Command::Rejected`],
//!   never a `open`/`opener` call; the module has no webview or UI dependency.
//! * **Redacted logging** — [`WebAppUrl`] carries the full URL (including whatever
//!   init data TDLib appended in the query/fragment) but its `Debug`/`Display`
//!   only ever reveal `scheme://host[:port]` plus an opaque `…` marker, so a log
//!   never leaks `initData` and no command's `Debug` does either.
//! * **Exact request/thread/bot/epoch correlation** — every `openWebApp` is stamped
//!   with a unique `@extra` token and recorded under that exact `(chat, bot)` with
//!   the thread and current epoch. A reply is applied only for the matching token
//!   and current epoch; a foreign token or a stale-epoch reply is discarded (and a
//!   stale-epoch `webAppInfo` is still closed so the launch cannot leak).
//! * **Signed-int64 close lifecycle** — `closeWebApp(web_app_launch_id)` is
//!   correlated by token, and `updateWebAppMessageSent(launch_id)` is matched by the
//!   signed `launch_id` against the active launch in the current epoch. Superseded
//!   ("stale successful") opens — where a newer open for the same `(chat, bot)`
//!   arrived before the older one's reply — are resolved to their `launch_id` and
//!   immediately closed, so an open that succeeded but is no longer wanted can never
//!   leak an open web app.
//!
//! # Boundaries
//!
//! * Only an *inline* Web App button in a *bot private chat* is modelled. The lead
//!   must confirm the chat is a private bot chat (and that the message is positively
//!   identified) before calling [`MiniApps::request`]; this module never re-derives
//!   eligibility.
//! * The `webAppOpenParameters` are sent as `null` (TDLib's full-size default); the
//!   lead may extend [`OpenRequest`] if it needs a mode/theme.
//! * No [`super::sponsored`] dependency is taken; the epoch is a local
//!   [`Epoch`](struct.Epoch.html) advanced by [`MiniApps::set_auth_ready`] /
//!   [`MiniApps::set_auth_not_ready`].
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! inlineKeyboardButtonTypeWebApp url:string = InlineKeyboardButtonType;
//! webAppUrl url:string require_same_origin:Bool = WebAppUrl;
//! webAppInfo launch_id:int64 url:webAppUrl = WebAppInfo;
//! messageTopicForum forum_topic_id:int32 = MessageTopic;
//! messageTopicThread message_thread_id:int53 = MessageTopic;
//! inputMessageReplyToMessage message_id:int53 quote:inputTextQuote
//!     checklist_task_id:int32 poll_option_id:string = InputMessageReplyTo;
//! openWebApp chat_id:int53 bot_user_id:int53 url:string topic_id:MessageTopic
//!     reply_to:InputMessageReplyTo parameters:webAppOpenParameters = WebAppInfo;
//! closeWebApp web_app_launch_id:int64 = Ok;
//! updateWebAppMessageSent web_app_launch_id:int64 = Update;
//! ```

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Prefix for every `@extra` token this module generates. The lead should route raw
/// replies whose `@extra` begins with this prefix to [`MiniApps::on_reply`] (or route
/// everything, which is also safe: foreign replies are ignored).
pub const TOKEN_PREFIX: &str = "fzma";

pub fn is_mini_app_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// Default cap on concurrently tracked launches (active + recently closed). When
/// exceeded, closed launches are evicted first, then the oldest.
pub const DEFAULT_MAX_LAUNCHES: usize = 64;
/// Default cap on in-flight `openWebApp` requests.
pub const DEFAULT_MAX_PENDING_OPENS: usize = 32;
/// Default cap on in-flight `closeWebApp` requests.
pub const DEFAULT_MAX_PENDING_CLOSES: usize = 32;
/// Default cap on queued, not-yet-consented open requests.
pub const DEFAULT_MAX_PENDING_CONSENT: usize = 32;
/// Default timeout after which an outstanding `openWebApp` reply is treated as
/// [`RejectReason::Timeout`].
pub const DEFAULT_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Default timeout after which an uncorrelated `closeWebApp` is dropped (the launch is
/// treated as closed; we cannot do better without a reply).
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the controller. All values are permissive safe defaults; the
/// lead may tune them but never needs to.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of tracked launches.
    pub max_launches: usize,
    /// Maximum number of in-flight `openWebApp` requests.
    pub max_pending_opens: usize,
    /// Maximum number of in-flight `closeWebApp` requests.
    pub max_pending_closes: usize,
    /// Maximum number of queued, not-yet-consented open requests.
    pub max_pending_consent: usize,
    /// Timeout for a correlated `openWebApp` reply.
    pub open_timeout: Duration,
    /// Timeout for a correlated `closeWebApp` reply.
    pub close_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_launches: DEFAULT_MAX_LAUNCHES,
            max_pending_opens: DEFAULT_MAX_PENDING_OPENS,
            max_pending_closes: DEFAULT_MAX_PENDING_CLOSES,
            max_pending_consent: DEFAULT_MAX_PENDING_CONSENT,
            open_timeout: DEFAULT_OPEN_TIMEOUT,
            close_timeout: DEFAULT_CLOSE_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------- auth epoch

/// A monotonically advancing authentication epoch. Each time the app crosses a
/// boundary that invalidates in-flight work (a fresh connection, a re-login, a
/// session/account reset) it must advance the epoch; a reply recorded under an older
/// epoch is then discarded rather than applied to newer state, and per-bot consent is
/// reset so the once-per-bot alert is shown again (fail closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Epoch(pub u64);

impl Epoch {
    /// The next epoch after this one.
    pub fn next(self) -> Self {
        Epoch(self.0.wrapping_add(1))
    }
}

// ----------------------------------------------------------------- thread/ctx

/// The forum/message thread a Web App's sent message will belong to. Passed as the
/// schema's `topic_id:MessageTopic`; `None` encodes JSON `null` (no thread, the normal
/// case for a private bot chat).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // schema-encoding type; variants are built only by tests
pub enum Thread {
    /// `messageTopicForum`: a forum topic identifier (int32).
    Forum(i32),
    /// `messageTopicThread`: a general message-thread identifier (int53).
    Message(i64),
}

impl Thread {
    fn topic_json(&self) -> Value {
        match self {
            Thread::Forum(id) => json!({"@type": "messageTopicForum", "forum_topic_id": id}),
            Thread::Message(id) => {
                json!({"@type": "messageTopicThread", "message_thread_id": id})
            }
        }
    }
}

/// An approved inline Web App button tap. The lead builds this once it has positively
/// confirmed the tap belongs to (a) a bot private chat and (b) an
/// `inlineKeyboardButtonTypeWebApp` button in the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRequest {
    /// The chat id the button was tapped in.
    pub chat_id: i64,
    /// The bot that provides the Web App.
    pub bot_user_id: i64,
    /// The raw URL from the inline keyboard web-app button.
    pub url: String,
    /// The thread the app's sent message will target; `None` for no topic.
    pub thread: Option<Thread>,
    /// A message the app's sent message should reply to; `None` for none.
    pub reply_to: Option<i64>,
    /// Optional `webAppOpenParameters` (application_name, theme, mode) sent with the
    /// `openWebApp`. Built by [`open_parameters_json`]; `None` means TDLib defaults.
    pub open_parameters: Option<Value>,
}

// ---------------------------------------------------------------- launch URL

/// Why a Web App URL was rejected as not launchable. This is the only way a URL
/// "fails" here; nothing falls back to an ordinary OS browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    /// The string was not a valid absolute URL (or a scheme-less relative URL).
    Unparseable,
    /// The URL parsed but its scheme was not `https` (e.g. `http`).
    NotHttps,
    /// The URL parsed but had no usable host (`https://` with an empty host).
    NoHost,
    /// Embedded credentials must never be forwarded to the runtime.
    Credentials,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::Unparseable => f.write_str("not a parseable absolute URL"),
            UrlError::NotHttps => f.write_str("scheme is not https"),
            UrlError::NoHost => f.write_str("missing host"),
            UrlError::Credentials => f.write_str("embedded credentials are not supported"),
        }
    }
}

/// A validated, HTTPS launch URL.
///
/// It stores the **full** URL (which may carry the bot's init data in its query or
/// fragment) and the parsed `scheme://host` origin. Its `Debug`/`Display` only ever
/// show the origin plus an opaque `…` marker, so a log never leaks the init data.
#[derive(Clone, PartialEq, Eq)]
pub struct WebAppUrl {
    /// The exact, unmodified URL to hand to `openWebApp`.
    raw: String,
    /// `scheme://host[:port]` — the parsed origin, safe to print.
    origin: String,
    /// True if the raw URL carried a query string (where init data usually lives).
    has_query: bool,
    /// True if the raw URL carried a fragment.
    has_fragment: bool,
}

impl WebAppUrl {
    /// The parsed origin, e.g. `https://bot.example`. This is the only URL text the
    /// module ever logs; it never contains the query/fragment (init data).
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The full URL string, including any init-data query/fragment. Use this when
    /// actually loading the web view; prefer [`origin`](Self::origin) for display.
    pub fn as_url(&self) -> &str {
        &self.raw
    }

    /// Check every top-level navigation and native bridge event against this
    /// launch. Runtime call sites must independently prove the frame is top-level.
    #[cfg(test)]
    pub fn permits_origin_of(&self, candidate: &str) -> bool {
        validate_launch_url(candidate).is_ok_and(|url| url.origin == self.origin)
    }

    /// Whether the raw URL carried a query string (potential init data).
    #[cfg(test)]
    pub fn has_query(&self) -> bool {
        self.has_query
    }

    /// Whether the raw URL carried a fragment.
    #[cfg(test)]
    pub fn has_fragment(&self) -> bool {
        self.has_fragment
    }

    fn extra(&self) -> &'static str {
        match (self.has_query, self.has_fragment) {
            (true, true) => "?…#…",
            (true, false) => "?…",
            (false, true) => "#…",
            (false, false) => "",
        }
    }
}

impl fmt::Debug for WebAppUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WebAppUrl({}{})", self.origin, self.extra())
    }
}

impl fmt::Display for WebAppUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.origin, self.extra())
    }
}

/// Validate a Web App URL against the strict launch rule: absolute `https` scheme and
/// a non-empty host. The origin is parsed so it can be safely logged; the full URL is
/// retained for `openWebApp`.
pub fn validate_launch_url(raw: &str) -> Result<WebAppUrl, UrlError> {
    if raw.len() > 32 * 1024
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(UrlError::Unparseable);
    }
    let parsed = url::Url::parse(raw).map_err(|_| UrlError::Unparseable)?;
    if parsed.scheme() != "https" {
        return Err(UrlError::NotHttps);
    }
    if !raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || raw[8..].starts_with('/')
    {
        return Err(UrlError::Unparseable);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UrlError::Credentials);
    }
    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        return Err(UrlError::NoHost);
    }
    let origin = match parsed.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    };
    Ok(WebAppUrl {
        raw: raw.to_string(),
        origin,
        has_query: parsed.query().is_some(),
        has_fragment: parsed.fragment().is_some(),
    })
}

// ----------------------------------------------------------- typed webAppInfo

/// The typed, correlated `openWebApp` reply: a `webAppInfo` object.
#[derive(Clone, PartialEq, Eq)]
pub struct WebAppInfo {
    /// Unique identifier for the Web App launch (signed int64). Use this for close.
    pub launch_id: i64,
    /// The resolved URL to open, exactly as TDLib returned it (may carry init data).
    pub url: String,
    /// Whether events from the Web App must be accepted only from the same origin.
    pub require_same_origin: bool,
}

/// Parse a `webAppInfo` value. Accepts `launch_id` as either a JSON number or a
/// string (TDLib may emit either for int64 fields).
fn parse_web_app_info(v: &Value) -> Option<WebAppInfo> {
    if v.get("@type")?.as_str()? != "webAppInfo" {
        return None;
    }
    let launch_id = val_i64(v, "launch_id")?;
    if launch_id == 0 {
        return None;
    }
    let url_obj = v.get("url")?;
    if url_obj.get("@type")?.as_str()? != "webAppUrl" {
        return None;
    }
    let url = url_obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let require_same_origin = url_obj
        .get("require_same_origin")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Some(WebAppInfo {
        launch_id,
        url,
        require_same_origin,
    })
}

// ---------------------------------------------------------------- request JSON

/// Build an `openWebApp` request. `extra`, when non-empty, is placed in `@extra` so
/// the `webAppInfo` reply can be exactly correlated. Parameters are sent as `null`
/// (TDLib's full-size default; the lead may extend this if it needs a mode/theme).
pub fn open_web_app_json(
    chat_id: i64,
    bot_user_id: i64,
    url: &str,
    thread: Option<Thread>,
    reply_to: Option<i64>,
    extra: &str,
    parameters: Option<&Value>,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("openWebApp"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("bot_user_id".to_string(), json!(bot_user_id));
    obj.insert("url".to_string(), json!(url));
    obj.insert(
        "topic_id".to_string(),
        thread.map_or(Value::Null, |t| t.topic_json()),
    );
    obj.insert(
        "reply_to".to_string(),
        reply_to.map_or(Value::Null, |mid| {
            json!({
                "@type": "inputMessageReplyToMessage",
                "message_id": mid,
                "quote": null,
                "checklist_task_id": 0,
                "poll_option_id": "",
            })
        }),
    );
    obj.insert(
        "parameters".to_string(),
        parameters.cloned().unwrap_or(Value::Null),
    );
    Value::Object(obj).to_string()
}

/// Build a `closeWebApp` request for a prior launch, correlated by `extra`.
pub fn close_web_app_json(web_app_launch_id: i64, extra: &str) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("closeWebApp"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert(
        "web_app_launch_id".to_string(),
        json!(web_app_launch_id.to_string()),
    );
    Value::Object(obj).to_string()
}

// --------------------------------------------------------------- open parameters

/// The mode in which a Web App is opened (mirrors `webAppOpenMode…`). `None`/`null`
/// means the TDLib default, which is `webAppOpenModeFullSize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // schema-encoding type; variants are built only by tests
pub enum OpenMode {
    Compact,
    FullSize,
    FullScreen,
}

impl OpenMode {
    fn type_str(self) -> &'static str {
        match self {
            OpenMode::Compact => "webAppOpenModeCompact",
            OpenMode::FullSize => "webAppOpenModeFullSize",
            OpenMode::FullScreen => "webAppOpenModeFullScreen",
        }
    }
}

/// The `themeParameters` builder input: packed RGB colors (`0xRRGGBB` int32, exactly as
/// TDLib's `themeParameters` expects). The host extracts these from its egui visuals and
/// hands them over; the schema requires every field, so a missing/default color is
/// `None`-coerced to `0x000000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThemeColors {
    pub background: u32,
    pub secondary_background: u32,
    pub header_background: u32,
    pub bottom_bar_background: u32,
    pub section_background: u32,
    pub section_separator: u32,
    pub text: u32,
    pub accent_text: u32,
    pub section_header_text: u32,
    pub subtitle_text: u32,
    pub destructive_text: u32,
    pub hint: u32,
    pub link: u32,
    pub button: u32,
    pub button_text: u32,
}

/// Build a valid `themeParameters` JSON object from [`ThemeColors`].
pub fn theme_parameters_json(c: &ThemeColors) -> Value {
    json!({
        "@type": "themeParameters",
        "background_color": c.background,
        "secondary_background_color": c.secondary_background,
        "header_background_color": c.header_background,
        "bottom_bar_background_color": c.bottom_bar_background,
        "section_background_color": c.section_background,
        "section_separator_color": c.section_separator,
        "text_color": c.text,
        "accent_text_color": c.accent_text,
        "section_header_text_color": c.section_header_text,
        "subtitle_text_color": c.subtitle_text,
        "destructive_text_color": c.destructive_text,
        "hint_color": c.hint,
        "link_color": c.link,
        "button_color": c.button,
        "button_text_color": c.button_text,
    })
}

/// Build a `webAppOpenParameters` object. `theme` is either an already-built
/// `themeParameters` JSON object or `None` for the default theme; `mode` is the open
/// mode or `None` for TDLib's default (FullSize). `application_name` is always
/// `"Fuzzygram"` as required by the schema (0-64 `[A-Za-z0-9_]`).
pub fn open_parameters_json(theme: Option<Value>, mode: Option<OpenMode>) -> Value {
    json!({
        "@type": "webAppOpenParameters",
        "theme": theme.unwrap_or(Value::Null),
        "application_name": "Fuzzygram",
        "mode": mode.map(|m| json!({"@type": m.type_str()})).unwrap_or(Value::Null),
    })
}

// ----------------------------------------------------------------- outcomes

/// Why a launch was rejected before (or instead of) opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    /// The button/reply URL was not strict-HTTPS launchable.
    Url(UrlError),
    /// The correlated `openWebApp` reply did not arrive within the configured timeout.
    Timeout,
    /// TDLib replied with an `error` (e.g. the bot is restricted for this user).
    Error { code: i32, message: String },
    /// The correlated reply was not a recognizable `webAppInfo`/`error`.
    Malformed(String),
}

/// The lifecycle phase of a tracked launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchState {
    /// The app is open and should be rendered.
    Active,
    /// `closeWebApp` was sent; awaiting the correlated `ok`.
    Closing,
    /// The launch is over (close acknowledged or superseded away).
    Closed,
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// A launch was accepted: render the Web App. `url` is `None` when TDLib's reply
    /// URL was not launchable (the launch still must be closed); use `url.as_url()`
    /// to load it and `url.origin()` for display (it never logs init data).
    Opened {
        launch_id: i64,
        url: Option<WebAppUrl>,
        require_same_origin: bool,
        chat_id: i64,
        bot_user_id: i64,
    },
    /// Stop rendering this launch now (the user closed it, an `updateWebAppMessageSent`
    /// arrived, or it was superseded). A correlated `ok` will later emit [`Command::Closed`].
    CloseRequested { launch_id: i64 },
    /// A correlated `closeWebApp` was acknowledged. The launch is fully over.
    Closed { launch_id: i64 },
    /// The open was rejected: do not open, and do not fall back to a browser.
    Rejected {
        chat_id: i64,
        bot_user_id: i64,
        reason: RejectReason,
    },
    /// The one-time per-bot data alert must be shown before `openWebApp` is sent.
    /// The lead shows a confirmation; on accept it calls [`MiniApps::on_consent`]
    /// (which will then send the open). `url` is the redacted button URL for display.
    ConsentRequired {
        token: String,
        chat_id: i64,
        bot_user_id: i64,
        url: WebAppUrl,
    },
}

// --------------------------------------------------- tracked state structures

/// A pending, not-yet-correlated `openWebApp` request.
struct PendingOpen {
    epoch: Epoch,
    chat_id: i64,
    bot_user_id: i64,
    deadline: Instant,
    /// True when a newer open for the same `(chat, bot)` superseded this one. A
    /// superseded open whose `webAppInfo` later arrives is resolved to its launch id
    /// and closed immediately (a stale successful open must not leak).
    superseded: bool,
}

/// A queued (not yet consented) open request.
struct ConsentIntent {
    chat_id: i64,
    bot_user_id: i64,
    thread: Option<Thread>,
    reply_to: Option<i64>,
    url: WebAppUrl,
    parameters: Option<Value>,
}

/// A pending `closeWebApp` request and the deadline after which it is dropped.
struct PendingClose {
    launch_id: i64,
    deadline: Instant,
}

/// A tracked launch by signed int64 `launch_id`.
struct Launch {
    epoch: Epoch,
    chat_id: i64,
    bot_user_id: i64,
    state: LaunchState,
}

// ------------------------------------------------------------------ controller

/// The Web App lifecycle controller. The lead owns it, advances auth via
/// [`set_auth_ready`](MiniApps::set_auth_ready)/[`set_auth_not_ready`](MiniApps::set_auth_not_ready),
/// drives opens via [`request`](MiniApps::request), routes raw replies via
/// [`on_reply`](MiniApps::on_reply), forwards `updateWebAppMessageSent` via
/// [`on_update_web_app_message_sent`](MiniApps::on_update_web_app_message_sent), and
/// calls [`tick`](MiniApps::tick) each frame for bounded timeouts.
pub struct MiniApps {
    cfg: Config,
    ready: bool,
    epoch: Epoch,
    /// Bot user ids that have acknowledged the once-per-bot data alert this epoch.
    consented: HashSet<i64>,
    /// `@extra` token -> pending `openWebApp` request.
    pending_opens: HashMap<String, PendingOpen>,
    /// `@extra` token -> queued, un-consented open request.
    pending_consent: HashMap<String, ConsentIntent>,
    /// `@extra` token -> pending `closeWebApp`.
    pending_closes: HashMap<String, PendingClose>,
    /// `launch_id` -> launch state.
    launches: HashMap<i64, Launch>,
    /// Insertion order of `launches`, for bounded FIFO eviction.
    launch_order: VecDeque<i64>,
    next_token: u64,
}

impl Default for MiniApps {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl MiniApps {
    pub fn new(cfg: Config) -> Self {
        MiniApps {
            cfg,
            ready: false,
            epoch: Epoch(0),
            consented: HashSet::new(),
            pending_opens: HashMap::new(),
            pending_consent: HashMap::new(),
            pending_closes: HashMap::new(),
            launches: HashMap::new(),
            launch_order: VecDeque::new(),
            next_token: 0,
        }
    }

    // --------------------------------------------------------------- queries

    /// Whether the controller is authorized to open Web Apps (auth ready).
    #[cfg(test)]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The current auth epoch.
    #[cfg(test)]
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The number of outstanding `openWebApp` requests.
    #[cfg(test)]
    pub fn pending_open_count(&self) -> usize {
        self.pending_opens.len()
    }

    /// The number of outstanding `closeWebApp` requests.
    #[cfg(test)]
    pub fn pending_close_count(&self) -> usize {
        self.pending_closes.len()
    }

    /// The number of queued, un-consented opens.
    #[cfg(test)]
    pub fn pending_consent_count(&self) -> usize {
        self.pending_consent.len()
    }

    /// Whether `bot_user_id` has consented in the current epoch.
    #[cfg(test)]
    pub fn has_consented(&self, bot_user_id: i64) -> bool {
        self.consented.contains(&bot_user_id)
    }

    /// The launch currently active for `(chat_id, bot_user_id)` in the current epoch,
    /// if any.
    #[cfg(test)]
    pub fn active_launch(&self, chat_id: i64, bot_user_id: i64) -> Option<i64> {
        self.find_active(chat_id, bot_user_id)
    }

    /// The lifecycle state of a tracked launch, if any.
    #[cfg(test)]
    pub fn launch_state(&self, launch_id: i64) -> Option<LaunchState> {
        self.launches.get(&launch_id).map(|l| l.state)
    }

    /// Next deadline among pending opens/closes, for a bounded re-arm.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_opens
            .values()
            .map(|p| p.deadline)
            .chain(self.pending_closes.values().map(|c| c.deadline))
            .min()
    }

    // ---------------------------------------------------------- auth lifecycle

    /// Mark auth as not ready: drop all outstanding requests and consent, and stop
    /// rendering every tracked launch. Anything from a prior session is discarded.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending_opens.clear();
        self.pending_closes.clear();
        self.pending_consent.clear();
        self.consented.clear();
        let mut cmds = Vec::new();
        for &launch_id in &self.launches.keys().copied().collect::<Vec<i64>>() {
            let l = self.launches.get(&launch_id).unwrap();
            if matches!(l.state, LaunchState::Active | LaunchState::Closing) {
                cmds.push(Command::CloseRequested { launch_id });
            }
        }
        self.launches.clear();
        self.launch_order.clear();
        cmds
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior state is discarded —
    /// so no stale request, token, launch or consent can ever leak — and, per the
    /// once-per-bot data alert, consent is reset so a fresh session prompts again.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending_opens.clear();
        self.pending_closes.clear();
        self.pending_consent.clear();
        self.consented.clear();
        let mut cmds = Vec::new();
        for &launch_id in &self.launches.keys().copied().collect::<Vec<i64>>() {
            let l = self.launches.get(&launch_id).unwrap();
            if matches!(l.state, LaunchState::Active | LaunchState::Closing) {
                cmds.push(Command::CloseRequested { launch_id });
            }
        }
        self.launches.clear();
        self.launch_order.clear();
        cmds
    }

    // ------------------------------------------------------------- open request

    /// Request an open for an approved inline Web App button.
    ///
    /// * If the bot has not yet consented this epoch, this queues the open and returns
    ///   [`Command::ConsentRequired`] (no `openWebApp` is sent until
    ///   [`on_consent`](MiniApps::on_consent)).
    /// * If the bot has consented, it supersedes any outstanding/active launch for the
    ///   same `(chat, bot)` and emits the correlated `openWebApp`.
    /// * A non-HTTPS/unparseable button URL never reaches TDLib: it returns a single
    ///   [`Command::Rejected`] (no browser fallback).
    pub fn request(&mut self, req: OpenRequest) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let url = match validate_launch_url(&req.url) {
            Ok(url) => url,
            Err(e) => {
                return vec![Command::Rejected {
                    chat_id: req.chat_id,
                    bot_user_id: req.bot_user_id,
                    reason: RejectReason::Url(e),
                }];
            }
        };
        let ctx = OpenCtx {
            chat_id: req.chat_id,
            bot_user_id: req.bot_user_id,
            thread: req.thread,
            reply_to: req.reply_to,
            url,
            parameters: req.open_parameters,
        };
        if self.consented.contains(&req.bot_user_id) {
            self.spawn_open(ctx)
        } else {
            self.queue_consent(ctx)
        }
    }

    /// The user accepted the once-per-bot data alert for the consent identified by
    /// `token` (returned in [`Command::ConsentRequired`]). Marks the bot consented for
    /// the epoch, but opens only the exact launch the user accepted.
    pub fn on_consent(&mut self, token: &str) -> Vec<Command> {
        let Some(intent) = self.pending_consent.remove(token) else {
            return Vec::new();
        };
        let bot = intent.bot_user_id;
        self.consented.insert(bot);
        self.pending_consent
            .retain(|_, pending| pending.bot_user_id != bot);
        self.spawn_open(OpenCtx {
            chat_id: intent.chat_id,
            bot_user_id: intent.bot_user_id,
            thread: intent.thread,
            reply_to: intent.reply_to,
            url: intent.url,
            parameters: intent.parameters,
        })
    }

    /// The user dismissed the once-per-bot data alert for `token`: drop that queued
    /// open (nothing is sent).
    pub fn on_decline(&mut self, token: &str) -> Vec<Command> {
        self.pending_consent.remove(token);
        Vec::new()
    }

    /// Retire launches for a chat as soon as its view changes. A pending open
    /// remains correlated so a successful late reply can be closed, not shown.
    pub fn leave_chat(&mut self, chat_id: i64) -> Vec<Command> {
        self.pending_consent
            .retain(|_, intent| intent.chat_id != chat_id);
        for open in self.pending_opens.values_mut() {
            if open.chat_id == chat_id {
                open.superseded = true;
            }
        }
        let launches: Vec<_> = self
            .launches
            .iter()
            .filter(|(_, launch)| launch.chat_id == chat_id && launch.state == LaunchState::Active)
            .map(|(&launch_id, _)| launch_id)
            .collect();
        launches
            .into_iter()
            .flat_map(|launch_id| self.close_launch_id(launch_id))
            .collect()
    }

    // ------------------------------------------------------- close / message sent

    /// The user closed the Web App view. Issues a correlated `closeWebApp` for an
    /// active launch in the current epoch. No-op if the launch is already closing or
    /// belongs to a previous epoch.
    pub fn close(&mut self, launch_id: i64) -> Vec<Command> {
        let Some(l) = self.launches.get(&launch_id) else {
            return Vec::new();
        };
        if l.epoch != self.epoch {
            return Vec::new();
        }
        if matches!(l.state, LaunchState::Active) {
            self.close_launch_id(launch_id)
        } else {
            Vec::new()
        }
    }

    /// Handle `updateWebAppMessageSent`: the app sent a message, so it must be closed.
    /// Only applied for a launch currently Active under the current epoch.
    pub fn on_update_web_app_message_sent(&mut self, launch_id: i64) -> Vec<Command> {
        let Some(l) = self.launches.get(&launch_id) else {
            return Vec::new();
        };
        if l.epoch != self.epoch {
            return Vec::new();
        }
        if matches!(l.state, LaunchState::Active) {
            self.close_launch_id(launch_id)
        } else {
            Vec::new()
        }
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply.
    ///
    /// * A reply whose `@extra` matches an outstanding open or close is applied exactly.
    /// * A reply carrying one of **this** module's own `@extra` tokens that is no longer
    ///   pending (the epoch advanced, or the pending cap evicted it) but is a
    ///   *successful* `webAppInfo` is treated as a stale successful open and closed, so a
    ///   launch that TDLib opened after we stopped tracking it can never leak.
    /// * Foreign replies (other `@extra` prefixes or unrecognized shapes) are ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        if v["@type"] == "updateWebAppMessageSent" {
            return v["web_app_launch_id"]
                .as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .map_or_else(Vec::new, |id| self.on_update_web_app_message_sent(id));
        }
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if self.pending_opens.contains_key(extra) {
            return self.resolve_open(extra, &v);
        }
        if let Some(pending) = self.pending_closes.remove(extra) {
            return self.resolve_close(pending.launch_id);
        }
        if is_mini_app_extra(extra) && v.get("@type").and_then(Value::as_str) == Some("webAppInfo")
        {
            // A stale successful open: our token, not pending, and it opened a launch we
            // no longer track (epoch advanced or the pending cap evicted it). Close it so
            // the launch cannot leak. A duplicate reply for a *known* launch is ignored.
            if let Some(info) = parse_web_app_info(&v)
                && !self.launches.contains_key(&info.launch_id)
            {
                return self.close_launch_id(info.launch_id);
            }
        }
        Vec::new()
    }

    /// Advance the clock and enforce correlated deadlines.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();

        let overdue_opens: Vec<String> = self
            .pending_opens
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_opens {
            if let Some(p) = self.pending_opens.remove(&token) {
                cmds.push(Command::Rejected {
                    chat_id: p.chat_id,
                    bot_user_id: p.bot_user_id,
                    reason: RejectReason::Timeout,
                });
            }
        }

        let overdue_closes: Vec<String> = self
            .pending_closes
            .iter()
            .filter(|(_, c)| c.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue_closes {
            if let Some(c) = self.pending_closes.remove(&token) {
                if let Some(l) = self.launches.get_mut(&c.launch_id) {
                    l.state = LaunchState::Closed;
                }
                cmds.push(Command::Closed {
                    launch_id: c.launch_id,
                });
            }
        }

        cmds
    }

    // -------------------------------------------------------------- internals

    /// Build and record a correlated `openWebApp` request for `ctx`, superseding any
    /// outstanding/active launch for the same `(chat, bot)`.
    fn spawn_open(&mut self, ctx: OpenCtx) -> Vec<Command> {
        let (chat, bot) = (ctx.chat_id, ctx.bot_user_id);
        let mut cmds = Vec::new();

        // Supersede an existing active launch for the same (chat, bot): it must close.
        if let Some(old) = self.find_active(chat, bot) {
            cmds.extend(self.close_launch_id(old));
        }

        // Any older pending open for the same (chat, bot) is now superseded: if its
        // reply later yields a launch id, that launch must be closed immediately.
        for pending in self.pending_opens.values_mut() {
            if pending.chat_id == chat && pending.bot_user_id == bot {
                pending.superseded = true;
            }
        }

        // Bounded pending opens.
        if self.pending_opens.len() >= self.cfg.max_pending_opens
            && let Some(oldest) = self
                .pending_opens
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(k, _)| k.clone())
        {
            self.pending_opens.remove(&oldest);
        }

        let token = self.fresh_token();
        let url_for_open = ctx.url.as_url().to_string();
        let deadline = Instant::now() + self.cfg.open_timeout;
        self.pending_opens.insert(
            token.clone(),
            PendingOpen {
                epoch: self.epoch,
                chat_id: chat,
                bot_user_id: bot,
                deadline,
                superseded: false,
            },
        );
        cmds.push(Command::Send(open_web_app_json(
            chat,
            bot,
            &url_for_open,
            ctx.thread,
            ctx.reply_to,
            &token,
            ctx.parameters.as_ref(),
        )));
        cmds
    }

    /// Queue a consent-gated open and report that the once-per-bot alert is required.
    fn queue_consent(&mut self, ctx: OpenCtx) -> Vec<Command> {
        if self.pending_consent.len() >= self.cfg.max_pending_consent
            && let Some(oldest) = self.pending_consent.keys().next().cloned()
        {
            self.pending_consent.remove(&oldest);
        }
        let token = self.fresh_token();
        let intent = ConsentIntent {
            chat_id: ctx.chat_id,
            bot_user_id: ctx.bot_user_id,
            thread: ctx.thread,
            reply_to: ctx.reply_to,
            url: ctx.url.clone(),
            parameters: ctx.parameters.clone(),
        };
        self.pending_consent.insert(token.clone(), intent);
        vec![Command::ConsentRequired {
            token,
            chat_id: ctx.chat_id,
            bot_user_id: ctx.bot_user_id,
            url: ctx.url,
        }]
    }

    /// Issue a correlated `closeWebApp` for `launch_id` (Active only is enforced by the
    /// caller; this helper also handles an untracked `launch_id` from a stale/superseded
    /// open, which is resolved to a launch and closed).
    fn close_launch_id(&mut self, launch_id: i64) -> Vec<Command> {
        if self
            .pending_closes
            .values()
            .any(|close| close.launch_id == launch_id)
        {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = PendingClose {
            launch_id,
            deadline: Instant::now() + self.cfg.close_timeout,
        };
        if self.pending_closes.len() >= self.cfg.max_pending_closes
            && let Some(oldest) = self
                .pending_closes
                .iter()
                .min_by_key(|(_, c)| c.deadline)
                .map(|(k, _)| k.clone())
        {
            self.pending_closes.remove(&oldest);
        }
        self.pending_closes.insert(token.clone(), pending);
        if let Some(l) = self.launches.get_mut(&launch_id)
            && matches!(l.state, LaunchState::Active)
        {
            l.state = LaunchState::Closing;
        }
        vec![
            Command::CloseRequested { launch_id },
            Command::Send(close_web_app_json(launch_id, &token)),
        ]
    }

    fn resolve_open(&mut self, extra: &str, v: &Value) -> Vec<Command> {
        let Some(pending) = self.pending_opens.remove(extra) else {
            return Vec::new();
        };
        if pending.epoch != self.epoch || pending.deadline <= Instant::now() {
            // Stale epoch: if the reply beat us to a launch id, close it so it cannot
            // leak; otherwise nothing.
            if let Some(info) = parse_web_app_info(v) {
                self.close_launch_id(info.launch_id)
            } else {
                Vec::new()
            }
        } else {
            self.resolve_open_current(pending, v)
        }
    }

    fn resolve_open_current(&mut self, pending: PendingOpen, v: &Value) -> Vec<Command> {
        let kind = v.get("@type").and_then(Value::as_str).unwrap_or("");
        if kind == "error" {
            let code = v
                .get("code")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok())
                .unwrap_or(-1);
            let message = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return vec![Command::Rejected {
                chat_id: pending.chat_id,
                bot_user_id: pending.bot_user_id,
                reason: RejectReason::Error { code, message },
            }];
        }
        let Some(info) = parse_web_app_info(v) else {
            return vec![Command::Rejected {
                chat_id: pending.chat_id,
                bot_user_id: pending.bot_user_id,
                reason: RejectReason::Malformed("unrecognized openWebApp reply".to_string()),
            }];
        };
        if pending.superseded {
            // A stale successful open: it DID succeed (got a launch id), but it is no
            // longer wanted (a newer open superseded it), so it must be closed.
            return self.close_launch_id(info.launch_id);
        }
        let (chat, bot) = (pending.chat_id, pending.bot_user_id);
        let validated = validate_launch_url(&info.url).ok();
        self.insert_launch(
            info.launch_id,
            Launch {
                epoch: pending.epoch,
                chat_id: chat,
                bot_user_id: bot,
                state: LaunchState::Active,
            },
        );
        vec![Command::Opened {
            launch_id: info.launch_id,
            url: validated,
            require_same_origin: info.require_same_origin,
            chat_id: chat,
            bot_user_id: bot,
        }]
    }

    fn resolve_close(&mut self, launch_id: i64) -> Vec<Command> {
        if let Some(l) = self.launches.get_mut(&launch_id) {
            l.state = LaunchState::Closed;
        }
        vec![Command::Closed { launch_id }]
    }

    /// Insert a launch, evicting closed launches (then the oldest) if the cap is hit.
    fn insert_launch(&mut self, launch_id: i64, launch: Launch) {
        self.launches.insert(launch_id, launch);
        self.launch_order.push_back(launch_id);
        while self.launches.len() > self.cfg.max_launches {
            self.evict_launch();
        }
    }

    fn evict_launch(&mut self) {
        // Prefer evicting a closed launch; otherwise the oldest by insertion order.
        let target = self
            .launch_order
            .iter()
            .copied()
            .find(|id| {
                self.launches
                    .get(id)
                    .is_some_and(|l| l.state == LaunchState::Closed)
            })
            .or_else(|| self.launch_order.front().copied());
        if let Some(id) = target {
            self.launches.remove(&id);
        }
        self.launch_order
            .retain(|id| self.launches.contains_key(id));
    }

    fn find_active(&self, chat_id: i64, bot_user_id: i64) -> Option<i64> {
        self.launches.iter().find_map(|(id, l)| {
            (l.epoch == self.epoch
                && l.chat_id == chat_id
                && l.bot_user_id == bot_user_id
                && l.state == LaunchState::Active)
                .then_some(*id)
        })
    }

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

/// The internal, already-validated context for an open.
struct OpenCtx {
    chat_id: i64,
    bot_user_id: i64,
    thread: Option<Thread>,
    reply_to: Option<i64>,
    url: WebAppUrl,
    parameters: Option<Value>,
}

// --------------------------------------------------- json value small helpers

/// Accepts an integer either as a JSON number or as a JSON string, as TDLib may emit
/// either for int64/int53 fields.
fn val_i64(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> MiniApps {
        MiniApps::new(Config::default())
    }

    fn ready(c: &mut MiniApps) {
        c.set_auth_ready();
    }

    fn open_req(chat: i64, bot: i64, url: &str) -> OpenRequest {
        OpenRequest {
            chat_id: chat,
            bot_user_id: bot,
            url: url.to_string(),
            thread: None,
            reply_to: None,
            open_parameters: None,
        }
    }

    /// Drive an open that skips the consent prompt by consenting first, returning the
    /// `@extra` token that must be used to correlate the `openWebApp` reply.
    fn open_ready(c: &mut MiniApps, chat: i64, bot: i64, url: &str) -> String {
        let cmds = c.request(open_req(chat, bot, url));
        // Pre-consent so the open is sent directly; the consent path returns the open Send.
        let sends = if let [Command::ConsentRequired { token, .. }] = &cmds[..] {
            c.on_consent(token)
        } else {
            cmds
        };
        let send = sends
            .iter()
            .find(|cmd| matches!(cmd, Command::Send(_)))
            .expect("open must be sent");
        extra_of(send).expect("open must be correlated")
    }

    fn extra_of(cmd: &Command) -> Option<String> {
        match cmd {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).ok()?;
                v.get("@extra").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    fn web_app_info(extra: &str, launch_id: i64, url: &str) -> String {
        json!({
            "@type": "webAppInfo",
            "@extra": extra,
            "launch_id": launch_id,
            "url": {"@type": "webAppUrl", "url": url, "require_same_origin": true},
        })
        .to_string()
    }

    fn ok_reply(extra: &str) -> String {
        json!({"@type": "ok", "@extra": extra}).to_string()
    }

    #[test]
    fn https_only_launch_urls_are_accepted() {
        let ok = validate_launch_url("https://bot.example/app").unwrap();
        assert_eq!(ok.origin(), "https://bot.example");
        assert_eq!(ok.as_url(), "https://bot.example/app");
        assert!(!ok.has_query() && !ok.has_fragment());

        let with_query = validate_launch_url("https://bot.example/app?x=1").unwrap();
        assert!(with_query.has_query());
        assert_eq!(with_query.origin(), "https://bot.example");

        assert_eq!(
            validate_launch_url("http://bot.example/app"),
            Err(UrlError::NotHttps)
        );
        assert_eq!(validate_launch_url("not a url"), Err(UrlError::Unparseable));
        assert_eq!(validate_launch_url("https://"), Err(UrlError::Unparseable));
    }

    #[test]
    fn url_debug_and_display_never_leak_query_or_fragment() {
        let url =
            validate_launch_url("https://bot.example/app?sig=0&tgWebAppData=H%3Dzz#init").unwrap();
        // Origin is safe; as_url() carries the secret for actually loading it.
        assert_eq!(url.origin(), "https://bot.example");
        assert!(url.as_url().contains("tgWebAppData"));
        // Neither Debug nor Display reveals the secret.
        assert!(!format!("{url:?}").contains("tgWebAppData"));
        assert!(!format!("{url:?}").contains("%3Dzz"));
        assert!(!format!("{url}").contains("tgWebAppData"));
        // And a command that carries it redacts too.
        let cmd = Command::Opened {
            launch_id: 1,
            url: Some(url.clone()),
            require_same_origin: true,
            chat_id: 1,
            bot_user_id: 2,
        };
        assert!(!format!("{cmd:?}").contains("tgWebAppData"));
    }

    #[test]
    fn open_web_app_json_encodes_exact_thread_and_reply() {
        // No thread / no reply -> null.
        let no_thread = open_web_app_json(10, 20, "https://b.example", None, None, "tok", None);
        let v: Value = serde_json::from_str(&no_thread).unwrap();
        assert_eq!(v["@type"], "openWebApp");
        assert_eq!(v["@extra"], "tok");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["bot_user_id"], 20);
        assert_eq!(v["url"], "https://b.example");
        assert!(v["topic_id"].is_null());
        assert!(v["reply_to"].is_null());
        assert!(v["parameters"].is_null());

        // Forum thread + reply message.
        let with = open_web_app_json(
            10,
            20,
            "https://b.example",
            Some(Thread::Forum(7)),
            Some(99),
            "tok",
            None,
        );
        let v: Value = serde_json::from_str(&with).unwrap();
        assert_eq!(v["topic_id"]["@type"], "messageTopicForum");
        assert_eq!(v["topic_id"]["forum_topic_id"], 7);
        assert_eq!(v["reply_to"]["@type"], "inputMessageReplyToMessage");
        assert_eq!(v["reply_to"]["message_id"], 99);
    }

    #[test]
    fn open_web_app_json_encodes_message_thread_and_omits_extra_when_empty() {
        // Generic message thread id (int53) is encoded with its own @type.
        let v_json = open_web_app_json(
            1,
            2,
            "https://b.example",
            Some(Thread::Message(5566778899i64)),
            None,
            "",
            None,
        );
        let v: Value = serde_json::from_str(&v_json).unwrap();
        assert_eq!(v["topic_id"]["@type"], "messageTopicThread");
        assert_eq!(v["topic_id"]["message_thread_id"], 5566778899i64);
        assert!(v.get("@extra").is_none(), "empty token must omit @extra");
    }

    #[test]
    fn close_web_app_json_is_correlated_and_uses_signed_launch_id() {
        // A signed int64 launch id round-trips as a JSON number.
        let v_json = close_web_app_json(-7, "close-tok");
        let v: Value = serde_json::from_str(&v_json).unwrap();
        assert_eq!(v["@type"], "closeWebApp");
        assert_eq!(v["@extra"], "close-tok");
        assert_eq!(v["web_app_launch_id"], "-7");
        // Empty token omits @extra.
        let v_json = close_web_app_json(5, "");
        let v: Value = serde_json::from_str(&v_json).unwrap();
        assert!(v.get("@extra").is_none());
    }

    #[test]
    fn close_request_for_already_closed_launch_is_a_noop() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        c.on_reply(&web_app_info(&extra, 300, "https://b.example/app"));

        // Close and ack.
        let close_cmds = c.close(300);
        let close_extra = close_cmds
            .iter()
            .find_map(extra_of)
            .expect("close must be correlated");
        c.on_reply(&ok_reply(&close_extra));
        assert_eq!(c.launch_state(300), Some(LaunchState::Closed));

        // A second close for an already-closed launch is a no-op.
        assert!(c.close(300).is_empty());
        // And an unknown launch id is a no-op.
        assert!(c.close(12345).is_empty());
    }

    #[test]
    fn open_requires_explicit_consent_per_bot() {
        let mut c = controller();
        ready(&mut c);

        // First open of a bot: only ConsentRequired, no Send.
        let cmds = c.request(open_req(1, 42, "https://b.example"));
        assert!(matches!(&cmds[..], [Command::ConsentRequired { .. }]));
        assert!(c.pending_consent_count() == 1);
        assert!(c.pending_open_count() == 0);

        // Consent triggers the open.
        let token = match &cmds[0] {
            Command::ConsentRequired { token, .. } => token.clone(),
            other => panic!("expected ConsentRequired, got {other:?}"),
        };
        let other_chat = c.request(open_req(2, 42, "https://b.example/other-chat"));
        let [Command::ConsentRequired { token: other, .. }] = &other_chat[..] else {
            panic!("second launch must still ask for consent");
        };
        let out = c.on_consent(&token);
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("openWebApp")))
        );
        assert!(c.pending_open_count() == 1);
        assert!(c.on_consent(other).is_empty());
        assert!(
            out.iter()
                .all(|cmd| !matches!(cmd, Command::Send(json) if json.contains("other-chat")))
        );

        // Second open of the same bot: no consent prompt, direct open.
        let cmds2 = c.request(open_req(1, 42, "https://b.example/2"));
        assert!(
            cmds2
                .iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("openWebApp")))
        );
        assert!(
            !cmds2
                .iter()
                .any(|cmd| matches!(cmd, Command::ConsentRequired { .. }))
        );

        // A different bot must prompt again.
        let cmds3 = c.request(open_req(1, 7, "https://b2.example"));
        assert!(matches!(&cmds3[..], [Command::ConsentRequired { .. }]));
    }

    #[test]
    fn decline_drops_queued_open_without_sending() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.request(open_req(1, 42, "https://b.example"));
        let token = match &cmds[0] {
            Command::ConsentRequired { token, .. } => token.clone(),
            other => panic!("expected ConsentRequired, got {other:?}"),
        };
        assert!(c.on_decline(&token).is_empty());
        assert!(c.pending_consent_count() == 0);
        assert!(c.pending_open_count() == 0);
        assert!(!c.has_consented(42));
    }

    #[test]
    fn leaving_chat_closes_late_launch_without_interrupting_another_chat() {
        let mut c = controller();
        ready(&mut c);
        let stale = open_ready(&mut c, 1, 42, "https://b.example");
        let current = open_ready(&mut c, 2, 42, "https://b.example");
        assert!(c.leave_chat(1).is_empty());
        let late = web_app_info(&stale, 100, "https://b.example");
        assert!(matches!(
            c.on_reply(&late).as_slice(),
            [Command::CloseRequested { launch_id: 100 }, Command::Send(_)]
        ));
        assert!(c.on_reply(&late).is_empty());
        assert!(matches!(
            c.on_reply(&web_app_info(&current, 200, "https://b.example"))
                .as_slice(),
            [Command::Opened { launch_id: 200, .. }]
        ));
    }

    #[test]
    fn open_reply_applies_only_for_exact_token_and_epoch() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");

        // Wrong token: ignored, still pending.
        assert!(
            c.on_reply(&web_app_info("other-token", 100, "https://b.example"))
                .is_empty()
        );
        assert!(c.pending_open_count() == 1);
        assert!(c.active_launch(1, 42).is_none());

        // Correct token: opened.
        let out = c.on_reply(&web_app_info(&extra, 100, "https://b.example/app"));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Opened { launch_id: 100, .. }))
        );
        assert_eq!(c.active_launch(1, 42), Some(100));
        assert_eq!(c.launch_state(100), Some(LaunchState::Active));

        // A duplicate reply for the same (already-known) launch is ignored; the token is
        // consumed, so the tracked launch is never re-applied or spuriously closed.
        assert!(
            c.on_reply(&web_app_info(&extra, 100, "https://b.example"))
                .is_empty()
        );
        assert_eq!(c.active_launch(1, 42), Some(100));
    }

    #[test]
    fn stale_epoch_successful_open_is_closed() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");

        // Epoch advances and drops all pending state.
        c.set_auth_not_ready();
        ready(&mut c);

        // A stale-epoch successful open resolved to a launch id: it is closed, so it
        // cannot leak an open web app.
        let out = c.on_reply(&web_app_info(&extra, 555, "https://b.example/app"));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 555 }))
        );
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("closeWebApp")))
        );
        assert_eq!(
            c.launch_state(555),
            None,
            "untracked stale launch is not stored"
        );
        assert_eq!(c.pending_close_count(), 1);
    }

    #[test]
    fn superseded_successful_open_is_closed_not_opened() {
        let mut c = controller();
        ready(&mut c);

        // Open #1 (superseded before its reply arrives).
        let extra1 = open_ready(&mut c, 1, 42, "https://b.example/one");

        // Open #2 for the same (chat, bot): supersedes #1.
        let cmds2 = c.request(open_req(1, 42, "https://b.example/two"));
        assert!(
            cmds2
                .iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("openWebApp")))
        );

        // Reply for #1 arrives late -> it succeeded but is stale -> must close, not open.
        let out = c.on_reply(&web_app_info(&extra1, 1000, "https://b.example/one"));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 1000 }))
        );
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("closeWebApp")))
        );
        assert!(!out.iter().any(|cmd| matches!(cmd, Command::Opened { .. })));
        assert_eq!(c.launch_state(1000), None);
    }

    #[test]
    fn opening_again_closes_the_previous_active_launch() {
        let mut c = controller();
        ready(&mut c);

        let extra1 = open_ready(&mut c, 1, 42, "https://b.example/one");
        c.on_reply(&web_app_info(&extra1, 200, "https://b.example/one"));
        assert_eq!(c.active_launch(1, 42), Some(200));

        // A second open supersedes: the active launch 200 must close.
        let cmds2 = c.request(open_req(1, 42, "https://b.example/two"));
        assert!(
            cmds2
                .iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 200 }))
        );
        assert!(
            cmds2
                .iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("closeWebApp")))
        );
        assert_eq!(c.launch_state(200), Some(LaunchState::Closing));
    }

    #[test]
    fn close_web_app_is_correlated_ok_to_closed() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        c.on_reply(&web_app_info(&extra, 300, "https://b.example/app"));
        assert_eq!(c.launch_state(300), Some(LaunchState::Active));

        // User closes.
        let cmds = c.close(300);
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 300 }))
        );
        let close_extra = cmds
            .iter()
            .find_map(extra_of)
            .expect("close must be correlated");
        assert_eq!(c.launch_state(300), Some(LaunchState::Closing));

        // Correlated ok -> Closed.
        let out = c.on_reply(&ok_reply(&close_extra));
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Closed { launch_id: 300 }))
        );
        assert_eq!(c.launch_state(300), Some(LaunchState::Closed));
        assert!(c.active_launch(1, 42).is_none());
    }

    #[test]
    fn update_web_app_message_sent_closes_active_launch() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        c.on_reply(&web_app_info(&extra, 400, "https://b.example/app"));

        let cmds = c.on_update_web_app_message_sent(400);
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 400 }))
        );
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("closeWebApp")))
        );
        assert_eq!(c.launch_state(400), Some(LaunchState::Closing));

        // A redundant update is a no-op.
        assert!(c.on_update_web_app_message_sent(400).is_empty());
        // An unknown launch id is ignored.
        assert!(c.on_update_web_app_message_sent(9999).is_empty());
    }

    #[test]
    fn stale_epoch_close_or_update_is_ignored() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        c.on_reply(&web_app_info(&extra, 500, "https://b.example/app"));

        // Epoch advances; the launch belongs to the previous epoch.
        c.set_auth_not_ready();
        ready(&mut c);
        assert_eq!(c.launch_state(500), None);
        assert!(c.close(500).is_empty());
        assert!(c.on_update_web_app_message_sent(500).is_empty());
    }

    #[test]
    fn invalid_reply_or_button_url_rejected_without_browser_fallback() {
        let mut c = controller();
        ready(&mut c);

        // Button URL not https -> Rejected, no Send.
        let cmds = c.request(open_req(1, 42, "http://b.example"));
        assert!(matches!(
            &cmds[..],
            [Command::Rejected {
                reason: RejectReason::Url(UrlError::NotHttps),
                ..
            }]
        ));
        assert!(c.pending_open_count() == 0);

        // A reply that is not webAppInfo -> Rejected (Malformed).
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        let out = c.on_reply(&json!({"@type": "someOtherObject", "@extra": extra}).to_string());
        assert!(matches!(&out[..], [Command::Rejected { .. }]));
    }

    #[test]
    fn rejects_ambiguous_or_credentialed_launch_urls() {
        assert_eq!(
            validate_launch_url("https://login:secret@bot.example/app"),
            Err(UrlError::Credentials)
        );
        for url in [
            "https:bot.example",
            "https:///bot.example",
            "https://bot.example\\redirect",
            "https://bot.example/\nembedded",
        ] {
            assert_eq!(validate_launch_url(url), Err(UrlError::Unparseable));
        }
    }

    #[test]
    fn runtime_policy_compares_origin_including_port() {
        let launch = validate_launch_url("https://bot.example/start#signed-data").unwrap();
        assert!(launch.permits_origin_of("https://BOT.example:443/next"));
        for candidate in [
            "https://bot.example:444/next",
            "https://bot.example.other/next",
            "https://bot.example@other.example/next",
            "http://bot.example/next",
            "data:text/html,untrusted",
        ] {
            assert!(!launch.permits_origin_of(candidate));
        }
    }

    #[test]
    fn reply_url_not_launchable_still_registers_launch_but_url_none() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        // TDLib replies with a webAppInfo whose URL is http (bad) but a launch id.
        let out = c.on_reply(&web_app_info(&extra, 700, "http://bad.example"));
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Opened {
                launch_id: 700,
                url: None,
                ..
            }
        )));
        // The launch is still tracked so it can be closed.
        assert_eq!(c.launch_state(700), Some(LaunchState::Active));
    }

    #[test]
    fn set_auth_not_ready_emits_close_requested_for_active() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        c.on_reply(&web_app_info(&extra, 800, "https://b.example/app"));

        let cmds = c.set_auth_not_ready();
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 800 }))
        );
        assert!(c.launches.is_empty());
        assert!(!c.is_ready());
    }

    #[test]
    fn epoch_advances_and_clears_consent_on_auth_ready() {
        let mut c = controller();
        let e0 = c.epoch();
        c.set_auth_ready();
        assert!(c.is_ready());
        assert!(c.epoch() != e0);
        assert!(!c.has_consented(42));
    }

    #[test]
    fn request_is_noop_when_not_ready() {
        let mut c = controller();
        assert!(c.request(open_req(1, 42, "https://b.example")).is_empty());
    }

    #[test]
    fn open_error_reply_surfaces_reject() {
        let mut c = controller();
        ready(&mut c);
        let extra = open_ready(&mut c, 1, 42, "https://b.example");
        let out = c.on_reply(
            &json!({"@type":"error","@extra": extra, "code": 403, "message": "bot restricted"})
                .to_string(),
        );
        assert!(matches!(
            &out[..],
            [Command::Rejected {
                reason: RejectReason::Error { code: 403, .. },
                ..
            }]
        ));
    }

    #[test]
    fn tick_times_out_correlated_requests() {
        let mut c = controller();
        ready(&mut c);
        let now = Instant::now();
        let extra = open_ready(&mut c, 1, 42, "https://b.example");

        // Not yet overdue: nothing.
        assert!(c.tick(now).is_empty());
        // Overdue after the configured timeout: reject the open.
        let out = c.tick(now + c.cfg.open_timeout + Duration::from_secs(1));
        assert!(out.iter().any(|cmd| matches!(
            cmd,
            Command::Rejected {
                reason: RejectReason::Timeout,
                ..
            }
        )));
        assert!(c.pending_open_count() == 0);
        // A late (untracked) successful open for the timed-out token is still closed so
        // the launch cannot leak.
        let late = c.on_reply(&web_app_info(&extra, 900, "https://b.example"));
        assert!(
            late.iter()
                .any(|cmd| matches!(cmd, Command::CloseRequested { launch_id: 900 }))
        );
        assert!(
            late.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("closeWebApp")))
        );
    }
}
