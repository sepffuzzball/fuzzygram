//! Startup folder choice and last-open folder/chat memory.
//!
//! This module decides which chat list and (optionally) which chat to open on
//! launch. It is host-independent: it reads the user's [`StartupPrefs`], the
//! previously remembered [`LastOpened`] target for the active slot, and the set of
//! folders that currently exist, and returns a `(ChatListId, Option<chat_id>)`
//! that is always safe to honour.
//!
//! Failing closed:
//! * [`StartupPrefs`] is strict (`deny_unknown_fields`) — an incompatible file is
//!   rejected, never silently dropped.
//! * [`LastOpened::from_json`] returns the default (Main, no chat) on any parse
//!   problem; nothing ever panics.
//! * [`resolve_startup`] falls back to Main whenever the configured/remembered
//!   folder no longer exists, and never returns a chat when
//!   `remember_last_chat` is false.
//!
//! No paths, secrets or wall-clock time are used.
use super::chat_folders::ChatListId;
use serde::{Deserialize, Serialize};
/// Startup preference: what to open, and whether to restore the last chat.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartupPrefs {
    /// What the app opens on start.
    #[serde(default)]
    pub open_on_start: StartupTarget,
    /// Whether to reopen the last chat (rather than the folder root) on start.
    #[serde(default)]
    pub remember_last_chat: bool,
}
impl Default for StartupPrefs {
    fn default() -> Self {
        Self {
            open_on_start: StartupTarget::LastOpened,
            remember_last_chat: true,
        }
    }
}
/// The startup target: either reopen the last-used location, or a fixed folder.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupTarget {
    /// Reopen the folder/chat the account last visited.
    #[default]
    LastOpened,
    /// Open a specific folder (serialized as a tagged enum, e.g.
    /// `"main"`, `"archive"`, `{"folder": 5}`).
    Folder(ChatListId),
}
/// The last folder/chat an account opened, for the `LastOpened` target.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastOpened {
    /// The chat list that was open.
    pub list: ChatListId,
    /// The specific chat that was open, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<i64>,
}
impl Default for LastOpened {
    fn default() -> Self {
        Self {
            list: ChatListId::Main,
            chat_id: None,
        }
    }
}
impl LastOpened {
    /// Serialize to a JSON string for the host to persist.
    #[cfg(test)]
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"list":"main"}"#.to_string())
    }
    /// Parse from a JSON string, failing closed to the default (Main, no chat)
    /// on any invalid or unknown-field input.
    #[cfg(test)]
    #[must_use]
    pub fn from_json(input: &str) -> Self {
        serde_json::from_str(input).unwrap_or_default()
    }
    /// Strict parse: `None` on invalid JSON, moving into a typed value.
    #[cfg(test)]
    #[must_use]
    pub fn try_from_json(input: &str) -> Option<Self> {
        serde_json::from_str(input).ok()
    }
}
/// Decide the list (and optional chat) to open.
///
/// * `available` is the set of chat list ids that currently exist (folder ids,
///   and any special lists the host wants to validate against). Main and Archive
///   are always considered valid.
/// * If `open_on_start` is a fixed folder that no longer exists, Main is used.
/// * On `LastOpened`, if `last` is missing the account starts at Main with no
///   chat; otherwise the remembered list is used (falling back to Main if it no
///   longer exists). A chat is returned only when `remember_last_chat` is true.
#[must_use]
pub fn resolve_startup(
    prefs: &StartupPrefs,
    last: Option<&LastOpened>,
    available: &[ChatListId],
) -> (ChatListId, Option<i64>) {
    match prefs.open_on_start {
        StartupTarget::Folder(target) => {
            let list = if list_available(target, available) {
                target
            } else {
                ChatListId::Main
            };
            (list, None)
        }
        StartupTarget::LastOpened => {
            let Some(last) = last else {
                return (ChatListId::Main, None);
            };
            let list = if list_available(last.list, available) {
                last.list
            } else {
                ChatListId::Main
            };
            let chat = if prefs.remember_last_chat {
                last.chat_id
            } else {
                None
            };
            (list, chat)
        }
    }
}
/// Whether a chat list id is currently valid. Main and Archive are always valid;
/// a folder is valid iff it appears in `available`.
fn list_available(list: ChatListId, available: &[ChatListId]) -> bool {
    match list {
        ChatListId::Main | ChatListId::Archive => true,
        ChatListId::Folder(_) => available.contains(&list),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn prefs(target: StartupTarget, remember: bool) -> StartupPrefs {
        StartupPrefs {
            open_on_start: target,
            remember_last_chat: remember,
        }
    }
    fn available() -> Vec<ChatListId> {
        vec![ChatListId::Folder(5), ChatListId::Folder(12)]
    }
    fn last(list: ChatListId, chat: Option<i64>) -> LastOpened {
        LastOpened {
            list,
            chat_id: chat,
        }
    }
    #[test]
    fn resolve_fixed_folder_never_returns_a_chat() {
        // A fixed-folder open never restores a chat, even with remember on.
        let p = prefs(StartupTarget::Folder(ChatListId::Folder(5)), true);
        let (list, chat) = resolve_startup(
            &p,
            Some(&last(ChatListId::Folder(5), Some(7))),
            &available(),
        );
        assert_eq!(list, ChatListId::Folder(5));
        assert_eq!(chat, None);
    }
    #[test]
    fn resolve_missing_fixed_folder_falls_back_to_main() {
        let p = prefs(StartupTarget::Folder(ChatListId::Folder(99)), true);
        let (list, _) = resolve_startup(&p, None, &available());
        assert_eq!(list, ChatListId::Main);
    }
    #[test]
    fn resolve_main_and_archive_always_available() {
        let p = prefs(StartupTarget::Folder(ChatListId::Archive), false);
        let (list, _) = resolve_startup(&p, None, &[]);
        assert_eq!(list, ChatListId::Archive);
        let p = prefs(StartupTarget::Folder(ChatListId::Main), false);
        let (list, _) = resolve_startup(&p, None, &[]);
        assert_eq!(list, ChatListId::Main);
    }
    #[test]
    fn resolve_last_opened_without_last_goes_to_main_no_chat() {
        let p = prefs(StartupTarget::LastOpened, true);
        let (list, chat) = resolve_startup(&p, None, &available());
        assert_eq!(list, ChatListId::Main);
        assert_eq!(chat, None);
    }
    #[test]
    fn resolve_restores_chat_only_when_remember_last_chat() {
        let p = prefs(StartupTarget::LastOpened, true);
        let (list, chat) =
            resolve_startup(&p, Some(&last(ChatListId::Main, Some(7))), &available());
        assert_eq!(list, ChatListId::Main);
        assert_eq!(chat, Some(7));
        let p = prefs(StartupTarget::LastOpened, false);
        let (list, chat) =
            resolve_startup(&p, Some(&last(ChatListId::Main, Some(7))), &available());
        assert_eq!(list, ChatListId::Main);
        assert_eq!(chat, None);
    }
    #[test]
    fn resolve_last_opened_valid_folder_keeps_list_gated_chat() {
        let p = prefs(StartupTarget::LastOpened, true);
        let (list, chat) = resolve_startup(
            &p,
            Some(&last(ChatListId::Folder(5), Some(7))),
            &available(),
        );
        assert_eq!(list, ChatListId::Folder(5));
        assert_eq!(chat, Some(7));
        let p = prefs(StartupTarget::LastOpened, false);
        let (list, chat) = resolve_startup(
            &p,
            Some(&last(ChatListId::Folder(5), Some(7))),
            &available(),
        );
        assert_eq!(list, ChatListId::Folder(5));
        assert_eq!(chat, None);
    }
    #[test]
    fn resolve_last_opened_missing_folder_falls_back_to_main() {
        // The remembered folder no longer exists -> Main, but a chat is still
        // returned when remember_last_chat is true.
        let p = prefs(StartupTarget::LastOpened, true);
        let (list, chat) = resolve_startup(
            &p,
            Some(&last(ChatListId::Folder(99), Some(7))),
            &available(),
        );
        assert_eq!(list, ChatListId::Main);
        assert_eq!(chat, Some(7));
        let p = prefs(StartupTarget::LastOpened, false);
        let (list, chat) = resolve_startup(
            &p,
            Some(&last(ChatListId::Folder(99), Some(7))),
            &available(),
        );
        assert_eq!(list, ChatListId::Main);
        assert_eq!(chat, None);
    }
    #[test]
    fn resolve_archive_list_is_remembered() {
        let p = prefs(StartupTarget::LastOpened, true);
        let (list, chat) =
            resolve_startup(&p, Some(&last(ChatListId::Archive, None)), &available());
        assert_eq!(list, ChatListId::Archive);
        assert_eq!(chat, None);
    }
    #[test]
    fn startup_prefs_round_trips_and_rejects_unknown_fields() {
        let p = prefs(StartupTarget::Folder(ChatListId::Folder(5)), false);
        let json = serde_json::to_string(&p).unwrap();
        let back: StartupPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
        // Unknown field rejected.
        assert!(
            serde_json::from_str::<StartupPrefs>(r#"{"remember_last_chat":true,"bogus":1}"#)
                .is_err()
        );
    }
    #[test]
    fn startup_prefs_default_is_last_opened_remember_on() {
        let p = StartupPrefs::default();
        assert_eq!(p.open_on_start, StartupTarget::LastOpened);
        assert!(p.remember_last_chat);
        let json = serde_json::to_string(&p).unwrap();
        let back: StartupPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
    }
    #[test]
    fn startup_target_tagged_serialization() {
        assert_eq!(
            serde_json::to_string(&StartupTarget::LastOpened).unwrap(),
            r#""last_opened""#
        );
        assert_eq!(
            serde_json::to_string(&StartupTarget::Folder(ChatListId::Main)).unwrap(),
            r#"{"folder":"main"}"#
        );
        assert_eq!(
            serde_json::to_string(&StartupTarget::Folder(ChatListId::Folder(5))).unwrap(),
            r#"{"folder":{"folder":5}}"#
        );
    }
    #[test]
    fn last_opened_json_round_trip_and_fail_closed() {
        let l = last(ChatListId::Folder(5), Some(7));
        let json = l.to_json();
        assert_eq!(LastOpened::from_json(&json), l);
        // Invalid / unknown-field input defaults to Main with no chat.
        assert_eq!(LastOpened::from_json("not json"), LastOpened::default());
        assert_eq!(
            LastOpened::from_json(r#"{"list":"main","chat_id":1,"bogus":2}"#),
            LastOpened::default()
        );
        // Strict parse returns None on bad input.
        assert_eq!(LastOpened::try_from_json("not json"), None);
        assert_eq!(LastOpened::try_from_json(&json), Some(l));
    }
}
