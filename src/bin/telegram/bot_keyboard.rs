#![allow(dead_code)]
// Standalone handoff API for the lead's wiring; the binary crate does not consume
// it yet (same pattern as mini_apps.rs / sponsored.rs).

//! Typed, bounded protocol for **bot keyboards**: ordinary reply text keyboards and
//! inline callback/URL buttons, with exact chat/message binding and unique request
//! correlation.
//!
//! This module owns only the bot-keyboard slice of the app. It never touches the
//! session, parse dispatch, or any other shared file. The lead extracts the
//! `reply_markup` field (or the raw `update`/`message` object) from a TDLib event,
//! routes it in via [`BotKeyboard::on_message_reply_markup`], drives button presses
//! via [`BotKeyboard::press_reply_text`] / [`BotKeyboard::press_inline`], forwards
//! any raw reply through [`BotKeyboard::on_reply`], and calls
//! [`BotKeyboard::tick`] each frame for the bounded timeout. Everything the lead
//! must *do* is returned as a [`Command`]; nothing here sends or renders.
//!
//! # What is modelled
//!
//! * **Ordinary reply text keyboard** — `replyMarkupShowKeyboard`. An active
//!   keyboard is tracked **per chat** and bound to the exact `message_id` that
//!   carried it, so a later press resolves against that exact message and a
//!   one-time keyboard is dismissed with `deleteChatReplyMarkup(chat_id,
//!   message_id)` using that exact id. `replyMarkupRemoveKeyboard` /
//!   `replyMarkupForceReply` only clear the active keyboard here.
//! * **Inline callback buttons** — `replyMarkupInlineKeyboard` with
//!   `inlineKeyboardButtonTypeCallback`. Pressing one issues a correlated
//!   `getCallbackQueryAnswer(chat_id, message_id, payload)` and records the exact
//!   `(chat_id, message_id)` plus a unique `@extra` token; the answer is applied
//!   only for the matching token and current auth epoch.
//! * **Safe HTTPS URL buttons** — `inlineKeyboardButtonTypeUrl` and a callback
//!   answer's `url` are validated as strict-HTTPS before they are ever opened.
//!   Nothing falls back to a browser for a non-HTTPS URL; it is rejected with a
//!   reason instead.
//! * **Sanitized callback answer** — the bot's `callbackQueryAnswer.text` is
//!   sanitized (control chars stripped, trimmed, length-capped) before the lead
//!   shows it, and the `url` is re-validated; a non-launchable URL is simply not
//!   opened (carried as `None`).
//! * **Unsupported intents are noted, not dispatched** — any button type or
//!   markup type this module does not act on (Web App, login URL, switch-inline,
//!   buy, game, user, copy-text, disabled, request-phone/location/poll/users/
//!   chat/managed-bot, …) produces [`Command::Unsupported`] naming the type, so
//!   the lead can pass it along (e.g. a Web App → `mini_apps`) without this module
//!   guessing.
//!
//! # Trust / correctness contract
//!
//! * **Exact binding, unique correlation** — every `getCallbackQueryAnswer` is
//!   stamped with a unique `@extra` token and recorded under its exact
//!   `(chat_id, message_id)`. A reply is applied only for the matching token and
//!   current epoch; a foreign token, a stale-epoch reply, or an unrecognized shape
//!   is discarded.
//! * **Bounded inputs** — keyboard rows/columns, button text, placeholder,
//!   callback-data bytes, and callback-answer text are all capped. Pending
//!   callbacks, tracked chat keyboards, and tracked inline markups are all bounded
//!   with FIFO eviction, so a flood of events can never grow memory.
//! * **Short timeout** — a correlated `getCallbackQueryAnswer` reply that does not
//!   arrive within [`DEFAULT_CALLBACK_TIMEOUT`] is rejected (fail closed); the
//!   lead may show a "no answer" state.
//! * **Fail closed on auth reset** — advancing to a new auth epoch drops all
//!   pending correlations and clears all tracked keyboards; nothing stale leaks.
//!
//! # Boundaries
//!
//! * The module assumes the lead has positively identified the message/update and
//!   the chat; it never re-derives eligibility.
//! * Only a *callback button* (data payload) is dispatched inline; a
//!   `inlineKeyboardButtonTypeCallbackWithPassword` is noted as `Unsupported`
//!   (TDLib prompts for the password itself) rather than guessed.
//! * No `super::*` dependency is taken. The Web App button is intentionally left
//!   to `mini_apps`; this module notes it.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! replyMarkupShowKeyboard rows:vector<vector<keyboardButton>> is_persistent:Bool
//!     resize_keyboard:Bool one_time:Bool is_personal:Bool force_reply:Bool
//!     input_field_placeholder:string = ReplyMarkup;
//! replyMarkupInlineKeyboard rows:vector<vector<inlineKeyboardButton>> force_reply:Bool = ReplyMarkup;
//! replyMarkupRemoveKeyboard is_personal:Bool = ReplyMarkup;
//! replyMarkupForceReply is_personal:Bool input_field_placeholder:string = ReplyMarkup;
//! keyboardButton text:string icon_custom_emoji_id:int64 style:ButtonStyle type:KeyboardButtonType = KeyboardButton;
//! inlineKeyboardButton text:string icon_custom_emoji_id:int64 style:ButtonStyle type:InlineKeyboardButtonType = InlineKeyboardButton;
//! inlineKeyboardButtonTypeCallback data:bytes = InlineKeyboardButtonType;
//! inlineKeyboardButtonTypeCallbackWithPassword data:bytes = InlineKeyboardButtonType;
//! inlineKeyboardButtonTypeUrl url:string = InlineKeyboardButtonType;
//! inlineKeyboardButtonTypeWebApp url:string = InlineKeyboardButtonType;
//! inlineKeyboardButtonTypeSwitchInline query:string target_chat:TargetChat = InlineKeyboardButtonType;
//! inlineKeyboardButtonTypeLoginUrl url:string id:int53 forward_text:string = InlineKeyboardButtonType;
//! callbackQueryPayloadData data:bytes = CallbackQueryPayload;
//! callbackQueryAnswer text:string show_alert:Bool url:string = CallbackQueryAnswer;
//! getCallbackQueryAnswer chat_id:int53 message_id:int53 payload:CallbackQueryPayload = CallbackQueryAnswer;
//! answerCallbackQuery callback_query_id:int64 text:string show_alert:Bool url:string cache_time:int32 = Ok;
//! deleteChatReplyMarkup chat_id:int53 message_id:int53 = Ok;
//! sendMessage chat_id:int53 topic_id:MessageTopic reply_to:InputMessageReplyTo options:messageSendOptions
//!     reply_markup:ReplyMarkup input_message_content:InputMessageContent = Message;
//! inputMessageText text:formattedText link_preview_options:linkPreviewOptions clear_draft:Bool = InputMessageContent;
//! updateNewCallbackQuery id:int64 sender_user_id:int53 chat_id:int53 message_id:int53 chat_instance:int64 payload:CallbackQueryPayload = Update;
//! updateChatReplyMarkup chat_id:int53 reply_markup_message:message = Update;
//! ```

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

// --------------------------------------------------------------------- bounds
// These are module-local safety caps. TDLib does not hard-bound most of these,
// so we truncate/ignore beyond the cap to keep every input bounded.

/// Maximum number of keyboard rows parsed/built.
pub const MAX_KEYBOARD_ROWS: usize = 12;
/// Maximum number of keyboard columns parsed/built.
pub const MAX_KEYBOARD_COLUMNS: usize = 8;
/// Maximum characters of a single button text (Telegram buttons are short).
pub const MAX_BUTTON_TEXT_CHARS: usize = 256;
/// Maximum characters of a reply-keyboard input field placeholder (schema: 0-64).
pub const MAX_PLACEHOLDER_CHARS: usize = 64;
/// Maximum characters of a sanitized callback answer (Bot API: 1-200).
pub const MAX_CALLBACK_TEXT_CHARS: usize = 200;
/// Maximum decoded bytes of callback-button data (Bot API: 64 bytes).
pub const MAX_CALLBACK_DATA_BYTES: usize = 512;
/// Maximum characters of a URL we will attempt to validate.
pub const MAX_URL_CHARS: usize = 4096;

/// Maximum tracked ordinary reply keyboards (one per chat).
pub const MAX_TRACKED_CHAT_KEYBOARDS: usize = 128;
/// Maximum tracked inline markups (bound to a specific chat/message).
pub const MAX_TRACKED_INLINE_MARKUPS: usize = 256;
/// Maximum in-flight correlated `getCallbackQueryAnswer` requests.
pub const DEFAULT_MAX_PENDING_CALLBACKS: usize = 32;
/// Short timeout after which an unanswered callback query is rejected.
pub const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(10);

/// `@extra` prefix for every request this module generates.
pub const TOKEN_PREFIX: &str = "fzkb";

pub fn is_keyboard_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|value| format!("{value:x}") == token)
    })
}

// ------------------------------------------------------------ safe HTTPS URL

/// Why a button/answer URL was rejected as not safe to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    /// The string was not a parseable absolute URL.
    Unparseable,
    /// The URL parsed but its scheme was not `https` (e.g. `http`, `tg://`).
    NotHttps,
    /// The URL parsed but had no usable host.
    NoHost,
    /// The URL exceeds the module's safety cap.
    TooLong,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::Unparseable => f.write_str("not a parseable absolute URL"),
            UrlError::NotHttps => f.write_str("scheme is not https"),
            UrlError::NoHost => f.write_str("missing host"),
            UrlError::TooLong => f.write_str("URL exceeds the safety cap"),
        }
    }
}

/// A validated strict-HTTPS URL that is safe to open.
///
/// It stores the full URL and the parsed `scheme://host[:port]` origin. Its
/// `Debug`/`Display` only ever reveal the origin (never the query/fragment), so
/// a log never leaks any init/query data a bot may have appended.
#[derive(Clone, PartialEq, Eq)]
pub struct SafeUrl {
    raw: String,
    origin: String,
    has_query: bool,
    has_fragment: bool,
}

impl SafeUrl {
    /// The parsed origin for display, e.g. `https://bot.example`.
    pub fn origin(&self) -> &str {
        &self.origin
    }
    /// The full URL to actually open.
    pub fn as_url(&self) -> &str {
        &self.raw
    }
    /// Whether the URL carried a query string.
    pub fn has_query(&self) -> bool {
        self.has_query
    }
    /// Whether the URL carried a fragment.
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

impl fmt::Debug for SafeUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SafeUrl({}{})", self.origin, self.extra())
    }
}

impl fmt::Display for SafeUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.origin, self.extra())
    }
}

/// Validate a button/answer URL against the strict safe-open rule: absolute
/// `https` scheme and a non-empty host. The origin is parsed so it can be safely
/// logged; the full URL is retained for actually opening.
pub fn validate_https_url(raw: &str) -> Result<SafeUrl, UrlError> {
    // Bounded memory: never feed an unbounded string to the parser.
    if raw.len() > MAX_URL_CHARS {
        return Err(UrlError::TooLong);
    }
    if raw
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
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(UrlError::Unparseable);
    }
    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        return Err(UrlError::NoHost);
    }
    let origin = match parsed.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    };
    Ok(SafeUrl {
        raw: raw.to_string(),
        origin,
        has_query: parsed.query().is_some(),
        has_fragment: parsed.fragment().is_some(),
    })
}

// ------------------------------------------------------------- sanitize text

/// Sanitize a bot-provided callback answer for display: strip control characters
/// (keeping newlines), trim outer whitespace, and cap the length at
/// [`MAX_CALLBACK_TEXT_CHARS`] (appending `…` when truncated). The lead may show
/// this text directly; it can never contain ANSI/terminal control garbage from an
/// unfriendly bot.
pub fn sanitize_callback_answer_text(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        let cp = ch as u32;
        // Keep printable ASCII (>=0x20), newline/CR, and any non-ASCII (emojis).
        if ch == '\n' || ch == '\r' || cp >= 0x20 {
            out.push(ch);
        }
    }
    let out = out.trim().to_string();
    if out.chars().count() > MAX_CALLBACK_TEXT_CHARS {
        let mut s: String = out
            .chars()
            .take(MAX_CALLBACK_TEXT_CHARS.saturating_sub(1))
            .collect();
        s.push('…');
        s
    } else {
        out
    }
}

// ----------------------------------------------------------------- base64

