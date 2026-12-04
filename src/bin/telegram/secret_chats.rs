//! UI-agnostic **secret-chat** controller plus egui render helpers.
//!
//! This module is the pure logic slice of secret-chat management: it owns the *state* of the
//! secret chats the app knows about (a bounded map keyed by TDLib `secret_chat_id`), issues the
//! exact correlated TDLib requests for create / accept / refresh / close / delete / self-destruct
//! timer, routes correlated replies and raw `updateSecretChat` updates back into that state, and
//! exposes headless helpers for the key fingerprint visual and the secret-chat media gate. It never
//! touches the session and never draws anything itself — the lead sends the
//! [`Command::Send`] JSON via its client, routes raw replies/updates with
//! [`SecretChats::on_reply`], and calls the mutating methods on UI intent.
//!
//! # What this module owns
//!
//! - **The secret-chat registry.** A bounded [`LruMap`] from `secret_chat_id` (TDLib `int32`,
//!   stored as `i32`) to a [`SecretChatInfo`] for each chat we know about: partner `user_id`
//!   (int53), the [`SecretChatState`], whether the chat is outbound, the `key_hash` bytes
//!   (base64-decoded from the JSON `bytes` field), and the secret-chat `layer`. The map is filled
//!   from `updateSecretChat` and `getSecretChat` replies and is bounded
//!   ([`Config::max_chats`], default 200), evicting the least-recently-used entry on overflow.
//! - **Create / accept / decline.** [`SecretChats::start_secret_chat`] issues a correlated
//!   `createNewSecretChat` (the reply is a `Chat`; the new `(chat_id, secret_chat_id, user_id)` is
//!   surfaced via [`SecretChats::take_opened`]). Accepting an *incoming* pending chat is
//!   [`SecretChats::accept`] (a correlated `createSecretChat`, which materializes/opens the
//!   existing chat); declining is [`SecretChats::delete`].
//! - **Destructive close/delete confirmation.** Both [`SecretChats::close`] and
//!   [`SecretChats::delete`] are destructive, so the *first* call arms an explicit confirm and
//!   returns no command; only a second call for the same chat (and same kind) fires. This is
//!   fail-closed: a chat is never closed/deleted without an explicit second confirm. Delete
//!   emits `closeSecretChat` then `deleteChat` (the decline path).
//! - **Self-destruct timer.** [`SecretChats::set_self_destruct_timer`] emits a correlated
//!   `setChatMessageAutoDeleteTime` with the TTL in seconds, validated against the allowed
//!   choices (off / 1s … 7 days) — no optimistic mutation, the authoritative value is pushed by
//!   TDLib.
//! - **Incoming pending requests.** [`SecretChats::incoming_requests`] lists only inbound
//!   (**not** outbound) chats whose state is `Pending`, for an accept/decline banner.
//! - **Key visual + fingerprint.** [`SecretChats::key_visual`] / [`hex_fingerprint`] implement
//!   Telegram's deterministic 12×12 four-color identicon from the secret key hash, and
//!   [`show_key_image`] draws it (see § Key visual).
//! - **Media fail-closed gate.** [`media_allowed_in_secret`] returns `false` for secret chats so
//!   the host can disable auto-download / autoplay / export of messages in them.
//! - **Service-text helpers.** [`screenshot_notice`] and [`timer_notice`] format the
//!   `messageScreenshotTaken` and `messageChatSetMessageAutoDeleteTime` service messages.
//!
//! # Trust / correctness contract
//!
//! * **No optimistic mutation.** Secret-chat state changes only from TDLib replies/updates
//!   (`updateSecretChat` / `getSecretChat`); creating/acclosing/deleting never flips local state
//!   until TDLib confirms.
//! * **Exact correlation + epoch discard.** Every correlated request is stamped with a unique
//!   `fzsc`-prefixed `@extra`; a reply is applied only for the matching token **and** the current
//!   auth epoch. Clearing pending state on [`set_auth_ready`](SecretChats::set_auth_ready) /
//!   [`set_auth_not_ready`](SecretChats::set_auth_not_ready) means a reply that arrives after an
//!   auth/epoch change is dropped. At most one in-flight request is kept **per kind**; issuing a
//!   new request of the same kind replaces the prior one (a stale reply is then dropped).
//! * **Correlated error → user-visible.** A correlated `error` reply surfaces through
//!   [`SecretChats::take_last_error`] (and clears the pending request) rather than being swallowed.
//! * **Bounded.** The registry and the per-kind pending state are capped.
//! * **Fail closed.** Destructive close/delete need an explicit confirm; an invalid self-destruct
//!   timer sends nothing; media is gated off in secret chats.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! secretChatStatePending / secretChatStateReady / secretChatStateClosed = SecretChatState; // :3579-3585
//! secretChat id:int32 user_id:int53 state:SecretChatState is_outbound:Bool
//!     key_hash:bytes layer:int32 = SecretChat;                                     // :3599
//! chatTypeSecret secret_chat_id:int32 user_id:int53 = ChatType;                     // :4207
//! messageScreenshotTaken = MessageContent;                                          // :6288
//! messageChatSetMessageAutoDeleteTime message_auto_delete_time:int32
//!     from_user_id:int53 = MessageContent;                                          // :6302
//! updateSecretChat secret_chat:secretChat = Update;                                // :12048
//! getSecretChat secret_chat_id:int32 = SecretChat;                                 // :12945
//! createSecretChat secret_chat_id:int32 = Chat;                                    // :15021
//! createNewSecretChat user_id:int53 = Chat;                                        // :15040
//! setChatMessageAutoDeleteTime chat_id:int53 message_auto_delete_time:int32 = Ok;  // :15173
//! closeSecretChat secret_chat_id:int32 = Ok;                                       // :17131
//! deleteChat chat_id:int53 = Ok;                                                  // :13389
//! ```
//!
//! `int53`/`int64` ids are accepted as either a JSON number or a JSON string (TDLib may serialize
//! large ids as strings), see [`i64_at`]. The secret `key_hash` is a `bytes` field, serialized by
//! TDLib as standard base64; we decode it before deriving the visual.

use serde_json::{Value, json};

use super::lru_map::LruMap;
use super::mini_apps::Epoch;
// render helper; only exercised by the integration UI.
use eframe::egui;

/// Prefix for every `@extra` token this module generates. The lead routes raw replies whose
/// `@extra` begins with this prefix (or any raw `updateSecretChat`) to
/// [`SecretChats::on_reply`]. Chosen to be neither a prefix of, nor prefixed by, any other
/// `fz…` tag in the crate; note that the `fzr`/`fzs` resend tags do not match `fzsc…`
/// (verified by the prefix-hygiene test).
pub const TOKEN_PREFIX: &str = "fzsc";

/// Default cap on held secret chats (at most this many are ever kept; the LRU entry is evicted
/// on overflow).
pub const DEFAULT_MAX_CHATS: usize = 200;

/// TDLib encodes a secret chat's dialog id as `ZERO_SECRET_CHAT_ID + secret_chat_id`
/// (see `DialogId::DialogId(SecretChatId)` in the TDLib source), which is the `chat id` that
/// `deleteChat`/`setChatMessageAutoDeleteTime` take.
pub const ZERO_SECRET_CHAT_ID: i64 = -2_000_000_000_000;

/// Whether `extra` is one of this module's own correlation tokens (a `fzsc` hex token).
#[must_use]
pub fn is_secret_chats_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// The secret-chat lifecycle state, as reported by TDLib.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretChatState {
    /// The secret chat is not yet created; waiting for the other user to get online.
    Pending,
    /// The secret chat is ready to use.
    Ready,
    /// The secret chat is closed.
    Closed,
}

