//! TDLib runtime bridge for the fuzzygram connected slice.
//!
//! The official TDLib JSON C ABI (`libtdjson`) is loaded at runtime via
//! `libloading`, so there is no build-time native dependency. A single worker
//! thread owns the loaded library and the client handle; it performs both
//! `td_send` and ordered `td_receive`, so the UI never
//! blocks and every request/update is processed in order.

pub mod account_catalog;
/// Multi-account registry: up to three connected TDLib clients, per-account unread totals.
pub mod accounts;
pub mod actions;
/// Active sessions (devices) list: terminate one / all others, toggles, inactive TTL.
pub mod active_sessions;
pub mod app_paths;
mod archive;
/// Shared atomic monotonic token allocator (see [`atomic_token`]) used by the
/// per-coordinator `@extra` counters; compiles on toolchains that deprecated
/// `AtomicU64::fetch_update`.
pub mod atomic_token;
pub mod attachment_send;
/// Bounded audio input (cpal) for voice-note recording.
pub mod audio_in;
/// Bounded audio output (cpal) for the built-in media player.
pub mod audio_out;
/// Full sign-in state machine: QR login, registration + ToS, password hint/recovery, resend code, log out.
pub mod auth_flow;
/// Full-size video/audio player: FFmpeg video + audio children, audio-clock sync, seeking.
pub mod av_player;
pub mod base64;
/// Typed, bounded protocol for bot keyboards (ordinary reply text keyboards and
/// inline callback/URL buttons) with exact chat/message binding and unique
/// request correlation. Self-contained; not wired into the session or parse
/// dispatch — the lead owns the gate.
pub mod bot_keyboard;
/// Reusable egui drawing for verified-scoped bot keyboards (ordinary reply text
/// keyboard + per-message inline buttons). Returns only row/col intents typed
/// against the exact chat/message; no I/O, no browser opening, unsupported
/// buttons disabled + explained. Rendering-only; the lead owns the gate.
pub mod bot_keyboard_ui;
/// Per-bot **menu button** state from `getUserFullInfo` (`userFullInfo.bot_info.menu_button`),
/// exact-correlated under a unique `fzbm` tag, with a bounded cache, auth/epoch reset,
/// and refresh on `updateUserFullInfo`. Produces an [`mini_apps::OpenRequest`] launch for
/// a Web App menu button (resolving a non-HTTPS deep link via `getWebAppUrl`), and
/// never opens an ordinary bot command menu. Self-contained; not wired into the session
/// or parse dispatch — the lead owns the gate.
pub mod bot_menu;
/// Runtime 1:1 voice call engine and lifecycle state machine. The real engine runs
/// every blocking NTgCalls call on one dedicated worker thread (commands in, events
/// out) so the egui thread never runs C code; the session wires the UI and TDLib.
/// Has a `CallEngine` trait with a fake impl for headless tests.
pub mod calls;
mod chat_discovery;
/// Chat-history export: tdesktop-compatible `result.json`/`messages.html` mappers, an
/// offline HTML renderer, and the paging + bounded-download export state machine.
/// Pure/host-independent.
pub mod chat_export;
mod chat_flags;
/// Telegram chat folders (updateChatFolders) and per-folder chat lists.
pub mod chat_folders;
pub mod chat_invites;
pub mod chat_invites_ui;
pub mod chat_members;
/// Host-ready adapter binding the members roster/admin coordinator to one exact
/// (account, epoch, chat, kind) scope; wired into the session.
pub mod chat_members_panel;
pub mod chat_members_ui;
/// Bounded, correlated per-chat mute coordinator + egui controls (read/snapshot ->
/// setChatNotificationSettings, preserving unrelated notification settings).
pub mod chat_mute;
/// Shared, pure proleptic-Gregorian calendar arithmetic reused by the scheduled-queue
/// and message-time formatting helpers.
pub mod civil_date;
pub mod client;
/// Composer media draft: drag-and-drop, clipboard image paste, albums (up to 10 items).
pub mod compose_media;
/// Pure composer helpers: text replacement on space and template filtering.
/// Side-effect free; the session wires them into the composer.
pub mod composer_tools;
mod contact_profile;
/// Bounded resolution of Telegram custom emoji (custom-emoji sticker metadata).
/// Self-contained coordinator + request/reply parsers + span extraction; not yet
/// wired into the session (the lead owns the gate).
pub mod custom_emoji;
/// Desktop OS toast popups (freedesktop `org.freedesktop.Notifications` over
/// D-Bus), composed with privacy redaction before the text leaves the UI thread.
/// Pure composition + a lazily-spawned background worker; D-Bus optional and a
/// missing daemon fails quietly.
pub mod desktop_notify;
pub mod document;
mod document_export;
pub mod document_transfer;
/// TDLib download manager state (addFileToDownloads/searchFileDownloads and updates).
pub mod downloads;
/// egui panel for the download manager.
pub mod downloads_ui;
/// Reusable egui tile gesture recognizer (primary click -> Send, long press -> Info,
/// drag threshold -> typed payload, no secondary sends). Self-contained and headlessly
/// testable; the session lane hosts it per open drawer scope.
pub mod drawer_gestures;
mod drawer_info;
/// Bounded, credential-free inline autoplay for drawer tiles (GIF/MP4/WebM) driven by
/// hover/focus, with usable static thumbnails and stable tile identity. Self-contained:
/// the session lane wires it into the favorites drawer tile closure.
pub mod drawer_packs;
pub mod drawer_preview;
pub mod drawer_source;
pub mod favorites;
pub mod favorites_ui;
/// Bounded, typed **write** coordinator for the account favorites lists (favorite
/// stickers + saved GIFs). Emits correlated `add*`/`remove*` mutations using
/// `inputFileId`; never holds the authoritative lists (the read-only `favorites`
/// module does, refreshed by the server push). Self-contained; the lead owns the gate.
pub mod favorites_write;
pub mod filing;
/// Pure matching and verdict logic for privacy filter rules (plain keywords and
/// regexes). Side-effect free; the session and host apply the verdict.
pub mod filters;
/// Edits Telegram chat folders on the server: getChatFolder / createChatFolder /
/// editChatFolder / deleteChatFolder with a `fzfe`-prefixed, single-in-flight, confirmed-delete
/// coordinator plus a pure egui editor form. Never holds the authoritative folder list.
pub mod folder_edit;
pub mod forum_admin;
pub mod forum_admin_ui;
pub mod forum_topics;
pub mod forward;
/// Bounded, correlated **global** message search (`searchMessages`) coordinator: debounced
/// query, exact-`@extra` correlation, opaque-string paging, capped at 1000 results, timeout,
/// raw result `Value`s for the host's own parsing. Self-contained; not wired into the session
/// or parse dispatch — the lead owns the gate.
pub mod global_search;
/// Bounded, correlated inline-bot requests (`searchPublicChat` -> confirm inline
/// support -> `getInlineQueryResults` -> explicit `sendInlineQueryResultMessage`).
/// Self-contained; never sends; auth/chat/session/time scoped with stale-discard.
pub mod inline_bots;
pub mod inline_bots_ui;
pub mod installed_packs;
pub mod installed_packs_ui;
pub mod invite_link_admin;
pub mod invite_link_admin_ui;
/// Chat join requests: list, approve and decline one or all.
pub mod join_requests;
/// Conservative cleanup of tracking query parameters from http(s) links.
pub mod link_cleanup;
pub mod link_media;
/// Local-only chat pins and hidden chats per account.
pub mod local_chats;
mod lru_map;
/// Pure conversion of a message's rich text into standard Markdown for clipboard copy.
/// Side-effect free; never logs.
pub mod markdown_copy;
pub mod media;
/// Original-attachment resolution and the pure bulk export engine for the
/// Shared-media panel: decides what the host must download/copy, owns download
/// cancellation and the item cap, and reports aggregate counts. Pure/host-independent.
pub mod media_export;
/// Persisted user-controlled media preferences (per-format autoplay switches,
/// autoplay size cap, media/sticker size) and the pure autoplay gate.
pub mod media_prefs;
/// Pure builder for the "Message details" modal rows (name resolution injected).
pub mod message_details;
/// Pure, user-arrangeable per-message context-menu item model (ids, default order,
/// [`effective_order`](message_menu::effective_order)).
pub mod message_menu;
/// Persisted user-controlled message display preferences (12/24-hour clock).
pub mod message_prefs;
/// Two-way Telegram Mini App bridge: a pure state machine that validates every
/// page->native event (payload types, lengths, `#RRGGBB` colors, popup button caps,
/// https-only open_link / t.me-only open_tg_link), keeps main/back/settings button and
/// header/background/bottom-bar state for the host to render, and returns
/// receiveEvent replies, render snapshots, and correlated TDLib requests. Self-contained;
/// the lead routes raw replies via `on_reply`, advances auth, and drops it on close.
pub mod mini_app_bridge;
// The native Mini App viewer (WebKitGTK) is Unix-only. On Unix use the real
// runtime; elsewhere provide a stub that degrades every accessor to "unavailable"
// so the session code keeps a uniform API surface.
#[cfg(unix)]
pub mod mini_app_runtime;
#[cfg(not(unix))]
#[path = "mini_app_runtime_stub.rs"]
pub mod mini_app_runtime;
/// Typed, bounded protocol for an approved inline Web App button in a positively
/// confirmed bot private chat: consent-gated `openWebApp`, strict HTTPS parsed
/// origin, no ordinary-browser fallback, redacted URL logging, and a correlated
/// signed-int64 `closeWebApp`/`updateWebAppMessageSent` lifecycle. Self-contained;
/// not wired into the session or parse dispatch — the lead owns the gate.
pub mod mini_apps;
pub mod model;
/// Moderation: multi-select bulk actions, sender cleanup, restrict presets, slow mode.
pub mod moderation;
/// Screenshot of selected messages: pure crop/file-name/availability helpers.
pub mod msg_screenshot;
/// Pure formatting of message send/edit times (UTC offset injected).
pub mod msg_time;
/// Network statistics (getNetworkStatistics / resetNetworkStatistics).
pub mod network_stats;
/// Per-account desktop notifications: mute and sound.
pub mod notifications;
/// Account-level notification *scope* settings (per-scope defaults) and the
/// per-scope exceptions list, backed by `getScopeNotificationSettings`,
/// `setScopeNotificationSettings`, `getChatNotificationSettingsExceptions` and
/// `resetAllNotificationSettings` under the exact `fzno` / `fzne` lanes. Pure
/// model + correlated request builders; the session wires it in.
pub mod notify_scope;
/// Background notification service (`fznotify`) that decides and dispatches
/// notifications off the UI thread.
pub mod notify_service;
/// Runtime-loaded NTgCalls media engine (v3.0.7, LGPL-3.0) for 1:1 and group
/// calls. Loaded from `FUZZYGRAM_NTGCALLS` via libloading like `raw` loads
/// libtdjson; not wired into the UI yet - the spike only proves it loads and
/// can produce a group-call join payload.
pub mod ntgcalls;
/// Fail-closed safety check + launch for the Downloads "Open file" action.
mod open_file;
/// Simplified/Traditional Chinese conversion via the system `opencc` binary.
pub mod opencc;
/// Bounded, typed **write** coordinator for the account's installed regular sticker
/// packs (install / archive / uninstall / reorder / archived list / pack preview).
/// Emits correlated `changeStickerSet`, `reorderInstalledStickerSets`,
/// `getArchivedStickerSets`, `getStickerSet` and `searchStickerSet` requests; never
/// holds the authoritative installed order (the read-only `installed_packs` module
/// does, refreshed by the server push). Self-contained; the lead owns the gate.
/// Versioned, credential-free export/import of the account's sticker and custom-emoji
/// packs (JSON file or t.me links). Pure model + request builders + import planner +
/// a bounded `fzpk` lane coordinator; self-contained, the session wires it.
pub mod pack_transfer;
pub mod packs_write;
pub mod parse;
mod participation;
/// Background "choose a profile photo" worker: opens the native rfd file dialog and
/// center-crops the picked (or dropped) image on a worker thread, delivering the
/// result to the session over a channel so the UI thread never blocks.
mod photo_pick;
pub mod pins;
pub mod playback;
pub mod playback_source;
pub mod poll_compose;
/// Typed, bounded parsers and request builders for TDLib polls (self-contained).
pub mod polls;
pub mod preview;
/// Persisted privacy preferences (SFW/streamer mode, notification redaction, link
/// cleanup, local aliases, per-chat/per-topic filters and keyword alerts).
pub mod privacy_prefs;
/// Pure coordinator for the own-profile editor: validates and saves first name, last
/// name, username and bio; checks username availability; sets/deletes the profile photo;
/// and a pure square-crop JPEG helper. Self-contained protocol/state; the session wires
/// it, and step B adds the window + file picker entry points.
mod profile_edit;
/// Proxy settings: SOCKS5/HTTP/MTProto add/edit/enable/disable/remove/ping and tg://proxy import.
pub mod proxy;
pub mod raster;
pub mod raw;
/// Typed, bounded parsers and request builders for TDLib message reactions (self-contained).
pub mod reactions;
/// Pure "Remind me..." time computation and validation (UTC offset injected).
pub mod reminder;
pub mod resend;
pub mod rich;
/// Typed composition + rendering for TDLib `formattedText`: inbound/outbound
/// parsing, local composer markup (parse_markup/to_markup), toggle helpers and an
/// egui layout_job. Self-contained; another lane wires it into the session.
pub mod rich_text;
/// Worker-thread native Save/Choose-folder dialogs (rfd), with a non-desktop stub
/// that reports [`save_dialog::DialogResult::Unavailable`].
mod save_dialog;
mod scheduled_queue;
/// Per-chat scroll positions remembered for this run.
pub mod scroll_memory;
pub mod search;
/// Secret chats: create, accept/decline, key fingerprint, self-destruct timer, close/delete.
pub mod secret_chats;
pub mod select_text;
/// Offline runtime self-check for the packaging/release path (`--self-check`): the
/// tdjson/ntgcalls loads, the ffmpeg/ffprobe capability probes, and info lines,
/// written as a plain-text report without opening a window or logging in.
pub mod self_check;
mod send_modes;
pub mod session;
/// Settings presets + credential-free JSON import/export of settings snapshots.
pub mod settings_presets;
/// Searchable settings catalog and sidebar navigation (name, section, match counts).
pub mod settings_search;
/// Pure safe-for-work display helpers: SFW chat titles, avatar initials and the
/// spoiler-tile conceal decision. Side-effect free; the session applies them.
pub mod sfw;
/// Bounded, correlated **shared-media** browser for one chat/topic (`searchChatMessages` +
/// `getChatMessageCounts`): per-tab state preserved across tab switches, `from_message_id`
/// paging, per-tab cap, timeout, raw result `Value`s. Self-contained; not wired into the session
/// or parse dispatch — the lead owns the gate.
pub mod shared_media;
/// Pure, rebindable keyboard-shortcut definitions (action list, binding format,
/// default table, conflict checks, effective-helper) for the desktop client.
pub mod shortcuts;
/// Standalone typed handling of TDLib sponsored messages (impression request /
/// response correlation, click/report/view helpers, destination classification).
/// Self-contained; not wired into the session or parse dispatch — the future
/// sponsored integration owns rendering and the placement gate.
pub mod sponsored;
/// Correlated, bounded sponsored-message lifecycle controller. Stateful
/// complement to `sponsored`; the lead wires this in, route raw replies via
/// `on_reply`, send the `Command::Send` payloads, and render `presentable`
/// messages. Wired into the session.
pub mod sponsored_controller;
/// Placement of a sponsored roster against ordinary timeline rows (runtime).
pub mod sponsored_placement;
/// Reusable egui ad card for an authorized sponsored-message display snapshot.
/// Rendering-only contract: caller supplies exact media texture, card returns typed
/// UI intents and a laid-out rect; full visibility is geometry+foreground only.
pub mod sponsored_ui;
/// Startup folder choice and last open folder/chat memory.
pub mod startup;
/// Pure state, request builders and parse helpers for Telegram active stories
/// (main-list strip, story viewer, like reaction and story replies). Self-contained:
/// no UI; the session wires it into the sidebar strip, viewer and reset paths.
pub mod stories;
/// Pure streamer-mode display helpers: phone masking and constant secret masks.
/// Side-effect free; the session applies them at display time only.
pub mod streamer;
/// Bounded, off-UI-thread decoding of Telegram animated stickers (gzip-compressed
/// Lottie / TGS) into CPU RGBA frames, via velato + tiny-skia (no vello/GPU).
/// Only ever reached via the `desktop` feature, which enables these deps.
/// Shared TDLib receive loop routing events to several clients by @client_id.
pub mod td_hub;
/// tg:// and t.me link handling (proxy links staged for confirmation).
pub mod tg_links;
pub mod tgs;
/// Bounded delivery driver for animated (TGS) stickers in the drawer, timeline, and
/// inline custom emoji: it issues `downloadFile`, submits bytes to the shared
/// [`tgs::TgsWorker`](tgs::TgsWorker), correlates `@extra` replies, and publishes the
/// decoded [`tgs::TgsAnimation`](tgs::TgsAnimation) per stable host slot. Wired into
/// the session.
pub mod tgs_stickers;
/// Pure speech-to-text support: the `fzsr` request lane (`recognizeSpeech`) helpers
/// (exact-shape `@extra` build/is/decode carrying chat_id, message_id and seq), the
/// bounded in-flight/eviction bookkeeping, and the `SpeechResult` state helpers.
/// Side-effect free; the session wires it.
pub mod transcribe;
/// Bounded static WebP sticker decoding (only ever reached via the `desktop`
/// feature, which also enables the `image` WebP codec).
/// Upload progress, cancel and retry tracking for outgoing media messages.
pub mod transfers;
/// Pure translation support: the allowlisted target-language list, locale default
/// resolution, the per-session bounded translation cache, and the `fztr` request
/// lane (`translateMessageText`) helpers. Side-effect free; the session wires it.
pub mod translate;
/// In-app update check against GitHub Releases via the system `curl`: pinned arg
/// vector, pure release parse + numeric version compare, the daily schedule gate,
/// and a bounded worker service that runs the child off the UI thread.
pub mod update_check;
/// XDG Downloads directory resolver (no shell evaluation) and its pure parser.
mod user_dirs;
/// Round video-note recording, encoding and send dispatch (square H.264/AAC MP4 via an
/// ffmpeg child, with a live round preview).
pub mod video_note_record;
/// Voice-note recording, encoding and send dispatch (mono Ogg/Opus via an ffmpeg child).
pub mod voice_record;
pub mod webp;
mod youtube;
/// Separate-window YouTube player via the WebKitGTK helper (browser fallback).
pub mod youtube_player;