/// Standard base64 alphabet for the tagless `bytes` fields TDLib uses.
const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_decode_char(c: u8) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some((c - b'A') as u32),
        b'a'..=b'z' => Some((c - b'a' + 26) as u32),
        b'0'..=b'9' => Some((c - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(B64_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(B64_ALPHABET[(((b0 & 0b11) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[(((b1 & 0b1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(b2 & 0b111111) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strict decode of standard (padded) base64. Requires `len % 4 == 0`, a valid
/// alphabet, and `=` only as trailing padding. Returns `None` otherwise.
fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let b = input.as_bytes();
    if b.is_empty() {
        return Some(Vec::new());
    }
    if !b.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((b.len() / 4) * 3);
    for chunk in b.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        if pad > 2 {
            return None;
        }
        // `=` only at the tail.
        let mut seen_eq = false;
        for &c in chunk {
            if c == b'=' {
                seen_eq = true;
            } else if seen_eq {
                return None;
            }
        }
        let mut acc: u32 = 0;
        let mut got: usize = 0;
        for &c in chunk {
            if c == b'=' {
                break;
            }
            acc = (acc << 6) | b64_decode_char(c)?;
            got += 1;
        }
        if got + pad != 4 {
            return None;
        }
        let nbytes = got * 6 / 8;
        if nbytes == 0 {
            // e.g. a degenerate "A===" — produces no byte and is harmless.
            continue;
        }
        let full = acc << (24 - got * 6);
        for k in 0..nbytes {
            out.push(((full >> (16 - 8 * k)) & 0xff) as u8);
        }
        // Unused trailing bits must be zero (canonical encoding requirement).
        let leftover_bits = got * 6 - nbytes * 8;
        if leftover_bits > 0 {
            let mask = (0xffu32 >> (8 - leftover_bits)) as u8;
            if let Some(last) = out.last()
                && last & mask != 0
            {
                return None;
            }
        }
    }
    Some(out)
}

/// Validated, bounded callback-button data. Stored in canonical padded base64 so
/// it can be echoed verbatim to `getCallbackQueryAnswer`/`answerCallbackQuery`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackData {
    b64: String,
    len: usize,
}

impl CallbackData {
    /// Parse and validate raw base64, re-encoding canonically. Returns `None`
    /// when the data is not valid standard base64 or exceeds
    /// [`MAX_CALLBACK_DATA_BYTES`].
    pub fn new(raw: &str) -> Option<Self> {
        let bytes = b64_decode(raw)?;
        if bytes.len() > MAX_CALLBACK_DATA_BYTES {
            return None;
        }
        let len = bytes.len();
        let b64 = b64_encode(&bytes);
        Some(CallbackData { b64, len })
    }
    /// The canonical base64 to send back to TDLib.
    pub fn as_base64(&self) -> &str {
        &self.b64
    }
    /// The decoded byte length.
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

// ---------------------------------------------------------- JSON value helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn bounded_str(v: &Value, key: &str, max: usize) -> String {
    str_at(v, key)
        .map(|s| s.chars().take(max).collect())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ styles

/// Button style (`ButtonStyle`), used by both keyboard kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonStyle {
    Default,
    Primary,
    Danger,
    Success,
    Link,
}

impl ButtonStyle {
    fn from_value(v: &Value) -> Self {
        match type_str(v) {
            Some("buttonStylePrimary") => ButtonStyle::Primary,
            Some("buttonStyleDanger") => ButtonStyle::Danger,
            Some("buttonStyleSuccess") => ButtonStyle::Success,
            Some("buttonStyleLink") => ButtonStyle::Link,
            _ => ButtonStyle::Default,
        }
    }
    fn to_value(self) -> Value {
        let t = match self {
            ButtonStyle::Default => "buttonStyleDefault",
            ButtonStyle::Primary => "buttonStylePrimary",
            ButtonStyle::Danger => "buttonStyleDanger",
            ButtonStyle::Success => "buttonStyleSuccess",
            ButtonStyle::Link => "buttonStyleLink",
        };
        json!({"@type": t})
    }
}

// ------------------------------------------------- ordinary keyboard button type

/// An ordinary (non-inline) `KeyboardButtonType`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyboardButtonType {
    /// `keyboardButtonTypeText` — the text is sent when pressed.
    Text,
    /// `keyboardButtonTypeRequestPhoneNumber`.
    RequestPhoneNumber,
    /// `keyboardButtonTypeRequestLocation`.
    RequestLocation,
    /// `keyboardButtonTypeRequestPoll`.
    RequestPoll {
        force_regular: bool,
        force_quiz: bool,
    },
    /// `keyboardButtonTypeRequestUsers`.
    RequestUsers {
        id: i32,
        max_quantity: i32,
        request_name: bool,
        request_username: bool,
        request_photo: bool,
    },
    /// `keyboardButtonTypeRequestChat`.
    RequestChat { id: i32, chat_is_channel: bool },
    /// `keyboardButtonTypeRequestManagedBot`.
    RequestManagedBot { id: i32 },
    /// `keyboardButtonTypeWebApp`.
    WebApp { url: String },
    /// Any other/unknown `KeyboardButtonType`; the `@type` is retained so it can
    /// be noted, never dispatched.
    Unsupported(String),
}

impl KeyboardButtonType {
    fn from_value(v: &Value) -> Self {
        match type_str(v) {
            Some("keyboardButtonTypeText") => KeyboardButtonType::Text,
            Some("keyboardButtonTypeRequestPhoneNumber") => KeyboardButtonType::RequestPhoneNumber,
            Some("keyboardButtonTypeRequestLocation") => KeyboardButtonType::RequestLocation,
            Some("keyboardButtonTypeRequestPoll") => KeyboardButtonType::RequestPoll {
                force_regular: bool_at(v, "force_regular"),
                force_quiz: bool_at(v, "force_quiz"),
            },
            Some("keyboardButtonTypeRequestUsers") => KeyboardButtonType::RequestUsers {
                id: i64_at(v, "id")
                    .and_then(|x| i32::try_from(x).ok())
                    .unwrap_or(0),
                max_quantity: i64_at(v, "max_quantity")
                    .and_then(|x| i32::try_from(x).ok())
                    .unwrap_or(0),
                request_name: bool_at(v, "request_name"),
                request_username: bool_at(v, "request_username"),
                request_photo: bool_at(v, "request_photo"),
            },
            Some("keyboardButtonTypeRequestChat") => KeyboardButtonType::RequestChat {
                id: i64_at(v, "id")
                    .and_then(|x| i32::try_from(x).ok())
                    .unwrap_or(0),
                chat_is_channel: bool_at(v, "chat_is_channel"),
            },
            Some("keyboardButtonTypeRequestManagedBot") => KeyboardButtonType::RequestManagedBot {
                id: i64_at(v, "id")
                    .and_then(|x| i32::try_from(x).ok())
                    .unwrap_or(0),
            },
            Some("keyboardButtonTypeWebApp") => KeyboardButtonType::WebApp {
                url: bounded_str(v, "url", MAX_URL_CHARS),
            },
            Some(other) => KeyboardButtonType::Unsupported(other.to_string()),
            None => KeyboardButtonType::Unsupported(String::new()),
        }
    }
    fn to_value(&self) -> Value {
        match self {
            KeyboardButtonType::Text => json!({"@type": "keyboardButtonTypeText"}),
            KeyboardButtonType::RequestPhoneNumber => {
                json!({"@type": "keyboardButtonTypeRequestPhoneNumber"})
            }
            KeyboardButtonType::RequestLocation => {
                json!({"@type": "keyboardButtonTypeRequestLocation"})
            }
            KeyboardButtonType::RequestPoll {
                force_regular,
                force_quiz,
            } => json!({
                "@type": "keyboardButtonTypeRequestPoll",
                "force_regular": force_regular,
                "force_quiz": force_quiz,
            }),
            KeyboardButtonType::RequestUsers {
                id,
                max_quantity,
                request_name,
                request_username,
                request_photo,
            } => json!({
                "@type": "keyboardButtonTypeRequestUsers",
                "id": id,
                "max_quantity": max_quantity,
                "request_name": request_name,
                "request_username": request_username,
                "request_photo": request_photo,
            }),
            KeyboardButtonType::RequestChat {
                id,
                chat_is_channel,
            } => json!({
                "@type": "keyboardButtonTypeRequestChat",
                "id": id,
                "chat_is_channel": chat_is_channel,
            }),
            KeyboardButtonType::RequestManagedBot { id } => {
                json!({"@type": "keyboardButtonTypeRequestManagedBot", "id": id})
            }
            KeyboardButtonType::WebApp { url } => {
                json!({"@type": "keyboardButtonTypeWebApp", "url": url})
            }
            // Unsupported types are echoed by @type so the JSON stays well-formed.
            KeyboardButtonType::Unsupported(t) => json!({"@type": t}),
        }
    }
}

// --------------------------------------------------- inline keyboard button type

/// An `InlineKeyboardButtonType`.
///
/// `SwitchInline` keeps the raw `target_chat` object verbatim so an existing
/// markup can be round-tripped even though the module never dispatches it.
#[derive(Debug, Clone, PartialEq)]
pub enum InlineKeyboardButtonType {
    /// `inlineKeyboardButtonTypeCallback`.
    Callback(CallbackData),
    /// `inlineKeyboardButtonTypeCallbackWithPassword` (noted, never dispatched).
    CallbackWithPassword(CallbackData),
    /// `inlineKeyboardButtonTypeUrl`.
    Url { url: String },
    /// `inlineKeyboardButtonTypeLoginUrl`.
    LoginUrl { url: String },
    /// `inlineKeyboardButtonTypeWebApp`.
    WebApp { url: String },
    /// `inlineKeyboardButtonTypeSwitchInline`.
    SwitchInline { query: String, target_chat: Value },
    /// `inlineKeyboardButtonTypeCallbackGame`.
    CallbackGame,
    /// `inlineKeyboardButtonTypeBuy`.
    Buy,
    /// `inlineKeyboardButtonTypeUser`.
    User { user_id: i64 },
    /// `inlineKeyboardButtonTypeCopyText`.
    CopyText { text: String },
    /// `inlineKeyboardButtonTypeDisabled`.
    Disabled,
    /// Any other/unknown `InlineKeyboardButtonType`; the `@type` is retained.
    Unsupported(String),
}

impl InlineKeyboardButtonType {
    fn from_value(v: &Value) -> Self {
        let callback_data = |x: &Value| str_at(x, "data").and_then(CallbackData::new);
        match type_str(v) {
            Some("inlineKeyboardButtonTypeCallback") => {
                // Malformed/invalid data keep the button but degrade to
                // "Unsupported" so it is never silently dispatched.
                match callback_data(v) {
                    Some(d) => InlineKeyboardButtonType::Callback(d),
                    None => InlineKeyboardButtonType::Unsupported(
                        "inlineKeyboardButtonTypeCallback".to_string(),
                    ),
                }
            }
            Some("inlineKeyboardButtonTypeCallbackWithPassword") => match callback_data(v) {
                Some(d) => InlineKeyboardButtonType::CallbackWithPassword(d),
                None => InlineKeyboardButtonType::Unsupported(
                    "inlineKeyboardButtonTypeCallbackWithPassword".to_string(),
                ),
            },
            Some("inlineKeyboardButtonTypeUrl") => InlineKeyboardButtonType::Url {
                url: bounded_str(v, "url", MAX_URL_CHARS),
            },
            Some("inlineKeyboardButtonTypeLoginUrl") => InlineKeyboardButtonType::LoginUrl {
                url: bounded_str(v, "url", MAX_URL_CHARS),
            },
            Some("inlineKeyboardButtonTypeWebApp") => InlineKeyboardButtonType::WebApp {
                url: bounded_str(v, "url", MAX_URL_CHARS),
            },
            Some("inlineKeyboardButtonTypeSwitchInline") => {
                InlineKeyboardButtonType::SwitchInline {
                    query: bounded_str(v, "query", MAX_BUTTON_TEXT_CHARS),
                    // Keep the raw target_chat (Value) so the markup can round-trip.
                    target_chat: v.get("target_chat").cloned().unwrap_or(Value::Null),
                }
            }
            Some("inlineKeyboardButtonTypeCallbackGame") => InlineKeyboardButtonType::CallbackGame,
            Some("inlineKeyboardButtonTypeBuy") => InlineKeyboardButtonType::Buy,
            Some("inlineKeyboardButtonTypeUser") => InlineKeyboardButtonType::User {
                user_id: i64_at(v, "user_id").unwrap_or(0),
            },
            Some("inlineKeyboardButtonTypeCopyText") => InlineKeyboardButtonType::CopyText {
                text: bounded_str(v, "text", MAX_BUTTON_TEXT_CHARS),
            },
            Some("inlineKeyboardButtonTypeDisabled") => InlineKeyboardButtonType::Disabled,
            Some(other) => InlineKeyboardButtonType::Unsupported(other.to_string()),
            None => InlineKeyboardButtonType::Unsupported(String::new()),
        }
    }
    fn to_value(&self) -> Value {
        match self {
            InlineKeyboardButtonType::Callback(d) => json!({
                "@type": "inlineKeyboardButtonTypeCallback",
                "data": d.as_base64(),
            }),
            InlineKeyboardButtonType::CallbackWithPassword(d) => json!({
                "@type": "inlineKeyboardButtonTypeCallbackWithPassword",
                "data": d.as_base64(),
            }),
            InlineKeyboardButtonType::Url { url } => {
                json!({"@type": "inlineKeyboardButtonTypeUrl", "url": url})
            }
            InlineKeyboardButtonType::LoginUrl { url } => {
                json!({"@type": "inlineKeyboardButtonTypeLoginUrl", "url": url})
            }
            InlineKeyboardButtonType::WebApp { url } => {
                json!({"@type": "inlineKeyboardButtonTypeWebApp", "url": url})
            }
            InlineKeyboardButtonType::SwitchInline { query, target_chat } => json!({
                "@type": "inlineKeyboardButtonTypeSwitchInline",
                "query": query,
                "target_chat": target_chat,
            }),
            InlineKeyboardButtonType::CallbackGame => {
                json!({"@type": "inlineKeyboardButtonTypeCallbackGame"})
            }
            InlineKeyboardButtonType::Buy => json!({"@type": "inlineKeyboardButtonTypeBuy"}),
            InlineKeyboardButtonType::User { user_id } => {
                json!({"@type": "inlineKeyboardButtonTypeUser", "user_id": user_id})
            }
            InlineKeyboardButtonType::CopyText { text } => {
                json!({"@type": "inlineKeyboardButtonTypeCopyText", "text": text})
            }
            InlineKeyboardButtonType::Disabled => {
                json!({"@type": "inlineKeyboardButtonTypeDisabled"})
            }
            InlineKeyboardButtonType::Unsupported(t) => json!({"@type": t}),
        }
    }
    /// The stable `@type` name, for logging/noting.
    pub fn type_name(&self) -> &str {
        match self {
            InlineKeyboardButtonType::Callback(_) => "inlineKeyboardButtonTypeCallback",
            InlineKeyboardButtonType::CallbackWithPassword(_) => {
                "inlineKeyboardButtonTypeCallbackWithPassword"
            }
            InlineKeyboardButtonType::Url { .. } => "inlineKeyboardButtonTypeUrl",
            InlineKeyboardButtonType::LoginUrl { .. } => "inlineKeyboardButtonTypeLoginUrl",
            InlineKeyboardButtonType::WebApp { .. } => "inlineKeyboardButtonTypeWebApp",
            InlineKeyboardButtonType::SwitchInline { .. } => "inlineKeyboardButtonTypeSwitchInline",
            InlineKeyboardButtonType::CallbackGame => "inlineKeyboardButtonTypeCallbackGame",
            InlineKeyboardButtonType::Buy => "inlineKeyboardButtonTypeBuy",
            InlineKeyboardButtonType::User { .. } => "inlineKeyboardButtonTypeUser",
            InlineKeyboardButtonType::CopyText { .. } => "inlineKeyboardButtonTypeCopyText",
            InlineKeyboardButtonType::Disabled => "inlineKeyboardButtonTypeDisabled",
            InlineKeyboardButtonType::Unsupported(t) => t,
        }
    }
}

// ------------------------------------------------------------------- buttons

/// A single ordinary keyboard button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardButton {
    pub text: String,
    pub icon_custom_emoji_id: i64,
    pub style: ButtonStyle,
    pub kind: KeyboardButtonType,
}

impl KeyboardButton {
    pub fn text(t: &str) -> Self {
        KeyboardButton {
            text: t.chars().take(MAX_BUTTON_TEXT_CHARS).collect(),
            icon_custom_emoji_id: 0,
            style: ButtonStyle::Default,
            kind: KeyboardButtonType::Text,
        }
    }
    fn from_value(v: &Value) -> Option<Self> {
        let kind = KeyboardButtonType::from_value(v.get("type")?);
        Some(KeyboardButton {
            text: bounded_str(v, "text", MAX_BUTTON_TEXT_CHARS),
            icon_custom_emoji_id: i64_at(v, "icon_custom_emoji_id").unwrap_or(0),
            style: v
                .get("style")
                .map(ButtonStyle::from_value)
                .unwrap_or(ButtonStyle::Default),
            kind,
        })
    }
    fn to_value(&self) -> Value {
        json!({
            "@type": "keyboardButton",
            "text": self.text,
            "icon_custom_emoji_id": self.icon_custom_emoji_id,
            "style": self.style.to_value(),
            "type": self.kind.to_value(),
        })
    }
}

/// A single inline keyboard button.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineKeyboardButton {
    pub text: String,
    pub icon_custom_emoji_id: i64,
    pub style: ButtonStyle,
    pub kind: InlineKeyboardButtonType,
}

impl InlineKeyboardButton {
    fn from_value(v: &Value) -> Option<Self> {
        let kind = InlineKeyboardButtonType::from_value(v.get("type")?);
        Some(InlineKeyboardButton {
            text: bounded_str(v, "text", MAX_BUTTON_TEXT_CHARS),
            icon_custom_emoji_id: i64_at(v, "icon_custom_emoji_id").unwrap_or(0),
            style: v
                .get("style")
                .map(ButtonStyle::from_value)
                .unwrap_or(ButtonStyle::Default),
            kind,
        })
    }
    fn to_value(&self) -> Value {
        json!({
            "@type": "inlineKeyboardButton",
            "text": self.text,
            "icon_custom_emoji_id": self.icon_custom_emoji_id,
            "style": self.style.to_value(),
            "type": self.kind.to_value(),
        })
    }
}

// --------------------------------------------------------------- markup types

/// A parsed ordinary reply keyboard (`replyMarkupShowKeyboard`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReplyKeyboard {
    pub rows: Vec<Vec<KeyboardButton>>,
    pub is_persistent: bool,
    pub resize_keyboard: bool,
    pub one_time: bool,
    pub is_personal: bool,
    pub force_reply: bool,
    pub input_field_placeholder: String,
}

/// A parsed inline keyboard (`replyMarkupInlineKeyboard`).
#[derive(Debug, Clone, PartialEq)]
pub struct InlineKeyboard {
    pub rows: Vec<Vec<InlineKeyboardButton>>,
    pub force_reply: bool,
}

impl InlineKeyboard {
    /// Resolve the button at `(row, col)`; `None` when out of range.
    pub fn button(&self, row: usize, col: usize) -> Option<&InlineKeyboardButton> {
        self.rows.get(row).and_then(|r| r.get(col))
    }
}

impl ReplyKeyboard {
    /// Resolve the button at `(row, col)`; `None` when out of range.
    pub fn button(&self, row: usize, col: usize) -> Option<&KeyboardButton> {
        self.rows.get(row).and_then(|r| r.get(col))
    }
}

/// A parsed `ReplyMarkup`, bounded.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplyMarkup {
    /// `replyMarkupShowKeyboard` — an ordinary reply text keyboard.
    ShowKeyboard(ReplyKeyboard),
    /// `replyMarkupInlineKeyboard` — inline buttons.
    InlineKeyboard(InlineKeyboard),
    /// `replyMarkupRemoveKeyboard`.
    RemoveKeyboard { is_personal: bool },
    /// `replyMarkupForceReply`.
    ForceReply {
        is_personal: bool,
        placeholder: String,
    },
    /// Any other/unknown `ReplyMarkup`; the `@type` is retained.
    Unsupported(String),
}

/// Parse a bounded `ReplyMarkup` from the `reply_markup` field value. Returns
/// `None` for JSON `null` or an object we cannot recognize. Rows/columns beyond
/// the caps are truncated; button text is capped. This never allocates
/// unboundedly.
pub fn parse_reply_markup(v: &Value) -> Option<ReplyMarkup> {
    if v.is_null() {
        return None;
    }
    match type_str(v) {
        Some("replyMarkupShowKeyboard") => {
            let rows = parse_rows(v, parse_keyboard_button)?;
            Some(ReplyMarkup::ShowKeyboard(ReplyKeyboard {
                rows,
                is_persistent: bool_at(v, "is_persistent"),
                resize_keyboard: bool_at(v, "resize_keyboard"),
                one_time: bool_at(v, "one_time"),
                is_personal: bool_at(v, "is_personal"),
                force_reply: bool_at(v, "force_reply"),
                input_field_placeholder: bounded_str(
                    v,
                    "input_field_placeholder",
                    MAX_PLACEHOLDER_CHARS,
                ),
            }))
        }
        Some("replyMarkupInlineKeyboard") => {
            let rows = parse_rows(v, parse_inline_button)?;
            Some(ReplyMarkup::InlineKeyboard(InlineKeyboard {
                rows,
                force_reply: bool_at(v, "force_reply"),
            }))
        }
        Some("replyMarkupRemoveKeyboard") => Some(ReplyMarkup::RemoveKeyboard {
            is_personal: bool_at(v, "is_personal"),
        }),
        Some("replyMarkupForceReply") => Some(ReplyMarkup::ForceReply {
            is_personal: bool_at(v, "is_personal"),
            placeholder: bounded_str(v, "input_field_placeholder", MAX_PLACEHOLDER_CHARS),
        }),
        Some(other) => Some(ReplyMarkup::Unsupported(other.to_string())),
        None => None,
    }
}

fn parse_rows<T>(v: &Value, parse_one: impl Fn(&Value) -> Option<T>) -> Option<Vec<Vec<T>>> {
    let rows = v.get("rows")?.as_array()?;
    let mut out = Vec::new();
    for row in rows.iter().take(MAX_KEYBOARD_ROWS) {
        let arr = row.as_array()?;
        let mut r = Vec::new();
        for btn in arr.iter().take(MAX_KEYBOARD_COLUMNS) {
            r.push(parse_one(btn)?);
        }
        out.push(r);
    }
    Some(out)
}

fn parse_keyboard_button(v: &Value) -> Option<KeyboardButton> {
    KeyboardButton::from_value(v)
}

fn parse_inline_button(v: &Value) -> Option<InlineKeyboardButton> {
    InlineKeyboardButton::from_value(v)
}

// ------------------------------------------------------------- markup builders

/// Options for building an ordinary reply keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShowKeyboardOptions {
    pub is_persistent: bool,
    pub resize_keyboard: bool,
    pub one_time: bool,
    pub is_personal: bool,
    pub force_reply: bool,
    pub input_field_placeholder: &'static str,
}

/// Build a `replyMarkupShowKeyboard` JSON request snippet (bounded rows/columns).
pub fn show_keyboard_json(rows: &[Vec<KeyboardButton>], opts: ShowKeyboardOptions) -> String {
    let rows_json: Vec<Value> = rows
        .iter()
        .take(MAX_KEYBOARD_ROWS)
        .map(|row| {
            Value::Array(
                row.iter()
                    .take(MAX_KEYBOARD_COLUMNS)
                    .map(|b| b.to_value())
                    .collect(),
            )
        })
        .collect();
    json!({
        "@type": "replyMarkupShowKeyboard",
        "rows": rows_json,
        "is_persistent": opts.is_persistent,
        "resize_keyboard": opts.resize_keyboard,
        "one_time": opts.one_time,
        "is_personal": opts.is_personal,
        "force_reply": opts.force_reply,
        "input_field_placeholder": opts.input_field_placeholder,
    })
    .to_string()
}

/// Build a `replyMarkupInlineKeyboard` JSON request snippet (bounded rows/columns).
pub fn inline_keyboard_json(rows: &[Vec<InlineKeyboardButton>], force_reply: bool) -> String {
    let rows_json: Vec<Value> = rows
        .iter()
        .take(MAX_KEYBOARD_ROWS)
        .map(|row| {
            Value::Array(
                row.iter()
                    .take(MAX_KEYBOARD_COLUMNS)
                    .map(|b| b.to_value())
                    .collect(),
            )
        })
        .collect();
    json!({
        "@type": "replyMarkupInlineKeyboard",
        "rows": rows_json,
        "force_reply": force_reply,
    })
    .to_string()
}

// ------------------------------------------------------------- request builders

/// Build a correlated `getCallbackQueryAnswer` request. `payload_data` is the
/// decoded callback data; it is re-encoded canonically. `extra`, when non-empty,
/// is placed in `@extra` so the answer is exactly correlated.
pub fn get_callback_query_answer_json(
    chat_id: i64,
    message_id: i64,
    data: &CallbackData,
    extra: &str,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("getCallbackQueryAnswer"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("message_id".to_string(), json!(message_id));
    obj.insert(
        "payload".to_string(),
        json!({"@type": "callbackQueryPayloadData", "data": data.as_base64()}),
    );
    Value::Object(obj).to_string()
}

/// Build an `answerCallbackQuery` request (bots only), correlated by `extra`.
pub fn answer_callback_query_json(
    callback_query_id: i64,
    text: &str,
    show_alert: bool,
    url: &str,
    cache_time: i32,
    extra: &str,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("answerCallbackQuery"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert("callback_query_id".to_string(), json!(callback_query_id));
    obj.insert("text".to_string(), json!(text));
    obj.insert("show_alert".to_string(), json!(show_alert));
    obj.insert("url".to_string(), json!(url));
    obj.insert("cache_time".to_string(), json!(cache_time));
    Value::Object(obj).to_string()
}

/// Build a `deleteChatReplyMarkup` request to dismiss an ordinary keyboard for
/// the exact `(chat_id, message_id)` it was bound to.
pub fn delete_chat_reply_markup_json(chat_id: i64, message_id: i64, extra: &str) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("deleteChatReplyMarkup"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("message_id".to_string(), json!(message_id));
    Value::Object(obj).to_string()
}

/// Build a `sendMessage` request that sends `text` as an ordinary text message.
/// Used for a pressed reply-keyboard text button; the caller may instead treat
/// the `ReplyText` command itself as the payload.
pub fn send_message_text_json(chat_id: i64, text: &str, extra: &str) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("@type".to_string(), json!("sendMessage"));
    if !extra.is_empty() {
        obj.insert("@extra".to_string(), json!(extra));
    }
    obj.insert("chat_id".to_string(), json!(chat_id));
    obj.insert("topic_id".to_string(), Value::Null);
    obj.insert("reply_to".to_string(), Value::Null);
    obj.insert("options".to_string(), Value::Null);
    obj.insert("reply_markup".to_string(), Value::Null);
    obj.insert(
        "input_message_content".to_string(),
        json!({
            "@type": "inputMessageText",
            "text": {"@type": "formattedText", "text": text, "entities": []},
            "link_preview_options": Value::Null,
            "clear_draft": true,
        }),
    );
    Value::Object(obj).to_string()
}

// -------------------------------------------------------------- callback query

/// A parsed callback query payload (`CallbackQueryPayload`).
#[derive(Debug, Clone, PartialEq)]
pub enum CallbackQueryPayload {
    /// `callbackQueryPayloadData`.
    Data { data: CallbackData },
    /// `callbackQueryPayloadDataWithPassword`.
    DataWithPassword {
        password: String,
        data: CallbackData,
    },
    /// `callbackQueryPayloadGame`.
    Game { game_short_name: String },
    /// Any other/unknown `CallbackQueryPayload`; the `@type` is retained.
    Unsupported(String),
}

impl CallbackQueryPayload {
    /// Parse a `CallbackQueryPayload` object (used by `updateNewCallbackQuery`).
    pub fn parse(v: &Value) -> Option<Self> {
        match type_str(v) {
            Some("callbackQueryPayloadData") => {
                let data = CallbackData::new(str_at(v, "data")?)?;
                Some(CallbackQueryPayload::Data { data })
            }
            Some("callbackQueryPayloadDataWithPassword") => {
                let data = CallbackData::new(str_at(v, "data")?)?;
                Some(CallbackQueryPayload::DataWithPassword {
                    password: bounded_str(v, "password", MAX_CALLBACK_TEXT_CHARS),
                    data,
                })
            }
            Some("callbackQueryPayloadGame") => Some(CallbackQueryPayload::Game {
                game_short_name: bounded_str(v, "game_short_name", MAX_BUTTON_TEXT_CHARS),
            }),
            Some(other) => Some(CallbackQueryPayload::Unsupported(other.to_string())),
            None => None,
        }
    }
}

/// A typed, sanitized `callbackQueryAnswer`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallbackAnswer {
    /// Sanitized answer text the lead may show directly.
    pub text: String,
    /// Whether the answer is an alert rather than a toast.
    pub show_alert: bool,
    /// A URL to open, only when it is strict-HTTPS; `None` otherwise (safe: never
    /// fall back to a browser for a non-HTTPS URL).
    pub url: Option<SafeUrl>,
}

impl CallbackAnswer {
    /// Parse and sanitize a `callbackQueryAnswer` reply. Returns `None` for an
    /// object that is not a `callbackQueryAnswer`.
    pub fn parse(v: &Value) -> Option<Self> {
        if type_str(v) != Some("callbackQueryAnswer") {
            return None;
        }
        let text = sanitize_callback_answer_text(str_at(v, "text").unwrap_or(""));
        let show_alert = bool_at(v, "show_alert");
        let url = str_at(v, "url").and_then(|u| validate_https_url(u).ok());
        Some(CallbackAnswer {
            text,
            show_alert,
            url,
        })
    }
}

// ------------------------------------------------------------------ outcomes

/// Why a press/answer was rejected before (or instead of) being acted on.
#[derive(Debug, Clone, PartialEq)]
pub enum RejectReason {
    /// A URL button / answer URL was not strict-HTTPS launchable.
    Url(UrlError),
    /// TDLib replied with an `error`.
    Error { code: i32, message: String },
    /// No correlated answer arrived within the timeout.
    CallbackTimeout,
    /// The correlated reply was not a recognizable `callbackQueryAnswer`/`error`.
    Malformed(String),
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RejectReason::Url(e) => write!(f, "URL not openable: {e}"),
            RejectReason::Error { code, message } => {
                write!(f, "Bot reply error (code {code}): {message}")
            }
            RejectReason::CallbackTimeout => f.write_str("The bot did not answer in time"),
            RejectReason::Malformed(m) => write!(f, "Unrecognized bot reply: {m}"),
        }
    }
}