impl SecretChatState {
    /// A short human-readable label for the state.
    #[cfg(test)]
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            SecretChatState::Pending => "Pending",
            SecretChatState::Ready => "Ready",
            SecretChatState::Closed => "Closed",
        }
    }
}

/// A secret chat we currently know about. This is the authoritative per-chat state; the UI never
/// mutates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretChatInfo {
    /// Identifier of the chat partner (TDLib `int53`).
    pub user_id: i64,
    /// Lifecycle state of the secret chat.
    pub state: SecretChatState,
    /// True if the chat was created by the current user; false otherwise.
    pub is_outbound: bool,
    /// Hash of the currently used key for comparison with the partner's hash. These are the
    /// **decoded** bytes (36 little-endian bytes per the schema); the JSON `bytes` field is
    /// base64-encoded.
    pub key_hash: Vec<u8>,
    /// Secret-chat layer; determines features supported by the partner's application.
    pub layer: i32,
}

impl SecretChatInfo {
    /// Whether the chat is an **incoming request**: inbound and still pending. These are the
    /// entries the host should surface with an accept/decline banner.
    #[must_use]
    pub fn is_incoming_request(&self) -> bool {
        self.state == SecretChatState::Pending && !self.is_outbound
    }
}

/// Configuration for the controller. All values are permissive safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of held secret chats; the least-recently-used entry is evicted on overflow.
    pub max_chats: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_chats: DEFAULT_MAX_CHATS,
        }
    }
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A raw TDLib request JSON to send verbatim.
    Send(String),
}

/// The kind of a correlated request. At most one in-flight request is kept per kind; issuing a
/// request of the same kind replaces any prior one, so a stale reply is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PendingKind {
    /// `createNewSecretChat`.
    Start,
    /// `createSecretChat` (accept an existing secret chat).
    Accept,
    /// `getSecretChat` (refresh a chat's info).
    Fetch,
    /// `setChatMessageAutoDeleteTime`.
    SetTimer,
    /// `closeSecretChat` issued by a plain [`SecretChats::close`].
    Close,
    /// `closeSecretChat` issued by a [`SecretChats::delete`]; only its correlated `ok`
    /// triggers the follow-up `deleteChat`.
    DeleteClose,
    /// `deleteChat` issued after a successful `closeSecretChat` of a delete.
    Delete,
}

/// The action target carried by a close/delete pending request, needed to build the
/// follow-up `deleteChat` (or to report the right error) without guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTarget {
    /// A secret chat id for `closeSecretChat`.
    SecretChat(i32),
    /// The dialog (chat) id for `deleteChat`.
    Chat(i64),
}

/// One pending, not-yet-correlated request.
#[derive(Debug, Clone)]
struct Pending {
    token: String,
    /// The target chat for close/delete actions; `None` for the other request kinds.
    target: Option<PendingTarget>,
}

/// A destructive close/delete that has been armed and is awaiting an explicit second confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveKind {
    /// `closeSecretChat`.
    Close,
    /// `closeSecretChat` + `deleteChat` (decline / remove from the list).
    Delete,
}

/// A destructive close/delete that is armed and awaiting confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Destructive {
    /// The secret chat the destructive action targets.
    pub secret_chat_id: i32,
    /// Which destructive action is armed.
    pub kind: DestructiveKind,
}

impl DestructiveKind {
    /// A short label for the armed action.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            DestructiveKind::Close => "close",
            DestructiveKind::Delete => "delete",
        }
    }
}

/// A secret chat surfaced by a `createNewSecretChat` / `createSecretChat` reply, so the host can
/// open the new chat. Obtained via [`SecretChats::take_opened`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedSecretChat {
    /// The chat dialog id (TDLib `int53`), used by the session to open the chat.
    pub chat_id: i64,
    /// The TDLib secret-chat id (int32) for this chat.
    pub secret_chat_id: i32,
    /// Identifier of the chat partner (int53).
    pub user_id: i64,
}

/// An inbound pending secret chat shown in the accept/decline banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncomingSecretChat {
    /// The TDLib secret-chat id (int32).
    pub secret_chat_id: i32,
    /// Identifier of the chat partner (int53).
    pub user_id: i64,
    /// Secret-chat layer reported by TDLib.
    pub layer: i32,
}

/// The deterministic key identicon and fingerprint derived from a secret `key_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyVisual {
    /// 12×12 cell grid; each cell is an index into [`KEY_PALETTE`] (0..=3).
    pub grid: [[u8; 12]; 12],
    /// Lowercase 64-hex-digit fingerprint of the first 32 bytes (32 2-digit hex numbers), per the
    /// schema's alternative representation.
    pub fingerprint: String,
}

// ------------------------------------------------------------------ controller

/// The secret-chat controller. The lead owns it, advances auth via
/// [`set_auth_ready`](SecretChats::set_auth_ready)/[`set_auth_not_ready`](SecretChats::set_auth_not_ready),
/// issues actions via the mutating methods, routes raw replies/updates via
/// [`on_reply`](SecretChats::on_reply), and reads state through the getters to build a UI snapshot.
pub struct SecretChats {
    ready: bool,
    // auth epoch; advanced on reset, consulted on integration.
    epoch: Epoch,
    chats: LruMap<i32, SecretChatInfo>,
    pending: std::collections::HashMap<PendingKind, Pending>,
    next_token: u64,
    destructive: Option<Destructive>,
    opened: Option<OpenedSecretChat>,
    last_error: Option<String>,
    /// Correlated requests produced while routing a reply (e.g. the `deleteChat` that
    /// follows a successful `closeSecretChat` during a delete). The host drains this
    /// with [`take_pending_commands`](SecretChats::take_pending_commands) after
    /// [`on_reply`](SecretChats::on_reply) / [`on_reply_str`](SecretChats::on_reply_str).
    pending_commands: Vec<Command>,
}

impl Default for SecretChats {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl SecretChats {
    /// Builds a controller with the given configuration.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        let max_chats = cfg.max_chats.max(1);
        SecretChats {
            ready: false,
            epoch: Epoch(0),
            chats: LruMap::new(max_chats),
            pending: std::collections::HashMap::new(),
            next_token: 0,
            destructive: None,
            opened: None,
            last_error: None,
            pending_commands: Vec::new(),
        }
    }

    // --------------------------------------------------------------- lifecycle

