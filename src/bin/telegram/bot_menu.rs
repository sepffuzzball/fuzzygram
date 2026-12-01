//! Per-bot **menu button** state (a bot's `botMenuButton`), for launching a Web App
//! from the bot's menu / side-menu button rather than an inline button.
//!
//! This is the read-only Web-Application slice for the **bot menu button**. The
//! [`crate::telegram::mini_apps`] controller does not know about the menu: it only
//! launches an approved inline button. This module answers "does this bot advertise a
//! Web App menu button, and what URL must be opened", by reading the bot's full
//! info (`getUserFullInfo` -> `userFullInfo.bot_info.menu_button`) and refreshing on
//! `updateUserFullInfo`.
//!
//! # What this module owns
//!
//! - **Fetching and caching per-bot menu-button state.** A `getUserFullInfo` is only
//!   sent on demand (never eagerly for every chat), exact-correlated by a unique
//!   `@extra` tag, and cached per bot until the epoch resets or an
//!   `updateUserFullInfo` refresh replaces it.
//! - **Turning the menu button into a launch.** A non-empty, strict-HTTPS button URL
//!   becomes a ready-to-open request (an [`mini_apps::OpenRequest`]) handed back to
//!   the lead for the guarded `openWebApp` flow. A non-HTTPS/deep-link URL (a
//!   `tg://` / `t.me` internal link) is first resolved via `getWebAppUrl`, and only
//!   then handed back as a launch. An empty/absent button is **not** a Web App menu:
//!   the ordinary bot command menu is shown instead, and nothing is opened.
//! - **Fail-closed eligibility.** The lead must confirm a positively-identified bot
//!   private chat; this module never re-derives eligibility and never sends an open.
//!
//! # Trust / correctness contract
//!
//! * **Exact correlation** — every `getUserFullInfo`/`getWebAppUrl` is stamped with a
//!   unique `@extra` token under a unique prefix (`fzbm`); a reply is applied only for
//!   the matching token and current epoch. A foreign/stale-epoch reply is discarded.
//! * **Fresh state only** — the cache is cleared on
//!   [`set_auth_ready`](BotMenu::set_auth_ready)/[`set_auth_not_ready`](BotMenu::set_auth_not_ready),
//!   so a menu button from a previous account/session can never leak.
//! * **No auto-launch / no browser** — a tap that cannot launch yields nothing; the
//!   lead may surface a fallback (or nothing). No OS browser is opened here.
//! * **Bounded** — the cache, the in-flight info/resolution queues, and the launch
//!   URL length are all capped.
//!
//! # Pinned schema (`td_api.tl`)
//!
//! ```text
//! botMenuButton text:string url:string = BotMenuButton;                 // :884
//! botInfo ... menu_button:botMenuButton ... = BotInfo;                  // :3191
//! userFullInfo ... bot_info:botInfo = UserFullInfo;                     // :3231
//! updateUserFullInfo user_id:int53 user_full_info:userFullInfo = Update;// :12051
//! getUserFullInfo user_id:int53 = UserFullInfo;                         // :12929
//! getWebAppUrl bot_user_id:int53 url:string
//!     parameters:webAppOpenParameters = WebAppUrl;                      // :14749
//! openWebApp chat_id:int53 bot_user_id:int53 url:string topic_id:MessageTopic
//!     reply_to:InputMessageReplyTo parameters:webAppOpenParameters = WebAppInfo; // :14770
//! ```
//!
//! A menu button with an empty `url` (or an absent `menu_button`) is the ordinary bot
//! command menu, not a Web App menu; the lead must not open anything for it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::lru_map::LruMap;
use super::mini_apps::{self, Epoch, Thread};

/// Prefix for every `@extra` token this module generates. The lead routes raw replies
/// whose `@extra` begins with this prefix to [`BotMenu::on_reply`].
///
/// This prefix was chosen to be **neither a prefix of, nor prefixed by**, any other
/// `fz…` tag in the crate (asserted in [`tests::tag_prefixes_do_not_collide`]), so a
/// reply can never be stolen by another lane's matcher.
pub const TOKEN_PREFIX: &str = "fzbm";

