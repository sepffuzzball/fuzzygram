//! Bounded, correlated **proxy-settings** controller + egui render.
//!
//! This module owns the *state* of TDLib's proxy list. It issues the exact correlated
//! TDLib requests (`getProxies`, `addProxy`, `editProxy`, `enableProxy`, `disableProxy`,
//! `removeProxy`, `pingProxy`, `getInternalLinkType`), and routes raw replies/updates back
//! into that state. It never touches the session and never draws anything itself except
//! through the [`show`] render helper, which the lead calls each frame with the live
//! controller and a caller-owned [`ProxyUiState`].
//!
//! # What this module owns
//!
//! - **The proxy list.** Each row is an [`AddedProxy`] (id, last-used date, enabled flag,
//!   comment, and the [`Proxy`] spec). The list is authoritative and only changes from
//!   TDLib replies: a `getProxies` reply replaces it, and every successful
//!   add/edit/enable/disable/remove triggers a fresh `getProxies` so the UI never guesses
//!   server truth (no optimistic mutation).
//! - **The add/edit form validation.** Server hostname/IP, port range, and the MTProto
//!   secret are validated *client-side* before a request is sent; an invalid proxy is never
//!   sent to TDLib (fail closed) and instead surfaces a user-visible error.
//! - **The proxy-link import flow.** A `tg://proxy` / `https://t.me/proxy` / `tg://socks`
//!   link is parsed by `getInternalLinkType` (correlated), then **staged** for an explicit
//!   confirmation showing `server:port` + type only; `addProxy` is only sent after the user
//!   confirms.
//! - **Connection state.** [`connect`](ProxySettings::connection_state) maps
//!   `updateConnectionState` into a [`ConnectionState`] getter.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation.** The proxy list changes only from TDLib replies. A
//!   mutation click never flips local state until the server confirms.
//! * **Exact correlation + epoch discard.** Every request is stamped with a unique
//!   [`TOKEN_PREFIX`]-prefixed `@extra`. At most one request of each *kind* is in flight at
//!   a time (a newer request of the same kind replaces the older, whose late reply is
//!   dropped); a reply is applied only for the matching token **and** the current auth
//!   epoch. Clearing pending state on [`set_auth_ready`](ProxySettings::set_auth_ready) /
//!   [`set_auth_not_ready`](ProxySettings::set_auth_not_ready) means no stale reply can ever
//!   resurrect old state.
//! * **Fail closed.** Adding/editing an invalid proxy, or a proxy list reply that is an
//!   `error`, leaves the list as it was. The proxy-id delete is **armed** first and only
//!   fires on an explicit second confirmation.
//! * **Redacted secrets.** A proxy's `password` and MTProto `secret` never appear in
//!   `Debug` output (they render as `••••`), and a `pingProxy`/`getProxies` request never
//!   logs them because the render never formats them into an error string.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! proxy server:string port:int32 type:ProxyType = Proxy;                            // :10029
//! proxyTypeSocks5 username:string password:string = ProxyType;                      // :11308
//! proxyTypeHttp   username:string password:string http_only:Bool = ProxyType;       // :11314
//! proxyTypeMtproto secret:string = ProxyType;                                       // :11317
//! addedProxy id:int32 last_used_date:int32 is_enabled:Bool comment:string
//!     proxy:proxy = AddedProxy;                                                     // :11333
//! addedProxies proxies:vector<addedProxy> = AddedProxies;                           // :11336
//! internalLinkTypeProxy proxy:proxy = InternalLinkType;                             // :10743
//! getInternalLinkType link:string = InternalLinkType;                               // :14953
//! addProxy proxy:proxy enable:Bool comment:string = AddedProxy;                     // :18468
//! editProxy proxy_id:int32 proxy:proxy enable:Bool comment:string = AddedProxy;     // :18475
//! enableProxy proxy_id:int32 = Ok;                                                  // :18478
//! disableProxy = Ok;                                                                 // :18481
//! removeProxy proxy_id:int32 = Ok;                                                   // :18484
//! getProxies = AddedProxies;                                                         // :18487
//! pingProxy proxy:proxy = Seconds;                                                   // :18491
//! seconds seconds:double = Seconds;                                                  // :11282
//! connectionState* :11128-11140; updateConnectionState state:ConnectionState;        // :12299
//! ```
//!
//! `int32` ids are sent as JSON numbers (per the schema). Proxy secrets are sent exactly as
//! typed (TDLib's `ProxySecret::from_link` accepts hex or base64url), so no secret is
//! transformed or logged.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value, json};

use super::mini_apps::Epoch;
use super::tg_links;

/// Prefix for every `@extra` token this module generates. Chosen to be neither a prefix of,
/// nor prefixed by, any other `fz…` tag in the crate.
pub const TOKEN_PREFIX: &str = "fzpx";

/// Maximum allowed proxy server length (hostname/IP), in bytes.
pub const MAX_SERVER_LEN: usize = 253;
/// Minimum MTProto secret byte length accepted by TDLib (`ProxySecret::from_binary`).
const MT_PROTO_MIN_BYTES: usize = 16;
/// Maximum MTProto secret byte length (17 + max domain name) accepted by TDLib.
const MT_PROTO_MAX_BYTES: usize = 17 + MAX_SERVER_LEN;
/// The placeholder printed in place of a secret in `Debug` output.
const REDACTED: &str = "••••";
/// Maximum number of latency samples kept per proxy (bounded ring).
const LATENCY_HISTORY_LEN: usize = 10;
/// How long the connection must stay non-Ready before auto-switch considers switching.
const AUTO_SWITCH_NOT_READY_THRESHOLD: Duration = Duration::from_secs(30);
/// Minimum interval between two auto-switches.
const AUTO_SWITCH_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Whether `extra` is one of this module's own correlation tokens (a `fzpx` hex token).
#[must_use]
pub fn is_proxy_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

// ----------------------------------------------------------------- proxy types

/// The concrete kind of proxy, mirroring the `ProxyType` polymorphic class. Used by the
/// form as a type selector and for display labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyKind {
    Socks5,
    Http,
    Mtproto,
}

impl ProxyKind {
    /// A human-readable label for the kind.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ProxyKind::Socks5 => "SOCKS5",
            ProxyKind::Http => "HTTP",
            ProxyKind::Mtproto => "MTProto",
        }
    }
}

/// A TDLib proxy type (SOCKS5 / HTTP / MTProto). The sensitive fields — `password` and
/// `secret` — are redacted from `Debug`, so logging a proxy never leaks credentials.
#[derive(Clone, PartialEq, Eq)]
pub enum ProxyType {
    /// `proxyTypeSocks5`.
    Socks5 { username: String, password: String },
    /// `proxyTypeHttp`.
    Http {
        username: String,
        password: String,
        http_only: bool,
    },
    /// `proxyTypeMtproto`.
    Mtproto { secret: String },
}

impl ProxyType {
    /// The kind of this proxy type.
    #[must_use]
    pub fn kind(&self) -> ProxyKind {
        match self {
            ProxyType::Socks5 { .. } => ProxyKind::Socks5,
            ProxyType::Http { .. } => ProxyKind::Http,
            ProxyType::Mtproto { .. } => ProxyKind::Mtproto,
        }
    }

    fn to_json(&self) -> Value {
        match self {
            ProxyType::Socks5 { username, password } => json!({
                "@type": "proxyTypeSocks5",
                "username": username,
                "password": password,
            }),
            ProxyType::Http {
                username,
                password,
                http_only,
            } => json!({
                "@type": "proxyTypeHttp",
                "username": username,
                "password": password,
                "http_only": http_only,
            }),
            ProxyType::Mtproto { secret } => json!({
                "@type": "proxyTypeMtproto",
                "secret": secret,
            }),
        }
    }
}

impl fmt::Debug for ProxyType {
    // Never reveal a password or an MTProto secret in logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProxyType::Socks5 { username, .. } => {
                write!(
                    f,
                    "Socks5 {{ username: {username:?}, password: {REDACTED} }}"
                )
            }
            ProxyType::Http { username, .. } => {
                write!(f, "Http {{ username: {username:?}, password: {REDACTED} }}")
            }
            ProxyType::Mtproto { .. } => write!(f, "Mtproto {{ secret: {REDACTED} }}"),
        }
    }
}

/// A TDLib `proxy` spec: server, port, and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    /// Proxy server domain or IP address.
    pub server: String,
    /// Proxy server port.
    pub port: i32,
    /// Type of the proxy.
    pub proxy_type: ProxyType,
}

impl Proxy {
    /// `server:port` for display (never includes the secret).
    #[must_use]
    pub fn address(&self) -> String {
        format!("{}:{}", self.server, self.port)
    }
}

/// A TDLib `addedProxy` row in the proxy list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedProxy {
    /// Unique identifier of the proxy.
    pub id: i32,
    /// Unix timestamp when the proxy was last used; 0 if never.
    pub last_used_date: i32,
    /// Whether the proxy is enabled now.
    pub is_enabled: bool,
    /// Comment for the proxy added by the user.
    pub comment: String,
    /// The proxy spec.
    pub proxy: Proxy,
}

// ------------------------------------------------------------------- errors

/// Why a proxy spec failed client-side validation. `Display` never includes a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyError {
    /// The server string was empty.
    ServerEmpty,
    /// The server string exceeded [`MAX_SERVER_LEN`].
    ServerTooLong,
    /// The server string contained whitespace or a control character.
    ServerInvalidChars,
    /// The port was outside the valid 1-65535 range.
    PortOutOfRange,
    /// The MTProto secret was not a valid hex/base64url secret of an acceptable length.
    InvalidMtprotoSecret,
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProxyError::ServerEmpty => f.write_str("server is required"),
            ProxyError::ServerTooLong => f.write_str("server is too long (max 253 chars)"),
            ProxyError::ServerInvalidChars => {
                f.write_str("server must not contain whitespace or control characters")
            }
            ProxyError::PortOutOfRange => f.write_str("port must be between 1 and 65535"),
            ProxyError::InvalidMtprotoSecret => {
                f.write_str("invalid MTProto secret (expected 16+ bytes hex or base64url)")
            }
        }
    }
}

// ----------------------------------------------------------------- validation

/// Validate a proxy server hostname/IP: non-empty, ≤ [`MAX_SERVER_LEN`], and free of
/// whitespace/control characters.
pub fn validate_server(server: &str) -> Result<(), ProxyError> {
    if server.is_empty() {
        return Err(ProxyError::ServerEmpty);
    }
    if server.chars().count() > MAX_SERVER_LEN {
        return Err(ProxyError::ServerTooLong);
    }
    if server.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ProxyError::ServerInvalidChars);
    }
    Ok(())
}

/// Validate a proxy port: 1-65535.
pub fn validate_port(port: i32) -> Result<(), ProxyError> {
    if (1..=65535).contains(&port) {
        Ok(())
    } else {
        Err(ProxyError::PortOutOfRange)
    }
}