/// An intent this module does not dispatch. Noted, never acted on, so the lead
/// can pass it along (e.g. a Web App → `mini_apps`).
#[derive(Debug, Clone, PartialEq)]
pub enum UnsupportedIntent {
    /// Pressed an ordinary keyboard button this module does not dispatch.
    ReplyButton(KeyboardButtonType),
    /// Pressed an inline button this module does not dispatch.
    InlineButton(InlineKeyboardButtonType),
    /// A reply markup `@type` this module does not model.
    ReplyMarkup(String),
    /// A callback query payload `@type` this module does not model.
    CallbackPayload(String),
}

impl fmt::Display for UnsupportedIntent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnsupportedIntent::ReplyButton(t) => {
                write!(f, "unsupported ordinary button: {}", button_type_name(t))
            }
            UnsupportedIntent::InlineButton(t) => {
                write!(f, "unsupported inline button: {}", t.type_name())
            }
            UnsupportedIntent::ReplyMarkup(t) => write!(f, "unsupported reply markup: {t}"),
            UnsupportedIntent::CallbackPayload(t) => {
                write!(f, "unsupported callback payload: {t}")
            }
        }
    }
}

fn button_type_name(t: &KeyboardButtonType) -> &str {
    match t {
        KeyboardButtonType::Text => "keyboardButtonTypeText",
        KeyboardButtonType::RequestPhoneNumber => "keyboardButtonTypeRequestPhoneNumber",
        KeyboardButtonType::RequestLocation => "keyboardButtonTypeRequestLocation",
        KeyboardButtonType::RequestPoll { .. } => "keyboardButtonTypeRequestPoll",
        KeyboardButtonType::RequestUsers { .. } => "keyboardButtonTypeRequestUsers",
        KeyboardButtonType::RequestChat { .. } => "keyboardButtonTypeRequestChat",
        KeyboardButtonType::RequestManagedBot { .. } => "keyboardButtonTypeRequestManagedBot",
        KeyboardButtonType::WebApp { .. } => "keyboardButtonTypeWebApp",
        KeyboardButtonType::Unsupported(t) => t,
    }
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// A TDLib request to send verbatim.
    Send(String),
    /// A reply-keyboard text button was pressed: the lead may send `text` to
    /// `chat_id` (or build it with [`send_message_text_json`]). `message_id` is
    /// the exact message the active keyboard was bound to.
    ReplyText {
        chat_id: i64,
        message_id: i64,
        text: String,
    },
    /// A correlated `getCallbackQueryAnswer` succeeded: show `text` (sanitized)
    /// possibly as an alert, and open `url` only when it is strict-HTTPS.
    CallbackAnswer {
        text: String,
        show_alert: bool,
        url: Option<SafeUrl>,
    },
    /// A strict-HTTPS URL button tapped: open this URL (safe).
    OpenUrl { url: SafeUrl },
    /// A positively-tapped inline Web App button (`inlineKeyboardButtonTypeWebApp`).
    /// The session confirms the bot identity and gets explicit consent, then drives a
    /// guarded `openWebApp`; there is no ordinary-browser fallback, and nothing is
    /// auto-opened.
    OpenWebApp {
        chat_id: i64,
        message_id: i64,
        url: String,
    },
    /// Rejected (URL/error/timeout): do not open/fall back.
    Rejected { reason: RejectReason },
    /// An intent this module does not dispatch; note it rather than guess.
    Unsupported(UnsupportedIntent),
}