/// Whether `extra` is one of this module's own correlation tags (a `fzbm` hex token).
pub fn is_bot_menu_extra(extra: &str) -> bool {
    extra.strip_prefix(TOKEN_PREFIX).is_some_and(|token| {
        u64::from_str_radix(token, 16).is_ok_and(|number| format!("{number:x}") == token)
    })
}

/// Default cap on cached menu buttons per bot.
pub const DEFAULT_MAX_CACHED: usize = 512;
/// Default cap on bots recorded as *not* having a Web App menu (the negative cache).
/// Kept bounded so a stream of no-web-app bots cannot grow memory without limit; an
/// evicted entry simply returns the bot to the unknown state (re-fetched on demand).
pub const DEFAULT_MAX_NEGATIVE: usize = 512;
/// Default cap on in-flight `getUserFullInfo`/`getWebAppUrl` correlations.
pub const DEFAULT_MAX_PENDING: usize = 32;
/// Default timeout after which an outstanding info/resolution request is dropped.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Configuration for the controller. All values are permissive safe defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum number of cached bots.
    pub max_cached: usize,
    /// Maximum number of bots recorded as having no Web App menu (negative cache).
    pub max_negative: usize,
    /// Maximum number of in-flight info/resolution requests.
    pub max_pending: usize,
    /// Timeout for a correlated info/resolution reply.
    pub request_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_cached: DEFAULT_MAX_CACHED,
            max_negative: DEFAULT_MAX_NEGATIVE,
            max_pending: DEFAULT_MAX_PENDING,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

/// Snapshot of a bot's advertised menu button. `url` is `None` when the button has no
/// Web App (empty/absent url) — the lead should then display the ordinary command menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuButton {
    /// The button text, if any (may be empty for a Web App button).
    pub text: Option<String>,
    /// The button URL, if it carries a Web App. `None` means no Web App menu.
    pub url: Option<String>,
}

impl MenuButton {
    /// Whether this button is a Web App menu button (a non-empty url exists).
    pub fn is_web_app(&self) -> bool {
        self.url.as_deref().is_some_and(|u| !u.is_empty())
    }
}

/// An output side-effect the lead must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A TDLib request to send verbatim (`getUserFullInfo` / `getWebAppUrl`).
    Send(String),
    /// A launch is ready: feed this to [`mini_apps::MiniApps::request`], which owns the
    /// consent-gated `openWebApp`. `origin_note` is a redacted display origin.
    Launch {
        request: mini_apps::OpenRequest,
        /// The parsed origin (`scheme://host[:port]`), safe to log/display.
        origin: String,
    },
    /// The tapped bot has no Web App menu button: do not open anything (the lead may
    /// show a note or the ordinary command menu).
    NoWebApp { bot_user_id: i64 },
    /// The bot's menu state could not be determined (fetch failed / no such bot).
    Failed { bot_user_id: i64 },
}

/// A pending, not-yet-correlated info/URL request.
#[derive(Debug, Clone)]
struct Pending {
    /// `userFullInfo` fetch vs. `getWebAppUrl` resolution.
    kind: PendingKind,
    deadline: Instant,
}

/// The two kinds of correlated request this module issues.
#[derive(Debug, Clone)]
enum PendingKind {
    /// `getUserFullInfo bot` — writing into the per-bot cache.
    Info { bot_user_id: i64 },
    /// `getWebAppUrl bot url parameters` — resolving a non-HTTPS menu URL, after which
    /// a launch is produced for the exact chat context the tap arrived in.
    Resolve {
        bot_user_id: i64,
        chat_id: i64,
        thread: Option<Thread>,
        reply_to: Option<i64>,
    },
}

/// The per-bot menu controller. The lead owns it, advances auth via
/// [`set_auth_ready`](BotMenu::set_auth_ready)/[`set_auth_not_ready`](BotMenu::set_auth_not_ready),
/// fetches a bot's menu state on demand via [`refresh`](BotMenu::refresh), routes raw
/// replies via [`on_reply`](BotMenu::on_reply), launches a tapped menu button via
/// [`launch_menu`](BotMenu::launch_menu), and calls [`tick`](BotMenu::tick) each frame
/// for bounded timeouts.
pub struct BotMenu {
    cfg: Config,
    ready: bool,
    epoch: Epoch,
    /// `bot_user_id` -> cached menu button.
    cached: HashMap<i64, MenuButton>,
    /// `bot_user_id` -> a bot that is known to have no Web App menu (empty/absent url).
    /// Bounded LRU negative cache: an evicted entry returns the bot to the unknown state
    /// so it is re-fetched on demand, never a permanent "no app" dead-end.
    no_web_app: LruMap<i64, ()>,
    /// `@extra` token -> pending request.
    pending: HashMap<String, Pending>,
    next_token: u64,
}

