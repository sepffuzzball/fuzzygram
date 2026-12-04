//! Pure, user-arrangeable per-message context-menu item model.
//!
//! The message bubble's context menu is split into a set of **arrangeable** items
//! (the ones the user may show/hide and reorder) and a fixed tail (the admin/delete
//! actions) that always renders after them, in its historical order, and can never be
//! hidden. This module owns the arrangeable item ids, the default order, and the pure
//! [`effective_order`]/[`ordered_ids`] helpers that resolve the persisted [`MessagePrefs::message_menu`]
//! list against the defaults. It is side-effect free and never renders.
//!
//! Hiding only hides: it never bypasses a gate. Each item keeps its existing gate and
//! behavior (the session renders them); [`effective_order`] returns the visible items
//! in the user's order, and the session further filters by per-item gates.

use std::collections::HashMap;

use crate::telegram::message_prefs::{MenuItemPref, MessagePrefs};

/// A user-arrangeable context-menu item. The admin/delete items are deliberately not
/// part of this enum: they are not arrangeable and always render after these items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuItemId {
    Reply,
    React,
    CopyText,
    CopyMarkdown,
    Save,
    Download,
    Pin,
    Forward,
    ForwardSaved,
    RemindMe,
    Select,
    Details,
    Translate,
    SelectText,
    ConvertChinese,
}

impl MenuItemId {
    /// All arrangeable items, in default order.
    pub const ALL: [MenuItemId; 15] = [
        MenuItemId::Reply,
        MenuItemId::React,
        MenuItemId::CopyText,
        MenuItemId::CopyMarkdown,
        MenuItemId::Save,
        MenuItemId::Download,
        MenuItemId::Pin,
        MenuItemId::Forward,
        MenuItemId::ForwardSaved,
        MenuItemId::RemindMe,
        MenuItemId::Select,
        MenuItemId::Details,
        MenuItemId::Translate,
        MenuItemId::SelectText,
        MenuItemId::ConvertChinese,
    ];

    /// The stable string id used for persistence (never changes).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            MenuItemId::Reply => "reply",
            MenuItemId::React => "react",
            MenuItemId::CopyText => "copy_text",
            MenuItemId::CopyMarkdown => "copy_markdown",
            MenuItemId::Save => "save",
            MenuItemId::Download => "download",
            MenuItemId::Pin => "pin",
            MenuItemId::Forward => "forward",
            MenuItemId::ForwardSaved => "forward_saved",
            MenuItemId::RemindMe => "remind_me",
            MenuItemId::Select => "select",
            MenuItemId::Details => "details",
            MenuItemId::Translate => "translate",
            MenuItemId::SelectText => "select_text",
            MenuItemId::ConvertChinese => "convert_chinese",
        }
    }

    /// Parse a stored item id back into an item. Unknown ids return `None`.
    #[must_use]
    pub fn from_id(s: &str) -> Option<MenuItemId> {
        Self::ALL.into_iter().find(|i| i.id() == s)
    }

    /// Human-readable label for the settings list.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            MenuItemId::Reply => "Reply",
            MenuItemId::React => "React",
            MenuItemId::CopyText => "Copy text",
            MenuItemId::CopyMarkdown => "Copy as Markdown",
            MenuItemId::Save => "Save",
            MenuItemId::Download => "Download",
            MenuItemId::Pin => "Pin...",
            MenuItemId::Forward => "Forward...",
            MenuItemId::ForwardSaved => "Forward to Saved Messages",
            MenuItemId::RemindMe => "Remind me...",
            MenuItemId::Select => "Select",
            MenuItemId::Details => "Message details",
            MenuItemId::Translate => "Translate",
            MenuItemId::SelectText => "Select text",
            MenuItemId::ConvertChinese => "Convert Chinese",
        }
    }
}

/// The default (shipped) order of the arrangeable items. Reproduces the historical
/// context-menu order exactly, with the newer `Translate` and `Select text` items
/// appended (existing persisted orders that lack them get them appended by
/// [`ordered_ids`]).
#[must_use]
pub const fn default_order() -> [MenuItemId; 15] {
    MenuItemId::ALL
}