/// Map a POSIX-literal absolute path (for example "/home/u/.local/share") to a
/// valid absolute path on the host running the tests: the path is returned
/// unchanged on Unix, and as a drive-absolute `C:\...` path on Windows. Tests
/// that inject an absolute base directory (HOME, APPDATA, an env path, a dest
/// dir) must use this so the same behaviour is exercised on every platform,
/// because `Path::is_absolute` is platform-dependent (a leading `/` is not
/// "absolute" on Windows). Test-only.
#[cfg(test)]
pub fn test_abs(path: &str) -> std::path::PathBuf {
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from(path)
    }
    #[cfg(windows)]
    {
        // Build `C:\...` by skipping the root component and pushing each normal
        // segment. The user's drive letter is a constant; the only requirement
        // is a valid absolute path, not the user's real drive. Start from the
        // drive prefix AND a root separator: `PathBuf::push` adds no separator
        // after a bare `C:` prefix, which would leave a drive-*relative* path
        // (`C:home\...`, where `is_absolute()` is false); `C:\` is absolute.
        let mut out = std::path::PathBuf::from(r"C:\");
        for component in std::path::Path::new(path).components() {
            if let std::path::Component::Normal(segment) = component {
                out.push(segment);
            }
        }
        out
    }
}

/// Whether [`test_abs`] returns a path that is absolute on the host platform. The
/// helper exists precisely because `Path::is_absolute` is platform-dependent, so
/// this asserts that on every platform the mapped path is genuinely absolute.
#[cfg(test)]
mod test_abs_tests {
    use super::test_abs;

    #[test]
    fn test_abs_is_absolute_on_every_platform() {
        let p = test_abs("/home/u/x");
        assert!(p.is_absolute(), "test_abs must be absolute: {p:?}");
    }

    #[test]
    #[cfg(windows)]
    fn test_abs_windows_uses_drive_root() {
        let p = test_abs("/home/u/x");
        assert_eq!(p, std::path::PathBuf::from(r"C:\home\u\x"));
        assert!(p.is_absolute(), "test_abs must be absolute: {p:?}");
    }
}