impl Default for BotMenu {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl BotMenu {
    pub fn new(cfg: Config) -> Self {
        let negative_cap = cfg.max_negative;
        BotMenu {
            cfg,
            ready: false,
            epoch: Epoch(0),
            cached: HashMap::new(),
            no_web_app: LruMap::new(negative_cap),
            pending: HashMap::new(),
            next_token: 0,
        }
    }

    // --------------------------------------------------------------- queries

    /// The cached menu button for `bot_user_id`, if it has been fetched (and is a Web
    /// App menu). Returns `None` if unknown or without a Web App.
    pub fn menu_button(&self, bot_user_id: i64) -> Option<&MenuButton> {
        self.cached.get(&bot_user_id)
    }

    /// Whether the bot is known to have no Web App menu button.
    pub fn has_no_web_app(&self, bot_user_id: i64) -> bool {
        self.no_web_app.contains_key(&bot_user_id)
    }

    /// The cached count (for diagnostics/bounding).
    #[cfg(test)]
    pub fn cached_count(&self) -> usize {
        self.cached.len()
    }

    /// The number of in-flight requests.
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    // ---------------------------------------------------------- auth lifecycle

    /// Mark auth as not ready: drop all in-flight requests and the whole cache.
    pub fn set_auth_not_ready(&mut self) -> Vec<Command> {
        self.ready = false;
        self.pending.clear();
        self.cached.clear();
        self.no_web_app.clear();
        Vec::new()
    }

    /// Mark auth as ready and advance to a fresh epoch. All prior state is discarded.
    pub fn set_auth_ready(&mut self) -> Vec<Command> {
        self.epoch = self.epoch.next();
        self.ready = true;
        self.pending.clear();
        self.cached.clear();
        self.no_web_app.clear();
        Vec::new()
    }

    // ----------------------------------------------------------------- refresh

    /// Ensure `bot_user_id`'s menu state is known. No-op if already cached/known-no-app,
    /// or if a `getUserFullInfo` is already in flight for this bot (dedup: a rapid double
    /// tap never stacks two identical requests). Issues a correlated `getUserFullInfo` only
    /// when needed (never eager, never for a bot that is not positively identified).
    pub fn refresh(&mut self, bot_user_id: i64) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.cached.contains_key(&bot_user_id) || self.no_web_app.contains_key(&bot_user_id) {
            return Vec::new();
        }
        if self.info_in_flight(bot_user_id) {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            kind: PendingKind::Info { bot_user_id },
            deadline: Instant::now() + self.cfg.request_timeout,
        };
        self.reserve_pending(token.clone(), pending);
        let json = json!({
            "@type": "getUserFullInfo",
            "@extra": token,
            "user_id": bot_user_id,
        })
        .to_string();
        vec![Command::Send(json)]
    }

    // --------------------------------------------------------------- launching