/// The full ordered list of arrangeable items, resolved from `prefs`:
/// unknown and duplicate ids are dropped, and any item not mentioned in prefs is
/// appended in default order. Hidden items are still included here (the settings
/// list must show them); use [`effective_order`] to get only the visible ones.
#[must_use]
pub fn ordered_ids(prefs: &MessagePrefs) -> Vec<MenuItemId> {
    let mut order: Vec<MenuItemId> = Vec::new();
    let mut seen: HashMap<MenuItemId, bool> = HashMap::new();
    for pref in &prefs.message_menu {
        let Some(id) = MenuItemId::from_id(&pref.id) else {
            continue;
        };
        seen.entry(id).or_insert(pref.visible);
        if !order.contains(&id) {
            order.push(id);
        }
    }
    for id in default_order() {
        if !seen.contains_key(&id) {
            order.push(id);
        }
    }
    order
}

/// Whether `id` is currently set to be visible in `prefs`. Items not mentioned in
/// prefs default to visible.
#[must_use]
pub fn is_visible(prefs: &MessagePrefs, id: MenuItemId) -> bool {
    for pref in &prefs.message_menu {
        if MenuItemId::from_id(&pref.id) == Some(id) {
            return pref.visible;
        }
    }
    true
}

/// The arrangeable items to render, in the user's order, with hidden items removed.
/// Unknown and duplicate ids are dropped, missing ids are appended in default order
/// as visible, and the result only contains items marked visible.
#[must_use]
pub fn effective_order(prefs: &MessagePrefs) -> Vec<MenuItemId> {
    let full = ordered_ids(prefs);
    full.into_iter()
        .filter(|id| is_visible(prefs, *id))
        .collect()
}

