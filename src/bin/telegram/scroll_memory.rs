//! Per-chat scroll positions remembered for this run.
//!
//! Memory-only: this module deliberately does not persist anything. It remembers
//! scroll anchor state in a capacity-bounded LRU cache so that a long scrolling
//! session cannot grow without limit. Entries are keyed by `(slot, chat_id)` so
//! multiple accounts never collide, and no wall-clock time is consulted — LRU
//! order is maintained purely by the order of operations.
use super::lru_map::LruMap;
/// Maximum number of remembered scroll positions across all slots.
// unwired API; exercised by unit tests.
pub const MAX_SCROLL_ENTRIES: usize = 500;
/// A remembered scroll anchor for one chat.
// unwired API; exercised by unit tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollPos {
    /// The message id to anchor on, if any. `None` means "no anchor" (e.g. a
    /// bottom-anchored position).
    pub anchor_message_id: Option<i64>,
    /// The vertical pixel offset from the anchor.
    pub offset_y: f32,
    /// Whether the view was at the very bottom of the chat.
    pub at_bottom: bool,
}
/// A run-scoped LRU memory of scroll positions keyed by `(slot, chat_id)`.
///
/// Bounded by [`MAX_SCROLL_ENTRIES`]; the least-recently-used entry is evicted
/// first. `remember`/`recall`/`forget_chat`/`clear_slot` are the whole surface.
// unwired API; exercised by unit tests.
pub struct ScrollMemory {
    entries: LruMap<(String, i64), ScrollPos>,
}
impl std::fmt::Debug for ScrollMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrollMemory")
            .field("len", &self.len())
            .finish()
    }
}
impl Default for ScrollMemory {
    fn default() -> Self {
        Self::new()
    }
}
// unwired API; exercised by unit tests.
impl ScrollMemory {
    /// Build an empty, capacity-bounded memory.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: LruMap::new(MAX_SCROLL_ENTRIES),
        }
    }
    /// Record `pos` for a chat, marking it as recently used.
    pub fn remember(&mut self, slot: &str, chat_id: i64, pos: ScrollPos) {
        self.entries.insert((slot.to_string(), chat_id), pos);
    }
    /// Recall the remembered position for a chat, marking it as recently used.
    ///
    /// A recalled entry is protected from eviction, so the chat the user most
    /// recently looked at is the last to be dropped.
    #[must_use]
    pub fn recall(&mut self, slot: &str, chat_id: i64) -> Option<ScrollPos> {
        self.entries.get(&(slot.to_string(), chat_id)).copied()
    }
    /// Forget a single chat's remembered position.
    #[cfg(test)]
    pub fn forget_chat(&mut self, slot: &str, chat_id: i64) {
        self.entries.remove(&(slot.to_string(), chat_id));
    }
    /// Forget every remembered position for a whole slot (e.g. on account
    /// switch or logout).
    #[cfg(test)]
    pub fn clear_slot(&mut self, slot: &str) {
        let keys: Vec<(String, i64)> = self
            .entries
            .iter()
            .filter(|(k, _)| k.0 == slot)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.entries.remove(&key);
        }
    }
    /// The number of remembered entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// Whether nothing is remembered.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn pos() -> ScrollPos {
        ScrollPos {
            anchor_message_id: Some(1),
            offset_y: 0.0,
            at_bottom: false,
        }
    }
    #[test]
    fn remember_and_recall_round_trip() {
        let mut mem = ScrollMemory::new();
        let p = ScrollPos {
            anchor_message_id: Some(77),
            offset_y: 12.5,
            at_bottom: true,
        };
        mem.remember("a", 10, p);
        assert_eq!(mem.recall("a", 10), Some(p));
        assert_eq!(mem.recall("a", 11), None);
    }
    #[test]
    fn forgot_chat_removes_entry() {
        let mut mem = ScrollMemory::new();
        mem.remember("a", 10, pos());
        assert_eq!(mem.len(), 1);
        mem.forget_chat("a", 10);
        assert!(mem.is_empty());
    }
    #[test]
    fn lru_evicts_oldest_and_recall_protects() {
        let mut mem = ScrollMemory::new();
        // Fill to capacity.
        let cap = MAX_SCROLL_ENTRIES;
        for i in 0..cap {
            mem.remember("s", i as i64, pos());
        }
        assert_eq!(mem.len(), cap);
        // One more insert evicts the oldest entry ("s",0).
        mem.remember("s", cap as i64, pos());
        assert_eq!(mem.len(), cap);
        assert_eq!(mem.recall("s", 0), None, "oldest must be evicted");
        assert!(mem.recall("s", 1).is_some());
        // Now protect the oldest remaining by touching it, then overflow: the
        // entry touched survives.
        let mut mem = ScrollMemory::new();
        for i in 0..cap {
            mem.remember("s", i as i64, pos());
        }
        let _ = mem.recall("s", 0); // touch
        mem.remember("s", cap as i64, pos());
        assert!(mem.recall("s", 0).is_some(), "touched entry must survive");
        assert_eq!(mem.recall("s", 1), None, "untouched LRU is evicted");
    }
    #[test]
    fn slots_are_isolated_and_clear_slot_only_affects_one() {
        let mut mem = ScrollMemory::new();
        mem.remember("a", 10, pos());
        mem.remember("b", 10, pos());
        mem.remember("a", 11, pos());
        // Same chat id in two slots stays independent.
        assert!(mem.recall("a", 10).is_some());
        assert!(mem.recall("b", 10).is_some());
        mem.clear_slot("a");
        assert!(mem.recall("a", 10).is_none());
        assert!(mem.recall("a", 11).is_none());
        assert!(mem.recall("b", 10).is_some());
        assert_eq!(mem.len(), 1);
    }
    #[test]
    fn default_is_empty() {
        let mem = ScrollMemory::default();
        assert!(mem.is_empty());
    }
}