/// Decode a hex string into bytes, if it is valid hex of even length.
fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|c| {
            let hi = (c[0] as char).to_digit(16)?;
            let lo = (c[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

/// Decode an unpadded (or optionally padded) base64url string into bytes.
fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    if s.is_empty() {
        return Some(Vec::new());
    }
    if s.len() % 4 == 1 {
        return None; // impossible base64 length
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for ch in s.chars() {
        let v = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '-' => 62,
            '_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// Validate a decoded MTProto secret against TDLib's `ProxySecret::from_binary` rules:
/// 16 bytes, or 17 bytes starting with `0xdd` (fake TLS), or ≥18 bytes starting with `0xee`
/// (domain spoofing) and ≤ [`MT_PROTO_MAX_BYTES`].
fn mtproto_bytes_valid(bytes: &[u8]) -> bool {
    let n = bytes.len();
    (n == MT_PROTO_MIN_BYTES)
        || (n == MT_PROTO_MIN_BYTES + 1 && bytes[0] == 0xdd)
        || ((MT_PROTO_MIN_BYTES + 2..=MT_PROTO_MAX_BYTES).contains(&n) && bytes[0] == 0xee)
}

/// Whether `secret` is a syntactically valid MTProto secret (hex or base64url, per TDLib).
#[must_use]
pub fn is_valid_mtproto_secret(secret: &str) -> bool {
    if let Some(bytes) = hex_decode(secret) {
        return mtproto_bytes_valid(&bytes);
    }
    if let Some(bytes) = base64url_decode(secret) {
        return mtproto_bytes_valid(&bytes);
    }
    false
}

/// Fully validate a proxy spec (server, port, and per-type). Used by the form as a safety
/// net so an invalid proxy is never sent to TDLib.
pub fn validate_proxy(proxy: &Proxy) -> Result<(), ProxyError> {
    validate_server(&proxy.server)?;
    validate_port(proxy.port)?;
    if let ProxyType::Mtproto { secret } = &proxy.proxy_type
        && !is_valid_mtproto_secret(secret)
    {
        return Err(ProxyError::InvalidMtprotoSecret);
    }
    Ok(())
}

// ----------------------------------------------------------- connection state

/// The current connection state, mirrored from `updateConnectionState`. For display only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionState {
    /// Waiting for the network to become available.
    #[default]
    WaitingForNetwork,
    /// Establishing a connection with a proxy server.
    ConnectingToProxy,
    /// Establishing a connection to the Telegram servers.
    Connecting,
    /// Downloading data expected to be received while the application was offline.
    Updating,
    /// There is a working connection to the Telegram servers.
    Ready,
}

impl ConnectionState {
    /// A human-readable label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ConnectionState::WaitingForNetwork => "Waiting for network",
            ConnectionState::ConnectingToProxy => "Connecting to proxy",
            ConnectionState::Connecting => "Connecting",
            ConnectionState::Updating => "Updating",
            ConnectionState::Ready => "Ready",
        }
    }

    fn from_type_str(s: &str) -> Option<ConnectionState> {
        match s {
            "connectionStateWaitingForNetwork" => Some(ConnectionState::WaitingForNetwork),
            "connectionStateConnectingToProxy" => Some(ConnectionState::ConnectingToProxy),
            "connectionStateConnecting" => Some(ConnectionState::Connecting),
            "connectionStateUpdating" => Some(ConnectionState::Updating),
            "connectionStateReady" => Some(ConnectionState::Ready),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ commands

/// An output side-effect the lead must perform.
#[derive(Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim.
    Send(String),
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Send(json) => write!(f, "Send({})", redact_request(json)),
        }
    }
}

// ---------------------------------------------------------------- controller

/// The kinds of correlated request this controller issues. At most one request of each kind
/// is in flight at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReqKind {
    GetProxies,
    AddProxy,
    EditProxy,
    EnableProxy,
    DisableProxy,
    RemoveProxy,
    GetInternalLinkType,
}

/// Context needed to apply a correlated reply for a specific request kind.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingCtx {
    GetProxies,
    AddProxy { enable: bool },
    EditProxy { proxy_id: i32 },
    EnableProxy { proxy_id: i32 },
    DisableProxy,
    RemoveProxy { proxy_id: i32 },
    Ping { proxy_id: i32 },
    GetInternalLinkType,
}

/// A pending, not-yet-correlated request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    epoch: Epoch,
    ctx: PendingCtx,
}

/// A per-proxy ping outcome (rounded milliseconds, or an error message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingOutcome {
    /// The ping succeeded in the given number of milliseconds.
    Success { millis: i64 },
    /// The ping failed with a user-visible message.
    Error { message: String },
}

/// A single latency sample for a proxy (used to draw the bounded history). Carries no
/// secret, so it is safe to `Debug`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencySample {
    /// The ping succeeded in the given number of milliseconds.
    Ok { millis: i64 },
    /// The ping failed (the sample is recorded so auto-switch never trusts it).
    Failed,
}

/// The proxy-settings controller. The lead owns it, advances auth via
/// [`set_auth_ready`](ProxySettings::set_auth_ready)/[`set_auth_not_ready`](ProxySettings::set_auth_not_ready),
/// issues list/import/mutations via the `refresh`/`add_proxy`/… methods, routes raw replies
/// via [`on_reply`](ProxySettings::on_reply), and reads state through the getters to build a
/// UI snapshot. [`show`] draws the panel directly against this controller each frame.
#[derive(Debug)]
pub struct ProxySettings {
    ready: bool,
    epoch: Epoch,
    proxies: Vec<AddedProxy>,
    pending: HashMap<ReqKind, Pending>,
    /// One in-flight ping per proxy id (0 = no-proxy ping), tracked separately so
    /// `ping_all` can overlap pings across proxies while still superseding a ping of
    /// the same proxy.
    ping_pending: HashMap<i32, Pending>,
    next_token: u64,
    remove_pending: Option<i32>,
    conn_state: ConnectionState,
    error: Option<String>,
    staged_import: Option<Box<Proxy>>,
    pings: HashMap<i32, PingOutcome>,
    /// Bounded ring of the last [`LATENCY_HISTORY_LEN`] latency samples per proxy id.
    latency_hist: HashMap<i32, Vec<LatencySample>>,
    /// Whether opt-in auto-switch is enabled.
    auto_switch: bool,
    /// When the last auto-switch happened, for the 60s rate limit.
    last_switch: Option<Instant>,
    /// When the connection first left `Ready` (used by the auto-switch threshold).
    conn_not_ready_since: Option<Instant>,
    /// A user-visible notice describing the last auto-switch.
    auto_notice: Option<String>,
    /// The proxy id and human address an auto-switch is currently enabling, awaiting the
    /// correlated `enableProxy` reply. The success/error notice is only emitted once that
    /// reply arrives (never optimistically at issue time).
    auto_switch_pending: Option<(i32, String)>,
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxySettings {
    /// Builds a controller.
    #[must_use]
    pub fn new() -> Self {
        ProxySettings {
            ready: false,
            epoch: Epoch(0),
            proxies: Vec::new(),
            pending: HashMap::new(),
            ping_pending: HashMap::new(),
            next_token: 0,
            remove_pending: None,
            conn_state: ConnectionState::WaitingForNetwork,
            error: None,
            staged_import: None,
            pings: HashMap::new(),
            latency_hist: HashMap::new(),
            auto_switch: false,
            last_switch: None,
            conn_not_ready_since: None,
            auto_notice: None,
            auto_switch_pending: None,
        }
    }

    // --------------------------------------------------------------- lifecycle

    /// Mark auth as not ready: drop the whole proxy state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.proxies.clear();
        self.pending.clear();
        self.ping_pending.clear();
        self.remove_pending = None;
        self.conn_state = ConnectionState::WaitingForNetwork;
        self.error = None;
        self.staged_import = None;
        self.pings.clear();
        self.latency_hist.clear();
        self.last_switch = None;
        self.conn_not_ready_since = None;
        self.auto_notice = None;
        self.auto_switch_pending = None;
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior proxy state is discarded;
    /// a reply from before the reset is dropped.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.proxies.clear();
        self.pending.clear();
        self.ping_pending.clear();
        self.remove_pending = None;
        self.conn_state = ConnectionState::WaitingForNetwork;
        self.error = None;
        self.staged_import = None;
        self.pings.clear();
        self.latency_hist.clear();
        self.last_switch = None;
        self.conn_not_ready_since = None;
        self.auto_notice = None;
        self.auto_switch_pending = None;
        Vec::new()
    }

    /// Whether auth is ready (and proxy operations are meaningful). When false, the
    /// render disables all controls and shows a "Connecting to TDLib…" label instead
    /// of silently ignoring clicks.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Reflect a host-observed connection state into the controller for display. The
    /// host already parses `updateConnectionState` into [`model::ConnectionState`]; this
    /// maps it onto the controller's display state so the panel shows reality without the
    /// host having to fabricate raw JSON. Unknown states fall back to `Connecting`.
    pub fn set_connection_state(&mut self, state: &crate::telegram::model::ConnectionState) {
        use crate::telegram::model::ConnectionState as M;
        self.conn_state = match state {
            M::WaitingForNetwork => ConnectionState::WaitingForNetwork,
            M::Connecting => ConnectionState::Connecting,
            M::Updating => ConnectionState::Updating,
            M::Ready => ConnectionState::Ready,
            M::Other(raw) => {
                ConnectionState::from_type_str(raw).unwrap_or(ConnectionState::Connecting)
            }
        };
    }

    // ------------------------------------------------------------------ listing

