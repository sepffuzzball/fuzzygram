//! Local-only chat pins and hidden chats per account.
//!
//! These are deliberately **local**: they are never sent to Telegram, only used
//! to reorder the server-provided chat list on this install. Pins are ordered
//! (newest last) and capped at [`MAX_LOCAL_PINS`]; hidden chats are a bounded set
//! capped at [`MAX_HIDDEN_CHATS`]. Hiding a chat also un-pins it.
//!
//! Persistence is strict and fail-closed:
//! * [`LocalChats`] uses `#[serde(deny_unknown_fields)]` so an incompatible file
//!   is rejected rather than silently dropping data.
//! * [`LocalChatsStore::load`] never fails: a missing, unreadable or corrupt file
//!   yields an empty store plus a user-safe error string (which never contains a
//!   path).
//! * [`LocalChatsStore::save`] writes atomically through a same-directory
//!   temporary file (mode `0600` on Unix) and then renames over the target, so a
//!   crash can never leave a half-written file.
//!
//! No paths are logged; no `Instant::now` is used.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Read, Write};
use std::path::Path;
/// Maximum number of locally pinned chats per account.
// unwired API; exercised by unit tests.
pub const MAX_LOCAL_PINS: usize = 200;
/// Maximum number of hidden chats per account.
// unwired API; exercised by unit tests.
pub const MAX_HIDDEN_CHATS: usize = 2000;
/// Hard cap on bytes read from the local-chats file (fail closed beyond it).
pub const MAX_LOCAL_CHATS_BYTES: u64 = 4 * 1024 * 1024;
/// Hard cap on the number of account slots stored (oldest-by-key dropped beyond it).
pub const MAX_LOCAL_CHATS_SLOTS: usize = 64;
/// Per-account local chat state: an ordered pin list and a hidden set.
///
/// `hidden` is a set (no user order is meaningful); `pinned` is an ordered list —
/// the first entry is pinned at the very top.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalChats {
    /// Locally pinned chat ids, most-first. Capped at [`MAX_LOCAL_PINS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pinned: Vec<i64>,
    /// Hidden chat ids (excluded from the normal list, not deleted).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    hidden: BTreeSet<i64>,
}
// unwired API; exercised by unit tests.
impl LocalChats {
    /// Pin a chat (appended last, so the most recent pin is at the bottom of the
    /// pin block). No-op if already pinned. On overflow the oldest pin (front)
    /// is dropped to respect [`MAX_LOCAL_PINS`].
    pub fn pin(&mut self, chat_id: i64) {
        if !self.pinned.contains(&chat_id) {
            self.pinned.push(chat_id);
        }
        self.trim_pins();
    }
    /// Unpin a chat. No-op if not pinned.
    pub fn unpin(&mut self, chat_id: i64) {
        self.pinned.retain(|&c| c != chat_id);
    }
    /// Move a pinned chat one slot up (`up == true`) or down (`up == false`)
    /// within the pin order. No-op if the chat is not pinned or already at the
    /// boundary.
    pub fn move_pin(&mut self, chat_id: i64, up: bool) {
        let Some(at) = self.pinned.iter().position(|&c| c == chat_id) else {
            return;
        };
        let to = if up {
            at.saturating_sub(1)
        } else {
            (at + 1).min(self.pinned.len() - 1)
        };
        if to != at {
            self.pinned.swap(at, to);
        }
    }
    /// Whether a chat is locally pinned.
    #[must_use]
    pub fn is_pinned(&self, chat_id: i64) -> bool {
        self.pinned.contains(&chat_id)
    }
    /// Hide a chat. Hiding always un-pins the chat, and the hidden set is capped
    /// at [`MAX_HIDDEN_CHATS`] (the smallest ids are dropped first on overflow).
    pub fn hide(&mut self, chat_id: i64) {
        self.unpin(chat_id);
        self.hidden.insert(chat_id);
        self.trim_hidden();
    }
    /// Un-hide a chat. No-op if not hidden.
    pub fn unhide(&mut self, chat_id: i64) {
        self.hidden.remove(&chat_id);
    }
    /// Whether a chat is hidden.
    #[must_use]
    pub fn is_hidden(&self, chat_id: i64) -> bool {
        self.hidden.contains(&chat_id)
    }
    /// The number of locally pinned chats.
    #[must_use]
    pub fn pinned_len(&self) -> usize {
        self.pinned.len()
    }
    /// The pinned chat ids, most-first (read-only accessor for UI views).
    #[must_use]
    pub fn pinned_ids(&self) -> &[i64] {
        &self.pinned
    }
    /// The hidden chat ids (read-only accessor for unread/view aggregation).
    #[must_use]
    pub fn hidden_ids(&self) -> &BTreeSet<i64> {
        &self.hidden
    }
    /// The number of hidden chats.
    #[must_use]
    pub fn hidden_len(&self) -> usize {
        self.hidden.len()
    }
    /// Project the server-provided (sorted) chat list through the local overrides:
    /// local pins first (in pin order, only those still present and not hidden),
    /// then the remaining chats in server order with hidden chats dropped.
    #[must_use]
    pub fn apply(&self, sorted: &[i64]) -> Vec<i64> {
        let present: HashSet<i64> = sorted.iter().copied().collect();
        let mut out = Vec::with_capacity(sorted.len());
        let mut emitted: HashSet<i64> = HashSet::new();
        for &pin in &self.pinned {
            if present.contains(&pin) && !self.hidden.contains(&pin) && emitted.insert(pin) {
                out.push(pin);
            }
        }
        for &chat in sorted {
            if emitted.contains(&chat) || self.hidden.contains(&chat) {
                continue;
            }
            emitted.insert(chat);
            out.push(chat);
        }
        out
    }
    /// The hidden chats that still exist in `sorted`, listed in the order they
    /// appear (a view for the "hidden chats" surface).
    #[must_use]
    pub fn hidden_view(&self, sorted: &[i64]) -> Vec<i64> {
        sorted
            .iter()
            .copied()
            .filter(|c| self.hidden.contains(c))
            .collect()
    }
    fn trim_pins(&mut self) {
        let over = self.pinned.len().saturating_sub(MAX_LOCAL_PINS);
        if over > 0 {
            self.pinned.drain(0..over);
        }
    }
    fn trim_hidden(&mut self) {
        if self.hidden.len() > MAX_HIDDEN_CHATS {
            let drop: Vec<i64> = self
                .hidden
                .iter()
                .take(self.hidden.len() - MAX_HIDDEN_CHATS)
                .copied()
                .collect();
            for c in drop {
                self.hidden.remove(&c);
            }
        }
    }
    /// Enforce the per-slot caps after deserialization, so a hand-edited or oversized
    /// file can never leave a slot above [`MAX_LOCAL_PINS`] / [`MAX_HIDDEN_CHATS`].
    fn sanitize(&mut self) {
        self.trim_pins();
        self.trim_hidden();
    }
}
/// A per-file store of per-account [`LocalChats`], keyed by an account slot
/// string. Serializes as a JSON object mapping slot -> `LocalChats`.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalChatsStore {
    accounts: BTreeMap<String, LocalChats>,
}
// unwired API; exercised by unit tests.
impl LocalChatsStore {
    /// Load from `path`, failing closed: any problem yields an empty store and a
    /// user-safe error string (no path, no secret) instead of an `Err`.
    ///
    /// Reading is bounded to [`MAX_LOCAL_CHATS_BYTES`] (a hostile/oversized file is
    /// never read in full); per-slot caps are re-enforced after deserialization, and
    /// the store is capped at [`MAX_LOCAL_CHATS_SLOTS`] slots.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        let mut bytes = Vec::new();
        let read = std::fs::File::open(path)
            .and_then(|f| f.take(MAX_LOCAL_CHATS_BYTES).read_to_end(&mut bytes));
        match read {
            Ok(_) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(mut store) => {
                    store.sanitize();
                    (store, None)
                }
                Err(_) => (
                    Self::default(),
                    Some("local chats file is not valid".to_string()),
                ),
            },
            Err(_) => (
                Self::default(),
                Some("local chats data unavailable".to_string()),
            ),
        }
    }
    /// Enforce the store-level caps (slot count and per-slot pin/hidden caps).
    fn sanitize(&mut self) {
        if self.accounts.len() > MAX_LOCAL_CHATS_SLOTS {
            let keep: Vec<String> = self
                .accounts
                .keys()
                .take(MAX_LOCAL_CHATS_SLOTS)
                .cloned()
                .collect();
            self.accounts.retain(|k, _| keep.contains(k));
        }
        for local in self.accounts.values_mut() {
            local.sanitize();
        }
    }
    /// Save to `path` atomically. The error string never includes a path.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let bytes =
            serde_json::to_vec(self).map_err(|_| "local chats could not be encoded".to_string())?;
        atomic_write(path, &bytes).map_err(|_| "local chats could not be saved".to_string())
    }
    /// The [`LocalChats`] for `slot`, creating an empty default if absent; a
    /// handle the host mutates in place.
    pub fn slot_mut(&mut self, slot: &str) -> &mut LocalChats {
        self.accounts.entry(slot.to_string()).or_default()
    }
    /// Borrow the [`LocalChats`] for `slot`, if present.
    #[must_use]
    pub fn slot(&self, slot: &str) -> Option<&LocalChats> {
        self.accounts.get(slot)
    }
    /// Remove and return the state for `slot`, if present.
    #[cfg(test)]
    pub fn remove_slot(&mut self, slot: &str) -> Option<LocalChats> {
        self.accounts.remove(slot)
    }
    /// Iterate over `(slot, LocalChats)` pairs.
    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (&str, &LocalChats)> {
        self.accounts.iter().map(|(k, v)| (k.as_str(), v))
    }
    /// The number of slots.
    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.accounts.len()
    }
    /// Whether no slot is present.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }
}
impl Serialize for LocalChatsStore {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.accounts.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for LocalChatsStore {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            accounts: BTreeMap::deserialize(deserializer)?,
        })
    }
}
/// Write `bytes` to `path` atomically via a same-directory temp file (mode `0600`
/// on Unix), `sync_all`, then rename over the target.
fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".fuzzygram-local-chats-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn busy() -> LocalChats {
        LocalChats::default()
    }
    #[test]
    fn pin_and_unpin_ordering_and_duplicate_guard() {
        let mut lc = busy();
        lc.pin(5);
        lc.pin(6);
        lc.pin(5); // duplicate no-op
        assert_eq!(lc.pinned, vec![5, 6]);
        assert!(lc.is_pinned(5));
        lc.unpin(5);
        assert_eq!(lc.pinned, vec![6]);
        assert!(!lc.is_pinned(5));
    }
    #[test]
    fn move_pin_up_down_and_boundaries() {
        let mut lc = busy();
        for c in [1, 2, 3] {
            lc.pin(c);
        }
        lc.move_pin(2, true);
        assert_eq!(lc.pinned, vec![2, 1, 3]);
        lc.move_pin(2, false);
        assert_eq!(lc.pinned, vec![1, 2, 3]);
        lc.move_pin(1, true); // already top
        assert_eq!(lc.pinned, vec![1, 2, 3]);
        lc.move_pin(3, false); // already bottom
        assert_eq!(lc.pinned, vec![1, 2, 3]);
        lc.move_pin(999, true); // not pinned
        assert_eq!(lc.pinned, vec![1, 2, 3]);
    }
    #[test]
    fn pin_cap_drops_oldest() {
        let mut lc = busy();
        for c in 0..(MAX_LOCAL_PINS + 5) {
            lc.pin(c as i64);
        }
        assert_eq!(lc.pinned_len(), MAX_LOCAL_PINS);
        assert!(!lc.is_pinned(0), "oldest pin must have been dropped");
        assert!(lc.is_pinned((MAX_LOCAL_PINS + 4) as i64));
    }
    #[test]
    fn hide_unpins_and_hidden_caps() {
        let mut lc = busy();
        lc.pin(7);
        lc.hide(7);
        assert!(!lc.is_pinned(7), "hiding must unpin");
        assert!(lc.is_hidden(7));
        lc.unhide(7);
        assert!(!lc.is_hidden(7));
        let mut lc = busy();
        for c in 0..(MAX_HIDDEN_CHATS + 3) {
            lc.hide(c as i64);
        }
        assert_eq!(lc.hidden_len(), MAX_HIDDEN_CHATS);
        assert!(!lc.is_hidden(0), "smallest hidden ids dropped first");
        assert!(lc.is_hidden((MAX_HIDDEN_CHATS + 2) as i64));
    }
    #[test]
    fn apply_orders_pins_first_drops_hidden_and_preserves_others() {
        let mut lc = busy();
        lc.pin(50);
        lc.pin(60);
        lc.hide(30);
        let sorted = vec![10, 20, 30, 40, 50, 60, 70];
        let out = lc.apply(&sorted);
        assert_eq!(out, vec![50, 60, 10, 20, 40, 70]);
    }
    #[test]
    fn apply_only_keeps_pins_present_in_server_list() {
        let mut lc = busy();
        lc.pin(999); // not present
        lc.pin(50);
        let out = lc.apply(&[10, 50]);
        assert_eq!(out, vec![50, 10]);
    }
    #[test]
    fn hidden_view_lists_present_hidden_in_order() {
        let mut lc = busy();
        lc.hide(30);
        lc.hide(10);
        let out = lc.hidden_view(&[10, 20, 30]);
        assert_eq!(out, vec![10, 30]); // in the order they appear in `sorted`
        assert_eq!(lc.hidden_view(&[20]), Vec::<i64>::new());
    }
    #[test]
    fn store_round_trip_through_atomic_save_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        let mut store = LocalChatsStore::default();
        store.slot_mut("slot0").pin(7);
        store.slot_mut("slot0").hide(9);
        store.slot_mut("slot1").pin(42);
        store.save(&path).expect("save succeeds");
        let (loaded, err) = LocalChatsStore::load(&path);
        assert_eq!(err, None);
        assert_eq!(loaded, store);
    }
    #[test]
    fn store_load_corrupt_file_returns_empty_with_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let (store, err) = LocalChatsStore::load(&path);
        assert!(store.is_empty());
        let err = err.expect("a corrupt file yields an error");
        assert!(!err.is_empty());
        assert!(
            !err.contains(path.to_str().unwrap()),
            "error must not leak the file path: {err}"
        );
    }
    #[test]
    fn store_load_missing_file_returns_empty_with_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, err) = LocalChatsStore::load(&dir.path().join("nope.json"));
        assert!(store.is_empty());
        assert!(err.is_some());
    }
    #[test]
    fn store_accessors_slot_iter_len_remove() {
        let mut store = LocalChatsStore::default();
        store.slot_mut("s0").pin(1);
        store.slot_mut("s0").hide(2);
        assert!(store.slot("s0").is_some());
        assert_eq!(store.len(), 1);
        let pairs: Vec<(&str, bool)> = store.iter().map(|(k, v)| (k, v.is_hidden(2))).collect();
        assert_eq!(pairs, vec![("s0", true)]);
        let removed = store.remove_slot("s0");
        assert_eq!(removed.map(|lc| lc.pinned_len()), Some(1));
        assert!(store.slot("s0").is_none());
        assert!(store.is_empty());
    }
    #[test]
    fn local_chats_rejects_unknown_fields() {
        let json = r#"{"pinned":[1,2],"bogus":true}"#;
        assert!(serde_json::from_str::<LocalChats>(json).is_err());
        let ok = r#"{"pinned":[1,2],"hidden":[3]}"#;
        assert!(serde_json::from_str::<LocalChats>(ok).is_ok());
    }
    #[test]
    fn atomic_write_uses_0600_on_unix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        LocalChatsStore::default().save(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
    #[test]
    fn store_load_oversized_file_is_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        let mut store = LocalChatsStore::default();
        store.slot_mut("slot0").pin(7);
        store.slot_mut("slot0").hide(9);
        let mut bytes = serde_json::to_vec(&store).unwrap();
        // Pad past the 4 MiB read cap with trailing whitespace (valid JSON). The bounded
        // read must still load the config rather than rejecting or OOM-ing on size.
        let target = (MAX_LOCAL_CHATS_BYTES as usize) + (1024 * 1024);
        bytes.resize(target, b' ');
        std::fs::write(&path, &bytes).unwrap();
        let (loaded, err) = LocalChatsStore::load(&path);
        assert_eq!(err, None);
        let lc = loaded.slot("slot0").expect("slot0 present");
        assert!(lc.is_pinned(7));
        assert!(lc.is_hidden(9));
    }
    #[test]
    fn store_load_caps_slots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        let mut store = LocalChatsStore::default();
        for i in 0..(MAX_LOCAL_CHATS_SLOTS + 8) {
            store.slot_mut(&format!("slot{i:02}")).pin(i as i64);
        }
        store.save(&path).unwrap();
        let (loaded, err) = LocalChatsStore::load(&path);
        assert_eq!(err, None);
        assert_eq!(loaded.len(), MAX_LOCAL_CHATS_SLOTS);
        // Fixed-width padded keys order lexicographically by numeric value, so the
        // first 64 slots are kept and the overflowing ones are dropped.
        assert!(loaded.slot("slot00").is_some());
        assert!(
            loaded
                .slot(&format!("slot{:02}", MAX_LOCAL_CHATS_SLOTS))
                .is_none()
        );
    }
    #[test]
    fn store_load_truncates_per_slot_caps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("local.json");
        let value = serde_json::json!({
            "slot0": {
                "pinned": (0..(MAX_LOCAL_PINS + 10)).map(|i| i as i64).collect::<Vec<_>>(),
                "hidden": (0..(MAX_HIDDEN_CHATS + 7)).map(|i| i as i64).collect::<Vec<_>>(),
            }
        });
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let (loaded, err) = LocalChatsStore::load(&path);
        assert_eq!(err, None);
        let lc = loaded.slot("slot0").expect("slot0 present");
        assert_eq!(lc.pinned_len(), MAX_LOCAL_PINS);
        assert_eq!(lc.hidden_len(), MAX_HIDDEN_CHATS);
    }
}