// ------------------------------------------------------------------ epoch

/// A monotonically advancing authentication epoch. Each time the app crosses a
/// boundary that invalidates in-flight work it must advance the epoch; a reply
/// recorded under an older epoch is then discarded rather than applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Epoch(pub u64);

impl Epoch {
    pub fn next(self) -> Self {
        Epoch(self.0.wrapping_add(1))
    }
}

// ------------------------------------------------------------------ config

/// Configuration for the controller. All values are permissive safe defaults; the
/// lead may tune them but never needs to.
#[derive(Debug, Clone)]
pub struct Config {
    pub max_tracked_chat_keyboards: usize,
    pub max_tracked_inline_markups: usize,
    pub max_pending_callbacks: usize,
    pub callback_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_tracked_chat_keyboards: MAX_TRACKED_CHAT_KEYBOARDS,
            max_tracked_inline_markups: MAX_TRACKED_INLINE_MARKUPS,
            max_pending_callbacks: DEFAULT_MAX_PENDING_CALLBACKS,
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
        }
    }
}

// ------------------------------------------------------------ tracked state

/// The active ordinary reply keyboard bound to a chat (and its exact message).
struct ActiveReplyKeyboard {
    epoch: Epoch,
    message_id: i64,
    keyboard: ReplyKeyboard,
}

/// A pending, not-yet-correlated `getCallbackQueryAnswer` request.
struct PendingCallback {
    epoch: Epoch,
    chat_id: i64,
    message_id: i64,
    deadline: Instant,
}

// ----------------------------------------------------- auth epoch + controller

/// Stateful controller for the bot-keyboard slice. The lead owns it, advances
/// auth via [`set_auth_ready`](BotKeyboard::set_auth_ready) /
/// [`set_auth_not_ready`](BotKeyboard::set_auth_not_ready), routes reply markup
/// in via [`on_message_reply_markup`](BotKeyboard::on_message_reply_markup),
/// drives presses, forwards raw replies via
/// [`on_reply`](BotKeyboard::on_reply), and calls
/// [`tick`](BotKeyboard::tick) each frame for the bounded timeout.
pub struct BotKeyboard {
    cfg: Config,
    ready: bool,
    epoch: Epoch,
    /// `chat_id` -> active ordinary reply keyboard.
    chat_keyboards: HashMap<i64, ActiveReplyKeyboard>,
    chat_keyboard_order: VecDeque<i64>,
    /// `(chat_id, message_id)` -> inline keyboard markup.
    inline_markups: HashMap<(i64, i64), InlineKeyboard>,
    inline_markup_order: VecDeque<(i64, i64)>,
    /// `@extra` token -> pending callback query.
    pending_callbacks: HashMap<String, PendingCallback>,
    next_token: u64,
}

