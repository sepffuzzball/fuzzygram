//! Searchable settings registry + sidebar navigation.
//!
//! This module is self-contained: it carries no application state beyond the
//! caller-owned [`SettingsNav`], and knows nothing about how settings are stored
//! or applied. It exposes:
//!
//! * a static [`ENTRIES`] catalog of every setting the host can render
//!   (theme, interface scale, per-account fields, notifications, privacy/security,
//!   proxy & network, and advanced preset/import/export actions), each tagged with
//!   a [`SettingsSection`];
//! * a tokenized, case-insensitive [`search`] that returns ranked matches
//!   (title prefix > title substring > section/keyword), or every entry in
//!   canonical section order for an empty query;
//! * [`SettingsNav`] with [`search_field`](SettingsNav::search_field),
//!   [`section_list`](SettingsNav::section_list) (wide sidebar) and
//!   [`section_picker`](SettingsNav::section_picker) (compact drop-down), plus [`entry_visible`](SettingsNav::entry_visible)
//!   and [`section_matches`](SettingsNav::section_matches) so the host can hide
//!   rows/sections that do not match the current query.
//!
//! Nothing here renders or mutates actual settings — the host owns the bodies of
//! each [`SettingsSection`] and calls this module only to filter and navigate.

use eframe::egui;

/// A top-level settings section. Ordering is canonical (the order of
/// [`SettingsSection::ALL`]) and is the order in which entries and sections are
/// presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    /// Visual theming and interface scale.
    Appearance,
    /// Per-format autoplay switches, autoplay size cap, and media/sticker render sizes.
    Media,
    /// Per-account name/color/theme/order/shortcuts.
    Accounts,
    /// Per-account notification mute and sound.
    Notifications,
    /// The target language for in-app message translation.
    Language,
    /// Active sessions (devices) and sign-out.
    PrivacyAndSecurity,
    /// Proxy list, pings, auto-switch, link import and network statistics.
    ProxyAndNetwork,
    /// System tray behaviour (show/minimize/close/start-minimized).
    Tray,
    /// What to open on start and whether to restore the last chat.
    Startup,
    /// Export/import settings JSON and presets.
    Advanced,
}

impl SettingsSection {
    /// Every section, in canonical order. The first section is "Appearance".
    pub const ALL: [SettingsSection; 10] = [
        SettingsSection::Appearance,
        SettingsSection::Media,
        SettingsSection::Accounts,
        SettingsSection::Notifications,
        SettingsSection::Language,
        SettingsSection::PrivacyAndSecurity,
        SettingsSection::ProxyAndNetwork,
        SettingsSection::Tray,
        SettingsSection::Startup,
        SettingsSection::Advanced,
    ];

    /// A human-readable section label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Media => "Media",
            SettingsSection::Accounts => "Accounts",
            SettingsSection::Notifications => "Notifications",
            SettingsSection::Language => "Language",
            SettingsSection::PrivacyAndSecurity => "Privacy & security",
            SettingsSection::ProxyAndNetwork => "Proxy & network",
            SettingsSection::Tray => "Tray",
            SettingsSection::Startup => "Startup",
            SettingsSection::Advanced => "Advanced",
        }
    }
}

/// One searchable setting entry in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingEntry {
    /// Stable, unique slug for this setting (used by the host as a row key).
    pub id: &'static str,
    /// The section this setting belongs to.
    pub section: SettingsSection,
    /// The user-facing title shown when the entry is matched.
    pub title: &'static str,
    /// Extra search terms (aliases, e.g. "dark mode", "tg://proxy").
    pub keywords: &'static [&'static str],
}

const KW_THEME: &[&str] = &["theme", "color", "palette", "dark mode", "light mode"];
const KW_UI_SCALE: &[&str] = &["scale", "size", "zoom", "text size", "ui"];
const KW_ACCOUNT_NAME: &[&str] = &["label", "name", "rename", "custom name"];
const KW_ACCOUNT_COLOR: &[&str] = &["color", "accent", "avatar"];
const KW_ACCOUNT_THEME: &[&str] = &["theme", "dark", "light", "override"];
const KW_ACCOUNT_ORDER: &[&str] = &["order", "reorder", "sort", "swap", "up", "down"];
const KW_ACCOUNT_SHORTCUTS: &[&str] = &["ctrl", "hotkey", "keyboard", "switch", "1", "2", "3"];
const KW_ACCOUNT_REMOVE: &[&str] = &["remove", "delete", "delete account", "remove account"];
const KW_NOTIFICATIONS_MUTE: &[&str] = &["mute", "quiet", "do not disturb", "notify"];
const KW_NOTIFICATION_SOUND: &[&str] = &["sound", "ring", "tone", "bell"];
const KW_NOTIFICATION_SCOPE_PRIVATE: &[&str] = &[
    "scope",
    "default",
    "private",
    "direct",
    "one-to-one",
    "preview",
];
const KW_NOTIFICATION_SCOPE_GROUP: &[&str] = &[
    "scope",
    "default",
    "group",
    "basic group",
    "supergroup",
    "preview",
];
const KW_NOTIFICATION_SCOPE_CHANNEL: &[&str] =
    &["scope", "default", "channel", "broadcast", "preview"];