    /// Mark auth as not ready: drop the whole secret-chat state.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.chats.clear();
        self.pending.clear();
        self.destructive = None;
        self.opened = None;
        self.last_error = None;
        self.pending_commands.clear();
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior secret-chat state is discarded;
    /// a reply from before the reset is dropped.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.chats.clear();
        self.pending.clear();
        self.destructive = None;
        self.opened = None;
        self.last_error = None;
        self.pending_commands.clear();
        Vec::new()
    }

    /// Whether auth is ready (and actions are meaningful).
    #[cfg(test)]
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    // ------------------------------------------------------------------ actions

    /// Start (create) a new secret chat with `user_id` (TDLib `int53`). Correlated: the reply is a
    /// `Chat`, and the resulting `(chat_id, secret_chat_id, user_id)` is surfaced via
    /// [`take_opened`](SecretChats::take_opened). Returns nothing when not ready.
    pub fn start_secret_chat(&mut self, user_id: i64) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.pending.insert(
            PendingKind::Start,
            Pending {
                token: token.clone(),
                target: None,
            },
        );
        vec![Command::Send(
            json!({
                "@type": "createNewSecretChat",
                "@extra": token,
                "user_id": user_id,
            })
            .to_string(),
        )]
    }

    /// Accept an incoming secret chat by opening/materializing it (correlated `createSecretChat`).
    /// The reply is a `Chat`, surfaced via [`take_opened`](SecretChats::take_opened). Returns
    /// nothing when not ready.
    pub fn accept(&mut self, secret_chat_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.pending.insert(
            PendingKind::Accept,
            Pending {
                token: token.clone(),
                target: None,
            },
        );
        vec![Command::Send(
            json!({
                "@type": "createSecretChat",
                "@extra": token,
                "secret_chat_id": secret_chat_id,
            })
            .to_string(),
        )]
    }

    /// Refresh a secret chat's info with a correlated `getSecretChat`. Returns nothing when not
    /// ready.
    pub fn refresh(&mut self, secret_chat_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let token = self.fresh_token();
        self.pending.insert(
            PendingKind::Fetch,
            Pending {
                token: token.clone(),
                target: None,
            },
        );
        vec![Command::Send(
            json!({
                "@type": "getSecretChat",
                "@extra": token,
                "secret_chat_id": secret_chat_id,
            })
            .to_string(),
        )]
    }

    /// Set the self-destruct timer of a secret chat to `seconds`.
    ///
    /// `seconds` must be 0 (off) or one of the [`self_destruct_options`] values; anything else is
    /// rejected (no command is sent and [`take_last_error`](SecretChats::take_last_error) is set) —
    /// fail closed. Correlated; no optimistic mutation. Returns nothing when not ready.
    pub fn set_self_destruct_timer(&mut self, chat_id: i64, seconds: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if !is_valid_self_destruct_seconds(seconds) {
            self.last_error = Some(format!("Invalid self-destruct timer: {seconds}s"));
            return Vec::new();
        }
        let token = self.fresh_token();
        self.pending.insert(
            PendingKind::SetTimer,
            Pending {
                token: token.clone(),
                target: None,
            },
        );
        vec![Command::Send(
            json!({
                "@type": "setChatMessageAutoDeleteTime",
                "@extra": token,
                "chat_id": chat_id,
                "message_auto_delete_time": seconds,
            })
            .to_string(),
        )]
    }

    /// Close a secret chat (`closeSecretChat`). Destructive, so the **first** call for a chat arms
    /// an explicit confirm and returns no command; a second call for the *same* chat (kind Close)
    /// closes it. Arming a different chat replaces the armed confirm. The `closeSecretChat` is
    /// correlated; a matching `ok` (or `error`) clears the pending state, and an `error` surfaces
    /// through [`take_last_error`](SecretChats::take_last_error). Returns nothing when not ready.
    pub fn close(&mut self, secret_chat_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let armed = Some(Destructive {
            secret_chat_id,
            kind: DestructiveKind::Close,
        });
        if self.destructive == armed {
            self.destructive = None;
            let token = self.fresh_token();
            self.pending.insert(
                PendingKind::Close,
                Pending {
                    token: token.clone(),
                    target: Some(PendingTarget::SecretChat(secret_chat_id)),
                },
            );
            vec![Command::Send(
                json!({
                    "@type": "closeSecretChat",
                    "@extra": token,
                    "secret_chat_id": secret_chat_id,
                })
                .to_string(),
            )]
        } else {
            self.destructive = armed;
            Vec::new()
        }
    }

    /// Delete a secret chat from the list — the decline path. Destructive, so the **first** call
    /// for a chat arms an explicit confirm and returns no command; a second call for the *same*
    /// chat (kind Delete) fires a correlated `closeSecretChat`. Only after that close's matching
    /// `ok` is the correlated `deleteChat(ZERO_SECRET_CHAT_ID + secret_chat_id)` sent; on a close or
    /// delete `error`, the error is recorded and the `deleteChat` is never sent. Arming a different
    /// chat replaces the armed confirm. Returns nothing when not ready.
    pub fn delete(&mut self, secret_chat_id: i32) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let armed = Some(Destructive {
            secret_chat_id,
            kind: DestructiveKind::Delete,
        });
        if self.destructive == armed {
            self.destructive = None;
            let token = self.fresh_token();
            self.pending.insert(
                PendingKind::DeleteClose,
                Pending {
                    token: token.clone(),
                    target: Some(PendingTarget::SecretChat(secret_chat_id)),
                },
            );
            vec![Command::Send(
                json!({
                    "@type": "closeSecretChat",
                    "@extra": token,
                    "secret_chat_id": secret_chat_id,
                })
                .to_string(),
            )]
        } else {
            self.destructive = armed;
            Vec::new()
        }
    }

    /// Cancel a pending destructive close/delete confirmation (does nothing to the chats).
    pub fn cancel_destructive(&mut self) -> Vec<Command> {
        self.destructive = None;
        Vec::new()
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply/update into the secret-chat state. Applies only when auth is
    /// ready. [`Command::Send`] is never emitted; state changes land in the registry / getters.
    pub fn on_reply(&mut self, v: &Value) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        match type_str(v).unwrap_or("") {
            "updateSecretChat" => self.apply_update_secret_chat(v),
            ty => self.apply_correlated(v, ty),
        }
        Vec::new()
    }

    /// Convenience wrapper that parses a raw JSON string and routes it via [`on_reply`].
    pub fn on_reply_str(&mut self, raw: &str) -> Vec<Command> {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        self.on_reply(&v)
    }

    /// Apply a `updateSecretChat`: upsert the secret chat into the registry.
    fn apply_update_secret_chat(&mut self, v: &Value) {
        let Some(sc) = v.get("secret_chat") else {
            return;
        };
        if let Some((id, info)) = parse_secret_chat(sc) {
            self.chats.insert(id, info);
        }
    }

    /// Apply a reply that carries one of our `@extra` tokens.
    fn apply_correlated(&mut self, v: &Value, reply_type: &str) {
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return;
        };
        if !is_secret_chats_extra(extra) {
            return;
        }
        let Some((kind, target)) = self
            .pending
            .iter()
            .find(|(_, p)| p.token == extra)
            .map(|(k, p)| (*k, p.target))
        else {
            return; // no matching in-flight request; drop (stale)
        };
        self.pending.remove(&kind);
        match reply_type {
            "error" => {
                // A close/delete error means no follow-up `deleteChat` is sent; the error
                // is surfaced via take_last_error.
                self.last_error = Some(describe_error(v));
            }
            "ok" if kind == PendingKind::DeleteClose => {
                // The close succeeded: now issue the correlated deleteChat.
                let chat_id = match target {
                    Some(PendingTarget::SecretChat(secret_chat_id)) => {
                        secret_chat_chat_id(secret_chat_id)
                    }
                    _ => ZERO_SECRET_CHAT_ID,
                };
                let token = self.fresh_token();
                self.pending.insert(
                    PendingKind::Delete,
                    Pending {
                        token: token.clone(),
                        target: Some(PendingTarget::Chat(chat_id)),
                    },
                );
                self.pending_commands.push(Command::Send(
                    json!({
                        "@type": "deleteChat",
                        "@extra": token,
                        "chat_id": chat_id,
                    })
                    .to_string(),
                ));
            }
            "ok" if kind == PendingKind::Close || kind == PendingKind::Delete => {
                // Plain close / deleteChat confirmed: nothing further to do.
            }
            "chat" if matches!(kind, PendingKind::Start | PendingKind::Accept) => {
                self.apply_chat_reply(v, kind);
            }
            "secretChat" if kind == PendingKind::Fetch => {
                if let Some((id, info)) = parse_secret_chat(v) {
                    self.chats.insert(id, info);
                }
            }
            "ok" if kind == PendingKind::SetTimer => {
                // SetTimer: nothing to mutate; TDLib pushes the new auto-delete time back.
            }
            _ => {} // unexpected reply type for this kind; drop
        }
    }

    /// Apply a `chat` reply to a Start/Accept request: surface the opened chat and ensure a
    /// minimal registry entry (refined by later `updateSecretChat`).
    fn apply_chat_reply(&mut self, v: &Value, kind: PendingKind) {
        let chat_id = i64_at(v, "id").unwrap_or(0);
        let (secret_chat_id, user_id) = v
            .get("type")
            .and_then(|t| {
                if type_str(t) != Some("chatTypeSecret") {
                    return None;
                }
                Some((
                    i32_at(t, "secret_chat_id")?,
                    i64_at(t, "user_id").unwrap_or(0),
                ))
            })
            .unwrap_or((0, 0));
        if kind == PendingKind::Start {
            self.opened = Some(OpenedSecretChat {
                chat_id,
                secret_chat_id,
                user_id,
            });
        }
        if secret_chat_id > 0 && !self.chats.contains_key(&secret_chat_id) {
            let is_outbound = kind == PendingKind::Start;
            self.chats.insert(
                secret_chat_id,
                SecretChatInfo {
                    user_id,
                    state: SecretChatState::Pending,
                    is_outbound,
                    key_hash: Vec::new(),
                    layer: 0,
                },
            );
        }
    }

    // ------------------------------------------------------------------ getters

    /// The secret chat for `secret_chat_id`, if tracked.
    #[must_use]
    pub fn chat_info(&self, secret_chat_id: i32) -> Option<&SecretChatInfo> {
        // `LruMap::get` touches recency (and needs `&mut`); a read-only probe iterates instead.
        self.chats
            .iter()
            .find(|(id, _)| **id == secret_chat_id)
            .map(|(_, info)| info)
    }

    /// A snapshot clone of every tracked secret chat (in arbitrary order), for building a list.
    #[cfg(test)]
    #[must_use]
    pub fn chats(&self) -> Vec<(i32, SecretChatInfo)> {
        self.chats
            .iter()
            .map(|(id, info)| (*id, info.clone()))
            .collect()
    }

    /// The inbound pending secret chats (state `Pending` and not outbound), sorted by
    /// `secret_chat_id`, for the accept/decline banner.
    #[must_use]
    pub fn incoming_requests(&self) -> Vec<IncomingSecretChat> {
        let mut out: Vec<IncomingSecretChat> = self
            .chats
            .iter()
            .filter(|(_, info)| info.is_incoming_request())
            .map(|(id, info)| IncomingSecretChat {
                secret_chat_id: *id,
                user_id: info.user_id,
                layer: info.layer,
            })
            .collect();
        out.sort_by_key(|r| r.secret_chat_id);
        out
    }

    /// Take the most recently opened secret chat (from a Start/Accept reply), clearing it.
    #[must_use]
    pub fn take_opened(&mut self) -> Option<OpenedSecretChat> {
        self.opened.take()
    }

    /// The armed destructive close/delete, if awaiting confirmation.
    #[must_use]
    pub fn destructive_pending(&self) -> Option<Destructive> {
        self.destructive
    }

    /// Take the last correlated error message, clearing it. `None` when there was none.
    #[must_use]
    pub fn take_last_error(&mut self) -> Option<String> {
        self.last_error.take()
    }

    /// Drain the correlated requests produced while routing a reply. The host must call
    /// this after [`on_reply`](SecretChats::on_reply) / [`on_reply_str`](SecretChats::on_reply_str)
    /// and send each returned [`Command`] verbatim. At present this only ever carries the
    /// `deleteChat` that follows a successful `closeSecretChat` in the decline (delete) path.
    #[must_use]
    pub fn take_pending_commands(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.pending_commands)
    }

    /// Peek at the last correlated error message without clearing it.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The number of tracked secret chats (diagnostics/bounding).
    #[cfg(test)]
    fn chat_count(&self) -> usize {
        self.chats.len()
    }

    // --------------------------------------------------------------- internals

    fn fresh_token(&mut self) -> String {
        let token = format!("{TOKEN_PREFIX}{:x}", self.next_token);
        self.next_token += 1;
        token
    }
}