impl Default for BotKeyboard {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl BotKeyboard {
    pub fn new(cfg: Config) -> Self {
        BotKeyboard {
            cfg,
            ready: false,
            epoch: Epoch(0),
            chat_keyboards: HashMap::new(),
            chat_keyboard_order: VecDeque::new(),
            inline_markups: HashMap::new(),
            inline_markup_order: VecDeque::new(),
            pending_callbacks: HashMap::new(),
            next_token: 0,
        }
    }

    // --------------------------------------------------------------- queries

    pub fn is_ready(&self) -> bool {
        self.ready
    }
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }
    /// Number of tracked ordinary reply keyboards (one per chat).
    pub fn chat_keyboard_count(&self) -> usize {
        self.chat_keyboards.len()
    }
    /// Number of tracked inline markups.
    pub fn inline_markup_count(&self) -> usize {
        self.inline_markups.len()
    }
    /// Number of in-flight correlated callback queries.
    pub fn pending_callback_count(&self) -> usize {
        self.pending_callbacks.len()
    }
    /// The active ordinary reply keyboard for a chat, if any.
    pub fn active_reply_keyboard(&self, chat_id: i64) -> Option<&ReplyKeyboard> {
        // Only a keyboard from the current epoch is usable.
        self.chat_keyboards
            .get(&chat_id)
            .filter(|k| k.epoch == self.epoch)
            .map(|k| &k.keyboard)
    }
    pub fn active_reply_message(&self, chat_id: i64) -> Option<i64> {
        self.chat_keyboards
            .get(&chat_id)
            .filter(|k| k.epoch == self.epoch)
            .map(|k| k.message_id)
    }

    /// History is not authoritative for the current chat-level keyboard. In
    /// particular, paging backward must not resurrect a removed reply keyboard.
    pub fn observe_message_snapshot(&mut self, chat_id: i64, message: &Value) {
        if message["@type"] != "message"
            || message["chat_id"].as_i64() != Some(chat_id)
            || !message["scheduling_state"].is_null()
        {
            return;
        }
        let Some(message_id) = message["id"].as_i64() else {
            return;
        };
        if let Some(markup) = message.get("reply_markup")
            && markup["@type"] == "replyMarkupInlineKeyboard"
        {
            self.on_message_reply_markup(chat_id, message_id, Some(markup));
        }
    }

    pub fn retire_message(&mut self, chat_id: i64, message_id: i64) {
        self.on_message_reply_markup(chat_id, message_id, None);
        if self.active_reply_message(chat_id) == Some(message_id) {
            self.clear_chat_keyboard(chat_id);
        }
    }