    /// Produce the launch for a tapped menu button in `chat_id` / `thread` / `reply_to`.
    /// Resolves a non-HTTPS button URL via `getWebAppUrl` if needed; otherwise emits a
    /// ready-to-open [`Command::Launch`] (or `NoWebApp` / `Failed`).
    pub fn launch_menu(
        &mut self,
        chat_id: i64,
        bot_user_id: i64,
        thread: Option<Thread>,
        reply_to: Option<i64>,
    ) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        if self.no_web_app.contains_key(&bot_user_id) {
            return vec![Command::NoWebApp { bot_user_id }];
        }
        let button = match self.cached.get(&bot_user_id) {
            Some(b) => b,
            None => return self.refresh(bot_user_id),
        };
        let Some(url) = button
            .url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map(str::to_string)
        else {
            return vec![Command::NoWebApp { bot_user_id }];
        };
        // TDLib, for a non-bot (user) session, returns the menu button URL prefixed with
        // `menu://` so that `openWebApp`/`getWebAppUrl` can set the `from_bot_menu` flag.
        // We validate and display the INNER https origin, but must hand TDLib the ORIGINAL
        // `menu://` URL, because it strips the prefix itself and needs to know this came
        // from a menu button. Invalidating on the prefix (not the real URL) would either
        // leak the prefix into logs or fail to set `from_bot_menu`.
        let (display_url, open_url) = match url.strip_prefix("menu://") {
            Some(inner) if !inner.is_empty() => (inner.to_string(), url.clone()),
            _ => (url.clone(), url.clone()),
        };
        if let Ok(validated) = mini_apps::validate_launch_url(&display_url) {
            return vec![Command::Launch {
                request: mini_apps::OpenRequest {
                    chat_id,
                    bot_user_id,
                    // The original `menu://` URL: TDLib strips it and marks the launch as
                    // `from_bot_menu`. The parsed `origin` is what we ever log/display.
                    url: open_url,
                    thread,
                    reply_to,
                    open_parameters: None,
                },
                origin: validated.origin().to_string(),
            }];
        }
        // Not strict-HTTPS (e.g. a `tg://`/`t.me` internal link): resolve it first.
        if self.pending.values().any(
            |p| matches!(&p.kind, PendingKind::Resolve { bot_user_id: b, .. } if *b == bot_user_id),
        ) {
            return Vec::new();
        }
        let token = self.fresh_token();
        let pending = Pending {
            kind: PendingKind::Resolve {
                bot_user_id,
                chat_id,
                thread,
                reply_to,
            },
            deadline: Instant::now() + self.cfg.request_timeout,
        };
        self.reserve_pending(token.clone(), pending);
        let json = json!({
            "@type": "getWebAppUrl",
            "@extra": token,
            "bot_user_id": bot_user_id,
            "url": open_url,
            "parameters": mini_apps::open_parameters_json(None, None),
        })
        .to_string();
        vec![Command::Send(json)]
    }

    // -------------------------------------------------------------- reply routing

    /// Route a raw TDLib reply (a correlated `userFullInfo` / `webAppUrl`, or the
    /// unsolicited `updateUserFullInfo` update). Applies only to the matching token and
    /// current epoch; everything else is discarded.
    pub fn on_reply(&mut self, raw: &str) -> Vec<Command> {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        if v.get("@type").and_then(Value::as_str) == Some("updateUserFullInfo") {
            // The bot id lives at the top level (`user_id`), not inside `user_full_info`,
            // so key the cache update on it. Without it the update could never be applied.
            let user_id = v.get("user_id").and_then(Value::as_i64);
            return self.apply_user_full_info(user_id, v.get("user_full_info"));
        }
        let Some(extra) = v.get("@extra").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !is_bot_menu_extra(extra) {
            return Vec::new();
        }
        let Some(pending) = self.pending.remove(extra) else {
            return Vec::new();
        };
        if pending.deadline < Instant::now() {
            return Vec::new(); // stale; the requester already moved on
        }
        match pending.kind {
            PendingKind::Info { bot_user_id } => {
                // A TDLib `error` (bot not found, access denied, …) is a FAILED fetch, not
                // evidence of "no Web App". Leave the bot unknown so a later tap retries;
                // only a well-formed userFullInfo with an absent/null menu marker may be
                // negative-cached.
                if v.get("@type").and_then(Value::as_str) == Some("error") {
                    Vec::new()
                } else {
                    match parse_menu_button(&v) {
                        Some(button) => {
                            self.upsert_cached(bot_user_id, button);
                            Vec::new()
                        }
                        None => {
                            // A user with no bot_info / a null menu button: no Web App.
                            self.no_web_app.insert(bot_user_id, ());
                            Vec::new()
                        }
                    }
                }
            }
            PendingKind::Resolve {
                bot_user_id,
                chat_id,
                thread,
                reply_to,
            } => match parse_resolved_url(&v) {
                Some(url) if mini_apps::validate_launch_url(&url).is_ok() => {
                    let origin = mini_apps::validate_launch_url(&url)
                        .map(|u| u.origin().to_string())
                        .unwrap_or_default();
                    vec![Command::Launch {
                        request: mini_apps::OpenRequest {
                            chat_id,
                            bot_user_id,
                            url,
                            thread,
                            reply_to,
                            open_parameters: None,
                        },
                        origin,
                    }]
                }
                _ => vec![Command::Failed { bot_user_id }],
            },
        }
    }

    /// Apply a `userFullInfo` object into the per-bot cache, keyed by the OUTER `user_id`.
    ///
    /// The inbound `updateUserFullInfo` carries the bot id at the top level (`user_id`),
    /// never inside `user_full_info`, so the cache must be keyed by that outer id — the
    /// unsolicited update is authoritative and must replace any stale cached button (or
    /// record "no Web App" for a null menu marker) without waiting for an explicit refresh.
    fn apply_user_full_info(
        &mut self,
        bot_user_id: Option<i64>,
        ufi: Option<&Value>,
    ) -> Vec<Command> {
        let Some(bot_user_id) = bot_user_id else {
            return Vec::new();
        };
        match ufi.and_then(parse_menu_button) {
            Some(button) => self.upsert_cached(bot_user_id, button),
            // A userFullInfo with no bot_info / a null menu button: no Web App.
            None => {
                self.no_web_app.insert(bot_user_id, ());
            }
        }
        Vec::new()
    }

    // -------------------------------------------------------------- internals

    /// Insert or replace a cached button, evicting the oldest entry if over cap.
    fn upsert_cached(&mut self, bot_user_id: i64, button: MenuButton) {
        if button.is_web_app() {
            self.cached.insert(bot_user_id, button);
            self.no_web_app.remove(&bot_user_id);
        } else {
            self.no_web_app.insert(bot_user_id, ());
            self.cached.remove(&bot_user_id);
        }
        while self.cached.len() > self.cfg.max_cached {
            if let Some(oldest) = self.cached.keys().next().copied() {
                self.cached.remove(&oldest);
            }
        }
    }

    /// Whether a `getUserFullInfo` is already outstanding for `bot_user_id`. Used to
    /// dedupe rapid taps so the same bot is never requested twice at once.
    fn info_in_flight(&self, bot_user_id: i64) -> bool {
        self.pending
            .values()
            .any(|p| matches!(&p.kind, PendingKind::Info { bot_user_id: b } if *b == bot_user_id))
    }

    fn reserve_pending(&mut self, token: String, pending: Pending) {
        if self.pending.len() >= self.cfg.max_pending
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(k, _)| k.clone())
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

    /// Advance the clock: drop requests that exceeded their timeout as failures.
    pub fn tick(&mut self, now: Instant) -> Vec<Command> {
        if !self.ready {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in expired {
            if let Some(p) = self.pending.remove(&token) {
                match p.kind {
                    PendingKind::Info { bot_user_id } => {
                        cmds.push(Command::Failed { bot_user_id });
                    }
                    PendingKind::Resolve { bot_user_id, .. } => {
                        cmds.push(Command::Failed { bot_user_id });
                    }
                }
            }
        }
        cmds
    }
}