    /// Request a fresh proxy list (`getProxies`). Replaces any in-flight list request.
    pub fn refresh(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::GetProxies,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::GetProxies,
            },
        );
        vec![Command::Send(
            json!({"@type": "getProxies", "@extra": token}).to_string(),
        )]
    }

    // ----------------------------------------------------------------- mutations

    /// Add a new proxy. Client-side validation is enforced: an invalid spec is never sent
    /// and instead surfaces a user-visible error (fail closed).
    pub fn add_proxy(&mut self, proxy: Proxy, enable: bool, comment: &str) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if let Err(e) = validate_proxy(&proxy) {
            self.error = Some(e.to_string());
            return Vec::new();
        }
        self.error = None;
        self.staged_import = None;
        self.remove_pending = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::AddProxy,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::AddProxy { enable },
            },
        );
        vec![Command::Send(add_proxy_json(
            &token, &proxy, enable, comment,
        ))]
    }

    /// Edit an existing proxy (by `proxy_id`). Enforces the same client-side validation.
    pub fn edit_proxy(
        &mut self,
        proxy_id: i32,
        proxy: Proxy,
        enable: bool,
        comment: &str,
    ) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if let Err(e) = validate_proxy(&proxy) {
            self.error = Some(e.to_string());
            return Vec::new();
        }
        self.error = None;
        self.remove_pending = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::EditProxy,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::EditProxy { proxy_id },
            },
        );
        vec![Command::Send(edit_proxy_json(
            &token, proxy_id, &proxy, enable, comment,
        ))]
    }

    /// Enable a specific proxy (TDLib disables all others).
    pub fn enable_proxy(&mut self, proxy_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::EnableProxy,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::EnableProxy { proxy_id },
            },
        );
        vec![Command::Send(
            json!({"@type": "enableProxy", "@extra": token, "proxy_id": proxy_id}).to_string(),
        )]
    }

    /// Disable the currently enabled proxy.
    pub fn disable_proxy(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::DisableProxy,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::DisableProxy,
            },
        );
        vec![Command::Send(
            json!({"@type": "disableProxy", "@extra": token}).to_string(),
        )]
    }

    /// Request removal of a proxy. Destructive, so it is **armed** first: the first call for
    /// a `proxy_id` records it as pending (returning no command), and a second call for the
    /// *same* id confirms and emits `removeProxy`. Arming a different id replaces the pending
    /// one. Fail closed: nothing is removed without an explicit confirm.
    pub fn request_remove(&mut self, proxy_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.remove_pending == Some(proxy_id) {
            self.remove_pending = None;
            self.error = None;
            let token = self.fresh_token();
            self.pending.insert(
                ReqKind::RemoveProxy,
                Pending {
                    token: token.clone(),
                    epoch: self.epoch,
                    ctx: PendingCtx::RemoveProxy { proxy_id },
                },
            );
            vec![Command::Send(
                json!({"@type": "removeProxy", "@extra": token, "proxy_id": proxy_id}).to_string(),
            )]
        } else {
            self.remove_pending = Some(proxy_id);
            Vec::new()
        }
    }

    /// Cancel a pending removal confirmation.
    pub fn cancel_remove(&mut self) -> Vec<Command> {
        self.remove_pending = None;
        Vec::new()
    }

    // --------------------------------------------------------------------- ping

    /// Ping the proxy with `proxy_id` from the current list, or (`id == 0`) ping a Telegram
    /// server without a proxy (TDLib's `proxy: null` case). One in-flight ping is allowed
    /// per proxy id; pings of different proxies may overlap, but a newer ping of the same
    /// proxy supersedes the older.
    pub fn ping_proxy(&mut self, proxy_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let proxy = if proxy_id == 0 {
            None
        } else {
            self.proxies
                .iter()
                .find(|p| p.id == proxy_id)
                .map(|p| p.proxy.clone())
        };
        if proxy_id != 0 && proxy.is_none() {
            return Vec::new(); // unknown row
        }
        let token = self.fresh_token();
        self.ping_pending.insert(
            proxy_id,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::Ping { proxy_id },
            },
        );
        vec![Command::Send(ping_json(&token, proxy.as_ref()))]
    }

    /// Queue a `pingProxy` for **every** configured proxy. One in-flight ping is allowed
    /// per proxy id (never a duplicate for a proxy already being pinged), so existing
    /// pings are preserved while new ones are queued for the rest.
    pub fn ping_all(&mut self) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        let mut cmds = Vec::new();
        let ids: Vec<i32> = self.proxies.iter().map(|p| p.id).collect();
        for id in ids {
            if self.ping_pending.contains_key(&id) {
                continue; // already in flight for this proxy
            }
            let proxy = self
                .proxies
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.proxy.clone());
            let Some(proxy) = proxy else {
                continue;
            };
            let token = self.fresh_token();
            self.ping_pending.insert(
                id,
                Pending {
                    token: token.clone(),
                    epoch: self.epoch,
                    ctx: PendingCtx::Ping { proxy_id: id },
                },
            );
            cmds.push(Command::Send(ping_json(&token, Some(&proxy))));
        }
        cmds
    }

    // ------------------------------------------------------------------- import

    /// Parse a proxy link (`tg://proxy` / `https://t.me/proxy` / `tg://socks`) via
    /// `getInternalLinkType`. On reply the parsed proxy is **staged** for an explicit
    /// confirmation; `addProxy` is only sent after [`confirm_import`](Proxy::confirm_import).
    pub fn import_link(&mut self, link: &str) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        self.error = None;
        self.staged_import = None;
        let token = self.fresh_token();
        self.pending.insert(
            ReqKind::GetInternalLinkType,
            Pending {
                token: token.clone(),
                epoch: self.epoch,
                ctx: PendingCtx::GetInternalLinkType,
            },
        );
        vec![Command::Send(
            json!({"@type": "getInternalLinkType", "@extra": token, "link": link}).to_string(),
        )]
    }

    /// Import a *pasted* proxy/socks link. Accepts `tg://proxy?…`, `tg://socks?…`,
    /// `https://t.me/proxy?…`, `t.me/socks?…` and routes them into the existing
    /// [`import_link`](ProxySettings::import_link) confirm path (the parse is still
    /// correlated and the proxy is still staged for an explicit confirmation). Anything
    /// else is rejected with a message that never echoes the (secret-bearing) link.
    pub fn import_pasted(&mut self, text: &str) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if text.trim().is_empty() {
            self.error = Some("paste a proxy or socks link".to_string());
            return Vec::new();
        }
        match tg_links::classify(text) {
            tg_links::TgLink::Proxy(link) => self.import_link(&link),
            // A pack link pasted into the proxy box is "not a proxy" (unchanged).
            tg_links::TgLink::Pack(_) | tg_links::TgLink::Other => {
                self.error = Some("not a proxy or socks link (expected tg://proxy, tg://socks, t.me/proxy, t.me/socks)".to_string());
                Vec::new()
            }
        }
    }

    /// Confirm a staged import: send `addProxy` for the parsed proxy. A no-op if nothing is
    /// staged.
    pub fn confirm_import(&mut self, enable: bool, comment: &str) -> Vec<Command> {
        let Some(proxy) = self.staged_import.clone() else {
            return Vec::new();
        };
        self.staged_import = None;
        self.add_proxy(*proxy, enable, comment)
    }

    /// Cancel a staged import (nothing is sent).
    pub fn cancel_import(&mut self) -> Vec<Command> {
        self.staged_import = None;
        Vec::new()
    }

    // ---------------------------------------------------------------- latency

    /// The bounded latency history for `proxy_id` (oldest first), or an empty slice if
    /// the proxy has not been pinged. Bounded to [`LATENCY_HISTORY_LEN`] samples.
    #[must_use]
    pub fn latency_history(&self, proxy_id: i32) -> &[LatencySample] {
        self.latency_hist
            .get(&proxy_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The most recent latency sample for `proxy_id`, if it has been pinged.
    #[must_use]
    pub fn last_latency(&self, proxy_id: i32) -> Option<LatencySample> {
        self.latency_hist
            .get(&proxy_id)
            .and_then(|v| v.last())
            .copied()
    }

    // --------------------------------------------------------------- auto-switch

    /// Enable or disable the opt-in auto-switch. Disabling clears the not-ready timer so
    /// re-enabling starts a fresh threshold.
    pub fn set_auto_switch(&mut self, enabled: bool) {
        self.auto_switch = enabled;
        if !enabled {
            self.conn_not_ready_since = None;
        }
    }

    /// Whether the opt-in auto-switch is enabled.
    #[must_use]
    pub fn auto_switch(&self) -> bool {
        self.auto_switch
    }

    /// A user-visible notice describing the last auto-switch, if any.
    #[must_use]
    pub fn last_auto_switch(&self) -> Option<&str> {
        self.auto_notice.as_deref()
    }

    /// The earliest instant the auto-switch logic may next change state, for the host to
    /// schedule a repaint. Considers the rate-limit window (one switch per interval) and the
    /// not-ready threshold. `None` while auto-switch is off or the controller is not ready.
    #[must_use]
    pub fn next_auto_switch_deadline(&self) -> Option<Instant> {
        if !self.ready || !self.auto_switch {
            return None;
        }
        let rate_limit = self.last_switch.map(|t| t + AUTO_SWITCH_MIN_INTERVAL);
        let not_ready = self
            .conn_not_ready_since
            .map(|t| t + AUTO_SWITCH_NOT_READY_THRESHOLD);
        [rate_limit, not_ready].into_iter().flatten().min()
    }

    /// Advance auto-switch logic at the current instant `now`. The caller passes a real
    /// `Instant` each frame; this module never calls `Instant::now()`.
    ///
    /// When auto-switch is enabled and either (a) the connection has been non-`Ready`
    /// for longer than the threshold, or (b) the newest ping of the currently enabled
    /// proxy failed, it picks the fastest proxy whose **last** ping succeeded (never an
    /// unpinged proxy) and enables it. At most one switch per 60 s. Returns the commands
    /// (an `enableProxy`) or an empty vector.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        if !self.ready || !self.auto_switch {
            return Vec::new();
        }
        // Maintain the not-ready timestamp without ever calling Instant::now().
        if self.conn_state == ConnectionState::Ready {
            self.conn_not_ready_since = None;
        } else if self.conn_not_ready_since.is_none() {
            self.conn_not_ready_since = Some(now);
        }

        let enabled = self.enabled_proxy_id();
        let enabled_failed =
            enabled.is_some_and(|id| self.last_latency(id) == Some(LatencySample::Failed));
        let not_ready_long = self
            .conn_not_ready_since
            .is_some_and(|t| now.duration_since(t) >= AUTO_SWITCH_NOT_READY_THRESHOLD);
        if !enabled_failed && !not_ready_long {
            return Vec::new();
        }
        // Rate limit: at most one switch per interval.
        if let Some(last) = self.last_switch
            && now.duration_since(last) < AUTO_SWITCH_MIN_INTERVAL
        {
            return Vec::new();
        }
        let Some(target) = self.best_pinged_proxy() else {
            return Vec::new(); // no proxy ever succeeded: never switch to an unpinged proxy
        };
        if Some(target) == enabled {
            return Vec::new(); // already on the fastest; nothing to do
        }
        let address = self
            .proxies
            .iter()
            .find(|p| p.id == target)
            .map(|p| p.proxy.address())
            .unwrap_or_else(|| target.to_string());
        let cmds = self.enable_proxy(target);
        self.last_switch = Some(now);
        // Don't claim success yet: the notice is only surfaced once the correlated
        // enableProxy reply for this exact proxy arrives (ok or error).
        self.auto_switch_pending = Some((target, address));
        cmds
    }

    /// The id of the currently enabled proxy, if any.
    fn enabled_proxy_id(&self) -> Option<i32> {
        self.proxies.iter().find(|p| p.is_enabled).map(|p| p.id)
    }

    /// The proxy id with the fastest **successful** last ping, or `None` if no proxy has
    /// ever succeeded (so auto-switch never trusts an unpinged proxy).
    fn best_pinged_proxy(&self) -> Option<i32> {
        self.proxies
            .iter()
            .filter_map(|p| match self.last_latency(p.id) {
                Some(LatencySample::Ok { millis }) => Some((p.id, millis)),
                _ => None,
            })
            .min_by_key(|(_, millis)| *millis)
            .map(|(id, _)| id)
    }

    // ------------------------------------------------------------ reply routing

    /// Route a raw TDLib reply/update. `updateConnectionState` is applied regardless of the
    /// auth epoch. Every correlated reply is applied only for the matching `fzpx` token *and*
    /// the current auth epoch; a foreign/stale token or a stale-epoch reply is dropped.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        if type_str(&v) == Some("updateConnectionState") {
            if let Some(state) = v
                .get("state")
                .and_then(|s| s.get("@type"))
                .and_then(Value::as_str)
                .and_then(ConnectionState::from_type_str)
            {
                self.conn_state = state;
            }
            return Vec::new();
        }
        if !self.ready {
            return Vec::new();
        }
        self.apply_correlated(&v)
    }

    fn apply_correlated(&mut self, v: &Value) -> Vec<Command> {
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_proxy_extra(extra) {
            return Vec::new();
        }
        // Per-proxy pings are tracked with one in-flight per proxy id, so check that map
        // first (a ping reply carries a unique token and only matches there).
        if let Some(proxy_id) = self.take_ping_pending(extra) {
            return self.apply_ping(&PendingCtx::Ping { proxy_id }, v);
        }
        // Find the pending request carrying exactly this token and current epoch.
        let pending = self
            .pending
            .iter()
            .find(|(_, p)| p.token == extra && p.epoch == self.epoch)
            .map(|(kind, p)| (*kind, p.ctx.clone()));
        let Some((kind, ctx)) = pending else {
            return Vec::new(); // stale/stale-epoch token: drop
        };
        self.pending.remove(&kind);
        match kind {
            ReqKind::GetProxies => self.apply_added_proxies(v),
            ReqKind::AddProxy
            | ReqKind::EditProxy
            | ReqKind::EnableProxy
            | ReqKind::DisableProxy
            | ReqKind::RemoveProxy => self.apply_ok_mutation(kind, &ctx, v),
            ReqKind::GetInternalLinkType => self.apply_internal_link_type(v),
        }
    }

    /// Take the ping-pending entry (if any) whose token matches `extra` and is in the
    /// current epoch, returning its proxy id.
    fn take_ping_pending(&mut self, extra: &str) -> Option<i32> {
        let id = self
            .ping_pending
            .iter()
            .find(|(_, p)| p.token == extra && p.epoch == self.epoch)
            .map(|(id, _)| *id);
        if let Some(id) = id {
            self.ping_pending.remove(&id);
        }
        id
    }

    fn apply_added_proxies(&mut self, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("addedProxies") {
            self.proxies = parse_added_proxies(v);
            self.error = None;
        } else if type_str(v) == Some("error") {
            self.set_error(v); // fail closed: list unchanged
        }
        Vec::new()
    }

    /// A mutation reply: on `ok`/`addedProxy`, trigger a fresh `getProxies` (no optimistic
    /// mutation). On an `error`, surface the message.
    fn apply_ok_mutation(&mut self, kind: ReqKind, ctx: &PendingCtx, v: &Value) -> Vec<Command> {
        match (type_str(v), ctx) {
            (Some("ok"), _)
            | (Some("addedProxy"), PendingCtx::AddProxy { .. })
            | (Some("addedProxy"), PendingCtx::EditProxy { .. }) => {
                // Clear the removal confirmation that a mutation may have superseded.
                self.error = None;
                // An auto-switch enableProxy is only confirmed *once* its matching `ok`
                // arrives — never optimistically at issue time.
                if kind == ReqKind::EnableProxy
                    && let PendingCtx::EnableProxy { proxy_id } = ctx
                    && let Some((pending_id, address)) = self.auto_switch_pending.take()
                    && *proxy_id == pending_id
                {
                    self.auto_notice =
                        Some(format!("Auto-switched to {address} (fastest responding)"));
                }
                self.refresh()
            }
            (Some("error"), _) => {
                self.set_error(v);
                // A failed auto-switch surfaces an error notice (not an optimistic success).
                if kind == ReqKind::EnableProxy
                    && let PendingCtx::EnableProxy { proxy_id } = ctx
                    && let Some((pending_id, address)) = self.auto_switch_pending.take()
                    && *proxy_id == pending_id
                {
                    let message = error_message(v);
                    self.auto_notice =
                        Some(format!("Couldn't auto-switch to {address}: {message}"));
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn apply_ping(&mut self, ctx: &PendingCtx, v: &Value) -> Vec<Command> {
        let proxy_id = match ctx {
            PendingCtx::Ping { proxy_id } => *proxy_id,
            _ => 0,
        };
        if type_str(v) == Some("seconds") {
            let seconds = v.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
            let millis = (seconds * 1000.0).round() as i64;
            self.pings.insert(proxy_id, PingOutcome::Success { millis });
            self.push_latency(proxy_id, LatencySample::Ok { millis });
        } else if type_str(v) == Some("error") {
            let message = error_message(v);
            self.pings.insert(proxy_id, PingOutcome::Error { message });
            self.push_latency(proxy_id, LatencySample::Failed);
        }
        Vec::new()
    }

    /// Record a latency sample into the bounded per-proxy ring, dropping the oldest once
    /// the ring exceeds [`LATENCY_HISTORY_LEN`].
    fn push_latency(&mut self, proxy_id: i32, sample: LatencySample) {
        let hist = self.latency_hist.entry(proxy_id).or_default();
        hist.push(sample);
        if hist.len() > LATENCY_HISTORY_LEN {
            let overflow = hist.len() - LATENCY_HISTORY_LEN;
            hist.drain(..overflow);
        }
    }

    fn apply_internal_link_type(&mut self, v: &Value) -> Vec<Command> {
        if type_str(v) == Some("internalLinkTypeProxy") {
            match v
                .get("proxy")
                .filter(|p| !p.is_null())
                .and_then(parse_proxy)
            {
                Some(proxy) => {
                    self.staged_import = Some(Box::new(proxy));
                    self.error = None;
                }
                None => self.error = Some("proxy link is unsupported".to_string()),
            }
        } else if type_str(v) == Some("error") {
            self.set_error(v);
        } else {
            self.error = Some("not a proxy link".to_string());
        }
        Vec::new()
    }

    fn set_error(&mut self, v: &Value) {
        self.error = Some(error_message(v));
    }

    // ------------------------------------------------------------------ getters

    /// The current proxy list (authoritative, from `getProxies`).
    #[must_use]
    pub fn proxies(&self) -> &[AddedProxy] {
        &self.proxies
    }

    /// The current connection state.
    #[must_use]
    pub fn connection_state(&self) -> ConnectionState {
        self.conn_state
    }

    /// The proxy id whose removal is awaiting confirmation, if any.
    #[must_use]
    pub fn remove_pending(&self) -> Option<i32> {
        self.remove_pending
    }

    /// The staged import (a parsed proxy awaiting explicit confirmation), if any.
    #[must_use]
    pub fn staged_import(&self) -> Option<&Proxy> {
        self.staged_import.as_deref()
    }

    /// The last user-visible error (correlated TDLib error or client-side validation).
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The last ping outcome for `proxy_id` (0 = no-proxy ping), if any.
    #[must_use]
    pub fn ping_outcome(&self, proxy_id: i32) -> Option<&PingOutcome> {
        self.pings.get(&proxy_id)
    }

    // -------------------------------------------------------------- internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

// --------------------------------------------------------------- json builders

fn add_proxy_json(token: &str, proxy: &Proxy, enable: bool, comment: &str) -> String {
    json!({
        "@type": "addProxy",
        "@extra": token,
        "proxy": proxy_json(proxy),
        "enable": enable,
        "comment": comment,
    })
    .to_string()
}

fn edit_proxy_json(
    token: &str,
    proxy_id: i32,
    proxy: &Proxy,
    enable: bool,
    comment: &str,
) -> String {
    json!({
        "@type": "editProxy",
        "@extra": token,
        "proxy_id": proxy_id,
        "proxy": proxy_json(proxy),
        "enable": enable,
        "comment": comment,
    })
    .to_string()
}

fn ping_json(token: &str, proxy: Option<&Proxy>) -> String {
    json!({
        "@type": "pingProxy",
        "@extra": token,
        "proxy": proxy.map(proxy_json).unwrap_or(Value::Null),
    })
    .to_string()
}

fn proxy_json(proxy: &Proxy) -> Value {
    json!({
        "@type": "proxy",
        "server": proxy.server,
        "port": proxy.port,
        "type": proxy.proxy_type.to_json(),
    })
}

// ----------------------------------------------------------- reply small helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

fn i32_at(v: &Value, key: &str) -> Option<i32> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64().and_then(|x| i32::try_from(x).ok()),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Extract a safe, user-visible message from a TDLib `error` object. The raw server
/// string is never echoed: only a fixed allowlist of known codes is passed through
/// (each mapped to friendly wording), anything else collapses to a generic phrase.
/// The numeric error code is always preserved.
fn error_message(v: &Value) -> String {
    let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = str_at(v, "message").unwrap_or("");
    let detail = friendly_error_detail(message);
    format!("Error {code}: {detail}")
}

/// Map a raw TDLib error message to a safe, friendly detail string (fixed allowlist;
/// anything else collapses to a generic phrase so a secret-bearing or cryptic server
/// message is never echoed).
fn friendly_error_detail(message: &str) -> &str {
    match message {
        "PROXY_INVALID" | "Proxy invalid" => "the proxy settings are invalid",
        "PROXY_LINK_INVALID" => "the proxy link is invalid",
        "Wrong proxy secret" | "PROXY_SECRET_INVALID" | "PROXY_PASSWORD_INVALID" => {
            "the proxy secret is invalid"
        }
        "Proxy not found" | "PROXY_NOT_FOUND" => "the proxy was not found",
        _ if message.starts_with("FLOOD_WAIT_") => "too many requests, try again in a moment",
        _ => "the server rejected the request",
    }
}

/// Redact every password / secret / proxy-link secret in a raw request JSON string so
/// `Debug` never leaks a credential.
fn redact_request(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    redact_value(&mut value);
    // A `getInternalLinkType` request carries the full proxy link, whose query holds the
    // secret: mask it so `Debug` never leaks a credential.
    if let Some(Value::String(link)) = value.get_mut("link") {
        *link = redact_link(link);
    }
    serde_json::to_string(&value).unwrap_or_else(|_| raw.to_string())
}

/// Mutate a value tree so every `password` and `secret` field becomes a placeholder.
/// Nested objects (e.g. the proxy `type`) are covered recursively.
fn redact_value(value: &mut Value) {
    if let Value::Object(map) = value {
        for key in ["password", "secret"] {
            if let Some(field) = map.get_mut(key)
                && *field != Value::Null
            {
                *field = Value::String(REDACTED.to_string());
            }
        }
        for child in map.values_mut() {
            redact_value(child);
        }
    }
}

/// Mask the sensitive query portion of a proxy link for display, so a `secret=…`
/// query parameter never leaks through a `Debug`/log line.
fn redact_link(link: &str) -> String {
    match link.split_once('?') {
        Some((base, _)) => format!("{base}?…"),
        None => link.to_string(),
    }
}

// ------------------------------------------------------------------- parsing

fn parse_added_proxies(v: &Value) -> Vec<AddedProxy> {
    v.get("proxies")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_added_proxy).collect())
        .unwrap_or_default()
}

fn parse_added_proxy(v: &Value) -> Option<AddedProxy> {
    if type_str(v) != Some("addedProxy") {
        return None;
    }
    let id = i32_at(v, "id")?;
    let proxy = parse_proxy(v.get("proxy")?)?;
    Some(AddedProxy {
        id,
        last_used_date: i32_at(v, "last_used_date").unwrap_or(0),
        is_enabled: bool_at(v, "is_enabled"),
        comment: str_at(v, "comment").unwrap_or("").to_string(),
        proxy,
    })
}

fn parse_proxy(v: &Value) -> Option<Proxy> {
    if type_str(v) != Some("proxy") {
        return None;
    }
    let server = str_at(v, "server")?.to_string();
    let port = i32_at(v, "port")?;
    let proxy_type = parse_proxy_type(v.get("type")?)?;
    Some(Proxy {
        server,
        port,
        proxy_type,
    })
}

fn parse_proxy_type(v: &Value) -> Option<ProxyType> {
    match type_str(v)? {
        "proxyTypeSocks5" => Some(ProxyType::Socks5 {
            username: str_at(v, "username").unwrap_or("").to_string(),
            password: str_at(v, "password").unwrap_or("").to_string(),
        }),
        "proxyTypeHttp" => Some(ProxyType::Http {
            username: str_at(v, "username").unwrap_or("").to_string(),
            password: str_at(v, "password").unwrap_or("").to_string(),
            http_only: bool_at(v, "http_only"),
        }),
        "proxyTypeMtproto" => Some(ProxyType::Mtproto {
            secret: str_at(v, "secret").unwrap_or("").to_string(),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------- egui render

/// A read-only binding of a proxy spec for the form, built from a stored row.
fn proxy_to_form(proxy: &Proxy) -> (String, String, ProxyKind, String, String, bool, String) {
    match &proxy.proxy_type {
        ProxyType::Socks5 { username, password } => (
            proxy.server.clone(),
            proxy.port.to_string(),
            ProxyKind::Socks5,
            username.clone(),
            password.clone(),
            false,
            String::new(),
        ),
        ProxyType::Http {
            username,
            password,
            http_only,
        } => (
            proxy.server.clone(),
            proxy.port.to_string(),
            ProxyKind::Http,
            username.clone(),
            password.clone(),
            *http_only,
            String::new(),
        ),
        ProxyType::Mtproto { secret } => (
            proxy.server.clone(),
            proxy.port.to_string(),
            ProxyKind::Mtproto,
            String::new(),
            String::new(),
            false,
            secret.clone(),
        ),
    }
}

/// Host-owned ephemeral UI state for the proxy panel (the editable form and import box).
/// Reset alongside the controller on auth loss / account switch.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyUiState {
    /// The proxy server being edited.
    pub server: String,
    /// The proxy port being edited (kept as text so the user can type).
    pub port: String,
    /// The selected proxy type.
    pub kind: ProxyKind,
    /// SOCKS5/HTTP username.
    pub username: String,
    /// SOCKS5/HTTP password (redacted in Debug).
    pub password: String,
    /// HTTP `http_only` flag.
    pub http_only: bool,
    /// MTProto secret (redacted in Debug).
    pub secret: String,
    /// The comment for add/edit.
    pub comment: String,
    /// Whether to enable the proxy immediately on add/edit.
    pub enable: bool,
    /// The proxy id being edited; `None` means adding a new proxy.
    pub editing_id: Option<i32>,
    /// The proxy-link import box text.
    pub import_link: String,
}

impl Default for ProxyUiState {
    fn default() -> Self {
        ProxyUiState {
            server: String::new(),
            port: "443".to_string(),
            kind: ProxyKind::Socks5,
            username: String::new(),
            password: String::new(),
            http_only: false,
            secret: String::new(),
            comment: String::new(),
            enable: true,
            editing_id: None,
            import_link: String::new(),
        }
    }
}

impl fmt::Debug for ProxyUiState {
    // Password, MTProto secret, and the full proxy import link are redacted so a log
    // line never leaks a credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyUiState")
            .field("server", &self.server)
            .field("port", &self.port)
            .field("kind", &self.kind)
            .field("username", &self.username)
            .field("password", &REDACTED)
            .field("http_only", &self.http_only)
            .field("secret", &REDACTED)
            .field("comment", &self.comment)
            .field("enable", &self.enable)
            .field("editing_id", &self.editing_id)
            .field("import_link", &redact_link(&self.import_link))
            .finish()
    }
}

impl ProxyUiState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all ephemeral UI state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Load a stored row into the form for editing.
    pub fn start_edit(&mut self, proxy: &AddedProxy) {
        let (server, port, kind, username, password, http_only, secret) =
            proxy_to_form(&proxy.proxy);
        self.server = server;
        self.port = port;
        self.kind = kind;
        self.username = username;
        self.password = password;
        self.http_only = http_only;
        self.secret = secret;
        self.comment = proxy.comment.clone();
        self.enable = proxy.is_enabled;
        self.editing_id = Some(proxy.id);
    }

    /// Reset the form to a blank "add" state.
    pub fn start_new(&mut self) {
        *self = Self::default();
    }

    /// Build the proxy spec from the form (does not validate).
    #[must_use]
    pub fn proxy(&self) -> Proxy {
        let port = self.port.trim().parse::<i32>().unwrap_or(0);
        let proxy_type = match self.kind {
            ProxyKind::Socks5 => ProxyType::Socks5 {
                username: self.username.clone(),
                password: self.password.clone(),
            },
            ProxyKind::Http => ProxyType::Http {
                username: self.username.clone(),
                password: self.password.clone(),
                http_only: self.http_only,
            },
            ProxyKind::Mtproto => ProxyType::Mtproto {
                secret: self.secret.clone(),
            },
        };
        Proxy {
            server: self.server.trim().to_string(),
            port,
            proxy_type,
        }
    }
}

/// The proxy types offered in the add/edit form.
const FORM_KINDS: [ProxyKind; 3] = [ProxyKind::Socks5, ProxyKind::Http, ProxyKind::Mtproto];

/// Clear a TextEdit's undo history for the widget with `id`. Call after a credential
/// field is submitted or the form is reset so a just-typed password/secret cannot be
/// reverted by an accidental undo.
fn clear_textedit_undo(ui: &egui::Ui, id: egui::Id) {
    if let Some(mut state) = egui::text_edit::TextEditState::load(ui.ctx(), id) {
        state.set_undoer(Default::default());
        state.store(ui.ctx(), id);
    }
}

/// Clear the undo history of every credential TextEdit in the proxy form after a
/// submit/reset, so a just-typed password/secret cannot be reverted by an undo.
fn clear_form_undo(ui: &egui::Ui) {
    clear_textedit_undo(ui, egui::Id::new("fzpx-password"));
    clear_textedit_undo(ui, egui::Id::new("fzpx-secret"));
}

/// Render the proxy settings panel. Returns the TDLib requests the lead must send.
///
/// * `ctl`   — the live controller (mutated by UI input and emits requests).
/// * `state` — host-owned ephemeral UI state.
pub fn show(
    ui: &mut egui::Ui,
    ctl: &mut ProxySettings,
    state: &mut ProxyUiState,
    streamer: bool,
) -> Vec<Command> {
    let mut cmds: Vec<Command> = Vec::new();

    ui.heading("Proxy");

    ui.label(egui::RichText::new(format!("Connection: {}", ctl.connection_state().label())).weak());

    if let Some(err) = ctl.error()
        && !err.is_empty()
    {
        ui.colored_label(
            egui::Color32::from_rgb(0xff, 0x66, 0x66),
            format!("⚠ {err}"),
        );
    }

    ui.separator();

    // Before auth is ready (the host now calls set_auth_ready as soon as TDLib
    // parameters are accepted), nothing is meaningful: show a connecting label and
    // disable every control instead of silently ignoring clicks.
    if !ctl.ready() {
        ui.label("Connecting to TDLib…");
        return cmds;
    }

    // Import a proxy link (paste field; validated by the controller before routing).
    ui.horizontal(|ui| {
        ui.label("Paste link:");
        let mut import_link = egui::TextEdit::singleline(&mut state.import_link)
            .hint_text("tg://proxy?… / https://t.me/proxy?…");
        if streamer {
            import_link = import_link.password(true);
        }
        ui.add(import_link);
        if ui.button("Import").clicked() && !state.import_link.trim().is_empty() {
            cmds.extend(ctl.import_pasted(state.import_link.trim()));
        }
    });

    // Staged import confirmation (server:port + type only, never the secret).
    let staged = ctl.staged_import().cloned();
    if let Some(proxy) = staged {
        ui.horizontal(|ui| {
            // In streamer mode the imported proxy address is blurred, like every proxy row.
            let addr = if streamer {
                crate::telegram::streamer::mask_secret(&proxy.address())
            } else {
                proxy.address()
            };
            ui.label(format!(
                "Add imported {} proxy {}?",
                proxy.proxy_type.kind().label(),
                addr
            ));
            if ui.button("Add proxy").clicked() {
                cmds.extend(ctl.confirm_import(true, ""));
            }
            if ui.button("Cancel").clicked() {
                cmds.extend(ctl.cancel_import());
            }
        });
    }

    ui.separator();

    // Add / edit form.
    ui.horizontal(|ui| {
        ui.label("Server:");
        let mut server = egui::TextEdit::singleline(&mut state.server)
            .hint_text("proxy.example.com")
            .desired_width(180.0);
        if streamer {
            server = server.password(true);
        }
        ui.add(server);
        ui.label("Port:");
        let mut port = egui::TextEdit::singleline(&mut state.port).desired_width(60.0);
        if streamer {
            port = port.password(true);
        }
        ui.add(port);
    });
    ui.horizontal(|ui| {
        ui.label("Type:");
        egui::ComboBox::from_id_salt("proxy_kind")
            .selected_text(state.kind.label())
            .show_ui(ui, |ui| {
                for kind in FORM_KINDS {
                    ui.selectable_value(&mut state.kind, kind, kind.label());
                }
            });
    });
    match state.kind {
        ProxyKind::Socks5 | ProxyKind::Http => {
            ui.horizontal(|ui| {
                ui.label("Username:");
                let mut username =
                    egui::TextEdit::singleline(&mut state.username).desired_width(160.0);
                if streamer {
                    username = username.password(true);
                }
                ui.add(username);
                ui.label("Password:");
                let mut password = egui::TextEdit::singleline(&mut state.password)
                    .id(egui::Id::new("fzpx-password"))
                    .password(true)
                    .desired_width(160.0);
                if streamer {
                    password = password.password(true);
                }
                ui.add(password);
            });
            if state.kind == ProxyKind::Http {
                ui.checkbox(&mut state.http_only, "HTTP only (no CONNECT tunnel)");
            }
        }
        ProxyKind::Mtproto => {
            ui.horizontal(|ui| {
                ui.label("Secret:");
                let mut secret = egui::TextEdit::singleline(&mut state.secret)
                    .id(egui::Id::new("fzpx-secret"))
                    .password(true)
                    .hint_text("hex or base64url")
                    .desired_width(300.0);
                if streamer {
                    secret = secret.password(true);
                }
                ui.add(secret);
            });
        }
    }
    ui.horizontal(|ui| {
        ui.label("Comment:");
        ui.add(egui::TextEdit::singleline(&mut state.comment).desired_width(220.0));
        ui.checkbox(&mut state.enable, "Enable");
    });

    // Validate live; show the reason but do not block the button (the controller rejects).
    let proxy = state.proxy();
    if let Err(e) = validate_proxy(&proxy) {
        ui.colored_label(egui::Color32::from_rgb(0xff, 0x99, 0x66), format!("{e}"));
    }

    ui.horizontal(|ui| {
        if state.editing_id.is_some() {
            if ui.button("Save").clicked() {
                if let Some(id) = state.editing_id {
                    cmds.extend(ctl.edit_proxy(
                        id,
                        proxy.clone(),
                        state.enable,
                        state.comment.trim(),
                    ));
                }
                state.start_new();
                clear_form_undo(ui);
            }
            if ui.button("Cancel edit").clicked() {
                state.start_new();
                clear_form_undo(ui);
            }
        } else if ui.button("Add proxy").clicked() {
            cmds.extend(ctl.add_proxy(proxy.clone(), state.enable, state.comment.trim()));
            clear_form_undo(ui);
        }
    });

    ui.separator();

    // Ping all + opt-in auto-switch controls.
    ui.horizontal(|ui| {
        if ui.button("Ping all").clicked() {
            cmds.extend(ctl.ping_all());
        }
        let mut auto = ctl.auto_switch();
        if ui
            .checkbox(&mut auto, "Auto-switch to fastest responding proxy")
            .changed()
        {
            ctl.set_auto_switch(auto);
        }
    });
    ui.label(
        egui::RichText::new(
            "When the connection is not Ready for 30s or the enabled proxy's latest ping fails, \
             enable the fastest proxy whose last ping succeeded (at most once a minute).",
        )
        .weak(),
    );
    if let Some(notice) = ctl.last_auto_switch() {
        ui.label(egui::RichText::new(format!("🔄 {notice}")).weak());
    }

    // Proxy list.
    let rows = ctl.proxies().to_vec();
    for row in &rows {
        let enabled = row.is_enabled;
        ui.horizontal(|ui| {
            // In streamer mode the read-only server:port row is blurred entirely.
            let addr = if streamer {
                crate::telegram::streamer::mask_secret(&row.proxy.address())
            } else {
                row.proxy.address()
            };
            let spec = if enabled {
                egui::RichText::new(addr)
            } else {
                egui::RichText::new(addr).weak()
            };
            ui.label(spec);
            ui.label(row.proxy.proxy_type.kind().label().to_string());
            if !row.comment.is_empty() {
                ui.label(format!("· {}", row.comment));
            }
            if enabled {
                ui.label(egui::RichText::new("✓").color(egui::Color32::from_rgb(0x66, 0xcc, 0x66)));
            }

            if enabled {
                if ui.button("Disable").clicked() {
                    cmds.extend(ctl.disable_proxy());
                }
            } else if ui.button("Enable").clicked() {
                cmds.extend(ctl.enable_proxy(row.id));
            }

            if ui.button("Edit").clicked() {
                state.start_edit(row);
                clear_form_undo(ui);
            }

            // Ping
            if ui.button("Ping").clicked() {
                cmds.extend(ctl.ping_proxy(row.id));
            }
            if let Some(outcome) = ctl.ping_outcome(row.id) {
                match outcome {
                    PingOutcome::Success { millis } => {
                        ui.label(egui::RichText::new(format!("{millis} ms")).weak());
                    }
                    PingOutcome::Error { message } => {
                        ui.label(
                            egui::RichText::new(message.to_string())
                                .color(egui::Color32::from_rgb(0xff, 0x66, 0x66)),
                        );
                    }
                }
            }
            // Bounded latency history (oldest first) as compact text.
            let history = ctl.latency_history(row.id);
            if !history.is_empty() {
                ui.label(egui::RichText::new(latency_brief(history)).weak());
            }

            // Delete (armed).
            if ctl.remove_pending() == Some(row.id) {
                if ui.button("Confirm delete").clicked() {
                    cmds.extend(ctl.request_remove(row.id));
                }
                if ui.button("Cancel").clicked() {
                    cmds.extend(ctl.cancel_remove());
                }
            } else if ui.button("Delete").clicked() {
                cmds.extend(ctl.request_remove(row.id)); // arms
            }
        });
    }

    // Ping without a proxy.
    ui.horizontal(|ui| {
        if ui.button("Ping without a proxy").clicked() {
            cmds.extend(ctl.ping_proxy(0));
        }
        if let Some(outcome) = ctl.ping_outcome(0) {
            match outcome {
                PingOutcome::Success { millis } => {
                    ui.label(egui::RichText::new(format!("{millis} ms")).weak());
                }
                PingOutcome::Error { message } => {
                    ui.label(
                        egui::RichText::new(message.to_string())
                            .color(egui::Color32::from_rgb(0xff, 0x66, 0x66)),
                    );
                }
            }
        }
    });

    if ctl.proxies().is_empty() {
        ui.label("No proxies configured.");
    }

    cmds
}

/// Render a bounded latency history as compact text (oldest first). Failed samples are
/// rendered literally; no secret is ever present.
fn latency_brief(samples: &[LatencySample]) -> String {
    samples
        .iter()
        .map(|s| match s {
            LatencySample::Ok { millis } => format!("{millis}ms"),
            LatencySample::Failed => "failed".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> ProxySettings {
        ProxySettings::new()
    }

    fn ready(c: &mut ProxySettings) {
        c.set_auth_ready();
    }

    fn extra_of(cmds: &[Command]) -> String {
        cmds.iter()
            .find_map(|c| match c {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .expect("request must be correlated with an @extra")
    }

    fn raw_first(cmds: &[Command]) -> &str {
        match &cmds[0] {
            Command::Send(s) => s,
        }
    }

    fn socks5(server: &str, port: i32) -> Proxy {
        Proxy {
            server: server.to_string(),
            port,
            proxy_type: ProxyType::Socks5 {
                username: "user".to_string(),
                password: "hunter2".to_string(),
            },
        }
    }

    fn mtproto(server: &str, port: i32, secret: &str) -> Proxy {
        Proxy {
            server: server.to_string(),
            port,
            proxy_type: ProxyType::Mtproto {
                secret: secret.to_string(),
            },
        }
    }

    fn added_proxy_value(id: i32, enabled: bool, comment: &str) -> Value {
        json!({
            "@type": "addedProxy",
            "id": id,
            "last_used_date": 0,
            "is_enabled": enabled,
            "comment": comment,
            "proxy": {
                "@type": "proxy",
                "server": "proxy.example.com",
                "port": 1080,
                "type": {"@type": "proxyTypeSocks5", "username": "u", "password": "p"},
            },
        })
    }

    fn added_proxies_reply(extra: &str, rows: Vec<Value>) -> String {
        json!({"@type": "addedProxies", "@extra": extra, "proxies": rows}).to_string()
    }

    // -------------------------------------------------------------- exact JSON

    #[test]
    fn add_proxy_emits_exact_json() {
        let mut c = controller();
        ready(&mut c);
        let p = socks5("proxy.example.com", 1080);
        let cmds = c.add_proxy(p, true, "my proxy");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "addProxy");
        assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));
        assert_eq!(v["proxy"]["@type"], "proxy");
        assert_eq!(v["proxy"]["server"], "proxy.example.com");
        assert_eq!(v["proxy"]["port"], 1080);
        assert_eq!(v["proxy"]["type"]["@type"], "proxyTypeSocks5");
        assert_eq!(v["proxy"]["type"]["username"], "user");
        assert_eq!(v["proxy"]["type"]["password"], "hunter2");
        assert_eq!(v["enable"], true);
        assert_eq!(v["comment"], "my proxy");
    }

    #[test]
    fn add_mtproto_proxy_emits_secret_in_type() {
        let mut c = controller();
        ready(&mut c);
        let p = mtproto("p.example.com", 443, "deadbeef0123456789abcdef01234567");
        let cmds = c.add_proxy(p, false, "");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["proxy"]["type"]["@type"], "proxyTypeMtproto");
        assert_eq!(
            v["proxy"]["type"]["secret"],
            "deadbeef0123456789abcdef01234567"
        );
        assert_eq!(v["enable"], false);
    }

    #[test]
    fn edit_enable_disable_remove_ping_exact_json() {
        let mut c = controller();
        ready(&mut c);
        // Seed a proxy row id 9 so ping_proxy(9) can find its spec.
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![json!({
                "@type": "addedProxy", "id": 9, "last_used_date": 0, "is_enabled": false,
                "comment": "", "proxy": {
                    "@type": "proxy", "server": "p.example.com", "port": 8080,
                    "type": {"@type":"proxyTypeSocks5", "username": "u", "password": ""},
                },
            })],
        ));
        let p = socks5("p.example.com", 8080);
        let v: Value = serde_json::from_str(raw_first(&c.edit_proxy(7, p, true, "c"))).unwrap();
        assert_eq!(v["@type"], "editProxy");
        assert_eq!(v["proxy_id"], 7);
        assert_eq!(v["proxy"]["server"], "p.example.com");
        assert_eq!(v["proxy"]["port"], 8080);
        assert_eq!(v["enable"], true);
        assert_eq!(v["comment"], "c");

        let v: Value = serde_json::from_str(raw_first(&c.enable_proxy(9))).unwrap();
        assert_eq!(v["@type"], "enableProxy");
        assert_eq!(v["proxy_id"], 9);
        assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));

        let v: Value = serde_json::from_str(raw_first(&c.disable_proxy())).unwrap();
        assert_eq!(v["@type"], "disableProxy");

        // Removal is armed first, then confirmed on a second call for the same id.
        assert!(
            c.request_remove(9).is_empty(),
            "removal must be armed first"
        );
        let v: Value = serde_json::from_str(raw_first(&c.request_remove(9))).unwrap();
        assert_eq!(v["@type"], "removeProxy");
        assert_eq!(v["proxy_id"], 9);

        let v: Value = serde_json::from_str(raw_first(&c.ping_proxy(9))).unwrap();
        assert_eq!(v["@type"], "pingProxy");
        assert_eq!(v["proxy"]["@type"], "proxy");
        assert_eq!(v["proxy"]["server"], "p.example.com");
    }

    #[test]
    fn ping_without_proxy_sends_null() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.ping_proxy(0);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "pingProxy");
        assert!(v["proxy"].is_null());
    }

    #[test]
    fn refresh_requests_get_proxies() {
        let mut c = controller();
        ready(&mut c);
        let v: Value = serde_json::from_str(raw_first(&c.refresh())).unwrap();
        assert_eq!(v["@type"], "getProxies");
        assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn import_link_requests_get_internal_link_type() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.import_link("tg://proxy?server=a&port=1080");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "getInternalLinkType");
        assert_eq!(v["link"], "tg://proxy?server=a&port=1080");
        assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));
    }

    // ------------------------------------------------------- list + correlation

    #[test]
    fn get_proxies_reply_populates_list() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![added_proxy_value(1, true, "main")],
        ));
        assert_eq!(c.proxies().len(), 1);
        assert_eq!(c.proxies()[0].id, 1);
        assert_eq!(c.proxies()[0].comment, "main");
        assert!(c.proxies()[0].is_enabled);
        assert_eq!(c.proxies()[0].proxy.server, "proxy.example.com");
    }

    #[test]
    fn stale_token_and_stale_epoch_replies_are_dropped() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        // A newer refresh replaces the pending token; the old reply is dropped.
        let extra2 = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![added_proxy_value(1, true, "old")],
        ));
        assert!(c.proxies().is_empty(), "stale token must be dropped");
        c.on_reply(&added_proxies_reply(
            &extra2,
            vec![added_proxy_value(2, false, "new")],
        ));
        assert_eq!(c.proxies().len(), 1);
        assert_eq!(c.proxies()[0].id, 2);

        // Stale epoch (auth reset) drops late replies.
        c.set_auth_ready();
        c.on_reply(&added_proxies_reply(
            &extra2,
            vec![added_proxy_value(3, true, "later")],
        ));
        assert!(c.proxies().is_empty(), "stale-epoch reply must be dropped");
    }

    #[test]
    fn error_get_proxies_reply_leaves_list_unchanged() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![added_proxy_value(1, true, "x")],
        ));
        assert_eq!(c.proxies().len(), 1);
        // A fresh list request whose reply is an `error`: list unchanged, message surfaced.
        let extra2 = extra_of(&c.refresh());
        let err = json!({"@type":"error","@extra":extra2,"code":400,"message":"boom"}).to_string();
        c.on_reply(&err);
        assert_eq!(c.proxies().len(), 1, "list unchanged on error");
        // The raw server string is never echoed; a known-safe phrase is shown instead.
        assert_eq!(
            c.error(),
            Some("Error 400: the server rejected the request")
        );
    }

    #[test]
    fn foreign_extra_and_garbage_are_ignored() {
        let mut c = controller();
        ready(&mut c);
        let _ = extra_of(&c.refresh());
        c.on_reply(&json!({"@type":"addedProxies","@extra":"fzas0","proxies":[]}).to_string());
        c.on_reply(&json!({"@type":"addedProxies","@extra":"fzpxx","proxies":[]}).to_string());
        assert!(c.proxies().is_empty());
        assert!(c.on_reply("not json").is_empty());
    }

    // ---------------------------------------------------------- mutation confirm

    #[test]
    fn delete_is_armed_then_confirmed() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![added_proxy_value(5, true, "")],
        ));
        // First call arms and sends nothing.
        let cmds = c.request_remove(5);
        assert!(cmds.is_empty(), "removal must be armed first");
        assert_eq!(c.remove_pending(), Some(5));
        // Second call for the same id confirms.
        let cmds = c.request_remove(5);
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "removeProxy");
        assert_eq!(v["proxy_id"], 5);
        assert_eq!(c.remove_pending(), None);
        // Arming a different id replaces the pending one.
        assert!(c.request_remove(5).is_empty());
        c.request_remove(6);
        assert_eq!(c.remove_pending(), Some(6));
        assert_eq!(c.cancel_remove(), vec![]);
        assert_eq!(c.remove_pending(), None);
    }

    // ------------------------------------------------------------- mutation ok

    #[test]
    fn mutation_ok_refreshes_the_list() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.add_proxy(socks5("a", 80), true, ""));
        let cmds = c.on_reply(
            &json!({"@type":"addedProxy","@extra":extra,"id":1,"last_used_date":0,
                "is_enabled":true,"comment":"","proxy":{"@type":"proxy","server":"a","port":80,
                "type":{"@type":"proxyTypeSocks5","username":"","password":""}}})
            .to_string(),
        );
        assert_eq!(cmds.len(), 1, "success must trigger a refresh");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "getProxies");
    }

    #[test]
    fn mutation_error_surfaces_message() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.add_proxy(socks5("a", 80), true, ""));
        let cmds = c.on_reply(
            &json!({"@type":"error","@extra":extra,"code":400,"message":"Wrong proxy secret"})
                .to_string(),
        );
        assert!(cmds.is_empty());
        // The raw "Wrong proxy secret" is mapped to a friendly known-safe message.
        assert_eq!(c.error(), Some("Error 400: the proxy secret is invalid"));
    }

    // ----------------------------------------------------------------- import

    #[test]
    fn import_link_then_confirm_add_proxy() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.import_link("https://t.me/proxy?server=x&port=1080"));
        assert!(c.staged_import().is_none());
        let reply = json!({
            "@type": "internalLinkTypeProxy",
            "@extra": extra,
            "proxy": {"@type": "proxy", "server": "x", "port": 1080,
                "type": {"@type": "proxyTypeMtproto", "secret": "deadbeef0123456789abcdef01234567"}},
        })
        .to_string();
        c.on_reply(&reply);
        let staged = c.staged_import().expect("proxy must be staged").clone();
        assert_eq!(staged.server, "x");
        assert_eq!(staged.port, 1080);
        assert_eq!(staged.proxy_type.kind(), ProxyKind::Mtproto);

        let cmds = c.confirm_import(true, "");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "addProxy");
        assert_eq!(v["proxy"]["server"], "x");
        assert_eq!(v["proxy"]["port"], 1080);
        assert_eq!(v["proxy"]["type"]["@type"], "proxyTypeMtproto");
        assert_eq!(v["enable"], true);
        assert!(c.staged_import().is_none());
    }

    #[test]
    fn import_unsupported_or_non_proxy_link_reports_error() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.import_link("https://t.me/proxy?x"));
        c.on_reply(
            &json!({"@type":"internalLinkTypeProxy","@extra":extra,"proxy":null}).to_string(),
        );
        assert_eq!(c.error(), Some("proxy link is unsupported"));
        assert!(c.staged_import().is_none());

        let extra2 = extra_of(&c.import_link("https://t.me/username"));
        c.on_reply(
            &json!({"@type":"internalLinkTypePublicChat","@extra":extra2,"chat_username":"x"})
                .to_string(),
        );
        assert!(c.staged_import().is_none());
    }

    #[test]
    fn confirm_without_staged_import_is_noop() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.confirm_import(true, "").is_empty());
        assert!(c.cancel_import().is_empty());
    }

    // --------------------------------------------------------------- validation

    #[test]
    fn validation_rejects_bad_server_port_and_secret() {
        assert_eq!(validate_server(""), Err(ProxyError::ServerEmpty));
        assert_eq!(validate_server("  "), Err(ProxyError::ServerInvalidChars));
        assert_eq!(
            validate_server(&"a".repeat(254)),
            Err(ProxyError::ServerTooLong)
        );
        assert_eq!(validate_server("ok.example"), Ok(()));
        assert_eq!(validate_port(0), Err(ProxyError::PortOutOfRange));
        assert_eq!(validate_port(65536), Err(ProxyError::PortOutOfRange));
        assert_eq!(validate_port(443), Ok(()));

        // Valid MTProto secrets.
        assert!(is_valid_mtproto_secret("deadbeef0123456789abcdef01234567"));
        // dd-prefixed 17-byte (34 hex chars) fake-TLS secret.
        assert!(is_valid_mtproto_secret(
            "dddeadbeef0123456789abcdef01234567"
        ));
        // Invalid: too short.
        assert!(!is_valid_mtproto_secret("deadbeef"));
        // Invalid: odd-length / non-hex and not valid base64.
        assert!(!is_valid_mtproto_secret("zzzz"));
    }

    #[test]
    fn add_proxy_rejects_invalid_and_surfaces_error() {
        let mut c = controller();
        ready(&mut c);
        let bad = mtproto("ok", 443, "deadbeef");
        assert!(
            c.add_proxy(bad, true, "").is_empty(),
            "invalid proxy not sent"
        );
        assert_eq!(
            c.error(),
            Some("invalid MTProto secret (expected 16+ bytes hex or base64url)")
        );
        // A valid one sends.
        let good = mtproto("ok", 443, "deadbeef0123456789abcdef01234567");
        assert_eq!(c.add_proxy(good, true, "").len(), 1);
    }

    #[test]
    fn not_ready_issues_nothing() {
        let mut c = controller();
        assert!(c.refresh().is_empty());
        assert!(c.add_proxy(socks5("a", 1), true, "").is_empty());
        assert!(c.enable_proxy(1).is_empty());
        assert!(c.disable_proxy().is_empty());
        assert!(c.request_remove(1).is_empty());
        assert!(c.ping_proxy(1).is_empty());
        assert!(c.import_link("tg://proxy?x").is_empty());
    }

    // -------------------------------------------------------- connection state

    #[test]
    fn connection_state_mapping() {
        assert_eq!(
            ConnectionState::from_type_str("connectionStateReady"),
            Some(ConnectionState::Ready)
        );
        assert_eq!(
            ConnectionState::from_type_str("connectionStateConnectingToProxy"),
            Some(ConnectionState::ConnectingToProxy)
        );
        assert_eq!(
            ConnectionState::from_type_str("connectionStateConnecting"),
            Some(ConnectionState::Connecting)
        );
        assert_eq!(
            ConnectionState::from_type_str("connectionStateUpdating"),
            Some(ConnectionState::Updating)
        );
        assert_eq!(
            ConnectionState::from_type_str("connectionStateWaitingForNetwork"),
            Some(ConnectionState::WaitingForNetwork)
        );
        assert_eq!(ConnectionState::from_type_str("connectionStateNope"), None);
    }

    #[test]
    fn update_connection_state_is_tracked() {
        let mut c = controller();
        c.on_reply(
            &json!({"@type":"updateConnectionState",
                "state":{"@type":"connectionStateReady"}})
            .to_string(),
        );
        assert_eq!(c.connection_state(), ConnectionState::Ready);
        // Also works when not auth-ready (the update is not correlated).
        assert!(!c.ready());
        c.on_reply(
            &json!({"@type":"updateConnectionState",
                "state":{"@type":"connectionStateConnectingToProxy"}})
            .to_string(),
        );
        assert_eq!(c.connection_state(), ConnectionState::ConnectingToProxy);
    }

    // ---------------------------------------------------------------- redaction

    #[test]
    fn secrets_absent_from_debug_output() {
        let p = mtproto("p.example.com", 443, "deadbeef0123456789abcdef01234567");
        let dbg = format!("{:?}", p.proxy_type);
        assert!(!dbg.contains("deadbeef0123456789abcdef01234567"));
        assert!(dbg.contains("••••"));

        let s = socks5("s.example.com", 1080);
        let dbg = format!("{:?}", s.proxy_type);
        assert!(!dbg.contains("hunter2"));
        assert!(dbg.contains("••••"));

        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(
            &extra,
            vec![json!({
                "@type": "addedProxy", "id": 1, "last_used_date": 0, "is_enabled": true,
                "comment": "", "proxy": {
                    "@type": "proxy", "server": "p.example.com", "port": 443,
                    "type": {"@type":"proxyTypeMtproto", "secret": "deadbeef0123456789abcdef01234567"},
                },
            })],
        ));
        let dbg = format!("{c:?}");
        assert!(
            !dbg.contains("deadbeef0123456789abcdef01234567"),
            "controller Debug must redact the secret: {dbg}"
        );
    }

    #[test]
    fn command_debug_redacts_password_and_secret() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.add_proxy(socks5("p.example.com", 1080), true, "");
        let dbg = format!("{cmds:?}");
        assert!(!dbg.contains("hunter2"), "password must be redacted: {dbg}");
        let cmds = c.add_proxy(
            mtproto("p.example.com", 443, "deadbeef0123456789abcdef01234567"),
            false,
            "",
        );
        let dbg = format!("{cmds:?}");
        assert!(
            !dbg.contains("deadbeef0123456789abcdef01234567"),
            "MTProto secret must be redacted: {dbg}"
        );
        assert!(dbg.contains("••••"), "redaction placeholder must be shown");
    }

    #[test]
    fn ui_state_debug_redacts_secrets_and_proxy_link() {
        let mut s = ProxyUiState::new();
        s.server = "proxy.example.com".to_string();
        s.password = "hunter2".to_string();
        s.secret = "deadbeef0123456789abcdef01234567".to_string();
        s.import_link =
            "tg://proxy?server=a&port=1080&secret=deadbeef0123456789abcdef01234567".to_string();
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2"), "password must be redacted: {dbg}");
        assert!(
            !dbg.contains("deadbeef0123456789abcdef01234567"),
            "secret + full link must be redacted: {dbg}"
        );
        assert!(
            dbg.contains("proxy.example.com"),
            "non-secrets stay visible"
        );
        assert!(
            dbg.contains("tg://proxy?…"),
            "full link query must be masked"
        );
    }

    #[test]
    fn unknown_error_is_mapped_and_never_echoed() {
        let mut c = controller();
        ready(&mut c);
        let extra = extra_of(&c.add_proxy(socks5("a", 80), true, ""));
        let cmds = c.on_reply(
            &json!({"@type":"error","@extra":extra,"code":422,"message":"0x7f9a some raw garbage"})
                .to_string(),
        );
        assert!(cmds.is_empty());
        let err = c.error().expect("error must be surfaced");
        assert!(
            !err.contains("0x7f9a"),
            "raw message must not be echoed: {err}"
        );
        assert!(err.contains("422"));
        assert!(err.contains("server rejected"));
    }

    // -------------------------------------------------------------- egui render

    const SCREEN: egui::Vec2 = egui::vec2(460.0, 520.0);

    fn run(ctx: &egui::Context, f: impl FnOnce(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        let mut f = Some(f);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    #[test]
    fn render_not_ready_shows_connecting_and_emits_nothing() {
        let ctx = egui::Context::default();
        let mut c = ProxySettings::new();
        let mut state = ProxyUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state, false);
        };
        run(&ctx, f);
        assert!(cmds.is_empty(), "not-ready render must not emit commands");
        assert!(!c.ready());
    }

    #[test]
    fn render_ready_idle_emits_nothing() {
        let ctx = egui::Context::default();
        let mut c = controller();
        ready(&mut c);
        let mut state = ProxyUiState::new();
        let mut cmds = Vec::new();
        let f = |ui: &mut egui::Ui| {
            cmds = show(ui, &mut c, &mut state, false);
        };
        run(&ctx, f);
        assert!(
            cmds.is_empty(),
            "idle proxy render should not emit commands"
        );
    }

    #[test]
    fn epoch_advances_on_auth_ready() {
        let mut c = controller();
        let e0 = c.epoch;
        c.set_auth_ready();
        assert_eq!(c.epoch.0, e0.0 + 1);
        c.set_auth_not_ready();
        assert!(!c.ready());
        assert!(c.proxies().is_empty());
    }

    #[test]
    fn tag_prefix_is_hex_only_and_unique() {
        assert!(is_proxy_extra("fzpx0"));
        assert!(is_proxy_extra("fzpxa"));
        assert!(!is_proxy_extra("fzpx"));
        assert!(!is_proxy_extra("fzdl0"));
        assert!(!is_proxy_extra("fzpxx"));
    }

    // ---------------------------------------------------------------- ping-all

    fn proxy_row_value(id: i32, enabled: bool, server: &str, port: i32) -> Value {
        json!({
            "@type": "addedProxy", "id": id, "last_used_date": 0, "is_enabled": enabled,
            "comment": "", "proxy": {
                "@type": "proxy", "server": server, "port": port,
                "type": {"@type": "proxyTypeSocks5", "username": "u", "password": "p"},
            },
        })
    }

    fn seed_proxies(c: &mut ProxySettings, rows: Vec<Value>) {
        let extra = extra_of(&c.refresh());
        c.on_reply(&added_proxies_reply(&extra, rows));
    }

    fn ping_success(c: &mut ProxySettings, proxy_id: i32, millis: i64) {
        let cmds = c.ping_proxy(proxy_id);
        let token = extra_of(&cmds);
        c.on_reply(
            &json!({"@type":"seconds","@extra":token,"seconds":(millis as f64) / 1000.0})
                .to_string(),
        );
    }

    fn ping_failed(c: &mut ProxySettings, proxy_id: i32) {
        let cmds = c.ping_proxy(proxy_id);
        let token = extra_of(&cmds);
        c.on_reply(
            &json!({"@type":"error","@extra":token,"code":500,"message":"boop"}).to_string(),
        );
    }

    #[test]
    fn ping_all_queues_every_proxy_once() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a.example.com", 443),
                proxy_row_value(2, false, "b.example.com", 8443),
            ],
        );
        let cmds = c.ping_all();
        assert_eq!(cmds.len(), 2);
        for cmd in &cmds {
            match cmd {
                Command::Send(s) => {
                    let v: Value = serde_json::from_str(s).unwrap();
                    assert_eq!(v["@type"], "pingProxy");
                    assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));
                    let server = v["proxy"]["server"].as_str().unwrap();
                    assert!(server == "a.example.com" || server == "b.example.com");
                }
            }
        }
    }

    #[test]
    fn ping_all_skips_a_proxy_already_in_flight() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a.example.com", 443),
                proxy_row_value(2, false, "b.example.com", 8443),
            ],
        );
        assert_eq!(c.ping_proxy(1).len(), 1);
        let all = c.ping_all();
        assert_eq!(all.len(), 1, "proxy 1 already in flight must be skipped");
        match &all[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                assert_eq!(v["proxy"]["server"], "b.example.com");
            }
        }
    }

    #[test]
    fn ping_all_reply_correlates_per_proxy_id() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a.example.com", 443),
                proxy_row_value(2, false, "b.example.com", 8443),
            ],
        );
        let cmds = c.ping_all();
        let mut token_server: Vec<(String, String)> = Vec::new();
        for cmd in &cmds {
            let Command::Send(s) = cmd;
            let v: Value = serde_json::from_str(s).unwrap();
            token_server.push((
                v["@extra"].as_str().unwrap().to_string(),
                v["proxy"]["server"].as_str().unwrap().to_string(),
            ));
        }
        assert_eq!(token_server.len(), 2);
        let token_a = token_server
            .iter()
            .find(|(_, s)| s == "a.example.com")
            .unwrap()
            .0
            .clone();
        // A reply for the "a" proxy must only affect proxy id 1, not id 2.
        c.on_reply(&json!({"@type":"seconds","@extra":token_a,"seconds":0.05}).to_string());
        assert_eq!(
            c.ping_outcome(1),
            Some(&PingOutcome::Success { millis: 50 })
        );
        assert_eq!(c.ping_outcome(2), None);
    }

    // ------------------------------------------------------------- history ring

    #[test]
    fn latency_history_is_bounded_to_ten() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(&mut c, vec![proxy_row_value(1, true, "a.example.com", 443)]);
        for i in 0..12 {
            ping_success(&mut c, 1, 100 + i as i64);
        }
        assert_eq!(c.latency_history(1).len(), 10);
        assert_eq!(c.latency_history(1)[0], LatencySample::Ok { millis: 102 });
        assert_eq!(c.latency_history(1)[9], LatencySample::Ok { millis: 111 });
        assert_eq!(c.last_latency(1), Some(LatencySample::Ok { millis: 111 }));
        // Failed samples are also recorded in the ring.
        ping_failed(&mut c, 1);
        assert_eq!(c.last_latency(1), Some(LatencySample::Failed));
        assert_eq!(c.latency_history(1).len(), 10);
    }

    // ------------------------------------------------------------- auto-switch

    #[test]
    fn auto_switch_is_off_by_default() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a", 443),
                proxy_row_value(2, false, "b", 8443),
            ],
        );
        ping_success(&mut c, 1, 300);
        ping_success(&mut c, 2, 100);
        assert!(!c.auto_switch());
        let t0 = Instant::now();
        assert!(c.tick(t0).is_empty(), "off by default: no switch");
    }

    #[test]
    fn auto_switch_picks_fastest_when_not_ready() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a", 443),
                proxy_row_value(2, false, "b", 8443),
                proxy_row_value(3, false, "c", 8080),
            ],
        );
        ping_success(&mut c, 1, 300);
        ping_success(&mut c, 3, 200);
        ping_success(&mut c, 2, 100); // fastest
        c.set_auto_switch(true);
        let t0 = Instant::now();
        c.tick(t0); // records the not-ready instant
        let cmds = c.tick(t0 + Duration::from_secs(31));
        assert_eq!(cmds.len(), 1);
        // The success notice is only surfaced once the matching enableProxy ok arrives.
        assert!(
            c.last_auto_switch().is_none(),
            "no optimistic success notice"
        );
        let (proxy_id, extra) = match &cmds[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                assert_eq!(v["@type"], "enableProxy");
                (
                    v["proxy_id"].as_i64().unwrap() as i32,
                    v["@extra"].as_str().unwrap().to_string(),
                )
            }
        };
        assert_eq!(proxy_id, 2);
        c.on_reply(&json!({"@type":"ok","@extra":extra, "proxy_id": proxy_id}).to_string());
        assert!(c.last_auto_switch().unwrap().contains("b:8443"));
    }

    #[test]
    fn auto_switch_never_switches_to_unpinged() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a", 443),
                proxy_row_value(2, false, "b", 8443), // unpinged
            ],
        );
        ping_success(&mut c, 1, 300);
        c.set_auto_switch(true);
        let t0 = Instant::now();
        c.tick(t0);
        assert!(
            c.tick(t0 + Duration::from_secs(31)).is_empty(),
            "must not switch to an unpinged proxy"
        );
    }

    #[test]
    fn auto_switch_switches_when_enabled_proxy_failed() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a", 443),
                proxy_row_value(2, false, "b", 8443),
                proxy_row_value(3, false, "c", 8080),
            ],
        );
        ping_failed(&mut c, 1);
        ping_success(&mut c, 3, 200);
        ping_success(&mut c, 2, 100);
        c.set_auto_switch(true);
        let t0 = Instant::now();
        let cmds = c.tick(t0);
        assert_eq!(cmds.len(), 1);
        match &cmds[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                assert_eq!(v["@type"], "enableProxy");
                assert_eq!(v["proxy_id"], 2);
            }
        }
    }

    #[test]
    fn auto_switch_is_rate_limited_to_one_per_minute() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a", 443),
                proxy_row_value(2, false, "b", 8443),
            ],
        );
        ping_success(&mut c, 1, 300);
        ping_success(&mut c, 2, 100);
        c.set_auto_switch(true);
        let t0 = Instant::now();
        c.tick(t0);
        assert_eq!(c.tick(t0 + Duration::from_secs(31)).len(), 1); // switch
        assert!(
            c.tick(t0 + Duration::from_secs(50)).is_empty(),
            "within 60s there must be no second switch"
        );
        assert_eq!(c.tick(t0 + Duration::from_secs(95)).len(), 1); // after 60s
    }

    #[test]
    fn auto_switch_does_not_fire_when_connection_ready() {
        let mut c = controller();
        ready(&mut c);
        c.on_reply(
            &json!({"@type":"updateConnectionState",
                "state":{"@type":"connectionStateReady"}})
            .to_string(),
        );
        seed_proxies(&mut c, vec![proxy_row_value(1, true, "a", 443)]);
        ping_success(&mut c, 1, 300);
        c.set_auto_switch(true);
        let t0 = Instant::now();
        c.tick(t0);
        assert!(
            c.tick(t0 + Duration::from_secs(31)).is_empty(),
            "a Ready connection must not trigger a switch"
        );
    }

    #[test]
    fn auto_switch_success_notice_only_on_matching_enable_proxy_ok() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a.example.com", 443),
                proxy_row_value(2, false, "b.example.com", 8443),
            ],
        );
        // Enabled proxy fails; the other is the fastest responding.
        ping_failed(&mut c, 1);
        ping_success(&mut c, 2, 20);
        c.set_auto_switch(true);
        let now = Instant::now();
        let cmds = c.tick(now);
        assert!(
            c.last_auto_switch().is_none(),
            "no optimistic success notice"
        );
        let (proxy_id, extra) = match &cmds[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                assert_eq!(v["@type"], "enableProxy");
                (
                    v["proxy_id"].as_i64().unwrap() as i32,
                    v["@extra"].as_str().unwrap().to_string(),
                )
            }
        };
        assert_eq!(proxy_id, 2);
        assert!(c.next_auto_switch_deadline().is_some(), "deadline exposed");

        // A foreign (stale) token must NOT produce the success notice.
        c.on_reply(&json!({"@type":"ok","@extra":"fzpx-foreign"}).to_string());
        assert!(c.last_auto_switch().is_none(), "foreign reply ignored");

        // The matching enableProxy ok produces the success notice.
        c.on_reply(&json!({"@type":"ok","@extra":extra, "proxy_id": proxy_id}).to_string());
        assert_eq!(
            c.last_auto_switch(),
            Some("Auto-switched to b.example.com:8443 (fastest responding)")
        );
    }

    #[test]
    fn auto_switch_surfaces_error_notice_on_enable_proxy_error() {
        let mut c = controller();
        ready(&mut c);
        seed_proxies(
            &mut c,
            vec![
                proxy_row_value(1, true, "a.example.com", 443),
                proxy_row_value(2, false, "b.example.com", 8443),
            ],
        );
        ping_failed(&mut c, 1);
        ping_success(&mut c, 2, 20);
        c.set_auto_switch(true);
        let now = Instant::now();
        let cmds = c.tick(now);
        assert!(c.last_auto_switch().is_none());
        let extra = match &cmds[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                v["@extra"].as_str().unwrap().to_string()
            }
        };
        assert!(c.next_auto_switch_deadline().is_some());
        // An enableProxy error surfaces an error notice, not a success.
        c.on_reply(
            &json!({"@type":"error","@extra":extra,"code":500,"message":"boom"}).to_string(),
        );
        let notice = c.last_auto_switch().expect("an error notice");
        assert!(
            notice.contains("Couldn't auto-switch to b.example.com:8443"),
            "{notice}"
        );
        assert!(notice.contains("Error 500"), "{notice}");
        assert!(c.error().is_some(), "the error is also surfaced");
    }

    #[test]
    fn auto_switch_deadline_none_when_disabled_or_not_ready() {
        let mut c = controller();
        // Not ready yet.
        assert!(c.next_auto_switch_deadline().is_none());
        ready(&mut c);
        // Ready but auto-switch off.
        assert!(c.next_auto_switch_deadline().is_none());
        c.set_auto_switch(true);
        // Ready + enabled: a deadline exists once an attempt time/not-ready is known.
        let t0 = Instant::now();
        c.tick(t0);
        assert!(c.next_auto_switch_deadline().is_some());
    }

    // ------------------------------------------------------------ import pasted

    #[test]
    fn import_pasted_routes_proxy_link_into_import() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.import_pasted("https://t.me/proxy?server=x&port=1080");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["@type"], "getInternalLinkType");
        assert_eq!(v["link"], "https://t.me/proxy?server=x&port=1080");
        assert!(is_proxy_extra(v["@extra"].as_str().unwrap()));
        assert!(c.staged_import().is_none(), "staged only after confirm");

        // tg:// and t.me/socks pastes route the same way.
        let cmds = c.import_pasted("tg://socks?server=y&port=1080");
        let v: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v["link"], "tg://socks?server=y&port=1080");
    }

    #[test]
    fn import_pasted_rejects_non_proxy_without_echoing_secret() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.import_pasted("https://t.me/username").is_empty());
        let err = c.error().unwrap();
        assert!(!err.contains("secret"), "must not echo the secret: {err}");
        assert!(c.import_pasted("  ").is_empty());
        assert_eq!(c.error(), Some("paste a proxy or socks link"));
    }

    #[test]
    fn import_pasted_validates_host_lookalikes() {
        let mut c = controller();
        ready(&mut c);
        assert!(
            c.import_pasted("https://t.me.evil.com/proxy?server=x&port=443&secret=dead")
                .is_empty(),
            "a lookalike host is not a proxy link"
        );
        let err = c.error().unwrap();
        assert!(!err.contains("dead"), "must not echo the secret: {err}");
        assert!(err.contains("not a proxy or socks link"));
    }
}