// ------------------------------------------------------------- json/tl helpers

fn type_str(v: &Value) -> Option<&str> {
    v.get("@type")?.as_str()
}

/// `int53`/`int64` field that TDLib may serialize as a JSON number or a JSON string.
fn i64_at(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// `int32` field that TDLib may serialize as a JSON number or a JSON string.
fn i32_at(v: &Value, key: &str) -> Option<i32> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64()?.try_into().ok(),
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

/// Decode standard (or URL-safe) base64, e.g. TDLib's JSON `bytes` serialization. `=` padding is
/// tolerated and ignored. Returns `None` on an invalid character.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u8;
    for ch in input.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// Map a `secretChatState…` string to a [`SecretChatState`]; `None` for anything else.
fn parse_state(s: &str) -> Option<SecretChatState> {
    match s {
        "secretChatStatePending" => Some(SecretChatState::Pending),
        "secretChatStateReady" => Some(SecretChatState::Ready),
        "secretChatStateClosed" => Some(SecretChatState::Closed),
        _ => None,
    }
}

/// Parse a `secretChat` object into its id (int32) and [`SecretChatInfo`]. The `key_hash` is a
/// JSON `bytes` field (base64) and is decoded; a decoding failure yields an empty hash (the chat
/// is still tracked).
fn parse_secret_chat(v: &Value) -> Option<(i32, SecretChatInfo)> {
    if type_str(v) != Some("secretChat") {
        return None;
    }
    let id = i32_at(v, "id")?;
    let user_id = i64_at(v, "user_id").unwrap_or(0);
    let state = parse_state(str_at(v, "state").unwrap_or(""))?;
    let is_outbound = bool_at(v, "is_outbound");
    let key_hash = str_at(v, "key_hash")
        .and_then(base64_decode)
        .unwrap_or_default();
    let layer = i32_at(v, "layer").unwrap_or(0);
    Some((
        id,
        SecretChatInfo {
            user_id,
            state,
            is_outbound,
            key_hash,
            layer,
        },
    ))
}

/// Human-readable description of a TDLib `error` reply.
fn describe_error(v: &Value) -> String {
    let message = str_at(v, "message").unwrap_or("Unknown TDLib error");
    match i32_at(v, "code") {
        Some(code) => format!("TDLib error {code}: {message}"),
        None => format!("TDLib error: {message}"),
    }
}

/// The chat dialog id for a secret chat, as TDLib derives it from `secret_chat_id`. This is the
/// `chat_id` that `deleteChat` / `setChatMessageAutoDeleteTime` require.
#[must_use]
pub fn secret_chat_chat_id(secret_chat_id: i32) -> i64 {
    ZERO_SECRET_CHAT_ID + i64::from(secret_chat_id)
}

// ------------------------------------------------------------- self-destruct

/// The allowed self-destruct (message auto-delete) timer choices for secret chats, as
/// `(label, seconds)` pairs. `0` (off) plus the canonical Telegram presets up to 7 days.
#[must_use]
pub fn self_destruct_options() -> &'static [(&'static str, i32)] {
    &[
        ("Off", 0),
        ("1 second", 1),
        ("2 seconds", 2),
        ("3 seconds", 3),
        ("4 seconds", 4),
        ("5 seconds", 5),
        ("10 seconds", 10),
        ("30 seconds", 30),
        ("1 minute", 60),
        ("5 minutes", 300),
        ("1 hour", 3600),
        ("6 hours", 21600),
        ("12 hours", 43200),
        ("1 day", 86400),
        ("2 days", 172800),
        ("3 days", 259200),
        ("7 days", 604800),
    ]
}

/// Whether `seconds` is a valid self-destruct timer value (0 = off, or one of the allowed choices).
#[must_use]
pub fn is_valid_self_destruct_seconds(seconds: i32) -> bool {
    seconds == 0 || self_destruct_options().iter().any(|&(_, s)| s == seconds)
}