const KW_NOTIFICATION_EXCEPTIONS: &[&str] =
    &["exception", "override", "per-chat", "chat exceptions"];
const KW_NOTIFICATION_RESET_ALL: &[&str] = &["reset", "restore defaults", "reset all"];
const KW_TRANSLATE_LANG: &[&str] = &["translate", "translation", "language", "target language"];
const KW_DRAFT_TRANSLATE_LANG: &[&str] = &[
    "translate",
    "translation",
    "language",
    "draft",
    "composer",
    "draft translation",
];
const KW_CHINESE_CONVERT: &[&str] = &[
    "chinese",
    "simplified",
    "traditional",
    "convert",
    "han",
    "opencc",
];
const KW_LOG_OUT: &[&str] = &["sign out", "logout", "session", "exit"];
const KW_ACTIVE_SESSIONS: &[&str] = &["devices", "session", "terminate", "other devices"];
const KW_PROXY_LIST: &[&str] = &["proxy", "server", "socks", "http", "mtproto", "add"];
const KW_PING_ALL: &[&str] = &["ping", "latency", "test connection", "network"];
const KW_AUTO_SWITCH_PROXY: &[&str] = &["proxy", "automatic", "failover", "network"];
const KW_IMPORT_PROXY_LINK: &[&str] = &["tg://proxy", "t.me/proxy", "import", "link"];
const KW_NETWORK_STATS: &[&str] = &["stats", "bandwidth", "data", "usage", "download", "upload"];
const KW_EXPORT_SETTINGS: &[&str] = &["backup", "save", "json", "export"];
const KW_IMPORT_SETTINGS: &[&str] = &["restore", "load", "json", "import"];
const KW_PRESETS: &[&str] = &["preset", "quick", "default", "compact", "theme preset"];
const KW_UPDATE_CHECK: &[&str] = &["update", "updates", "check", "new version", "release"];
const KW_DENSITY: &[&str] = &[
    "density",
    "compact",
    "comfortable",
    "spacious",
    "row height",
];
const KW_BUBBLE_SHAPE: &[&str] = &["bubble", "corner", "tail", "rounded", "square"];
const KW_BUBBLE_TAIL: &[&str] = &["bubble", "tail", "speech", "corner"];
const KW_BUBBLE_MAX_WIDTH: &[&str] = &["bubble", "width", "max width", "message width"];
const KW_FONT_SIZE: &[&str] = &["font", "text size", "type size", "pt"];
const KW_FONT_FAMILY: &[&str] = &["font", "family", "typeface", "type"];
const KW_WALLPAPER: &[&str] = &["wallpaper", "background", "chat background", "image"];
const KW_RESET_APPEARANCE: &[&str] = &["reset", "defaults", "restore appearance"];
const KW_TRAY_ENABLED: &[&str] = &["tray", "icon", "notification area", "system tray"];
const KW_TRAY_MINIMIZE: &[&str] = &["tray", "minimize", "hide", "systray"];
const KW_TRAY_CLOSE: &[&str] = &["tray", "close", "exit", "hide"];
const KW_TRAY_START_MINIMIZED: &[&str] = &["tray", "start minimized", "launch", "hidden"];
const KW_TRAY_UNREAD_BADGE: &[&str] = &[
    "unread", "badge", "count", "taskbar", "dock", "title", "launcher", "tray",
];
const KW_STARTUP_OPEN: &[&str] = &["startup", "open on start", "folder", "launch"];
const KW_STARTUP_REMEMBER: &[&str] = &["startup", "remember", "last chat", "restore"];
const KW_HIDDEN_CHATS: &[&str] = &["hidden chats", "hidden", "archived"];
const KW_PRIVACY_SFW: &[&str] = &[
    "safe for work",
    "sfw",
    "mature",
    "content filter",
    "privacy",
];
const KW_PRIVACY_STREAMER: &[&str] = &["streamer", "streaming", "capture", "obs", "privacy"];
const KW_PRIVACY_DESKTOP_NOTIFICATIONS: &[&str] = &[
    "desktop notifications",
    "notify",
    "popup",
    "notifications",
    "privacy",
];
const KW_PRIVACY_NOTIFICATION_REDACTION: &[&str] = &[
    "redaction",
    "hide text",
    "hide sender",
    "notifications",
    "privacy",
];
const KW_ACCOUNTS_EDIT_PROFILE: &[&str] = &[
    "profile", "name", "username", "bio", "photo", "avatar", "picture",
];
const KW_PRIVACY_LINK_CLEANUP: &[&str] =
    &["link", "tracking", "utm", "params", "cleanup", "privacy"];
