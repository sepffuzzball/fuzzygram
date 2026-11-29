//! A small bounded LRU cache map used to cap host-side media caches.
//!
//! The desktop slice keeps several unbounded `HashMap`s (custom-emoji textures, media
//! statuses, raster bindings, and TGS tiles) that are only ever keyed by a stable id. Left
//! alone they grow without limit as the user scrolls through chats and drawers. This type
//! bounds each of them with a least-recently-used eviction policy so memory stays flat.

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// A capacity-bounded map that evicts the least-recently-used entry on overflow.
///
/// Access policy: [`insert`](Self::insert), [`get`](Self::get) and [`get_mut`](Self::get_mut)
/// all mark the key as recently used, so a texture that is still being drawn stays protected
/// while an idle entry is the one to be evicted.
///
/// Key lookup mirrors [`HashMap`]: the accessor methods accept any borrowed key `Q` for which
/// `K: Borrow<Q>`, so a `LruMap<String, _>` can be probed with a `&str`.
///
/// The map never silently exceeds `capacity`; after every write the oldest entry is evicted
/// until the bound holds. `capacity` is clamped to at least 1 so a zero bound cannot disable
/// eviction.
pub struct LruMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K, V> LruMap<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Creates an empty map that will evict the least-recently-used entry once it holds
    /// more than `capacity` items.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Marks `key` as the most-recently-used entry, moving it to the back of the LRU order.
    fn touch<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        // Clone the owned key out of the map (if present) so the order deque holds an owned
        // key; then remove any stale occurrence and push it as most-recently-used.
        let Some(existing) = self.map.get_key_value(key).map(|(k, _)| k.clone()) else {
            return;
        };
        self.order.retain(|k| k != &existing);
        self.order.push_back(existing);
    }

    /// Evicts the least-recently-used entries while the map exceeds its capacity.
    fn evict_if_over(&mut self) {
        while self.map.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
    }

    /// Inserts a key/value pair and marks it recently used, evicting the oldest entry if the
    /// map is over its capacity. Returns the previous value for the key, if any.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let previous = self.map.insert(key.clone(), value);
        self.touch(&key);
        self.evict_if_over();
        previous
    }

    /// Returns a reference to the value for `key`, marking it as recently used.
    #[must_use]
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.map.contains_key(key) {
            self.touch(key);
        }
        self.map.get(key)
    }

    /// Returns a mutable reference to the value for `key`, marking it as recently used.
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.map.contains_key(key) {
            self.touch(key);
        }
        self.map.get_mut(key)
    }

    /// Removes a key, returning its value if it was present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let removed = self.map.remove(key);
        if removed.is_some() {
            self.order.retain(|k| k.borrow() != key);
        }
        removed
    }

    /// Whether `key` is present.
    #[must_use]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.contains_key(key)
    }

    /// Clears every entry.
    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    /// Iterates over the key/value pairs in arbitrary (map) order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.map.iter()
    }

    /// The number of entries currently held.
    #[must_use]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the map is empty.
    #[must_use]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// A bound-free `Debug` so `LruMap` can be a field of a `#[derive(Debug)]` struct
// (e.g. `ScrollMemory`) without requiring `K`/`V` themselves to be `Debug`.
impl<K, V> std::fmt::Debug for LruMap<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LruMap")
            .field("capacity", &self.capacity)
            .field("len", &self.map.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::LruMap;

    #[test]
    fn bounds_capacity_evicting_the_oldest_entry() {
        let mut map = LruMap::new(3);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        map.insert("c".to_string(), 3);
        assert_eq!(map.len(), 3);
        // One more insertion overflows and evicts the LRU entry ("a").
        map.insert("d".to_string(), 4);
        assert_eq!(map.len(), 3);
        assert!(!map.contains_key("a"), "a is oldest and must be evicted");
        assert!(map.contains_key("b"));
        assert!(map.contains_key("c"));
        assert!(map.contains_key("d"));
    }

    #[test]
    fn get_mut_refreshes_recency_so_a_touched_entry_survives_eviction() {
        let mut map = LruMap::new(3);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        map.insert("c".to_string(), 3);
        // Touch "a" (recently used), then overflow: the true LRU is now "b".
        let _ = map.get_mut("a");
        map.insert("d".to_string(), 4);
        assert_eq!(map.len(), 3);
        assert!(map.contains_key("a"), "a was touched and must survive");
        assert!(!map.contains_key("b"), "b is now the LRU entry");
        assert!(map.contains_key("c"));
        assert!(map.contains_key("d"));
    }

    #[test]
    fn get_refreshes_recency_so_a_read_entry_survives_eviction() {
        let mut map = LruMap::new(2);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        // A read protects "a" from eviction because it is marked recently used.
        let _ = map.get("a");
        map.insert("c".to_string(), 3);
        assert!(map.contains_key("a"), "get() must refresh recency");
        assert!(!map.contains_key("b"), "b is now the LRU entry");
        assert!(map.contains_key("c"));
    }

    #[test]
    fn remove_drops_the_key_and_its_order_record() {
        let mut map = LruMap::new(5);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        assert_eq!(map.remove("a"), Some(1));
        assert_eq!(map.remove("a"), None);
        // Re-inserting a removed key does not resurrect an old order record, so eviction
        // counts it exactly once.
        map.insert("a".to_string(), 10);
        map.remove("b");
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("a"), Some(&10));
    }

    #[test]
    fn replacing_an_existing_key_does_not_grow_or_evict() {
        let mut map = LruMap::new(2);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        let old = map.insert("a".to_string(), 10);
        assert_eq!(old, Some(1));
        assert_eq!(map.len(), 2, "replace must not grow the map");
        assert!(map.contains_key("a"));
        assert!(map.contains_key("b"));
    }

    #[test]
    fn capacity_is_clamped_to_at_least_one() {
        let mut map = LruMap::new(0);
        map.insert("a".to_string(), 1);
        map.insert("b".to_string(), 2);
        assert_eq!(map.len(), 1);
        assert!(!map.contains_key("a"));
        assert!(map.contains_key("b"));
    }
}