    pub fn leave_chat(&mut self, chat_id: i64) {
        self.pending_callbacks
            .retain(|_, pending| pending.chat_id != chat_id);
    }
    /// The inline markup recorded for an exact `(chat_id, message_id)`.
    pub fn inline_markup(&self, chat_id: i64, message_id: i64) -> Option<&InlineKeyboard> {
        self.inline_markups.get(&(chat_id, message_id))
    }
    /// Next deadline among pending callback queries, for a bounded re-arm.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_callbacks.values().map(|c| c.deadline).min()
    }

    // ---------------------------------------------------------- auth lifecycle

    /// Mark auth as not ready: drop all pending correlations and tracked state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending_callbacks.clear();
        self.chat_keyboards.clear();
        self.chat_keyboard_order.clear();
        self.inline_markups.clear();
        self.inline_markup_order.clear();
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior state is
    /// discarded so no stale token, keyboard, or markup can ever leak.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending_callbacks.clear();
        self.chat_keyboards.clear();
        self.chat_keyboard_order.clear();
        self.inline_markups.clear();
        self.inline_markup_order.clear();
        Vec::new()
    }

    // ------------------------------------------------------------- markup feed

    /// Route a message's `reply_markup` field (the `&Value` of that field).
    ///
    /// * `replyMarkupShowKeyboard` — bind an active ordinary reply keyboard to
    ///   this exact `(chat_id, message_id)`, replacing any prior one for the chat.
    /// * `replyMarkupInlineKeyboard` — record the inline markup under the exact
    ///   `(chat_id, message_id)` for a later [`press_inline`](Self::press_inline).
    /// * `replyMarkupRemoveKeyboard` / `replyMarkupForceReply` — clear the active
    ///   ordinary keyboard for the chat.
    /// * anything unknown — a [`Command::Unsupported`] is returned so the type is
    ///   noted, never silently dropped.
    ///
    /// `markup` is `None` or JSON `null` for a message with no markup.
    pub fn on_message_reply_markup(
        &mut self,
        chat_id: i64,
        message_id: i64,
        markup: Option<&Value>,
    ) -> Vec<Command> {
        if !self.is_ready()
            || !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&chat_id)
            || chat_id == 0
            || !(1..=9_007_199_254_740_991).contains(&message_id)
        {
            return Vec::new();
        }
        let parsed = markup.and_then(parse_reply_markup);
        let key = (chat_id, message_id);
        if let Some(existing) = self.inline_markups.get(&key) {
            if matches!(&parsed, Some(ReplyMarkup::InlineKeyboard(next)) if next == existing) {
                return Vec::new();
            }
            self.inline_markups.remove(&key);
            self.inline_markup_order.retain(|item| *item != key);
            self.pending_callbacks
                .retain(|_, pending| (pending.chat_id, pending.message_id) != key);
        }
        match parsed {
            Some(ReplyMarkup::ShowKeyboard(k)) => {
                self.set_chat_keyboard(chat_id, message_id, k);
                Vec::new()
            }
            Some(ReplyMarkup::InlineKeyboard(k)) => {
                self.set_inline_markup(chat_id, message_id, k);
                Vec::new()
            }
            Some(ReplyMarkup::RemoveKeyboard { .. }) | Some(ReplyMarkup::ForceReply { .. }) => {
                // These don't carry a text keyboard; clear any active one.
                if self.chat_keyboards.remove(&chat_id).is_some() {
                    self.chat_keyboard_order.retain(|c| *c != chat_id);
                }
                Vec::new()
            }
            Some(ReplyMarkup::Unsupported(t)) => {
                vec![Command::Unsupported(UnsupportedIntent::ReplyMarkup(t))]
            }
            None => Vec::new(),
        }
    }

    /// Handle a chat-level `updateChatReplyMarkup` authoritatively.
    ///
    /// `reply_markup_message` is the `reply_markup_message` field value of an
    /// `updateChatReplyMarkup` update (a `message` object), or `None`/JSON `null`
    /// when it was null (no default reply markup in the chat). This is the **only**
    /// authoritative path by which a chat's ordinary reply keyboard is installed or
    /// removed: a keyboard is never resurrected from message history.
    ///
    /// `bot_user_id` is the bot peer currently in scope (the selected bot chat's
    /// user id). When `Some(id)`, the message must be an **incoming** message whose
    /// `sender_id` is `messageSenderUser` with that exact user id; any other
    /// message (a stale, foreign, or outgoing one) is not authoritative and only
    /// clears the tracked keyboard, so a historical keyboard cannot reactivate.
    /// When `None`, only the inbound + exact-chat rules are enforced (e.g. a future
    /// group scope).
    ///
    /// A message that carries `replyMarkupShowKeyboard` installs the authoritative
    /// keyboard, replacing any prior one. Any other markup type / null only clears
    /// the ordinary keyboard (an inline keyboard is still recorded for its exact
    /// message). Unknown markup types are noted, never silently dropped.
    pub fn on_chat_reply_markup(
        &mut self,
        chat_id: i64,
        bot_user_id: Option<i64>,
        reply_markup_message: Option<&Value>,
    ) -> Vec<Command> {
        if !self.is_ready() || chat_id == 0 {
            return Vec::new();
        }
        let Some(v) = reply_markup_message else {
            self.clear_chat_keyboard(chat_id);
            return Vec::new();
        };
        if v.is_null() {
            self.clear_chat_keyboard(chat_id);
            return Vec::new();
        }
        if !self.is_authoritative_markup_message(v, chat_id, bot_user_id) {
            // Not authoritative for this chat: no default reply keyboard remains.
            self.clear_chat_keyboard(chat_id);
            return Vec::new();
        }
        let Some(message_id) =
            i64_at(v, "id").filter(|id| (1..=9_007_199_254_740_991).contains(id))
        else {
            self.clear_chat_keyboard(chat_id);
            return Vec::new();
        };
        let markup = v.get("reply_markup").filter(|m| !m.is_null());
        let is_show = matches!(
            markup.and_then(parse_reply_markup),
            Some(ReplyMarkup::ShowKeyboard(_))
        );
        // A stale historical `replyMarkupShowKeyboard` from an **older** message id
        // than the currently active keyboard must never reactivate over a newer
        // authoritative one. Message ids in a chat only increase, so any lower id
        // is superseded.
        if is_show
            && let Some(active) = self.chat_keyboards.get(&chat_id)
            && active.epoch == self.epoch
            && message_id < active.message_id
        {
            return Vec::new();
        }
        let cmds = self.on_message_reply_markup(chat_id, message_id, markup);
        // `updateChatReplyMarkup` is authoritative for the chat's default reply
        // keyboard. Unless the message carries `replyMarkupShowKeyboard`, no
        // ordinary keyboard remains: clear any stale one so a historical keyboard
        // cannot reactivate.
        if !is_show {
            self.clear_chat_keyboard(chat_id);
        }
        cmds
    }

    /// Whether a `reply_markup_message` is authoritative for `chat_id` under the
    /// `bot_user_id` scope. Enforces the pinned `message` shape, the exact
    /// `chat_id`, an inbound (non-outgoing, non-scheduled) message, and — when a
    /// bot peer is configured — that the sender is exactly that bot.
    fn is_authoritative_markup_message(
        &self,
        v: &Value,
        chat_id: i64,
        bot_user_id: Option<i64>,
    ) -> bool {
        if v["@type"] != "message"
            || v["chat_id"].as_i64() != Some(chat_id)
            || v["is_outgoing"] != false
        {
            return false;
        }
        // A scheduled message is never the current chat reply markup.
        if v.get("scheduling_state").is_some_and(|s| !s.is_null()) {
            return false;
        }
        if let Some(bot) = bot_user_id {
            let is_bot_sender = v["sender_id"]["@type"] == "messageSenderUser"
                && i64_at(&v["sender_id"], "user_id") == Some(bot);
            if !is_bot_sender {
                return false;
            }
        }
        true
    }

    /// Observe a message's `reply_markup` from message history. History is not
    /// authoritative for a chat's ordinary reply keyboard, so only an inline
    /// `replyMarkupInlineKeyboard` is recorded (bound to its exact message); a
    /// `replyMarkupShowKeyboard` in history never overrides the authoritative
    /// [`updateChatReplyMarkup`](Self::on_chat_reply_markup) keyboard.
    pub fn observe_message_markup(
        &mut self,
        chat_id: i64,
        message_id: i64,
        markup: &Value,
    ) -> Vec<Command> {
        if markup["@type"] != "replyMarkupInlineKeyboard" {
            return Vec::new();
        }
        self.on_message_reply_markup(chat_id, message_id, Some(markup))
    }

    /// Detach from `chat_id` (navigation away / leaving scope): drop its pending
    /// callback correlations, its tracked ordinary keyboard, and any recorded
    /// inline markups. The next authoritative `updateChatReplyMarkup` (or an
    /// inline-markup snapshot) re-establishes them; nothing stale leaks.
    pub fn detach_chat(&mut self, chat_id: i64) {
        self.pending_callbacks.retain(|_, p| p.chat_id != chat_id);
        self.clear_chat_keyboard(chat_id);
        let stale: Vec<(i64, i64)> = self
            .inline_markups
            .keys()
            .filter(|(c, _)| *c == chat_id)
            .copied()
            .collect();
        for key in stale {
            self.inline_markups.remove(&key);
            self.inline_markup_order.retain(|k| *k != key);
        }
    }

    // ------------------------------------------------------------------ presses

    /// Press an ordinary reply keyboard button at `(row, col)` for `chat_id`,
    /// resolved against the active keyboard bound to that chat in the current
    /// epoch.
    ///
    /// * `Text` → [`Command::ReplyText`] (and, for a one-time keyboard, a
    ///   [`Command::Send`] `deleteChatReplyMarkup` for the exact message id).
    /// * any other ordinary button type → [`Command::Unsupported`] (noted).
    /// * no active keyboard / out-of-range index → no-op.
    pub fn press_reply_text(&mut self, chat_id: i64, row: usize, col: usize) -> Vec<Command> {
        let Some(active) = self.chat_keyboards.get(&chat_id) else {
            return Vec::new();
        };
        if active.epoch != self.epoch {
            return Vec::new();
        }
        let Some(btn) = active.keyboard.button(row, col) else {
            return Vec::new();
        };
        let message_id = active.message_id;
        match &btn.kind {
            KeyboardButtonType::Text => {
                let mut cmds = vec![Command::ReplyText {
                    chat_id,
                    message_id,
                    text: btn.text.clone(),
                }];
                if active.keyboard.one_time {
                    cmds.push(Command::Send(delete_chat_reply_markup_json(
                        chat_id, message_id, "",
                    )));
                }
                cmds
            }
            other => vec![Command::Unsupported(UnsupportedIntent::ReplyButton(
                other.clone(),
            ))],
        }
    }

    /// Press an inline button at `(row, col)` for the exact `(chat_id,
    /// message_id)`.
    ///
    /// * `Callback` → correlated [`Command::Send`] `getCallbackQueryAnswer`.
    /// * `Url` → strict-HTTPS validated [`Command::OpenUrl`] or [`Command::Rejected`].
    /// * any other inline button type → [`Command::Unsupported`] (noted).
    /// * no recorded markup / out-of-range index → no-op.
    pub fn press_inline(
        &mut self,
        chat_id: i64,
        message_id: i64,
        row: usize,
        col: usize,
    ) -> Vec<Command> {
        let Some(kb) = self.inline_markups.get(&(chat_id, message_id)) else {
            return Vec::new();
        };
        let Some(btn) = kb.button(row, col) else {
            return Vec::new();
        };
        // Clone the button kind so the `inline_markups` borrow is released before
        // any mutable controller call below.
        let kind = btn.kind.clone();
        match &kind {
            InlineKeyboardButtonType::Callback(data) => {
                self.spawn_callback(chat_id, message_id, data)
            }
            InlineKeyboardButtonType::Url { url } => match validate_https_url(url) {
                Ok(safe) => vec![Command::OpenUrl { url: safe }],
                Err(e) => vec![Command::Rejected {
                    reason: RejectReason::Url(e),
                }],
            },
            InlineKeyboardButtonType::WebApp { url } => vec![Command::OpenWebApp {
                chat_id,
                message_id,
                url: url.clone(),
            }],
            other => vec![Command::Unsupported(UnsupportedIntent::InlineButton(
                other.clone(),
            ))],
        }
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply. A reply whose `@extra` matches an outstanding
    /// callback query is applied exactly (answer/error). Anything else is ignored.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !self.pending_callbacks.contains_key(extra) {
            return Vec::new();
        }
        self.resolve_callback(extra, &v)
    }

    /// Advance the clock and enforce correlated deadlines.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();
        let overdue: Vec<String> = self
            .pending_callbacks
            .iter()
            .filter(|(_, c)| c.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in overdue {
            if let Some(c) = self.pending_callbacks.remove(&token)
                && c.epoch == self.epoch
            {
                cmds.push(Command::Rejected {
                    reason: RejectReason::CallbackTimeout,
                });
            }
        }
        cmds
    }

    // -------------------------------------------------------------- internals

    fn set_chat_keyboard(&mut self, chat_id: i64, message_id: i64, keyboard: ReplyKeyboard) {
        if self.chat_keyboards.len() >= self.cfg.max_tracked_chat_keyboards
            && !self.chat_keyboards.contains_key(&chat_id)
        {
            self.evict_chat_keyboard();
        }
        self.chat_keyboards.insert(
            chat_id,
            ActiveReplyKeyboard {
                epoch: self.epoch,
                message_id,
                keyboard,
            },
        );
        self.chat_keyboard_order.retain(|c| *c != chat_id);
        self.chat_keyboard_order.push_back(chat_id);
    }

    fn clear_chat_keyboard(&mut self, chat_id: i64) {
        if self.chat_keyboards.remove(&chat_id).is_some() {
            self.chat_keyboard_order.retain(|c| *c != chat_id);
        }
    }

    fn evict_chat_keyboard(&mut self) {
        if let Some(chat) = self.chat_keyboard_order.pop_front() {
            self.chat_keyboards.remove(&chat);
        }
    }

    fn set_inline_markup(&mut self, chat_id: i64, message_id: i64, kb: InlineKeyboard) {
        let key = (chat_id, message_id);
        if self.inline_markups.len() >= self.cfg.max_tracked_inline_markups
            && !self.inline_markups.contains_key(&key)
            && let Some(old) = self.inline_markup_order.pop_front()
        {
            self.inline_markups.remove(&old);
            self.pending_callbacks
                .retain(|_, pending| (pending.chat_id, pending.message_id) != old);
        }
        self.inline_markups.insert(key, kb);
        self.inline_markup_order.retain(|k| *k != key);
        self.inline_markup_order.push_back(key);
    }

    fn spawn_callback(
        &mut self,
        chat_id: i64,
        message_id: i64,
        data: &CallbackData,
    ) -> Vec<Command> {
        if self.pending_callbacks.len() >= self.cfg.max_pending_callbacks
            || self
                .pending_callbacks
                .values()
                .any(|pending| (pending.chat_id, pending.message_id) == (chat_id, message_id))
        {
            return Vec::new();
        }
        let Some(next_token) = self.next_token.checked_add(1) else {
            return Vec::new();
        };
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token = next_token;
        let deadline = Instant::now() + self.cfg.callback_timeout;
        self.pending_callbacks.insert(
            token.clone(),
            PendingCallback {
                epoch: self.epoch,
                chat_id,
                message_id,
                deadline,
            },
        );
        vec![Command::Send(get_callback_query_answer_json(
            chat_id, message_id, data, &token,
        ))]
    }

    fn resolve_callback(&mut self, extra: &str, v: &Value) -> Vec<Command> {
        let Some(pending) = self.pending_callbacks.remove(extra) else {
            return Vec::new();
        };
        if pending.epoch != self.epoch {
            // Stale epoch: discard.
            return Vec::new();
        }
        if pending.deadline <= Instant::now() {
            return vec![Command::Rejected {
                reason: RejectReason::CallbackTimeout,
            }];
        }
        let kind = type_str(v).unwrap_or("");
        if kind == "error" {
            let code = i64_at(v, "code")
                .and_then(|c| i32::try_from(c).ok())
                .unwrap_or(-1);
            let message = bounded_str(v, "message", MAX_CALLBACK_TEXT_CHARS);
            return vec![Command::Rejected {
                reason: RejectReason::Error { code, message },
            }];
        }
        match CallbackAnswer::parse(v) {
            Some(ans) => vec![Command::CallbackAnswer {
                text: ans.text,
                show_alert: ans.show_alert,
                url: ans.url,
            }],
            None => vec![Command::Rejected {
                reason: RejectReason::Malformed(
                    "unrecognized getCallbackQueryAnswer reply".to_string(),
                ),
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn controller() -> BotKeyboard {
        BotKeyboard::new(Config::default())
    }

    fn ready(c: &mut BotKeyboard) {
        c.set_auth_ready();
    }

    fn value(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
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

    /// A single-row, one-time reply show keyboard of text buttons.
    fn show_keyboard(rows: &[&[&str]]) -> String {
        let arr: Vec<Vec<Value>> = rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|t| {
                        json!({
                            "@type": "keyboardButton",
                            "text": t,
                            "icon_custom_emoji_id": 0,
                            "style": {"@type": "buttonStyleDefault"},
                            "type": {"@type": "keyboardButtonTypeText"},
                        })
                    })
                    .collect()
            })
            .collect();
        json!({
            "@type": "replyMarkupShowKeyboard",
            "rows": arr,
            "is_persistent": false,
            "resize_keyboard": false,
            "one_time": true,
            "is_personal": false,
            "force_reply": false,
            "input_field_placeholder": "",
        })
        .to_string()
    }

    /// An inline keyboard with one callback button carrying `data_b64`.
    fn inline_callback_markup(data_b64: &str) -> String {
        json!({
            "@type": "replyMarkupInlineKeyboard",
            "rows": [[
                {"@type":"inlineKeyboardButton","text":"Go","icon_custom_emoji_id":0,
                 "style":{"@type":"buttonStyleDefault"},
                 "type":{"@type":"inlineKeyboardButtonTypeCallback","data":data_b64}}
            ]],
            "force_reply": false,
        })
        .to_string()
    }

    #[test]
    fn https_only_url_buttons_are_safe_and_redacted() {
        let ok = validate_https_url("https://bot.example/app").unwrap();
        assert_eq!(ok.origin(), "https://bot.example");
        assert_eq!(ok.as_url(), "https://bot.example/app");
        assert!(!ok.has_query() && !ok.has_fragment());

        let with_query = validate_https_url("https://bot.example/app?x=1#frag").unwrap();
        assert!(with_query.has_query() && with_query.has_fragment());
        assert_eq!(with_query.origin(), "https://bot.example");
        // Debug/Display only ever reveal the origin, never the query/fragment.
        assert!(!format!("{with_query:?}").contains("x=1"));
        assert!(!format!("{with_query}").contains("x=1"));

        assert_eq!(
            validate_https_url("http://bot.example/app"),
            Err(UrlError::NotHttps)
        );
        assert_eq!(
            validate_https_url("tg://resolve?domain=bot"),
            Err(UrlError::NotHttps)
        );
        assert_eq!(validate_https_url("not a url"), Err(UrlError::Unparseable));
        assert_eq!(validate_https_url("https://"), Err(UrlError::Unparseable));
        assert_eq!(
            validate_https_url(&format!("https://x.com/{}", "a".repeat(5000))),
            Err(UrlError::TooLong)
        );
    }

    #[test]
    fn sanitize_callback_answer_text_strips_control_and_bounds() {
        // Control chars (incl. NUL/ESC) are stripped; newline and emoji kept.
        let sanitized = sanitize_callback_answer_text("a\u{0}\u{1b}b\nc🎉");
        assert_eq!(sanitized, "ab\nc🎉");
        // Outer whitespace trimmed.
        assert_eq!(sanitize_callback_answer_text("  hi  "), "hi");
        // Overlong text is capped with an ellipsis at MAX_CALLBACK_TEXT_CHARS.
        let long = "x".repeat(300);
        let capped = sanitize_callback_answer_text(&long);
        assert!(capped.chars().count() == MAX_CALLBACK_TEXT_CHARS);
        assert!(capped.ends_with('…'));
        // Emoji are counted as chars, not bytes.
        assert_eq!(
            sanitize_callback_answer_text(&"🎉".repeat(300))
                .chars()
                .count(),
            MAX_CALLBACK_TEXT_CHARS
        );
    }

    #[test]
    fn callback_data_validates_and_roundtrips() {
        // "foo" -> canonical base64 rounds back to the same bytes.
        let data = CallbackData::new("Zm9v").unwrap();
        assert_eq!(data.as_base64(), "Zm9v");
        assert_eq!(data.len(), 3);
        assert!(!data.is_empty());
        let empty = CallbackData::new("").unwrap();
        assert!(empty.is_empty());

        // Rejects bad charset / padding / too long.
        assert!(CallbackData::new("Zm9").is_none(), "bad length");
        assert!(CallbackData::new("Zm=9").is_none(), "'=' not at tail");
        assert!(CallbackData::new("Zm$v").is_none(), "bad charset");
        // Too-long data (over MAX_CALLBACK_DATA_BYTES).
        let big = crate_b64(MAX_CALLBACK_DATA_BYTES + 1);
        assert!(CallbackData::new(&big).is_none());
        assert!(CallbackData::new(&crate_b64(MAX_CALLBACK_DATA_BYTES)).is_some());
    }

    /// Base64-encode a run of zero bytes of the given length.
    fn crate_b64(len: usize) -> String {
        b64_encode(&vec![0u8; len])
    }

    #[test]
    fn parse_show_keyboard_bounds_rows_columns_and_text() {
        // 3 rows x 3 cols, but the third row/col roll over the caps and long
        // button text is capped.
        let mut rows: Vec<Vec<Value>> = Vec::new();
        for _ in 0..(MAX_KEYBOARD_ROWS + 3) {
            let mut row = Vec::new();
            for _ in 0..(MAX_KEYBOARD_COLUMNS + 2) {
                row.push(json!({
                    "@type": "keyboardButton",
                    "text": "t".repeat(MAX_BUTTON_TEXT_CHARS + 10),
                    "icon_custom_emoji_id": 0,
                    "style": {"@type": "buttonStyleDefault"},
                    "type": {"@type": "keyboardButtonTypeText"},
                }));
            }
            rows.push(row);
        }
        let v = value(
            &json!({
                "@type": "replyMarkupShowKeyboard",
                "rows": rows,
                "one_time": true,
            })
            .to_string(),
        );

        let Some(ReplyMarkup::ShowKeyboard(kb)) = parse_reply_markup(&v) else {
            panic!("expected show keyboard");
        };
        assert_eq!(kb.rows.len(), MAX_KEYBOARD_ROWS);
        assert_eq!(kb.rows[0].len(), MAX_KEYBOARD_COLUMNS);
        assert!(kb.one_time);
        // Button text is capped.
        assert!(kb.rows[0][0].text.chars().count() <= MAX_BUTTON_TEXT_CHARS);
        assert_eq!(kb.rows[0][0].text.chars().count(), MAX_BUTTON_TEXT_CHARS);
    }

    #[test]
    fn parse_inline_keyboard_callback_data() {
        let v = value(&inline_callback_markup("Zm9v"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = parse_reply_markup(&v) else {
            panic!("expected inline keyboard");
        };
        assert_eq!(kb.rows.len(), 1);
        assert_eq!(
            kb.rows[0][0].kind,
            InlineKeyboardButtonType::Callback(CallbackData::new("Zm9v").unwrap())
        );
        // Invalid base64 degrades to an unsupported note, never a bad dispatch.
        let bad = value(&inline_callback_markup("!!!!"));
        let Some(ReplyMarkup::InlineKeyboard(kb)) = parse_reply_markup(&bad) else {
            panic!("expected inline keyboard");
        };
        assert_eq!(
            kb.rows[0][0].kind,
            InlineKeyboardButtonType::Unsupported("inlineKeyboardButtonTypeCallback".to_string())
        );
    }

    #[test]
    fn unknown_markup_is_noted_unsupported() {
        let v = value(r#"{"@type":"replyMarkupFutureThing","rows":[]}"#);
        assert_eq!(
            parse_reply_markup(&v),
            Some(ReplyMarkup::Unsupported(
                "replyMarkupFutureThing".to_string()
            ))
        );
        // Null is ignored; any other unrecognized @type is noted as unsupported,
        // never silently dropped.
        assert!(parse_reply_markup(&Value::Null).is_none());
        assert_eq!(
            parse_reply_markup(&value(r#"{"@type":"messageText"}"#)),
            Some(ReplyMarkup::Unsupported("messageText".to_string()))
        );
    }

    #[test]
    fn markup_builders_match_schema() {
        let kb = KeyboardButton::text("A");
        let out = show_keyboard_json(&[vec![kb]], ShowKeyboardOptions::default());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["@type"], "replyMarkupShowKeyboard");
        assert_eq!(v["rows"][0][0]["@type"], "keyboardButton");
        assert_eq!(v["rows"][0][0]["text"], "A");
        assert_eq!(v["rows"][0][0]["type"]["@type"], "keyboardButtonTypeText");
        assert!(v["one_time"] == false);

        let inline = inline_keyboard_json(
            &[vec![InlineKeyboardButton {
                text: "Go".into(),
                icon_custom_emoji_id: 0,
                style: ButtonStyle::Default,
                kind: InlineKeyboardButtonType::Callback(CallbackData::new("Zm9v").unwrap()),
            }]],
            true,
        );
        let v: Value = serde_json::from_str(&inline).unwrap();
        assert_eq!(v["@type"], "replyMarkupInlineKeyboard");
        assert_eq!(v["force_reply"], true);
        assert_eq!(v["rows"][0][0]["type"]["data"], "Zm9v");
    }

    #[test]
    fn request_builders_are_exact_and_correlated() {
        let data = CallbackData::new("Zm9v").unwrap();
        let s = get_callback_query_answer_json(10, 20, &data, "tok");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "getCallbackQueryAnswer");
        assert_eq!(v["@extra"], "tok");
        assert_eq!(v["chat_id"], 10);
        assert_eq!(v["message_id"], 20);
        assert_eq!(v["payload"]["@type"], "callbackQueryPayloadData");
        assert_eq!(v["payload"]["data"], "Zm9v");

        let s = answer_callback_query_json(-7, "ok", true, "https://x", 5, "ctok");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "answerCallbackQuery");
        assert_eq!(v["@extra"], "ctok");
        assert_eq!(v["callback_query_id"], -7);
        assert_eq!(v["text"], "ok");
        assert_eq!(v["show_alert"], true);
        assert_eq!(v["url"], "https://x");
        assert_eq!(v["cache_time"], 5);

        let s = delete_chat_reply_markup_json(1, 99, "");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "deleteChatReplyMarkup");
        assert!(v.get("@extra").is_none());
        assert_eq!(v["chat_id"], 1);
        assert_eq!(v["message_id"], 99);

        let s = send_message_text_json(1, "hello", "tok");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["@type"], "sendMessage");
        assert_eq!(v["chat_id"], 1);
        assert!(v["topic_id"].is_null());
        assert!(v["reply_to"].is_null());
        assert!(v["options"].is_null());
        assert!(v["reply_markup"].is_null());
        assert_eq!(v["input_message_content"]["@type"], "inputMessageText");
        assert_eq!(v["input_message_content"]["text"]["text"], "hello");
    }

    #[test]
    fn controller_binds_reply_keyboard_per_chat_and_replaces() {
        let mut c = controller();
        ready(&mut c);
        let m1 = value(&show_keyboard(&[&["A"]]));
        c.on_message_reply_markup(1, 100, Some(&m1));
        assert_eq!(
            c.active_reply_keyboard(1)
                .unwrap()
                .button(0, 0)
                .unwrap()
                .text,
            "A"
        );
        assert_eq!(c.chat_keyboard_count(), 1);

        // A newer message for the same chat replaces the bound keyboard & message id.
        let m2 = value(&show_keyboard(&[&["B"]]));
        c.on_message_reply_markup(1, 101, Some(&m2));
        assert_eq!(
            c.active_reply_keyboard(1)
                .unwrap()
                .button(0, 0)
                .unwrap()
                .text,
            "B"
        );
        assert_eq!(c.chat_keyboard_count(), 1);

        // Another chat is independent.
        let m3 = value(&show_keyboard(&[&["C"]]));
        c.on_message_reply_markup(2, 200, Some(&m3));
        assert_eq!(c.chat_keyboard_count(), 2);
        assert_eq!(
            c.active_reply_keyboard(1)
                .unwrap()
                .button(0, 0)
                .unwrap()
                .text,
            "B"
        );
        assert_eq!(
            c.active_reply_keyboard(2)
                .unwrap()
                .button(0, 0)
                .unwrap()
                .text,
            "C"
        );

        // Auth reset drops everything and nothing stale is usable.
        c.set_auth_not_ready();
        assert_eq!(c.chat_keyboard_count(), 0);
        assert!(c.active_reply_keyboard(1).is_none());
    }

    #[test]
    fn press_reply_text_sends_text_and_dismisses_one_time() {
        let mut c = controller();
        ready(&mut c);
        let m = value(&show_keyboard(&[&["A"]]));
        c.on_message_reply_markup(1, 100, Some(&m));

        let cmds = c.press_reply_text(1, 0, 0);
        assert!(
            matches!(&cmds[0], Command::ReplyText { chat_id: 1, message_id: 100, text } if text == "A")
        );
        // one_time keyboard -> a correlated dismissal request with the exact id.
        assert!(
            matches!(&cmds[1], Command::Send(s) if s.contains("deleteChatReplyMarkup") && s.contains("\"message_id\":100"))
        );

        // Out-of-range and unknown chat are no-ops.
        assert!(c.press_reply_text(1, 0, 9).is_empty());
        assert!(c.press_reply_text(9, 0, 0).is_empty());
    }

    #[test]
    fn press_reply_text_notes_untyped_buttons() {
        let mut c = controller();
        ready(&mut c);
        // A request-phone button is not dispatched; it is noted.
        let m = value(
            &json!({
                "@type": "replyMarkupShowKeyboard",
                "rows": [[
                    {"@type":"keyboardButton","text":"Call","icon_custom_emoji_id":0,
                     "style":{"@type":"buttonStyleDefault"},
                     "type":{"@type":"keyboardButtonTypeRequestPhoneNumber"}}
                ]],
                "one_time": false,
            })
            .to_string(),
        );
        c.on_message_reply_markup(1, 100, Some(&m));
        let cmds = c.press_reply_text(1, 0, 0);
        assert!(matches!(
            &cmds[..],
            [Command::Unsupported(UnsupportedIntent::ReplyButton(
                KeyboardButtonType::RequestPhoneNumber
            ))]
        ));
    }

    #[test]
    fn replayed_markup_preserves_callback_but_replaced_markup_retires_it() {
        let mut c = controller();
        ready(&mut c);
        let markup = value(&inline_callback_markup("Zm9v"));
        c.on_message_reply_markup(1, 100, Some(&markup));
        let request = c.press_inline(1, 100, 0, 0);
        let extra = extra_of(&request[0]).unwrap();
        c.on_message_reply_markup(1, 100, Some(&markup));
        assert_eq!(c.pending_callback_count(), 1);
        c.on_message_reply_markup(1, 100, None);
        assert!(c.press_inline(1, 100, 0, 0).is_empty());
        assert!(
            c.on_reply(
                &json!({
                    "@type": "callbackQueryAnswer",
                    "@extra": extra,
                    "text": "stale answer",
                })
                .to_string()
            )
            .is_empty()
        );
    }

    #[test]
    fn press_inline_callback_correlates_and_on_reply_sanitizes() {
        let mut c = controller();
        ready(&mut c);
        let m = value(&inline_callback_markup("Zm9v"));
        c.on_message_reply_markup(1, 100, Some(&m));

        let cmds = c.press_inline(1, 100, 0, 0);
        let token = extra_of(&cmds[0]).expect("callback request must be correlated");
        assert!(matches!(&cmds[0], Command::Send(s) if s.contains("getCallbackQueryAnswer")));
        assert_eq!(c.pending_callback_count(), 1);

        // A correlated answer with control chars + non-HTTPS URL -> safe, sanitized.
        let reply = json!({
            "@type": "callbackQueryAnswer",
            "@extra": token,
            "text": "A\u{0}\u{1b}\nchoice",
            "show_alert": true,
            "url": "http://x.example/app",
        })
        .to_string();
        let out = c.on_reply(&reply);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Command::CallbackAnswer {
                text,
                show_alert,
                url,
            } => {
                assert_eq!(text, "A\nchoice");
                assert!(url.is_none(), "non-HTTPS URL must not open");
                assert!(*show_alert);
            }
            other => panic!("expected CallbackAnswer, got {other:?}"),
        }
        assert_eq!(c.pending_callback_count(), 0);

        // A foreign @extra is ignored.
        assert!(
            c.on_reply(r#"{"@type":"callbackQueryAnswer","@extra":"nope","text":"x"}"#)
                .is_empty()
        );
    }

    #[test]
    fn callback_timeout_rejects() {
        let mut c = controller();
        ready(&mut c);
        let m = value(&inline_callback_markup("Zm9v"));
        c.on_message_reply_markup(1, 100, Some(&m));
        c.press_inline(1, 100, 0, 0);
        assert_eq!(c.pending_callback_count(), 1);

        // Before the deadline: nothing.
        assert!(c.tick(Instant::now()).is_empty());
        // After the (short) deadline: rejected, pending cleared.
        let out = c.tick(Instant::now() + DEFAULT_CALLBACK_TIMEOUT + Duration::from_secs(1));
        assert!(matches!(
            &out[..],
            [Command::Rejected {
                reason: RejectReason::CallbackTimeout
            }]
        ));
        assert_eq!(c.pending_callback_count(), 0);
    }

    #[test]
    fn stale_epoch_reply_is_discarded() {
        let mut c = controller();
        ready(&mut c);
        let m = value(&inline_callback_markup("Zm9v"));
        c.on_message_reply_markup(1, 100, Some(&m));
        let cmds = c.press_inline(1, 100, 0, 0);
        let token = extra_of(&cmds[0]).unwrap();

        // Auth advances -> pending is dropped, so a late answer is a no-op.
        c.set_auth_ready();
        assert_eq!(c.pending_callback_count(), 0);
        let reply = json!({"@type":"callbackQueryAnswer","@extra":token,"text":"late"}).to_string();
        assert!(c.on_reply(&reply).is_empty());
    }

    #[test]
    fn on_chat_reply_markup_null_clears_keyboard() {
        let mut c = controller();
        ready(&mut c);
        let m = value(&show_keyboard(&[&["A"]]));
        c.on_message_reply_markup(1, 100, Some(&m));
        assert!(c.active_reply_keyboard(1).is_some());

        // updateChatReplyMarkup with a null reply_markup_message clears it.
        c.on_chat_reply_markup(1, None, None);
        assert!(c.active_reply_keyboard(1).is_none());
        assert_eq!(c.chat_keyboard_count(), 0);
    }

    #[test]
    fn historical_markup_cannot_replace_the_authoritative_keyboard() {
        let mut c = controller();
        ready(&mut c);
        let snapshot = |chat_id, id, reply_markup| {
            json!({
                "@type": "message", "chat_id": chat_id, "id": id,
                "is_outgoing": false, "reply_markup": reply_markup
            })
        };
        let current = snapshot(1, 200, value(&show_keyboard(&[&["Current"]])));
        c.on_chat_reply_markup(1, None, Some(&current));
        let old = snapshot(1, 100, value(&show_keyboard(&[&["Old"]])));
        c.observe_message_snapshot(1, &old);
        assert_eq!(c.active_reply_message(1), Some(200));

        let inline = snapshot(2, 101, value(&inline_callback_markup("Zm9v")));
        c.observe_message_snapshot(1, &inline);
        assert!(c.inline_markup(1, 101).is_none());
        c.observe_message_snapshot(2, &inline);
        assert!(c.inline_markup(2, 101).is_some());
        c.retire_message(2, 101);
        c.retire_message(1, 200);
        assert!(c.inline_markup(2, 101).is_none());
        assert!(c.active_reply_message(1).is_none());
    }

    /// Build a message with an explicit `sender_id`, optional scheduling state,
    /// and the given reply markup, for the strict `updateChatReplyMarkup` scope tests.
    fn scoped_message(
        chat_id: i64,
        id: i64,
        is_outgoing: bool,
        sender_user_id: i64,
        scheduled: bool,
        reply_markup: Value,
    ) -> Value {
        json!({
            "@type": "message",
            "chat_id": chat_id,
            "id": id,
            "is_outgoing": is_outgoing,
            "scheduling_state": if scheduled {
                json!({"@type":"messageSchedulingStateSendAtDate","send_date":0})
            } else {
                Value::Null
            },
            "sender_id": {"@type": "messageSenderUser", "user_id": sender_user_id},
            "reply_markup": reply_markup,
        })
    }

    #[test]
    fn update_chat_reply_markup_requires_exact_bot_sender() {
        let mut c = controller();
        ready(&mut c);
        let bot = 42_i64;
        let kb = value(&show_keyboard(&[&["A"]]));

        // A message from a different sender is not authoritative: clears.
        let foreign = scoped_message(1, 200, false, 7, false, kb.clone());
        c.on_chat_reply_markup(1, Some(bot), Some(&foreign));
        assert!(c.active_reply_keyboard(1).is_none());

        // An authoritative message from the exact bot peer installs the keyboard.
        let mine = scoped_message(1, 201, false, bot, false, kb.clone());
        let cmds = c.on_chat_reply_markup(1, Some(bot), Some(&mine));
        assert!(cmds.is_empty());
        assert_eq!(c.active_reply_message(1), Some(201));
        assert_eq!(c.active_reply_keyboard(1).map(|k| k.rows.len()), Some(1));
    }

    #[test]
    fn update_chat_reply_markup_rejects_outgoing_and_scheduled_messages() {
        let mut c = controller();
        ready(&mut c);
        let bot = 42_i64;
        let kb = value(&show_keyboard(&[&["A"]]));

        // Outgoing (our own) message: not the bot's authoritative keyboard.
        let outgoing = scoped_message(1, 200, true, bot, false, kb.clone());
        c.on_chat_reply_markup(1, Some(bot), Some(&outgoing));
        assert!(c.active_reply_keyboard(1).is_none());

        // A scheduled message is never the current reply markup.
        let scheduled = scoped_message(1, 201, false, bot, true, kb.clone());
        c.on_chat_reply_markup(1, Some(bot), Some(&scheduled));
        assert!(c.active_reply_keyboard(1).is_none());

        // A foreign chat id is never authoritative for this chat.
        let other_chat = scoped_message(2, 202, false, bot, false, kb.clone());
        c.on_chat_reply_markup(1, Some(bot), Some(&other_chat));
        assert!(c.active_reply_keyboard(1).is_none());
    }

    #[test]
    fn update_chat_reply_markup_replaces_and_newer_wins() {
        let mut c = controller();
        ready(&mut c);
        let bot = 42_i64;

        let older = scoped_message(
            1,
            100,
            false,
            bot,
            false,
            value(&show_keyboard(&[&["Old"]])),
        );
        c.on_chat_reply_markup(1, Some(bot), Some(&older));
        assert_eq!(c.active_reply_message(1), Some(100));

        // A newer authoritative message replaces the prior keyboard (no stacking).
        let newer = scoped_message(
            1,
            300,
            false,
            bot,
            false,
            value(&show_keyboard(&[&["New"]])),
        );
        c.on_chat_reply_markup(1, Some(bot), Some(&newer));
        assert_eq!(c.active_reply_message(1), Some(300));
        assert_eq!(c.chat_keyboard_count(), 1);

        // The old historical message cannot reactivate after the newer one.
        c.on_chat_reply_markup(1, Some(bot), Some(&older));
        assert_eq!(c.active_reply_message(1), Some(300));
    }

    #[test]
    fn update_chat_reply_markup_with_scopeless_bot_installs_on_show() {
        // When no bot peer is configured (future group scope), only the inbound +
        // exact-chat rules are enforced; a ShowKeyboard message installs.
        let mut c = controller();
        ready(&mut c);
        let msg = json!({
            "@type": "message", "chat_id": 1, "id": 55,
            "is_outgoing": false,
            "reply_markup": value(&show_keyboard(&[&["A"]]))
        });
        c.on_chat_reply_markup(1, None, Some(&msg));
        assert_eq!(c.active_reply_message(1), Some(55));
    }

    #[test]
    fn detach_chat_clears_keyboard_inline_and_callbacks() {
        let mut c = controller();
        ready(&mut c);
        let kb = value(&show_keyboard(&[&["A"]]));
        c.on_chat_reply_markup(1, None, Some(&scoped_message(1, 50, false, 42, false, kb)));
        c.on_message_reply_markup(1, 60, Some(&value(&inline_callback_markup("Zm9v"))));

        c.detach_chat(1);
        assert!(c.active_reply_keyboard(1).is_none());
        assert!(c.inline_markup(1, 60).is_none());
        let _ = c.press_inline(1, 60, 0, 0);
        // A chat that was never attached stays untouched.
        c.on_message_reply_markup(2, 70, Some(&value(&inline_callback_markup("Zm9v"))));
        c.detach_chat(1);
        assert!(c.inline_markup(2, 70).is_some());
    }

    #[test]
    fn observe_message_markup_only_records_inline() {
        let mut c = controller();
        ready(&mut c);
        let show = value(&show_keyboard(&[&["A"]]));
        let inline = value(&inline_callback_markup("Zm9v"));

        // An ordinary ShowKeyboard in history never installs (authoritative).
        let _ = c.observe_message_markup(1, 100, &show);
        assert!(c.active_reply_keyboard(1).is_none());

        // An inline markup is recorded per exact message.
        c.observe_message_markup(1, 101, &inline);
        assert!(c.inline_markup(1, 101).is_some());
        assert!(c.inline_markup(1, 102).is_none());
    }

    #[test]
    fn inline_web_app_emits_scoped_intent_not_a_native_request() {
        let mut c = controller();
        ready(&mut c);
        let m = value(
            &json!({
                "@type": "replyMarkupInlineKeyboard",
                "rows": [[
                    {"@type":"inlineKeyboardButton","text":"App","icon_custom_emoji_id":0,
                     "style":{"@type":"buttonStyleDefault"},
                     "type":{"@type":"inlineKeyboardButtonTypeWebApp","url":"https://app.example"}}
                ]],
                "force_reply": false,
            })
            .to_string(),
        );
        c.on_message_reply_markup(1, 100, Some(&m));
        let cmds = c.press_inline(1, 100, 0, 0);
        assert!(matches!(
            &cmds[..],
            [Command::OpenWebApp { chat_id: 1, message_id: 100, url }]
                if url == "https://app.example"
        ));
    }

    #[test]
    fn pending_callbacks_are_bounded() {
        let cfg = Config {
            max_pending_callbacks: 1,
            ..Default::default()
        };
        let mut c = BotKeyboard::new(cfg);
        ready(&mut c);
        // An already-sent callback is not displaced to make room for a new one.
        c.on_message_reply_markup(1, 100, Some(&value(&inline_callback_markup("Zm9v"))));
        c.on_message_reply_markup(1, 101, Some(&value(&inline_callback_markup("Zm9v"))));
        assert_eq!(c.press_inline(1, 100, 0, 0).len(), 1);
        assert!(c.press_inline(1, 100, 0, 0).is_empty());
        assert!(c.press_inline(1, 101, 0, 0).is_empty());
        assert_eq!(c.pending_callback_count(), 1);
        c.leave_chat(1);
        assert_eq!(c.pending_callback_count(), 0);
        assert!(is_keyboard_extra("fzkb0"));
        assert!(is_keyboard_extra("fzkb12a"));
        assert!(!is_keyboard_extra("fzkb00"));
        assert!(!is_keyboard_extra("fzkb:12a"));
    }

    #[test]
    fn callback_payload_parse_and_answer_builder() {
        // Parsing a callback query payload.
        let p = value(r#"{"@type":"callbackQueryPayloadData","data":"Zm9v"}"#);
        assert_eq!(
            CallbackQueryPayload::parse(&p),
            Some(CallbackQueryPayload::Data {
                data: CallbackData::new("Zm9v").unwrap()
            })
        );
        let gp = value(r#"{"@type":"callbackQueryPayloadGame","game_short_name":"snake"}"#);
        assert_eq!(
            CallbackQueryPayload::parse(&gp),
            Some(CallbackQueryPayload::Game {
                game_short_name: "snake".into()
            })
        );
        assert!(
            CallbackQueryPayload::parse(&value(r#"{"@type":"whatever"}"#))
                .is_some_and(|x| matches!(x, CallbackQueryPayload::Unsupported(_)))
        );
    }

    #[test]
    fn url_button_press_opens_https_only() {
        let mut c = controller();
        ready(&mut c);
        let mk = |url: &str| {
            value(
                &json!({
                    "@type": "replyMarkupInlineKeyboard",
                    "rows": [[
                        {"@type":"inlineKeyboardButton","text":"L","icon_custom_emoji_id":0,
                         "style":{"@type":"buttonStyleDefault"},
                         "type":{"@type":"inlineKeyboardButtonTypeUrl","url":url}}
                    ]],
                    "force_reply": false,
                })
                .to_string(),
            )
        };
        let https = mk("https://ok.example/a?x=1");
        c.on_message_reply_markup(1, 100, Some(&https));
        let out = c.press_inline(1, 100, 0, 0);
        assert!(matches!(&out[..], [Command::OpenUrl { .. }]));

        let http = mk("http://nope.example");
        c.on_message_reply_markup(1, 101, Some(&http));
        let out = c.press_inline(1, 101, 0, 0);
        assert!(matches!(
            &out[..],
            [Command::Rejected {
                reason: RejectReason::Url(UrlError::NotHttps)
            }]
        ));
    }
}