const KW_PRIVACY_FILTERS: &[&str] = &[
    "filter",
    "keyword",
    "regex",
    "hide",
    "mute words",
    "block words",
    "conceal",
];
const KW_PRIVACY_KEYWORD_ALERTS: &[&str] =
    &["alert", "keyword", "mention", "highlight", "notify", "ping"];
const KW_MEDIA_AUTOPLAY: &[&str] = &[
    "autoplay",
    "gif",
    "video",
    "sticker",
    "emoji",
    "animation",
    "play",
    "motion",
];
const KW_MEDIA_AUTOPLAY_LIMIT: &[&str] =
    &["autoplay", "limit", "size", "download", "data", "mb", "cap"];
const KW_MEDIA_MAX_HEIGHT: &[&str] = &["height", "size", "media", "max height", "px"];
const KW_MEDIA_STICKER_SIZE: &[&str] = &["sticker", "size", "height", "px", "emoji"];
const KW_MESSAGE_TIME_FORMAT: &[&str] = &[
    "time",
    "clock",
    "24",
    "12",
    "hour",
    "format",
    "bubble",
    "send time",
    "edit time",
];
const KW_COMPOSER_FORMAT_TOOLBAR: &[&str] = &[
    "format",
    "toolbar",
    "bold",
    "italic",
    "quote",
    "code block",
    "clear formatting",
    "composer",
];
const KW_COMPOSER_TEMPLATES: &[&str] = &["template", "snippet", "save", "insert", "composer"];
const KW_COMPOSER_REPLACEMENTS: &[&str] = &[
    "replacement",
    "autocorrect",
    "expand",
    "shortcut",
    "text",
    "composer",
    "space",
];
const KW_COMPOSER_SHORTCUTS: &[&str] = &[
    "shortcut",
    "hotkey",
    "keyboard",
    "binding",
    "ctrl",
    "rebind",
    "composer",
    "bold",
    "italic",
    "underline",
    "strike",
    "spoiler",
    "code",
    "link",
];
const KW_MESSAGE_MENU: &[&str] = &[
    "context menu",
    "right click",
    "menu",
    "reorder",
    "hide",
    "show",
    "copy",
    "reply",
    "forward",
    "pin",
    "save",
    "download",
];