/// Sanitize the persisted menu list in place. Idempotent.
///
/// Drops entries whose id is unknown and duplicate ids (the first occurrence wins).
/// The visibility flag is kept as-is; order is preserved. Idempotent and intended to
/// be called from [`MessagePrefs::sanitize`].
pub fn sanitize_menu(menu: &mut Vec<MenuItemPref>) {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut result: Vec<MenuItemPref> = Vec::new();
    for entry in menu.drain(..) {
        if MenuItemId::from_id(&entry.id).is_some() && seen.insert(entry.id.clone()) {
            result.push(entry);
        }
    }
    *menu = result;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::message_prefs::{MenuItemPref, MessagePrefs};

    fn prefs_with_menu(menu: Vec<MenuItemPref>) -> MessagePrefs {
        MessagePrefs {
            message_menu: menu,
            ..Default::default()
        }
    }

    #[test]
    fn default_order_reproduces_historical_menu() {
        let ids: Vec<&str> = default_order().iter().map(|i| i.id()).collect();
        assert_eq!(
            ids,
            vec![
                "reply",
                "react",
                "copy_text",
                "copy_markdown",
                "save",
                "download",
                "pin",
                "forward",
                "forward_saved",
                "remind_me",
                "select",
                "details",
                "translate",
                "select_text",
                "convert_chinese",
            ]
        );
    }

    #[test]
    fn empty_prefs_equals_default_order_and_all_visible() {
        let prefs = MessagePrefs::default();
        let eff = effective_order(&prefs);
        let expected: Vec<MenuItemId> = default_order().to_vec();
        assert_eq!(eff, expected);
        assert_eq!(ordered_ids(&prefs), expected);
    }

    #[test]
    fn hiding_an_item_removes_it_from_effective_order() {
        let prefs = prefs_with_menu(vec![MenuItemPref {
            id: "react".to_string(),
            visible: false,
        }]);
        let eff = effective_order(&prefs);
        assert!(!eff.contains(&MenuItemId::React));
        // The full order still lists it (for the settings list).
        assert!(ordered_ids(&prefs).contains(&MenuItemId::React));
        assert_eq!(eff.len(), default_order().len() - 1);
        // Other items remain in default order.
        assert_eq!(eff[0], MenuItemId::Reply);
        assert_eq!(eff[1], MenuItemId::CopyText);
    }

    #[test]
    fn reorder_places_items_in_pref_order_with_missing_appended() {
        let prefs = prefs_with_menu(vec![
            MenuItemPref {
                id: "details".to_string(),
                visible: true,
            },
            MenuItemPref {
                id: "reply".to_string(),
                visible: true,
            },
        ]);
        let eff = effective_order(&prefs);
        assert_eq!(eff[0], MenuItemId::Details);
        assert_eq!(eff[1], MenuItemId::Reply);
        // The remaining items are appended in default order.
        let rest: Vec<MenuItemId> = eff[2..].to_vec();
        assert_eq!(
            rest,
            vec![
                MenuItemId::React,
                MenuItemId::CopyText,
                MenuItemId::CopyMarkdown,
                MenuItemId::Save,
                MenuItemId::Download,
                MenuItemId::Pin,
                MenuItemId::Forward,
                MenuItemId::ForwardSaved,
                MenuItemId::RemindMe,
                MenuItemId::Select,
                MenuItemId::Translate,
                MenuItemId::SelectText,
                MenuItemId::ConvertChinese,
            ]
        );
    }

    #[test]
    fn unknown_and_duplicate_ids_are_dropped() {
        let prefs = prefs_with_menu(vec![
            MenuItemPref {
                id: "bogus".to_string(),
                visible: true,
            },
            MenuItemPref {
                id: "reply".to_string(),
                visible: true,
            },
            MenuItemPref {
                id: "reply".to_string(),
                visible: false,
            },
        ]);
        let eff = effective_order(&prefs);
        // The first "reply" visibility (true) wins; the duplicate is dropped.
        assert_eq!(eff[0], MenuItemId::Reply);
        // Every arrangeable id is present exactly once.
        assert_eq!(eff.len(), default_order().len());
    }

    #[test]
    fn sanitize_menu_drops_unknown_and_duplicates() {
        let mut menu = vec![
            MenuItemPref {
                id: "bogus".to_string(),
                visible: true,
            },
            MenuItemPref {
                id: "pin".to_string(),
                visible: false,
            },
            MenuItemPref {
                id: "pin".to_string(),
                visible: true,
            },
            MenuItemPref {
                id: "details".to_string(),
                visible: true,
            },
        ];
        sanitize_menu(&mut menu);
        assert_eq!(
            menu,
            vec![
                MenuItemPref {
                    id: "pin".to_string(),
                    visible: false,
                },
                MenuItemPref {
                    id: "details".to_string(),
                    visible: true,
                },
            ]
        );
    }

    /// A persisted order written before `translate`/`select_text`/`convert_chinese` existed
    /// must still include the new items: `ordered_ids`/`effective_order` append missing items
    /// (visible by default), so an old saved order never silently drops the new affordances.
    #[test]
    fn effective_order_includes_translate_for_old_saved_order() {
        let prefs = prefs_with_menu(vec![MenuItemPref {
            id: "reply".to_string(),
            visible: true,
        }]);
        let eff = effective_order(&prefs);
        assert!(eff.contains(&MenuItemId::Reply));
        assert!(eff.contains(&MenuItemId::Translate));
        // The new items are appended after the historical default-order items.
        assert_eq!(*eff.last().unwrap(), MenuItemId::ConvertChinese);
        assert!(ordered_ids(&prefs).contains(&MenuItemId::Translate));
        assert!(ordered_ids(&prefs).contains(&MenuItemId::SelectText));
    }

    /// A persisted order written before `select_text` existed must still include the
    /// new item: the append path adds it (visible by default), so an old saved order
    /// never silently drops the select-text affordance.
    #[test]
    fn effective_order_includes_select_text_for_old_saved_order() {
        let prefs = prefs_with_menu(vec![MenuItemPref {
            id: "reply".to_string(),
            visible: true,
        }]);
        let eff = effective_order(&prefs);
        assert!(eff.contains(&MenuItemId::SelectText));
        // The new item is appended after the historical default-order items.
        assert_eq!(*eff.last().unwrap(), MenuItemId::ConvertChinese);
        assert!(ordered_ids(&prefs).contains(&MenuItemId::SelectText));
        assert!(ordered_ids(&prefs).contains(&MenuItemId::ConvertChinese));
    }

    /// A persisted order written before `convert_chinese` existed must still include
    /// the new item: `ordered_ids`/`effective_order` append it (visible by default),
    /// so an old saved order never silently drops the conversion affordance.
    #[test]
    fn effective_order_includes_convert_chinese_for_old_saved_order() {
        let prefs = prefs_with_menu(vec![MenuItemPref {
            id: "reply".to_string(),
            visible: true,
        }]);
        let eff = effective_order(&prefs);
        assert!(eff.contains(&MenuItemId::ConvertChinese));
        // The new item is appended after the historical default-order items.
        assert_eq!(*eff.last().unwrap(), MenuItemId::ConvertChinese);
        assert!(ordered_ids(&prefs).contains(&MenuItemId::ConvertChinese));
    }
}