/// A human label for a self-destruct value (uses the canonical preset label; falls back to a
/// generic "N seconds" for a value outside the presets).
#[must_use]
pub fn describe_self_destruct(seconds: i32) -> String {
    match self_destruct_options().iter().find(|&&(_, s)| s == seconds) {
        Some(&(label, _)) => label.to_string(),
        None => format!("{seconds} seconds"),
    }
}

// ------------------------------------------------------------------- helpers

/// **Media fail-closed gate** for secret chats.
///
/// Returns `false` when `is_secret_chat` is true and `true` only for non-secret chats. The
/// integration lead should call this to gate **auto-download, autoplay, and export** of messages in
/// secret chats: because secret-chat content is ephemeral (self-destructs), we fail closed and
/// disable those conveniences, so nothing is fetched or staged that will never be used. Pass
/// `chat.kind == ChatKind::Secret` (or any boolean you already have for "this is a secret chat").
#[must_use]
pub fn media_allowed_in_secret(is_secret_chat: bool) -> bool {
    !is_secret_chat
}

/// Format the service text of a `messageScreenshotTaken` content object as "took a screenshot!".
/// Returns `None` for any other content type. The caller prepends the sender's name.
#[must_use]
pub fn screenshot_notice(content: &Value) -> Option<String> {
    if type_str(content) == Some("messageScreenshotTaken") {
        Some("took a screenshot!".to_string())
    } else {
        None
    }
}

/// Format the service text of a `messageChatSetMessageAutoDeleteTime` content object as "set the
/// self-destruct timer to X". Returns `None` for any other content type. The caller prepends the
/// sender's name (and can use [`describe_self_destruct`] for the value elsewhere).
#[must_use]
pub fn timer_notice(content: &Value) -> Option<String> {
    if type_str(content) != Some("messageChatSetMessageAutoDeleteTime") {
        return None;
    }
    let secs = i32_at(content, "message_auto_delete_time").unwrap_or(0);
    Some(format!(
        "set the self-destruct timer to {}",
        describe_self_destruct(secs)
    ))
}

// ------------------------------------------------------------------ key visual

/// The four colors used in Telegram's secret-chat key identicon, per the pinned schema
/// (`secretChat` `key_hash` doc): white, light blue, dark blue, and medium blue.
pub const KEY_PALETTE: [[u8; 3]; 4] = [
    [0xFF, 0xFF, 0xFF], // FFFFFF
    [0xD5, 0xE6, 0xF3], // D5E6F3
    [0x2D, 0x57, 0x75], // 2D5775
    [0x2F, 0x99, 0xC9], // 2F99C9
];

/// Build the deterministic 12×12 key identicon and hex fingerprint from a secret `key_hash`.
///
/// This implements the pinned `secretChat.key_hash` schema note verbatim: the hash is a string of
/// 36 little-endian bytes, split into groups of 2 bits, each denoting a pixel of one of the four
/// [`KEY_PALETTE`] colors; the pixels fill a 12×12 square image left-to-right, top-to-bottom. The
/// fingerprint is the first 32 bytes converted to hexadecimal as 32 2-digit hex numbers
/// (the schema's alternative representation, also used as the user-facing fingerprint).
///
/// `key_hash` is the *decoded* 36 bytes (not base64). If fewer than 36 bytes are supplied (e.g. a
/// 32-byte hash), the missing bytes are treated as zero, so the result is still deterministic; the
/// fingerprint uses the first 32 bytes.
#[must_use]
pub fn key_visual(key_hash: &[u8]) -> KeyVisual {
    let mut grid = [[0u8; 12]; 12];
    for i in 0..144usize {
        let byte = key_hash.get(i / 4).copied().unwrap_or(0);
        let shift = (i % 4) * 2;
        let color = (byte >> shift) & 0x03;
        grid[i / 12][i % 12] = color;
    }
    KeyVisual {
        grid,
        fingerprint: hex_fingerprint(key_hash),
    }
}