// ------------------------------------------------------------- json small helpers

/// Parse a `botMenuButton` from a `userFullInfo.bot_info.menu_button`. Returns `Some`
/// with `url: None` when the button exists but has no Web App (empty/absent url).
fn parse_menu_button(v: &Value) -> Option<MenuButton> {
    // `v` may be the whole `userFullInfo` or an `updateUserFullInfo` payload; walk to
    // `bot_info.menu_button`. A userFullInfo that is not a bot (no bot_info, or a null
    // menu_button) yields `None` -> treated as no Web App.
    let bot_info = v.get("bot_info")?;
    let menu = bot_info.get("menu_button")?;
    if menu.is_null() {
        return None;
    }
    if menu.get("@type").and_then(Value::as_str) != Some("botMenuButton") {
        return None;
    }
    let text = menu.get("text").and_then(Value::as_str).map(str::to_string);
    let url = menu.get("url").and_then(Value::as_str).map(str::to_string);
    let url = url.filter(|u| !u.is_empty());
    Some(MenuButton { text, url })
}

/// Parse a `webAppUrl` reply into its resolved `url` string.
fn parse_resolved_url(v: &Value) -> Option<String> {
    if v.get("@type").and_then(Value::as_str) != Some("webAppUrl") {
        return None;
    }
    let url = v.get("url").and_then(Value::as_str)?;
    (!url.is_empty()).then(|| url.to_string())
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> BotMenu {
        BotMenu::new(Config::default())
    }

    fn ready(c: &mut BotMenu) {
        c.set_auth_ready();
    }

    #[test]
    fn tag_prefixes_do_not_collide() {
        // The full set of `fz…` tags in the crate. New tags must be NEITHER a prefix
        // of any of these, NOR prefixed by any of them, or they would steal another
        // lane's replies (or get their own replies stolen).
        let existing: &[&str] = &[
            "fzs", "fzr", "fzi", "fzf", "fzip", "fzdp", "fzds", "fzpg", "fzsv", "fzsp", "fzgp",
            "fzci", "fzli", "fzft", "fzfa", "fzme", "fzmx", "fzib", "fzkb", "fzma", "fzcl", "fzcm",
            "fzcf", "fzsq", "fzq", "fzsm", "fzfw", "fzcp", "fzw", "fzx", "fzce", "fztg", "fzra",
            "fzbr",
        ];
        // Note: `fzi`/`fzip` and `fzr`/`fzra` already overlap among themselves; only
        // THIS module's tag must be collision-free against every existing lane.
        assert!(
            !is_tag_conflicted(TOKEN_PREFIX, existing),
            "{TOKEN_PREFIX} collides with an existing lane"
        );
    }

    fn is_tag_conflicted(tag: &str, known: &[&str]) -> bool {
        known
            .iter()
            .any(|k| *k != tag && (k.starts_with(tag) || tag.starts_with(k)))
    }

    fn user_full_info_with_menu(extra: &str, bot: i64, text: &str, url: &str) -> String {
        json!({
            "@type": "userFullInfo",
            "@extra": extra,
            "user_id": bot,
            "bot_info": {
                "menu_button": {"@type": "botMenuButton", "text": text, "url": url},
            },
        })
        .to_string()
    }

    /// Extract the `@extra` token from the `refresh`/`launch` command's `Send`.
    fn refresh_extra(cmds: &[Command]) -> String {
        cmds.iter()
            .find_map(|c| match c {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .expect("request must be correlated with an @extra")
    }

    #[test]
    fn refresh_issues_get_user_full_info_and_caches_web_app_menu() {
        let mut c = controller();
        ready(&mut c);
        assert!(c.menu_button(42).is_none());
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        assert!(is_bot_menu_extra(&extra));

        // No reply yet: not cached.
        assert!(c.menu_button(42).is_none());
        assert!(c.pending_count() == 1);

        // Correlated reply.
        let out = c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "https://b.example/app",
        ));
        assert!(out.is_empty());
        let b = c.menu_button(42).unwrap();
        assert!(b.is_web_app());
        assert_eq!(b.text.as_deref(), Some("Open"));
        assert_eq!(b.url.as_deref(), Some("https://b.example/app"));
        assert!(c.pending_count() == 0);
        assert!(!c.has_no_web_app(42));
    }

    #[test]
    fn empty_menu_url_is_treated_as_no_web_app() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(7);
        let extra = refresh_extra(&cmds);
        let reply = json!({
            "@type": "userFullInfo",
            "@extra": extra,
            "user_id": 7,
            "bot_info": {"menu_button": {"@type": "botMenuButton", "text": "/help", "url": ""}},
        })
        .to_string();
        c.on_reply(&reply);
        assert!(c.menu_button(7).is_none());
        assert!(c.has_no_web_app(7));
    }

    #[test]
    fn null_menu_button_is_not_a_web_app_menu() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(8);
        let extra = refresh_extra(&cmds);
        let reply = json!({
            "@type": "userFullInfo",
            "@extra": extra,
            "user_id": 8,
            "bot_info": {"menu_button": null},
        })
        .to_string();
        c.on_reply(&reply);
        assert!(c.menu_button(8).is_none());
        assert!(c.has_no_web_app(8));
    }

    #[test]
    fn launch_menu_produces_ready_request_for_https_url() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "https://b.example/app",
        ));
        let out = c.launch_menu(10, 42, None, None);
        assert!(
            out.iter().any(|cmd| matches!(cmd, Command::Launch { .. })),
            "expected Launch, got {out:?}"
        );
        if let Command::Launch { request, origin } = &out[0] {
            assert_eq!(request.chat_id, 10);
            assert_eq!(request.bot_user_id, 42);
            assert_eq!(request.url, "https://b.example/app");
            assert_eq!(origin, "https://b.example");
        }
    }

    #[test]
    fn launch_menu_for_tdlib_shaped_menu_url_passes_original_and_displays_inner_origin() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        // TDLib, for a non-bot session, prefixes the menu button URL with `menu://` so it
        // can set `from_bot_menu` when the URL is handed to `openWebApp`/`getWebAppUrl`.
        c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "menu://https://b.example/app",
        ));
        let out = c.launch_menu(10, 42, None, None);
        match &out[..] {
            [Command::Launch { request, origin }] => {
                // The ORIGINAL `menu://` URL must be what reaches `openWebApp`, so TDLib
                // strips it and marks the launch as coming from the bot menu button.
                assert_eq!(request.url, "menu://https://b.example/app");
                // The displayed/logged origin must be the INNER https origin, never the
                // `menu://` prefix or the raw query/fragment.
                assert_eq!(origin, "https://b.example");
                assert_eq!(request.chat_id, 10);
                assert_eq!(request.bot_user_id, 42);
            }
            other => panic!("expected a single Launch, got {other:?}"),
        }
    }

    #[test]
    fn launch_menu_for_non_web_app_emits_no_web_app() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(7);
        let extra = refresh_extra(&cmds);
        let reply = json!({
            "@type": "userFullInfo",
            "@extra": extra,
            "user_id": 7,
            "bot_info": {"menu_button": {"@type": "botMenuButton", "text": "/help", "url": ""}},
        })
        .to_string();
        c.on_reply(&reply);
        let out = c.launch_menu(10, 7, None, None);
        assert!(matches!(&out[..], [Command::NoWebApp { bot_user_id: 7 }]));
    }

    #[test]
    fn launch_menu_resolves_non_https_url_via_get_web_app_url() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "https://t.me/bot/app",
        ));
        // t.me is https, so it launches directly; use a genuinely non-https link instead.
        let mut c2 = controller();
        ready(&mut c2);
        let cmds2 = c2.refresh(42);
        let extra2 = refresh_extra(&cmds2);
        c2.on_reply(&user_full_info_with_menu(
            &extra2,
            42,
            "Open",
            "tg://resolve?domain=bot&start=x",
        ));
        let out = c2.launch_menu(10, 42, None, None);
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Send(s) if s.contains("getWebAppUrl"))),
            "expected getWebAppUrl resolution, got {out:?}"
        );
        assert!(c2.pending_count() == 1);
        let resolve_extra = out
            .iter()
            .find_map(|cmd| match cmd {
                Command::Send(s) => serde_json::from_str::<Value>(s)
                    .ok()?
                    .get("@extra")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .unwrap();
        let reply = json!({
            "@type": "webAppUrl",
            "@extra": resolve_extra,
            "url": "https://b.example/app",
            "require_same_origin": true,
        })
        .to_string();
        let out2 = c2.on_reply(&reply);
        assert!(
            out2.iter().any(|cmd| matches!(cmd, Command::Launch { .. })),
            "expected Launch after resolution, got {out2:?}"
        );
        if let Command::Launch { request, .. } = &out2[0] {
            assert_eq!(request.url, "https://b.example/app");
            assert_eq!(request.chat_id, 10);
        }
    }

    #[test]
    fn stale_epoch_reply_is_discarded() {
        let mut c = controller();
        ready(&mut c);
        c.refresh(42);
        let extra = "fzbm0";
        let reply = json!({
            "@type": "userFullInfo",
            "@extra": extra,
            "user_id": 42,
            "bot_info": {"menu_button": {"@type": "botMenuButton", "text": "Open", "url": "https://b.example/app"}},
        })
        .to_string();
        // Advance the epoch (new session): the pending request was dropped, so a reply
        // under the old tag must not resurrect state.
        c.set_auth_ready();
        assert!(c.on_reply(&reply).is_empty());
        assert!(c.menu_button(42).is_none());
    }

    #[test]
    fn tick_drops_timed_out_request_as_failed() {
        let mut c = controller();
        ready(&mut c);
        c.refresh(99);
        let now = Instant::now() + Config::default().request_timeout + Duration::from_secs(1);
        let out = c.tick(now);
        assert!(
            out.iter()
                .any(|cmd| matches!(cmd, Command::Failed { bot_user_id: 99 }))
        );
        assert!(c.pending_count() == 0);
    }

    #[test]
    fn update_user_full_info_replaces_cache_keyed_by_outer_user_id() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "https://b.example/app",
        ));
        assert_eq!(
            c.menu_button(42).unwrap().url.as_deref(),
            Some("https://b.example/app")
        );
        // An unsolicited update carries the bot id at the TOP level (`user_id`), never inside
        // `user_full_info`. The cache update must be keyed on that outer id or it is dropped.
        let update = json!({
            "@type": "updateUserFullInfo",
            "user_id": 42,
            "user_full_info": {
                "user_id": 42,
                "bot_info": {"menu_button": {"@type": "botMenuButton", "text": "Open", "url": "https://c.example/new"}},
            },
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        assert_eq!(
            c.menu_button(42).unwrap().url.as_deref(),
            Some("https://c.example/new"),
            "an updateUserFullInfo must refresh the cached menu button"
        );
    }

    #[test]
    fn update_user_full_info_null_menu_marks_no_web_app() {
        let mut c = controller();
        ready(&mut c);
        let update = json!({
            "@type": "updateUserFullInfo",
            "user_id": 7,
            "user_full_info": {"user_id": 7, "bot_info": {"menu_button": null}},
        })
        .to_string();
        assert!(c.on_reply(&update).is_empty());
        assert!(c.has_no_web_app(7), "a null menu marker means no Web App");
        assert!(c.menu_button(7).is_none());
    }

    #[test]
    fn error_reply_leaves_bot_unknown_and_retryable() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        // A TDLib `error` reply (bot not found / access denied) is a FAILED fetch, not a
        // "no Web App" fact: the bot must stay unknown so it can be retried.
        let err = json!({
            "@type": "error",
            "@extra": extra,
            "code": 404,
            "message": "User not found",
        })
        .to_string();
        assert!(c.on_reply(&err).is_empty());
        assert!(
            c.menu_button(42).is_none(),
            "a failed fetch must not cache a button"
        );
        assert!(
            !c.has_no_web_app(42),
            "a fetch error must not negative-cache the bot"
        );
        // Retryable: a later tap issues a fresh correlated request.
        let cmds2 = c.refresh(42);
        assert!(c.pending_count() == 1);
        assert!(!cmds2.is_empty(), "a failed fetch must be retryable");
    }

    #[test]
    fn in_flight_info_request_is_deduplicated() {
        let mut c = controller();
        ready(&mut c);
        let cmds = c.refresh(42);
        assert!(c.pending_count() == 1);
        assert!(!cmds.is_empty());
        // A second tap while the request is still in flight must not stack a duplicate
        // getUserFullInfo.
        let again = c.refresh(42);
        assert!(
            again.is_empty(),
            "an in-flight request must not be reissued"
        );
        assert!(c.pending_count() == 1);
    }

    #[test]
    fn set_auth_ready_clears_cached_and_negative_cache() {
        let mut c = controller();
        ready(&mut c);
        // Seed a positive cache entry and a negative (no-web-app) entry.
        let cmds = c.refresh(42);
        let extra = refresh_extra(&cmds);
        c.on_reply(&user_full_info_with_menu(
            &extra,
            42,
            "Open",
            "https://b.example/app",
        ));
        assert!(c.menu_button(42).is_some());
        let cmds7 = c.refresh(7);
        let extra7 = refresh_extra(&cmds7);
        let reply7 = json!({
            "@type": "userFullInfo",
            "@extra": extra7,
            "user_id": 7,
            "bot_info": {"menu_button": null},
        })
        .to_string();
        c.on_reply(&reply7);
        assert!(c.has_no_web_app(7));
        // A new auth/account epoch must drop BOTH the positive and the negative cache.
        c.set_auth_ready();
        assert!(
            c.menu_button(42).is_none(),
            "auth reset must clear cached button"
        );
        assert!(
            !c.has_no_web_app(7),
            "auth reset must clear the no-web-app negative cache"
        );
    }
}