/// The static catalog of every known setting, in canonical section order.
///
/// The host renders each row by `id`; nothing here depends on how the row is
/// actually implemented.
pub static ENTRIES: [SettingEntry; 63] = [
    // ------------------------------------------------------------- Appearance
    SettingEntry {
        id: "theme",
        section: SettingsSection::Appearance,
        title: "Appearance theme",
        keywords: KW_THEME,
    },
    SettingEntry {
        id: "ui_scale",
        section: SettingsSection::Appearance,
        title: "Interface scale",
        keywords: KW_UI_SCALE,
    },
    SettingEntry {
        id: "density",
        section: SettingsSection::Appearance,
        title: "Chat density",
        keywords: KW_DENSITY,
    },
    SettingEntry {
        id: "bubble_shape",
        section: SettingsSection::Appearance,
        title: "Bubble shape",
        keywords: KW_BUBBLE_SHAPE,
    },
    SettingEntry {
        id: "bubble_tail",
        section: SettingsSection::Appearance,
        title: "Bubble tail",
        keywords: KW_BUBBLE_TAIL,
    },
    SettingEntry {
        id: "bubble_max_width",
        section: SettingsSection::Appearance,
        title: "Bubble max width",
        keywords: KW_BUBBLE_MAX_WIDTH,
    },
    SettingEntry {
        id: "font_size",
        section: SettingsSection::Appearance,
        title: "Font size",
        keywords: KW_FONT_SIZE,
    },
    SettingEntry {
        id: "font_family",
        section: SettingsSection::Appearance,
        title: "Font family",
        keywords: KW_FONT_FAMILY,
    },
    SettingEntry {
        id: "wallpaper",
        section: SettingsSection::Appearance,
        title: "Wallpaper",
        keywords: KW_WALLPAPER,
    },
    SettingEntry {
        id: "reset_appearance",
        section: SettingsSection::Appearance,
        title: "Reset appearance",
        keywords: KW_RESET_APPEARANCE,
    },
    // ------------------------------------------------------------------- Media
    SettingEntry {
        id: "media_autoplay",
        section: SettingsSection::Media,
        title: "Autoplay media",
        keywords: KW_MEDIA_AUTOPLAY,
    },
    SettingEntry {
        id: "media_autoplay_limit",
        section: SettingsSection::Media,
        title: "Autoplay size limit",
        keywords: KW_MEDIA_AUTOPLAY_LIMIT,
    },
    SettingEntry {
        id: "media_max_height",
        section: SettingsSection::Media,
        title: "Media height",
        keywords: KW_MEDIA_MAX_HEIGHT,
    },
    SettingEntry {
        id: "media_sticker_size",
        section: SettingsSection::Media,
        title: "Sticker size",
        keywords: KW_MEDIA_STICKER_SIZE,
    },
    SettingEntry {
        id: "message_time_format",
        section: SettingsSection::Media,
        title: "Time format",
        keywords: KW_MESSAGE_TIME_FORMAT,
    },
    SettingEntry {
        id: "composer_format_toolbar",
        section: SettingsSection::Media,
        title: "Formatting toolbar",
        keywords: KW_COMPOSER_FORMAT_TOOLBAR,
    },
    SettingEntry {
        id: "composer_templates",
        section: SettingsSection::Media,
        title: "Message templates",
        keywords: KW_COMPOSER_TEMPLATES,
    },
    SettingEntry {
        id: "composer_replacements",
        section: SettingsSection::Media,
        title: "Text replacements",
        keywords: KW_COMPOSER_REPLACEMENTS,
    },
    SettingEntry {
        id: "composer_shortcuts",
        section: SettingsSection::Media,
        title: "Keyboard shortcuts",
        keywords: KW_COMPOSER_SHORTCUTS,
    },
    SettingEntry {
        id: "message_menu",
        section: SettingsSection::Media,
        title: "Message context menu",
        keywords: KW_MESSAGE_MENU,
    },
    // --------------------------------------------------------------- Accounts
    SettingEntry {
        id: "account_name",
        section: SettingsSection::Accounts,
        title: "Account name",
        keywords: KW_ACCOUNT_NAME,
    },
    SettingEntry {
        id: "account_color",
        section: SettingsSection::Accounts,
        title: "Account color",
        keywords: KW_ACCOUNT_COLOR,
    },
    SettingEntry {
        id: "account_theme",
        section: SettingsSection::Accounts,
        title: "Account theme",
        keywords: KW_ACCOUNT_THEME,
    },
    SettingEntry {
        id: "accounts_edit_profile",
        section: SettingsSection::Accounts,
        title: "Edit profile",
        keywords: KW_ACCOUNTS_EDIT_PROFILE,
    },
    SettingEntry {
        id: "account_order",
        section: SettingsSection::Accounts,
        title: "Account order",
        keywords: KW_ACCOUNT_ORDER,
    },
    SettingEntry {
        id: "account_shortcuts",
        section: SettingsSection::Accounts,
        title: "Account shortcuts",
        keywords: KW_ACCOUNT_SHORTCUTS,
    },
    SettingEntry {
        id: "account_remove",
        section: SettingsSection::Accounts,
        title: "Remove this account",
        keywords: KW_ACCOUNT_REMOVE,
    },
    // ---------------------------------------------------------- Notifications
    SettingEntry {
        id: "notifications_mute",
        section: SettingsSection::Notifications,
        title: "Notification mute",
        keywords: KW_NOTIFICATIONS_MUTE,
    },
    SettingEntry {
        id: "notification_sound",
        section: SettingsSection::Notifications,
        title: "Notification sound",
        keywords: KW_NOTIFICATION_SOUND,
    },
    SettingEntry {
        id: "notification_scope_private",
        section: SettingsSection::Notifications,
        title: "Private chat defaults",
        keywords: KW_NOTIFICATION_SCOPE_PRIVATE,
    },
    SettingEntry {
        id: "notification_scope_group",
        section: SettingsSection::Notifications,
        title: "Group chat defaults",
        keywords: KW_NOTIFICATION_SCOPE_GROUP,
    },
    SettingEntry {
        id: "notification_scope_channel",
        section: SettingsSection::Notifications,
        title: "Channel defaults",
        keywords: KW_NOTIFICATION_SCOPE_CHANNEL,
    },
    SettingEntry {
        id: "notification_exceptions",
        section: SettingsSection::Notifications,
        title: "Notification exceptions",
        keywords: KW_NOTIFICATION_EXCEPTIONS,
    },
    SettingEntry {
        id: "notification_reset_all",
        section: SettingsSection::Notifications,
        title: "Reset all notification settings",
        keywords: KW_NOTIFICATION_RESET_ALL,
    },
    // ----------------------------------------------------------------- Language
    SettingEntry {
        id: "translate_to",
        section: SettingsSection::Language,
        title: "Translate to",
        keywords: KW_TRANSLATE_LANG,
    },
    SettingEntry {
        id: "draft_translate_to",
        section: SettingsSection::Language,
        title: "Translate my drafts to",
        keywords: KW_DRAFT_TRANSLATE_LANG,
    },
    SettingEntry {
        id: "chinese_convert",
        section: SettingsSection::Language,
        title: "Chinese conversion",
        keywords: KW_CHINESE_CONVERT,
    },
    // --------------------------------------------------- Privacy & security
    SettingEntry {
        id: "active_sessions",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Active sessions",
        keywords: KW_ACTIVE_SESSIONS,
    },
    SettingEntry {
        id: "log_out",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Log out",
        keywords: KW_LOG_OUT,
    },
    SettingEntry {
        id: "privacy_sfw",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Safe-for-work mode",
        keywords: KW_PRIVACY_SFW,
    },
    SettingEntry {
        id: "privacy_streamer",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Streamer mode",
        keywords: KW_PRIVACY_STREAMER,
    },
    SettingEntry {
        id: "privacy_desktop_notifications",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Desktop notifications",
        keywords: KW_PRIVACY_DESKTOP_NOTIFICATIONS,
    },
    SettingEntry {
        id: "privacy_notification_redaction",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Notification redaction",
        keywords: KW_PRIVACY_NOTIFICATION_REDACTION,
    },
    SettingEntry {
        id: "privacy_link_cleanup",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Link cleanup",
        keywords: KW_PRIVACY_LINK_CLEANUP,
    },
    SettingEntry {
        id: "privacy_filters",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Message filters",
        keywords: KW_PRIVACY_FILTERS,
    },
    SettingEntry {
        id: "privacy_keyword_alerts",
        section: SettingsSection::PrivacyAndSecurity,
        title: "Keyword alerts",
        keywords: KW_PRIVACY_KEYWORD_ALERTS,
    },
    // ------------------------------------------------------- Proxy & network
    SettingEntry {
        id: "proxy_list",
        section: SettingsSection::ProxyAndNetwork,
        title: "Proxy list",
        keywords: KW_PROXY_LIST,
    },
    SettingEntry {
        id: "ping_all",
        section: SettingsSection::ProxyAndNetwork,
        title: "Ping all",
        keywords: KW_PING_ALL,
    },
    SettingEntry {
        id: "auto_switch_proxy",
        section: SettingsSection::ProxyAndNetwork,
        title: "Auto-switch proxy",
        keywords: KW_AUTO_SWITCH_PROXY,
    },
    SettingEntry {
        id: "import_proxy_link",
        section: SettingsSection::ProxyAndNetwork,
        title: "Import proxy link",
        keywords: KW_IMPORT_PROXY_LINK,
    },
    SettingEntry {
        id: "network_stats",
        section: SettingsSection::ProxyAndNetwork,
        title: "Network statistics",
        keywords: KW_NETWORK_STATS,
    },
    // ----------------------------------------------------------------- Tray
    SettingEntry {
        id: "tray_enabled",
        section: SettingsSection::Tray,
        title: "Tray enabled",
        keywords: KW_TRAY_ENABLED,
    },
    SettingEntry {
        id: "tray_minimize",
        section: SettingsSection::Tray,
        title: "Minimize to tray",
        keywords: KW_TRAY_MINIMIZE,
    },
    SettingEntry {
        id: "tray_close",
        section: SettingsSection::Tray,
        title: "Close to tray",
        keywords: KW_TRAY_CLOSE,
    },
    SettingEntry {
        id: "tray_start_minimized",
        section: SettingsSection::Tray,
        title: "Start minimized",
        keywords: KW_TRAY_START_MINIMIZED,
    },
    SettingEntry {
        id: "tray_unread_badge",
        section: SettingsSection::Tray,
        title: "Show unread count",
        keywords: KW_TRAY_UNREAD_BADGE,
    },
    // -------------------------------------------------------------- Startup
    SettingEntry {
        id: "startup_open",
        section: SettingsSection::Startup,
        title: "Open on start",
        keywords: KW_STARTUP_OPEN,
    },
    SettingEntry {
        id: "startup_remember_last_chat",
        section: SettingsSection::Startup,
        title: "Remember last chat",
        keywords: KW_STARTUP_REMEMBER,
    },
    SettingEntry {
        id: "hidden_chats",
        section: SettingsSection::Startup,
        title: "Hidden chats",
        keywords: KW_HIDDEN_CHATS,
    },
    // --------------------------------------------------------------- Advanced
    SettingEntry {
        id: "export_settings",
        section: SettingsSection::Advanced,
        title: "Export settings",
        keywords: KW_EXPORT_SETTINGS,
    },
    SettingEntry {
        id: "import_settings",
        section: SettingsSection::Advanced,
        title: "Import settings",
        keywords: KW_IMPORT_SETTINGS,
    },
    SettingEntry {
        id: "presets",
        section: SettingsSection::Advanced,
        title: "Presets",
        keywords: KW_PRESETS,
    },
    SettingEntry {
        id: "check_updates",
        section: SettingsSection::Advanced,
        title: "Check for updates",
        keywords: KW_UPDATE_CHECK,
    },
];