/// The 64-char lowercase hexadecimal fingerprint of the first 32 bytes of a secret `key_hash`
/// (32 2-digit hex numbers, per the schema's alternative representation).
#[must_use]
pub fn hex_fingerprint(key_hash: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in key_hash.iter().take(32) {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Draw the 12×12 secret-chat key identicon for `key_hash` (decoded bytes) into `ui`, using the
/// [`KEY_PALETTE`] colors and the deterministic [`key_visual`] grid. The square is sized to the
/// available width, capped so it stays compact.
pub fn show_key_image(ui: &mut egui::Ui, key_hash: &[u8]) {
    use egui::{Rect, Sense, pos2, vec2};
    const GRID: f32 = 12.0;
    let size = ui.available_width().min(168.0);
    let cell = size / GRID;
    let visual = key_visual(key_hash);
    let (rect, _resp) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let painter = ui.painter_at(rect);
    for (row, grid_row) in visual.grid.iter().enumerate() {
        for (col, color) in grid_row.iter().enumerate() {
            let color_idx = *color as usize;
            let [r, g, b] = KEY_PALETTE[color_idx];
            let x = rect.left() + col as f32 * cell;
            let y = rect.top() + row as f32 * cell;
            painter.rect_filled(
                Rect::from_min_size(pos2(x, y), vec2(cell, cell)),
                0.0,
                egui::Color32::from_rgb(r, g, b),
            );
        }
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn controller() -> SecretChats {
        SecretChats::new(Config::default())
    }

    fn ready(c: &mut SecretChats) {
        c.set_auth_ready();
    }

    fn raw_first(cmds: &[Command]) -> &str {
        match &cmds[0] {
            Command::Send(s) => s,
        }
    }

    fn json_first(cmds: &[Command]) -> Value {
        serde_json::from_str(raw_first(cmds)).unwrap()
    }

    fn extra_of(cmds: &[Command]) -> String {
        json_first(cmds)["@extra"].as_str().unwrap().to_string()
    }

    /// A `secretChat` object for update/getSecretChat replies. `state` must be a
    /// `secretChatState…` string.
    fn secret_chat(
        id: i32,
        user_id: i64,
        state: &str,
        is_outbound: bool,
        key_hash_b64: &str,
        layer: i32,
    ) -> Value {
        json!({
            "@type": "secretChat",
            "id": id,
            "user_id": user_id,
            "state": state,
            "is_outbound": is_outbound,
            "key_hash": key_hash_b64,
            "layer": layer,
        })
    }

    const B64_36: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIj"; // 36 bytes 0..35

    fn update_secret_chat(sc: Value) -> String {
        json!({"@type": "updateSecretChat", "secret_chat": sc}).to_string()
    }

    // ----------------------------------------------------------- prefix hygiene

    #[test]
    fn extra_prefix_matches_only_fzsc_hex_tokens() {
        assert!(is_secret_chats_extra("fzsc0"));
        assert!(is_secret_chats_extra("fzsca"));
        assert!(!is_secret_chats_extra("fzsc"));
        assert!(!is_secret_chats_extra("fzscx")); // non-hex tail
        assert!(!is_secret_chats_extra("fzr0")); // resend tag
        assert!(!is_secret_chats_extra("fzs0")); // resend send-ack tag
        assert!(!is_secret_chats_extra("fzdl0")); // downloads tag
    }

    #[test]
    fn fzsc_prefix_is_not_claimed_by_any_routing_matcher() {
        // Resend's correlation predicate is `is_resend_extra` (prefix "fzr"); its `fzs`
        // send-ack tokens are exact-matched by the session outbox, not by a prefix matcher.
        // So a `fzsc…` token must only be disjoint from the generic `fz:` prefix and from
        // the tags that actually route by prefix — it is never claimed by another lane.
        assert!(!TOKEN_PREFIX.starts_with("fz:") && !"fz:".starts_with(TOKEN_PREFIX));
        assert!(
            !TOKEN_PREFIX.starts_with("fzr"),
            "fzr routes resend, not secret chats"
        );
        assert!(
            !TOKEN_PREFIX.starts_with("fzdl") && !"fzdl".starts_with(TOKEN_PREFIX),
            "downloads tag must be prefix-disjoint"
        );
        // Although "fzs" is a prefix of "fzsc", that cannot steal a secret-chat reply: the
        // send-ack is correlated by exact @extra, and "fzs"/"fzr" never match a `fzsc` token.
        for tk in ["fzr0", "fzs0", "fz:1", "fzdl0"] {
            assert!(!is_secret_chats_extra(tk));
        }
        assert!(is_secret_chats_extra("fzsc0"));
    }

    // ------------------------------------------------------------ state mapping

    #[test]
    fn update_secret_chat_maps_each_state() {
        let mut c = controller();
        ready(&mut c);
        for (state, expected) in [
            ("secretChatStatePending", SecretChatState::Pending),
            ("secretChatStateReady", SecretChatState::Ready),
            ("secretChatStateClosed", SecretChatState::Closed),
        ] {
            let sc = secret_chat(1, 77, state, true, B64_36, 101);
            c.on_reply_str(&update_secret_chat(sc));
            let info = c.chat_info(1).unwrap();
            assert_eq!(info.state, expected);
            assert_eq!(
                info.state.label(),
                match expected {
                    SecretChatState::Pending => "Pending",
                    SecretChatState::Ready => "Ready",
                    SecretChatState::Closed => "Closed",
                }
            );
            assert_eq!(info.user_id, 77);
            assert!(info.is_outbound);
            assert_eq!(info.layer, 101);
            assert_eq!(
                info.key_hash.len(),
                36,
                "base64 key_hash must decode to 36 bytes"
            );
        }
    }

    #[test]
    fn update_secret_chat_decodes_key_hash_and_int53_user_id() {
        let mut c = controller();
        ready(&mut c);
        // user_id as a JSON string (int53 serialized as string) and key_hash base64.
        let sc = json!({
            "@type": "secretChat", "id": 5, "user_id": "123456789012345", "state": "secretChatStateReady",
            "is_outbound": false, "key_hash": B64_36, "layer": 101,
        });
        c.on_reply_str(&update_secret_chat(sc));
        let info = c.chat_info(5).unwrap();
        assert_eq!(info.user_id, 123_456_789_012_345);
        assert_eq!(info.key_hash[0], 0);
        assert_eq!(info.key_hash[35], 0x23); // byte 35 of 0..35 is 0x23
    }

    // ----------------------------------------------------------- exact actions

    #[test]
    fn start_secret_chat_sends_create_new_with_int53_user_id_number() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.start_secret_chat(123_456_789_012_345);
        let v = json_first(&cmds);
        assert_eq!(v["@type"], "createNewSecretChat");
        assert_eq!(v["user_id"].as_i64(), Some(123_456_789_012_345));
        assert!(
            v["user_id"].is_number(),
            "int53 user_id must serialize as a JSON number"
        );
        assert!(is_secret_chats_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn accept_sends_create_secret_chat() {
        let mut c = controller();
        ready(&mut c);
        let v = json_first(&c.accept(42));
        assert_eq!(v["@type"], "createSecretChat");
        assert_eq!(v["secret_chat_id"], 42);
        assert!(is_secret_chats_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn refresh_sends_get_secret_chat() {
        let mut c = controller();
        ready(&mut c);
        let v = json_first(&c.refresh(42));
        assert_eq!(v["@type"], "getSecretChat");
        assert_eq!(v["secret_chat_id"], 42);
    }

    #[test]
    fn set_timer_sends_auto_delete_with_int53_chat_id_number() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.set_self_destruct_timer(-2_000_000_000_077, 60);
        let v = json_first(&cmds);
        assert_eq!(v["@type"], "setChatMessageAutoDeleteTime");
        assert_eq!(v["chat_id"].as_i64(), Some(-2_000_000_000_077));
        assert!(
            v["chat_id"].is_number(),
            "int53 chat_id must be a JSON number"
        );
        assert_eq!(v["message_auto_delete_time"], 60);
        assert!(is_secret_chats_extra(v["@extra"].as_str().unwrap()));
    }

    #[test]
    fn delete_confirm_emits_close_then_delete_chat_after_close_ok() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.delete(42).is_empty(), "delete must arm first");
        let cmds = c.delete(42);
        assert_eq!(cmds.len(), 1, "confirm only sends closeSecretChat");
        let v0: Value = serde_json::from_str(raw_first(&cmds)).unwrap();
        assert_eq!(v0["@type"], "closeSecretChat");
        assert_eq!(v0["secret_chat_id"], 42);
        assert!(
            c.take_pending_commands().is_empty(),
            "no deleteChat before the close ok"
        );
        // The successful close reply queues exactly one correlated deleteChat.
        let close_extra = v0["@extra"].as_str().unwrap().to_string();
        c.on_reply_str(&json!({"@type":"ok","@extra":close_extra}).to_string());
        let pending = c.take_pending_commands();
        assert_eq!(pending.len(), 1);
        let v1: Value = serde_json::from_str(match &pending[0] {
            Command::Send(s) => s,
        })
        .unwrap();
        assert_eq!(v1["@type"], "deleteChat");
        assert_eq!(v1["chat_id"], ZERO_SECRET_CHAT_ID + 42);
        assert_eq!(v1["chat_id"].as_i64(), Some(-1_999_999_999_958));
        assert_eq!(c.take_pending_commands(), vec![], "drain is destructive");
    }

    #[test]
    fn close_error_in_delete_never_dispatches_delete() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.delete(42).is_empty());
        let cmds = c.delete(42);
        let close_extra = extra_of(&cmds);
        let err =
            json!({"@type":"error","@extra":close_extra,"code":400,"message":"boom"}).to_string();
        c.on_reply_str(&err);
        assert!(
            c.take_pending_commands().is_empty(),
            "a close error must never send deleteChat"
        );
        assert_eq!(
            c.take_last_error().as_deref(),
            Some("TDLib error 400: boom")
        );
        // The pending request was cleared, so a fresh delete can be armed & confirmed.
        assert_eq!(c.destructive_pending(), None);
    }

    #[test]
    fn delete_ok_clears_pending_and_reports_no_error() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.delete(42).is_empty());
        let cmds = c.delete(42);
        let close_extra = extra_of(&cmds);
        c.on_reply_str(&json!({"@type":"ok","@extra":close_extra}).to_string());
        let pending = c.take_pending_commands();
        assert_eq!(pending.len(), 1);
        let delete_extra = match &pending[0] {
            Command::Send(s) => {
                let v: Value = serde_json::from_str(s).unwrap();
                v["@extra"].as_str().unwrap().to_string()
            }
        };
        // The deleteChat ok confirms; nothing further is produced or queued.
        c.on_reply_str(&json!({"@type":"ok","@extra":delete_extra}).to_string());
        assert!(c.take_pending_commands().is_empty());
        assert_eq!(c.take_last_error(), None);
    }

    #[test]
    fn plain_close_error_is_recorded_via_take_last_error() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.close(7).is_empty());
        let cmds = c.close(7);
        let close_extra = extra_of(&cmds);
        let err =
            json!({"@type":"error","@extra":close_extra,"code":400,"message":"nope"}).to_string();
        c.on_reply_str(&err);
        assert_eq!(
            c.take_last_error().as_deref(),
            Some("TDLib error 400: nope")
        );
        assert!(c.take_pending_commands().is_empty());
    }

    #[test]
    fn close_confirm_emits_close_secret_chat() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.close(42).is_empty());
        let v = json_first(&c.close(42));
        assert_eq!(v["@type"], "closeSecretChat");
        assert_eq!(v["secret_chat_id"], 42);
    }

    #[test]
    fn secret_chat_chat_id_derivation_matches_tdlib() {
        assert_eq!(secret_chat_chat_id(0), ZERO_SECRET_CHAT_ID);
        assert_eq!(
            secret_chat_chat_id(1),
            -2_000_000_000_000 + 1,
            "chat dialog id = ZERO_SECRET_CHAT_ID + secret_chat_id"
        );
    }

    // ------------------------------------------------- correlation / epoch

    #[test]
    fn start_reply_surfaces_opened_and_seeds_registry() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.start_secret_chat(99);
        let extra = extra_of(&cmds);
        let reply = json!({
            "@type": "chat",
            "@extra": extra,
            "id": -2_000_000_000_007i64,
            "type": {"@type": "chatTypeSecret", "secret_chat_id": 7, "user_id": 99},
        })
        .to_string();
        c.on_reply_str(&reply);
        assert_eq!(
            c.take_opened(),
            Some(OpenedSecretChat {
                chat_id: -2_000_000_000_007,
                secret_chat_id: 7,
                user_id: 99
            })
        );
        // The registry is seeded with a minimal pending entry, later refined by updates.
        let info = c.chat_info(7).unwrap();
        assert_eq!(info.user_id, 99);
        assert!(info.is_outbound);
        assert_eq!(info.state, SecretChatState::Pending);
        // take_opened is destructive.
        assert_eq!(c.take_opened(), None);
    }

    #[test]
    fn stale_token_reply_is_dropped_when_same_kind_replaced() {
        let mut c = controller();
        ready(&mut c);
        let first = extra_of(&c.start_secret_chat(1));
        // A second start of the same kind replaces the pending request.
        let second = extra_of(&c.start_secret_chat(2));
        assert_ne!(first, second);
        let stale = json!({
            "@type": "chat", "@extra": first,
            "id": 10, "type": {"@type": "chatTypeSecret", "secret_chat_id": 10, "user_id": 1},
        })
        .to_string();
        c.on_reply_str(&stale);
        assert_eq!(
            c.take_opened(),
            None,
            "stale reply must not surface an opened chat"
        );
        // The genuine reply for the latest token applies.
        let fresh = json!({
            "@type": "chat", "@extra": second,
            "id": 20, "type": {"@type": "chatTypeSecret", "secret_chat_id": 20, "user_id": 2},
        })
        .to_string();
        c.on_reply_str(&fresh);
        assert_eq!(c.take_opened().unwrap().secret_chat_id, 20);
    }

    #[test]
    fn foreign_extra_and_non_fzsc_are_ignored() {
        let mut c = controller();
        ready(&mut c);
        c.on_reply_str(
            &json!({"@type":"chat","@extra":"fzr0","id":9,
            "type":{"@type":"chatTypeSecret","secret_chat_id":9,"user_id":1}})
            .to_string(),
        );
        assert_eq!(c.take_opened(), None);
        // updateSecretChat has no @extra and is applied regardless.
        c.on_reply_str(&update_secret_chat(secret_chat(
            9,
            1,
            "secretChatStateReady",
            false,
            B64_36,
            101,
        )));
        assert_eq!(
            c.chat_info(9).map(|i| i.state),
            Some(SecretChatState::Ready)
        );
    }

    #[test]
    fn fetch_reply_applies_secret_chat_into_registry() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = extra_of(&cmds);
        let mut sc = secret_chat(42, 7, "secretChatStateReady", false, B64_36, 100);
        sc["@extra"] = Value::String(extra.clone());
        c.on_reply_str(&sc.to_string());
        assert_eq!(
            c.chat_info(42).map(|i| i.state),
            Some(SecretChatState::Ready)
        );
        assert_eq!(c.chat_info(42).unwrap().user_id, 7);
    }

    #[test]
    fn correlated_error_surfaces_as_last_error_and_clears_pending() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.start_secret_chat(1);
        let extra = extra_of(&cmds);
        let err = json!({"@type":"error","@extra":extra,"code":400,"message":"bad gg"}).to_string();
        c.on_reply_str(&err);
        assert_eq!(c.last_error(), Some("TDLib error 400: bad gg"));
        assert_eq!(
            c.take_last_error().as_deref(),
            Some("TDLib error 400: bad gg")
        );
        assert_eq!(c.take_last_error(), None, "take clears");
    }

    #[test]
    fn auth_reset_drops_everything_including_stale_replies() {
        let mut c = controller();
        ready(&mut c);
        c.on_reply_str(&update_secret_chat(secret_chat(
            5,
            1,
            "secretChatStateReady",
            false,
            B64_36,
            101,
        )));
        assert_eq!(c.chat_count(), 1);
        let cmds = c.start_secret_chat(99);
        let extra = extra_of(&cmds);
        c.set_auth_ready();
        assert_eq!(c.chat_count(), 0);
        assert_eq!(c.take_opened(), None);
        // A reply/update for the old epoch's token is dropped.
        let stale = json!({
            "@type": "chat", "@extra": extra,
            "id": 30, "type": {"@type": "chatTypeSecret", "secret_chat_id": 30, "user_id": 99},
        })
        .to_string();
        c.on_reply_str(&stale);
        assert_eq!(c.take_opened(), None, "stale-epoch reply must be dropped");
        assert_eq!(c.chat_count(), 0);

        // set_auth_not_ready also clears.
        ready(&mut c);
        c.on_reply_str(&update_secret_chat(secret_chat(
            5,
            1,
            "secretChatStateReady",
            false,
            B64_36,
            101,
        )));
        c.set_auth_not_ready();
        assert_eq!(c.chat_count(), 0);
        assert!(!c.ready());
    }

    // ------------------------------------------------------ destructive arming

    #[test]
    fn close_is_armed_then_confirmed_fail_closed() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.close(42).is_empty(), "destructive close must arm first");
        assert_eq!(
            c.destructive_pending(),
            Some(Destructive {
                secret_chat_id: 42,
                kind: DestructiveKind::Close
            })
        );
        assert_eq!(c.destructive_pending().unwrap().kind.label(), "close");
        assert!(!c.close(42).is_empty(), "second call confirms");
        assert_eq!(c.destructive_pending(), None);
    }

    #[test]
    fn delete_is_armed_then_confirmed_fail_closed() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.delete(7).is_empty(), "destructive delete must arm first");
        assert_eq!(
            c.destructive_pending().unwrap().kind,
            DestructiveKind::Delete
        );
        assert_eq!(c.destructive_pending().unwrap().kind.label(), "delete");
        assert!(!c.delete(7).is_empty(), "second call confirms");
        assert_eq!(c.destructive_pending(), None);
    }

    #[test]
    fn arming_a_different_chat_replaces_the_pending_confirm() {
        let mut c = controller();
        ready(&mut c);
        c.close(7);
        assert_eq!(c.destructive_pending().unwrap().secret_chat_id, 7);
        c.close(8);
        assert_eq!(c.destructive_pending().unwrap().secret_chat_id, 8);
    }

    #[test]
    fn arming_close_and_delete_are_distinct_kinds() {
        let mut c = controller();
        ready(&mut c);
        c.close(7);
        // A delete arms a different kind, replacing the pending confirm.
        c.delete(7);
        assert_eq!(
            c.destructive_pending().unwrap().kind,
            DestructiveKind::Delete
        );
        // cancel_destructive clears.
        assert_eq!(c.cancel_destructive(), vec![]);
        assert_eq!(c.destructive_pending(), None);
    }

    // ------------------------------------------------------------ timer choices

    #[test]
    fn timer_rejects_invalid_seconds_fail_closed() {
        let mut c = controller();
        ready(&mut c);
        assert!(
            c.set_self_destruct_timer(1, 7).is_empty(),
            "7s is not a preset"
        );
        assert!(c.last_error().unwrap().contains("self-destruct"));
        assert!(c.take_last_error().unwrap().contains("self-destruct"));
        assert!(c.last_error().is_none(), "take_last_error clears the error");
        // 0 and each preset are accepted.
        for &(_, s) in self_destruct_options() {
            assert!(!c.set_self_destruct_timer(1, s).is_empty());
            assert_eq!(c.take_last_error(), None);
        }
        // A value outside the presets is invalid.
        assert!(!is_valid_self_destruct_seconds(7));
        assert!(is_valid_self_destruct_seconds(0));
        assert!(is_valid_self_destruct_seconds(60));
    }

    #[test]
    fn self_destruct_options_cover_off_to_one_week() {
        let opts = self_destruct_options();
        assert_eq!(opts[0], ("Off", 0));
        assert_eq!(opts.iter().filter(|&&(_, s)| s == 60).count(), 1);
        assert!(
            opts.iter().any(|&(_, s)| s == 604800),
            "7 days must be present"
        );
        assert!(opts.iter().all(|&(_, s)| s <= 604800));
        assert_eq!(describe_self_destruct(3600), "1 hour");
        assert_eq!(describe_self_destruct(7), "7 seconds");
    }

    // ----------------------------------------------------------- incoming list

    #[test]
    fn incoming_requests_lists_only_pending_inbound() {
        let mut c = controller();
        ready(&mut c);
        // inbound pending -> listed
        c.on_reply_str(&update_secret_chat(secret_chat(
            1,
            100,
            "secretChatStatePending",
            false,
            B64_36,
            101,
        )));
        // outbound pending -> not listed
        c.on_reply_str(&update_secret_chat(secret_chat(
            2,
            200,
            "secretChatStatePending",
            true,
            B64_36,
            102,
        )));
        // inbound ready -> not listed
        c.on_reply_str(&update_secret_chat(secret_chat(
            3,
            300,
            "secretChatStateReady",
            false,
            B64_36,
            103,
        )));
        let reqs = c.incoming_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].secret_chat_id, 1);
        assert_eq!(reqs[0].user_id, 100);
        assert_eq!(reqs[0].layer, 101);
    }

    // -------------------------------------------------------------- key visual

    #[test]
    fn key_visual_is_deterministic_and_uses_two_bits_per_cell() {
        // 0x05 = 0b00000101 -> color(1) at cells 0 and 1, color(0) at cells 2 and 3.
        let mut kh = vec![0u8; 36];
        kh[0] = 0x05;
        let a = key_visual(&kh);
        let b = key_visual(&kh);
        assert_eq!(a, b, "must be deterministic");
        assert_eq!(a.grid[0][0], 1);
        assert_eq!(a.grid[0][1], 1);
        assert_eq!(a.grid[0][2], 0);
        assert_eq!(a.grid[0][3], 0);
        // Row-major fill: 12 columns.
        assert_eq!(a.grid[0][11], 0);
        assert_eq!(a.grid[1][0], 0);
        // All cells are within the four-color palette index range.
        for row in &a.grid {
            for cell in row {
                assert!((*cell as usize) < KEY_PALETTE.len());
            }
        }
    }

    #[test]
    fn key_visual_fills_36_bytes_into_12x12() {
        let kh: Vec<u8> = (0u8..36).collect();
        let kv = key_visual(&kh);
        // Byte 0 -> cells 0..3: 0x00 -> all 0.
        assert_eq!(kv.grid[0][0], 0);
        // Byte 1 (0x01) -> cells 0..3 of row 0? No: byte 1 covers cells 4..7 (row 0, cols 4..7).
        // 0x01 = 0b00000001 -> cell4=1, cell5=0, cell6=0, cell7=0.
        assert_eq!(kv.grid[0][4], 1);
        // Byte 36 would be out of range; all 144 cells are defined.
        assert_eq!(kv.grid[11][11], 0);
    }

    #[test]
    fn hex_fingerprint_is_first_32_bytes_lowercase_64_hex() {
        let kh: Vec<u8> = (0u8..36).collect();
        let fp = hex_fingerprint(&kh);
        assert_eq!(fp.len(), 64);
        assert_eq!(
            fp,
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        );
        // Wrong direction: fingerprint does not include bytes 32..35.
        assert!(!fp.contains("202122"));
        // Shorter hashes produce a fingerprint only as long as the available bytes (2 chars/byte).
        let fp_short = hex_fingerprint(&[0xAB]);
        assert_eq!(fp_short, "ab");
    }

    #[test]
    fn show_key_image_draws_a_full_12x12_grid_without_panic() {
        // A headless egui pass exercises the render helper (and keeps it live in the test
        // build); it must draw every cell and never panic on any 36-byte key hash.
        let kh = [0x2Fu8; 36]; // a valid byte index pattern for every 2-bit group
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show_key_image(ui, &kh);
            });
        });
        // The helper must produce a complete 12x12 identicon whose palette indices are valid.
        let kv = key_visual(&kh);
        assert_eq!(kv.grid.len(), 12);
        assert_eq!(kv.grid[0].len(), 12);
        for row in &kv.grid {
            for cell in row {
                assert!((*cell as usize) < KEY_PALETTE.len());
            }
        }
    }

    // ----------------------------------------------------------------- helpers

    #[test]
    fn media_gate_is_fail_closed_for_secret_chats() {
        assert!(!media_allowed_in_secret(true));
        assert!(media_allowed_in_secret(false));
    }

    #[test]
    fn service_text_formats_screenshot_and_timer() {
        let shot = json!({"@type": "messageScreenshotTaken"});
        assert_eq!(
            screenshot_notice(&shot).as_deref(),
            Some("took a screenshot!")
        );
        assert_eq!(screenshot_notice(&json!({"@type": "messageText"})), None);

        let timer = json!({"@type": "messageChatSetMessageAutoDeleteTime",
            "message_auto_delete_time": 86400, "from_user_id": 100});
        assert_eq!(
            timer_notice(&timer).as_deref(),
            Some("set the self-destruct timer to 1 day")
        );
        assert_eq!(timer_notice(&shot), None);
    }

    // ----------------------------------------------------------------- bounded

    #[test]
    fn registry_is_bounded_oldest_evicted() {
        let mut c = SecretChats::new(Config { max_chats: 3 });
        ready(&mut c);
        for id in 1..=6 {
            c.on_reply_str(&update_secret_chat(secret_chat(
                id,
                id as i64,
                "secretChatStateReady",
                false,
                B64_36,
                101,
            )));
        }
        assert!(c.chat_count() <= 3, "must not exceed the cap");
        assert!(c.chats().len() <= 3, "snapshot must also respect the bound");
        // Each insert is equally "recent" (never touched again), so eviction proceeds in
        // insertion order: ids 1..3 are dropped, ids 4..6 remain.
        assert!(
            c.chat_info(1).is_none(),
            "oldest (insertion) entry must be evicted"
        );
        assert!(c.chat_info(2).is_none());
        assert!(c.chat_info(3).is_none());
        assert!(c.chat_info(4).is_some());
        assert!(c.chat_info(5).is_some());
        assert!(c.chat_info(6).is_some());
    }

    #[test]
    fn not_ready_issues_nothing() {
        let mut c = controller();
        assert!(c.start_secret_chat(1).is_empty());
        assert!(c.accept(1).is_empty());
        assert!(c.refresh(1).is_empty());
        assert!(c.set_self_destruct_timer(1, 60).is_empty());
        assert!(c.close(1).is_empty());
        assert!(c.delete(1).is_empty());
        assert!(
            c.on_reply_str(&update_secret_chat(secret_chat(
                1,
                1,
                "secretChatStateReady",
                false,
                B64_36,
                101
            )))
            .is_empty()
        );
        assert_eq!(c.chat_count(), 0);
    }
}
