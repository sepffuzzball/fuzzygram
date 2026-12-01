//! Telegram chat folders (`updateChatFolders`) and per-folder chat lists.
//!
//! This module is self-contained and host-independent. It turns the pinned
//! TDLib `updateChatFolders` update into a typed [`FolderSet`] (with a verified
//! [`ChatListId`] vocabulary), turns `chatPosition` objects into `(list, order,
//! pinned)` tuples, maintains a per-list [`FolderIndex`] of chat positions, and
//! builds the left-rail entry list ([`rail_entries`]) and the matching
//! `loadChats` request ([`load_chats_request`]).
//!
//! Failing closed is the rule:
//! * An `@type` we do not recognise is rejected (`None`) rather than assumed.
//! * [`parse_update_chat_folders`] rejects the **whole** update when any part is
//!   malformed; it never silently drops a bad folder entry. This is deliberate:
//!   a gap in the folder list would leave the rail stale and untrustworthy, so
//!   the host instead treats the whole update as if it never arrived.
//! * An `order` of `0` means "removed from this list" and is mapped to `None`.
//!
//! No paths, secrets or `Instant::now` are used anywhere here.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
/// The request correlation prefix for `loadChats`.
///
/// **`fzcf` is already claimed by `chat_flags.rs`** (its `EXTRA_PREFIX`), so this
/// lane uses the disjoint prefix `fzldr` — it is neither a prefix of, nor
/// prefixed by, any existing `@extra` prefix. Never hand-write an extra for this
/// lane.
// unwired API; exercised by unit tests.
pub const LOAD_CHATS_PREFIX: &str = "fzldr";
/// Maximum characters kept in a folder title.
// unwired API; exercised by unit tests.
pub const MAX_FOLDER_TITLE_CHARS: usize = 64;
/// A chat list identity: the special Main/Archive lists or a user folder.
///
/// This serde representation is the compact, host-side form used for the
/// `StartupTarget` preference ("main"/"archive"/`{"folder": id}`). The TDLib
/// wire form is handled separately by [`ChatListId::from_json`] /
/// [`ChatListId::to_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
// unwired API; exercised by unit tests.
pub enum ChatListId {
    /// The special "All chats" list.
    Main,
    /// The special Archived chats list.
    Archive,
    /// A user-created chat folder (its `chat_folder_id`).
    Folder(i32),
}
// unwired API; exercised by unit tests.
impl ChatListId {
    /// Parse a TDLib `ChatList` object. Returns `None` for any `@type` that is
    /// not `chatListMain`, `chatListArchive` or a well-formed `chatListFolder`.
    #[must_use]
    pub fn from_json(v: &Value) -> Option<Self> {
        let kind = v.get("@type")?.as_str()?;
        match kind {
            "chatListMain" => Some(ChatListId::Main),
            "chatListArchive" => Some(ChatListId::Archive),
            "chatListFolder" => Some(ChatListId::Folder(i32_at(v, "chat_folder_id")?)),
            _ => None,
        }
    }
    /// Serialize to the TDLib `ChatList` object form.
    #[must_use]
    pub fn to_json(self) -> Value {
        match self {
            ChatListId::Main => json!({ "@type": "chatListMain" }),
            ChatListId::Archive => json!({ "@type": "chatListArchive" }),
            ChatListId::Folder(id) => json!({ "@type": "chatListFolder", "chat_folder_id": id }),
        }
    }
    /// A stable, human-readable identity for this list, used as part of the appearance
    /// override key (`"<slot>:<list-id>"`). `Main` and `Archive` are literal; a folder is
    /// `Folder(n)` where `n` is the TDLib `chat_folder_id`. Never a secret, never a path.
    #[must_use]
    pub fn override_key(self) -> String {
        match self {
            ChatListId::Main => "Main".to_string(),
            ChatListId::Archive => "Archive".to_string(),
            ChatListId::Folder(id) => format!("Folder({id})"),
        }
    }
}
/// One chat folder as surfaced by `updateChatFolders`.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFolder {
    /// The folder's `chat_folder_id`.
    pub id: i32,
    /// The folder's plain-text title (trimmed, capped at [`MAX_FOLDER_TITLE_CHARS`]).
    pub title: String,
    /// The folder's icon name, or `None` when absent/blank (falls back to the
    /// generic folder glyph).
    pub icon_name: Option<String>,
    /// The folder's accent color id.
    pub color_id: i32,
}
/// The result of a successfully parsed `updateChatFolders`.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSet {
    /// The folders, in the order TDLib reported them.
    pub folders: Vec<ChatFolder>,
    /// The index at which the built-in "All chats" rail entry sits, clamped to
    /// `0..=folders.len()`.
    pub main_position: usize,
    /// Whether tags are enabled for chat folders.
    pub tags_enabled: bool,
}
/// Parse and validate an `updateChatFolders` update.
///
/// Failing closed: if the top-level shape is wrong, or any folder entry is
/// structurally malformed, the whole update is rejected (`None`). Nothing is
/// silently skipped. `main_chat_list_position` is clamped to `0..=folders.len()`
/// (a missing value is treated as `0`), and `are_tags_enabled` defaults to
/// `false` when absent.
// unwired API; exercised by unit tests.
#[must_use]
pub fn parse_update_chat_folders(v: &Value) -> Option<FolderSet> {
    if v.get("@type")?.as_str()? != "updateChatFolders" {
        return None;
    }
    let entries = v.get("chat_folders")?.as_array()?;
    let mut folders = Vec::with_capacity(entries.len());
    for entry in entries {
        folders.push(parse_chat_folder_info(entry)?);
    }
    let main_position = i32_at(v, "main_chat_list_position").unwrap_or(0).max(0) as usize;
    let main_position = main_position.min(folders.len());
    let tags_enabled = bool_at(v, "are_tags_enabled").unwrap_or(false);
    Some(FolderSet {
        folders,
        main_position,
        tags_enabled,
    })
}
/// Parse a single `chatFolderInfo` object.
// reached only via the unwired parse entry point.
fn parse_chat_folder_info(v: &Value) -> Option<ChatFolder> {
    let id = i32_at(v, "id")?;
    // `name` is a chatFolderName carrying `text:formattedText`.
    let name = v.get("name")?;
    let text = name.get("text")?;
    let title = plain_text_title(text)?;
    // `icon` is a chatFolderIcon carrying `name:string`.
    let icon_name = v
        .get("icon")?
        .get("name")?
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let color_id = i32_at(v, "color_id")?;
    Some(ChatFolder {
        id,
        title,
        icon_name,
        color_id,
    })
}
/// Extract the plain text of a `formattedText`, trimmed and capped.
// reached only via the unwired parse entry point.
fn plain_text_title(text: &Value) -> Option<String> {
    let raw = text.get("text")?.as_str()?.trim();
    Some(raw.chars().take(MAX_FOLDER_TITLE_CHARS).collect())
}
/// Parse a `chatPosition` object.
///
/// Returns `(list, order, is_pinned)` where `order` is `None` for a value of `0`
/// (i.e. the chat was removed from that list). The `order` field is accepted as
/// either a JSON number or a string (TDLib `int64` safe form); any other type is
/// rejected.
// unwired API; exercised by unit tests.
#[must_use]
pub fn parse_chat_position(v: &Value) -> Option<(ChatListId, Option<i64>, bool)> {
    if v.get("@type")?.as_str()? != "chatPosition" {
        return None;
    }
    let list = ChatListId::from_json(v.get("list")?)?;
    let order = val_i64(v.get("order")?)?;
    let order = (order != 0).then_some(order);
    let is_pinned = v.get("is_pinned").and_then(Value::as_bool).unwrap_or(false);
    Some((list, order, is_pinned))
}
/// A chat's position within one chat list.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChatEntry {
    /// The list order (larger = higher). `0` is never stored (it means removed).
    order: i64,
    /// Whether the chat is pinned at the top of this list.
    pinned: bool,
}
/// A per-list index of chat positions used to derive the sidebar/rail ordering.
// unwired API; exercised by unit tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FolderIndex {
    by_list: HashMap<ChatListId, HashMap<i64, ChatEntry>>,
}
// unwired API; exercised by unit tests.
impl FolderIndex {
    /// Apply a position for `chat_id` in `list`.
    ///
    /// An `order` of `None` marks the chat as removed from that list and it is
    /// dropped from the index. Otherwise the entry is inserted/updated.
    pub fn apply_position(
        &mut self,
        list: ChatListId,
        chat_id: i64,
        order: Option<i64>,
        pinned: bool,
    ) {
        match order {
            Some(order) => {
                self.by_list
                    .entry(list)
                    .or_default()
                    .insert(chat_id, ChatEntry { order, pinned });
            }
            None => self.remove_chat_from_list(list, chat_id),
        }
    }
    /// Remove a chat from a list entirely.
    pub fn remove_chat_from_list(&mut self, list: ChatListId, chat_id: i64) {
        if let Some(map) = self.by_list.get_mut(&list) {
            map.remove(&chat_id);
            if map.is_empty() {
                self.by_list.remove(&list);
            }
        }
    }
    /// Replace every indexed position for `chat_id` with the given snapshot.
    ///
    /// The chat is first removed from every list it currently occupies, then the
    /// snapshot is applied; a malformed/absent snapshot is never partially applied
    /// across lists (each entry is validated by the caller before this is called).
    pub fn replace_chat_positions(
        &mut self,
        chat_id: i64,
        positions: &[(ChatListId, Option<i64>, bool)],
    ) {
        let mut empties: Vec<ChatListId> = Vec::new();
        for (list, map) in self.by_list.iter_mut() {
            map.remove(&chat_id);
            if map.is_empty() {
                empties.push(*list);
            }
        }
        for list in empties {
            self.by_list.remove(&list);
        }
        for (list, order, pinned) in positions {
            self.apply_position(*list, chat_id, *order, *pinned);
        }
    }
    /// The chat ids in `list`, sorted pinned-first, then by descending order,
    /// then by ascending chat id (stable total order).
    #[must_use]
    pub fn sorted_chats(&self, list: ChatListId) -> Vec<i64> {
        let Some(map) = self.by_list.get(&list) else {
            return Vec::new();
        };
        let mut chats: Vec<(i64, ChatEntry)> = map.iter().map(|(&c, &e)| (c, e)).collect();
        chats.sort_by(|(ca, ea), (cb, eb)| {
            eb.pinned
                .cmp(&ea.pinned)
                .then_with(|| eb.order.cmp(&ea.order))
                .then_with(|| ca.cmp(cb))
        });
        chats.into_iter().map(|(c, _)| c).collect()
    }
    /// The total unread count across every chat in `list`, computed with the
    /// caller-supplied per-chat unread function.
    #[must_use]
    pub fn unread_for(&self, list: ChatListId, mut unread: impl FnMut(i64) -> u32) -> u32 {
        let Some(map) = self.by_list.get(&list) else {
            return 0;
        };
        map.keys()
            .fold(0u32, |total, &chat| total.saturating_add(unread(chat)))
    }
}
/// A single left-rail entry.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailEntry {
    /// The chat list this entry opens.
    pub list: ChatListId,
    /// The human-readable label.
    pub label: String,
    /// A static emoji glyph; always non-empty (never blank).
    pub icon: &'static str,
}
/// Build the left-rail entries: the user folders in TDLib order with the built-in
/// "All chats" entry inserted at `main_position`. Unknown icons fall back to the
/// generic folder glyph.
// unwired API; exercised by unit tests.
#[must_use]
pub fn rail_entries(folders: &FolderSet) -> Vec<RailEntry> {
    let mut entries: Vec<RailEntry> = folders
        .folders
        .iter()
        .map(|f| RailEntry {
            list: ChatListId::Folder(f.id),
            label: f.title.clone(),
            icon: folder_icon(f.icon_name.as_deref()),
        })
        .collect();
    let main = RailEntry {
        list: ChatListId::Main,
        label: "All chats".to_string(),
        icon: folder_icon(Some("All")),
    };
    let at = folders.main_position.min(entries.len());
    entries.insert(at, main);
    entries
}
/// Map a TDLib folder icon name to an emoji glyph; unknown/blank names fall back
/// to the generic folder glyph.
// reached only via the unwired rail builder.
fn folder_icon(name: Option<&str>) -> &'static str {
    let name = name.unwrap_or("").to_ascii_lowercase();
    match name.as_str() {
        "all" => "💬",
        "unread" => "🔵",
        "unmuted" => "🔊",
        "bots" => "🤖",
        "channels" => "📣",
        "groups" => "👥",
        "private" => "🔒",
        "custom" => "🏷️",
        "setup" => "⚙️",
        "cat" => "🐱",
        "crown" => "👑",
        "favorite" => "⭐",
        "flower" => "🌸",
        "game" => "🎮",
        "home" => "🏠",
        "love" => "❤️",
        "mask" => "🎭",
        "party" => "🎉",
        "sport" => "⚽",
        "study" => "📚",
        "trade" => "📊",
        "travel" => "🧳",
        "work" => "💼",
        "airplane" => "✈️",
        "book" => "📖",
        "light" => "💡",
        "like" => "👍",
        "money" => "💰",
        "note" => "📝",
        "palette" => "🎨",
        _ => "📁",
    }
}
/// Build a correlated `loadChats` request. `extra` must be a `fzldr`-prefixed
/// correlation token (see [`load_chats_extra`]).
// unwired API; exercised by unit tests.
#[must_use]
pub fn load_chats_request(list: &ChatListId, limit: i32, extra: &str) -> Value {
    json!({
        "@type": "loadChats",
        "@extra": extra,
        "chat_list": list.to_json(),
        "limit": limit,
    })
}
/// Build a `fzldr`-prefixed correlation token for [`load_chats_request`].
// unwired API; exercised by unit tests.
#[must_use]
pub fn load_chats_extra(token: u64) -> String {
    format!("{LOAD_CHATS_PREFIX}{token}")
}
// --------------------------------------------------------------- TDLib readers
// reached only via the unwired parse entry points.
fn val_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}
// reached only via the unwired parse entry points.
fn i64_at(v: &Value, key: &str) -> Option<i64> {
    val_i64(v.get(key)?)
}
// reached only via the unwired parse entry points.
fn i32_at(v: &Value, key: &str) -> Option<i32> {
    i32::try_from(i64_at(v, key)?).ok()
}
// reached only via the unwired parse entry points.
fn bool_at(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}
#[cfg(test)]
mod tests {
    use super::*;
    fn folder_entry(id: i32, name: &str, icon: &str, color_id: i32) -> Value {
        json!({
            "@type": "chatFolderInfo",
            "id": id,
            "name": {
                "@type": "chatFolderName",
                "text": { "@type": "formattedText", "text": name, "entities": [] },
                "animate_custom_emoji": false,
            },
            "icon": { "@type": "chatFolderIcon", "name": icon },
            "color_id": color_id,
            "is_shareable": false,
            "has_my_invite_links": false,
        })
    }
    fn update(folders: Value, main_position: i32, tags: bool) -> Value {
        json!({
            "@type": "updateChatFolders",
            "chat_folders": folders,
            "main_chat_list_position": main_position,
            "are_tags_enabled": tags,
        })
    }
    #[test]
    fn chat_list_id_round_trips_via_wire_and_host_forms() {
        for list in [ChatListId::Main, ChatListId::Archive, ChatListId::Folder(7)] {
            let wire = list.to_json();
            assert_eq!(ChatListId::from_json(&wire), Some(list));
            let host = serde_json::to_string(&list).unwrap();
            let back: ChatListId = serde_json::from_str(&host).unwrap();
            assert_eq!(back, list);
        }
        // Malformed / unknown list objects are rejected.
        assert_eq!(
            ChatListId::from_json(&json!({ "@type": "chatListUnknown" })),
            None
        );
        assert_eq!(
            ChatListId::from_json(&json!({ "@type": "chatListFolder" })),
            None
        );
        assert_eq!(
            ChatListId::from_json(&json!({ "@type": "chatListFolder", "chat_folder_id": "x" })),
            None
        );
    }
    #[test]
    fn folder_update_parses_valid_input() {
        let v = update(
            json!([
                folder_entry(1, "Work", "Work", 0x336699),
                folder_entry(2, "Personal", "Home", 0xCC3366),
            ]),
            1,
            true,
        );
        let set = parse_update_chat_folders(&v).expect("valid update parses");
        assert_eq!(set.folders.len(), 2);
        assert_eq!(set.folders[0].id, 1);
        assert_eq!(set.folders[0].title, "Work");
        assert_eq!(set.folders[0].icon_name.as_deref(), Some("Work"));
        assert_eq!(set.folders[0].color_id, 0x336699);
        assert_eq!(set.main_position, 1);
        assert!(set.tags_enabled);
    }
    #[test]
    fn folder_update_rejects_malformed_entry_whole_update() {
        // One bad folder (missing color_id) rejects the entire update.
        let mut bad = folder_entry(1, "Work", "Work", 0);
        bad.as_object_mut().unwrap().remove("color_id");
        let v = update(json!([folder_entry(2, "OK", "Home", 0), bad]), 0, false);
        assert_eq!(parse_update_chat_folders(&v), None);
        // An empty folders array is valid; a missing array is not.
        assert!(parse_update_chat_folders(&update(json!([]), 0, false)).is_some());
        assert_eq!(
            parse_update_chat_folders(&json!({ "@type": "updateChatFolders" })),
            None
        );
        assert_eq!(
            parse_update_chat_folders(&json!({ "@type": "other" })),
            None
        );
    }
    #[test]
    fn folder_update_clamps_main_position() {
        let v = update(json!([folder_entry(1, "A", "All", 0)]), -5, false);
        assert_eq!(parse_update_chat_folders(&v).unwrap().main_position, 0);
        let v = update(json!([folder_entry(1, "A", "All", 0)]), 99, false);
        assert_eq!(parse_update_chat_folders(&v).unwrap().main_position, 1);
    }
    #[test]
    fn folder_title_is_trimmed_and_capped() {
        let long = "x".repeat(200);
        let v = update(
            json!([folder_entry(1, &format!("  {long}  "), "All", 0)]),
            0,
            false,
        );
        let set = parse_update_chat_folders(&v).unwrap();
        assert_eq!(set.folders[0].title.len(), MAX_FOLDER_TITLE_CHARS);
        assert!(!set.folders[0].title.contains(' '));
    }
    #[test]
    fn position_parses_number_and_string_order() {
        let num = json!({
            "@type": "chatPosition",
            "list": { "@type": "chatListFolder", "chat_folder_id": 3 },
            "order": 100500,
            "is_pinned": false,
        });
        let (list, order, pinned) = parse_chat_position(&num).unwrap();
        assert_eq!(list, ChatListId::Folder(3));
        assert_eq!(order, Some(100500));
        assert!(!pinned);
        let str = json!({
            "@type": "chatPosition",
            "list": { "@type": "chatListMain" },
            "order": "9007199254740993",
            "is_pinned": true,
        });
        let (list, order, pinned) = parse_chat_position(&str).unwrap();
        assert_eq!(list, ChatListId::Main);
        assert_eq!(order, Some(9007199254740993));
        assert!(pinned);
    }
    #[test]
    fn position_zero_means_removed_and_bad_order_is_rejected() {
        let zero = json!({
            "@type": "chatPosition",
            "list": { "@type": "chatListMain" },
            "order": 0,
            "is_pinned": false,
        });
        let (_, order, _) = parse_chat_position(&zero).unwrap();
        assert_eq!(order, None);
        for bad_order in [json!(true), json!(1.5), json!(null)] {
            let v = json!({
                "@type": "chatPosition",
                "list": { "@type": "chatListMain" },
                "order": bad_order,
                "is_pinned": false,
            });
            assert_eq!(parse_chat_position(&v), None);
        }
        // Unknown list type is rejected.
        let bad = json!({
            "@type": "chatPosition",
            "list": { "@type": "chatListNope" },
            "order": 1,
            "is_pinned": false,
        });
        assert_eq!(parse_chat_position(&bad), None);
    }
    #[test]
    fn folder_index_sorts_pinned_first_then_order_desc_then_chat_id() {
        let mut idx = FolderIndex::default();
        idx.apply_position(ChatListId::Folder(1), 10, Some(50), false);
        idx.apply_position(ChatListId::Folder(1), 20, Some(50), true); // pinned, same order
        idx.apply_position(ChatListId::Folder(1), 30, Some(500), false);
        idx.apply_position(ChatListId::Folder(1), 40, Some(50), false);
        idx.apply_position(ChatListId::Folder(1), 99, None, false); // removed
        assert_eq!(
            idx.sorted_chats(ChatListId::Folder(1)),
            vec![20, 30, 10, 40]
        );
        assert!(idx.sorted_chats(ChatListId::Main).is_empty());
    }
    #[test]
    fn folder_index_unread_sums_with_saturating() {
        let mut idx = FolderIndex::default();
        idx.apply_position(ChatListId::Folder(1), 10, Some(1), false);
        idx.apply_position(ChatListId::Folder(1), 20, Some(2), false);
        assert_eq!(
            idx.unread_for(ChatListId::Folder(1), |c| if c == 10 {
                3
            } else {
                u32::MAX
            }),
            3u32.saturating_add(u32::MAX)
        );
        assert_eq!(idx.unread_for(ChatListId::Main, |_| 5), 0);
    }
    #[test]
    fn folder_index_remove_chat_from_list() {
        let mut idx = FolderIndex::default();
        idx.apply_position(ChatListId::Folder(1), 10, Some(1), false);
        idx.remove_chat_from_list(ChatListId::Folder(1), 10);
        assert!(idx.sorted_chats(ChatListId::Folder(1)).is_empty());
    }
    #[test]
    fn rail_entries_insert_main_at_position_and_order_folders() {
        let set = FolderSet {
            folders: vec![
                ChatFolder {
                    id: 1,
                    title: "One".into(),
                    icon_name: Some("Bots".into()),
                    color_id: 0,
                },
                ChatFolder {
                    id: 2,
                    title: "Two".into(),
                    icon_name: None,
                    color_id: 0,
                },
                ChatFolder {
                    id: 3,
                    title: "Three".into(),
                    icon_name: Some("MysteryName".into()),
                    color_id: 0,
                },
            ],
            main_position: 1,
            tags_enabled: false,
        };
        let rail = rail_entries(&set);
        assert_eq!(rail.len(), 4);
        assert_eq!(rail[0].list, ChatListId::Folder(1));
        assert_eq!(rail[1].list, ChatListId::Main);
        assert_eq!(rail[1].label, "All chats");
        assert_eq!(rail[1].icon, "💬");
        assert_eq!(rail[2].list, ChatListId::Folder(2));
        assert_eq!(rail[3].list, ChatListId::Folder(3));
        // Known icon maps to emoji; unknown icon falls back to the folder glyph.
        assert_eq!(rail[0].icon, "🤖");
        assert_eq!(rail[2].icon, "📁");
        assert_eq!(rail[3].icon, "📁");
    }
    #[test]
    fn rail_entries_clamps_main_position_to_end() {
        let set = FolderSet {
            folders: vec![ChatFolder {
                id: 1,
                title: "One".into(),
                icon_name: None,
                color_id: 0,
            }],
            main_position: 5,
            tags_enabled: false,
        };
        let rail = rail_entries(&set);
        assert_eq!(rail.len(), 2);
        assert_eq!(rail[1].list, ChatListId::Main);
    }
    #[test]
    fn load_chats_request_shape_and_extra_prefix() {
        let req = load_chats_request(&ChatListId::Folder(11), 50, "fzldr9");
        assert_eq!(req["@type"], "loadChats");
        assert_eq!(req["@extra"], "fzldr9");
        assert_eq!(req["chat_list"]["@type"], "chatListFolder");
        assert_eq!(req["chat_list"]["chat_folder_id"], 11);
        assert_eq!(req["limit"], 50);
        assert_eq!(load_chats_extra(9), "fzldr9");
        assert!(!load_chats_extra(0).is_empty());
    }
    #[test]
    fn load_chats_prefix_is_disjoint_from_all_existing_lanes() {
        // Every `@extra` prefix already claimed by another lane (parsed from the
        // per-lane guard lists). `fzcf` is *not* ours — `chat_flags` owns it — so
        // this lane must never collide with any of these. A candidate is a
        // collision if it is a prefix of, or prefixed by, an existing prefix.
        const CLAIMED: &[&str] = &[
            "fzs",
            "fzr",
            "fzi",
            "fzf",
            "fzip",
            "fzdp",
            "fzds",
            "fzpg",
            "fzsv",
            "fzsp",
            "fzgp",
            "fzci",
            "fzli",
            "fzft",
            "fzfa",
            "fzme",
            "fzmx",
            "fzmo",
            "fzns",
            "fzjr",
            "fzmb",
            "fzib",
            "fzkb",
            "fzma",
            "fzcl",
            "fzcm",
            "fzcf",
            "fzsq",
            "fzq",
            "fzsm",
            "fzfw",
            "fzcp",
            "fzw",
            "fzx",
            "fzra",
            "fzpo",
            "fzdt",
            "fztg",
            "fzce",
            "fzpin",
            "fzcd",
            "fzpreview",
            "fza",
            "fzg",
        ];
        for claimed in CLAIMED {
            assert!(
                !LOAD_CHATS_PREFIX.starts_with(claimed) && !claimed.starts_with(LOAD_CHATS_PREFIX),
                "{LOAD_CHATS_PREFIX} collides with `{claimed}`"
            );
        }
    }
}