/// Best score for `token` against `entry`, or `None` if the token does not match
/// any of title, section, or keywords. Scores follow the ranking contract:
/// title prefix (4) > title substring (3) > section (2) > keyword (1).
fn best_score(entry: &SettingEntry, token: &str) -> Option<i32> {
    let title = entry.title.to_ascii_lowercase();
    let section = entry.section.label().to_ascii_lowercase();
    let mut best = 0i32;
    let mut any = false;
    if title.starts_with(token) {
        best = best.max(4);
        any = true;
    }
    if title.contains(token) {
        best = best.max(3);
        any = true;
    }
    if section.starts_with(token) || section.contains(token) {
        best = best.max(2);
        any = true;
    }
    for kw in entry.keywords {
        if kw.to_ascii_lowercase().contains(token) {
            best = best.max(1);
            any = true;
        }
    }
    any.then_some(best)
}

/// Search the settings catalog.
///
/// The query is lower-cased and split on whitespace; **every** token must match
/// title, a keyword, or the section label (as a prefix or substring) for an entry
/// to be returned. Results are ranked: title prefix > title substring >
/// section/keyword, ties broken by canonical catalog order. An empty (or
/// whitespace-only) query returns every entry in canonical section order.
#[must_use]
pub fn search(query: &str) -> Vec<&'static SettingEntry> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    if tokens.is_empty() {
        return ENTRIES.iter().collect();
    }

    let mut scored: Vec<(i32, usize, &'static SettingEntry)> = Vec::new();
    for (idx, entry) in ENTRIES.iter().enumerate() {
        let mut total = 0i32;
        let mut all_tokens_match = true;
        for token in &tokens {
            match best_score(entry, token) {
                Some(score) => total += score,
                None => {
                    all_tokens_match = false;
                    break;
                }
            }
        }
        if all_tokens_match {
            scored.push((total, idx, entry));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, entry)| entry).collect()
}

/// What [`SettingsNav::section_list`] drew this frame.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SectionListOutput {
    /// The section row clicked this frame, if any ("All" is reported as `None`).
    pub clicked: Option<SettingsSection>,
    /// Screen rect of every row drawn, "All" first, in draw order.
    pub rows: Vec<egui::Rect>,
}

/// Caller-owned navigation state for the settings sidebar.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettingsNav {
    /// The current search text. Empty means "show everything".
    pub query: String,
    /// The section currently selected for browsing; `None` means "All".
    pub selected_section: Option<SettingsSection>,
}

impl SettingsNav {
    /// Build an empty navigation state (no query, "All" selected).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `entry` matches the current query (ignores the selected section).
    fn query_matches(&self, entry: &SettingEntry) -> bool {
        if self.query.trim().is_empty() {
            return true;
        }
        search(&self.query).iter().any(|e| e.id == entry.id)
    }

    /// Whether a specific setting row should currently be shown: it must match the
    /// query **and** (when a section is selected) belong to that section.
    ///
    /// The host calls this per row to hide non-matching entries.
    #[must_use]
    pub fn entry_visible(&self, id: &str) -> bool {
        let Some(entry) = ENTRIES.iter().find(|e| e.id == id) else {
            return false;
        };
        if !self.query_matches(entry) {
            return false;
        }
        match self.selected_section {
            Some(selected) => entry.section == selected,
            None => true,
        }
    }

    /// Whether a section has any currently visible entry under the query.
    ///
    /// With an empty query every section matches; with a query only sections that
    /// contain at least one matching entry match. The host calls this to decide
    /// whether to render a section body.
    #[must_use]
    pub fn section_matches(&self, section: SettingsSection) -> bool {
        if self.query.trim().is_empty() {
            return true;
        }
        ENTRIES
            .iter()
            .any(|e| e.section == section && self.query_matches(e))
    }

    /// The sections that should be listed in the sidebar given the current query.
    #[must_use]
    pub fn visible_sections(&self) -> Vec<SettingsSection> {
        SettingsSection::ALL
            .iter()
            .copied()
            .filter(|&section| self.section_matches(section))
            .collect()
    }

    /// Number of entries in `section` matching the current query (for count badges).
    fn section_count(&self, section: SettingsSection) -> usize {
        ENTRIES
            .iter()
            .filter(|e| e.section == section && self.query_matches(e))
            .count()
    }

    /// Label for the "All" entry, with the number of entries matching the query.
    #[must_use]
    pub fn all_label(&self) -> String {
        format!("All ({})", self.total_count())
    }

    /// Label for `section`, with the number of its entries matching the query.
    #[must_use]
    pub fn section_label(&self, section: SettingsSection) -> String {
        format!("{} ({})", section.label(), self.section_count(section))
    }

    /// Label for the current selection ("All" or the selected section), with its count.
    #[must_use]
    pub fn selection_label(&self) -> String {
        match self.selected_section {
            Some(section) => self.section_label(section),
            None => self.all_label(),
        }
    }

    /// Render the settings search box bound to [`query`](Self::query).
    ///
    /// The field takes exactly the width the `ui` has left: egui subtracts the frame
    /// margin from the available width, so the outer rect never spills past the
    /// host's allocation. The id is global so focus survives a layout switch.
    pub fn search_field(ui: &mut egui::Ui, nav: &mut SettingsNav) -> egui::Response {
        ui.add(
            egui::TextEdit::singleline(&mut nav.query)
                .id(egui::Id::new("settings-search"))
                .desired_width(f32::INFINITY)
                .hint_text("Search settings..."),
        )
    }

    /// Render the vertical section list: an "All" row followed by every section that
    /// matches the query, each with its match count, one full-width row per line.
    ///
    /// Clicking "All" sets [`selected_section`](Self::selected_section) back to
    /// `None`; clicking a section selects it and reports it in
    /// [`SectionListOutput::clicked`]. Selecting a section never applies anything.
    pub fn section_list(ui: &mut egui::Ui, nav: &mut SettingsNav) -> SectionListOutput {
        let mut out = SectionListOutput::default();
        ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
            let all = ui.selectable_label(nav.selected_section.is_none(), nav.all_label());
            if all.clicked() {
                nav.selected_section = None;
            }
            out.rows.push(all.rect);
            for section in nav.visible_sections() {
                let selected = nav.selected_section == Some(section);
                let row = ui.selectable_label(selected, nav.section_label(section));
                if row.clicked() {
                    nav.selected_section = Some(section);
                    out.clicked = Some(section);
                }
                out.rows.push(row.rect);
            }
        });
        out
    }

    /// Render a compact drop-down picker ("All" or one section, with counts) that
    /// fills the available width. Used instead of [`section_list`](Self::section_list)
    /// when the dialog is too narrow for a sidebar.
    pub fn section_picker(ui: &mut egui::Ui, nav: &mut SettingsNav) -> egui::Response {
        let width = ui.available_width();
        let all_label = nav.all_label();
        let labels: Vec<(SettingsSection, String)> = nav
            .visible_sections()
            .into_iter()
            .map(|section| (section, nav.section_label(section)))
            .collect();
        egui::ComboBox::from_id_salt("settings-section-picker")
            .width(width)
            .selected_text(nav.selection_label())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut nav.selected_section, None, all_label);
                for (section, label) in labels {
                    ui.selectable_value(&mut nav.selected_section, Some(section), label);
                }
            })
            .response
    }

    /// Total entries matching the query across all sections (for the "All" badge).
    fn total_count(&self) -> usize {
        if self.query.trim().is_empty() {
            ENTRIES.len()
        } else {
            search(&self.query).len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(query: &str) -> Vec<&'static str> {
        search(query).into_iter().map(|e| e.id).collect()
    }

    #[test]
    fn empty_query_returns_all_in_section_order() {
        let all = search("");
        assert_eq!(all.len(), ENTRIES.len());
        // first entry is the first Appearance entry, then canonical section order.
        assert_eq!(all[0].id, "theme");
        let mut last_section_rank = 0usize;
        for entry in &all {
            let rank = SettingsSection::ALL
                .iter()
                .position(|s| *s == entry.section)
                .expect("unknown section");
            assert!(
                rank >= last_section_rank,
                "entries must be in canonical section order"
            );
            last_section_rank = rank;
        }
    }

    #[test]
    fn search_is_case_insensitive() {
        assert_eq!(ids("THEME"), ids("theme"));
        assert_eq!(ids("  Proxy   "), ids("proxy"));
    }

    #[test]
    fn search_requires_every_token_to_match() {
        // "account name" must match both tokens -> only the account-name entry.
        let hits = ids("account name");
        assert!(hits.contains(&"account_name"));
        assert!(!hits.contains(&"theme"));
        assert!(!hits.contains(&"proxy_list"));
    }

    #[test]
    fn search_no_match_returns_empty() {
        assert!(ids("zzzzzz").is_empty());
    }

    #[test]
    fn search_ranks_title_prefix_first() {
        let hits = ids("proxy");
        assert_eq!(hits.first(), Some(&"proxy_list"));
    }

    #[test]
    fn search_keyword_only_matches() {
        // "ctrl" is a keyword of both the composer-rebind row and the account-switch row.
        let hits = ids("ctrl");
        assert!(hits.contains(&"composer_shortcuts"));
        assert!(hits.contains(&"account_shortcuts"));
        // It is not a keyword of unrelated rows.
        assert!(!hits.contains(&"proxy_list"));
    }

    #[test]
    fn search_ranks_title_substring_before_keyword() {
        let hits = ids("theme");
        let pos_theme = hits.iter().position(|id| *id == "theme").unwrap();
        let pos_account_theme = hits.iter().position(|id| *id == "account_theme").unwrap();
        let pos_presets = hits.iter().position(|id| *id == "presets").unwrap();
        // Title-substring matches outrank the keyword-only "presets" match.
        assert!(pos_theme < pos_presets);
        assert!(pos_account_theme < pos_presets);
    }

    #[test]
    fn nav_entry_visible_respects_query_and_section() {
        let mut nav = SettingsNav {
            query: "proxy".to_string(),
            ..Default::default()
        };
        assert!(nav.entry_visible("proxy_list"));
        assert!(!nav.entry_visible("theme"));

        nav.query.clear();
        nav.selected_section = Some(SettingsSection::ProxyAndNetwork);
        assert!(nav.entry_visible("proxy_list"));
        assert!(!nav.entry_visible("theme"));

        nav.query = "ping".to_string();
        assert!(nav.entry_visible("ping_all"));
        assert!(!nav.entry_visible("proxy_list"));
    }

    #[test]
    fn nav_visible_sections_and_section_matches() {
        let mut nav = SettingsNav {
            query: "theme".to_string(),
            ..Default::default()
        };
        let visible = nav.visible_sections();
        assert!(visible.contains(&SettingsSection::Appearance));
        assert!(visible.contains(&SettingsSection::Accounts));
        assert!(visible.contains(&SettingsSection::Advanced));
        assert!(!visible.contains(&SettingsSection::Notifications));
        assert!(!visible.contains(&SettingsSection::PrivacyAndSecurity));
        assert!(!visible.contains(&SettingsSection::ProxyAndNetwork));

        assert!(nav.section_matches(SettingsSection::Appearance));
        assert!(!nav.section_matches(SettingsSection::ProxyAndNetwork));

        // No query -> every section matches.
        nav.query.clear();
        for section in SettingsSection::ALL {
            assert!(nav.section_matches(section));
        }
    }

    #[test]
    fn sidebar_helpers_stack_vertically_inside_a_narrow_column() {
        // Even when the host ui is horizontal (the 0.1.2 bug), a top-down child
        // column must yield a search field above a vertical list of rows, all
        // inside the column.
        let column = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(200.0, 400.0));
        let ctx = egui::Context::default();
        let mut search = egui::Rect::NOTHING;
        let mut list = SectionListOutput::default();
        let mut picker = egui::Rect::NOTHING;
        let mut nav = SettingsNav::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let mut col = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(column)
                            .layout(egui::Layout::top_down(egui::Align::LEFT)),
                    );
                    search = SettingsNav::search_field(&mut col, &mut nav).rect;
                    list = SettingsNav::section_list(&mut col, &mut nav);
                    picker = SettingsNav::section_picker(&mut col, &mut nav).rect;
                });
            });
        });
        assert!(column.contains_rect(search), "search {search:?} spills out");
        assert!(
            search.width() > column.width() - 2.0,
            "search {search:?} must fill the column"
        );
        assert_eq!(list.rows.len(), SettingsSection::ALL.len() + 1);
        let mut prev_bottom = search.bottom();
        for row in &list.rows {
            assert!(column.contains_rect(*row), "row {row:?} spills out");
            assert!(row.top() >= prev_bottom - 0.5, "rows must stack vertically");
            assert!(
                (row.left() - column.left()).abs() < 0.5,
                "rows left-aligned"
            );
            assert!(row.width() > column.width() - 2.0, "rows are full width");
            prev_bottom = row.bottom();
        }
        assert!(column.contains_rect(picker), "picker {picker:?} spills out");
        assert!(list.clicked.is_none());
    }

    #[test]
    fn labels_carry_query_counts_and_selection() {
        let mut nav = SettingsNav::new();
        assert_eq!(nav.all_label(), format!("All ({})", ENTRIES.len()));
        assert_eq!(nav.selection_label(), nav.all_label());
        nav.query = "proxy".to_string();
        let proxy_count = ENTRIES
            .iter()
            .filter(|e| e.section == SettingsSection::ProxyAndNetwork && nav.query_matches(e))
            .count();
        nav.selected_section = Some(SettingsSection::ProxyAndNetwork);
        assert_eq!(
            nav.selection_label(),
            format!("Proxy & network ({proxy_count})")
        );
    }

    #[test]
    fn media_entries_are_catalogued_under_the_media_section() {
        let media_ids = [
            "media_autoplay",
            "media_autoplay_limit",
            "media_max_height",
            "media_sticker_size",
            "message_time_format",
        ];
        for id in media_ids {
            let entry = ENTRIES
                .iter()
                .find(|e| e.id == id)
                .unwrap_or_else(|| panic!("missing media entry {id}"));
            assert_eq!(entry.section, SettingsSection::Media);
        }
        // The Media section is part of the canonical set and the catalog grew by 5.
        assert!(SettingsSection::ALL.contains(&SettingsSection::Media));
        assert_eq!(SettingsSection::ALL.len(), 10);
        assert_eq!(ENTRIES.len(), 63);
    }

    #[test]
    fn media_keywords_route_autoplay_and_sticker_searches() {
        // "autoplay gif" can only match the autoplay entry's keyword set.
        let hits = ids("autoplay gif");
        assert!(hits.contains(&"media_autoplay"));
        assert!(
            !hits.contains(&"media_autoplay_limit"),
            "the size-limit row has no gif keyword"
        );
        // "sticker size" routes to the sticker-size row, never the autoplay/height rows.
        let hits = ids("sticker size");
        assert!(hits.contains(&"media_sticker_size"));
        assert!(!hits.contains(&"media_autoplay"));
        assert!(!hits.contains(&"media_max_height"));
    }
}
