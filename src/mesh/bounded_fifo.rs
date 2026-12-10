//! A map bounded by insertion order, for state that must not grow with what the network
//! sends.

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// Values by key, oldest first, no more than `CAP` of them. A key inserted again keeps
/// its place and its value.
#[derive(Debug)]
pub(crate) struct BoundedFifo<K, V, const CAP: usize> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V, const CAP: usize> Default for BoundedFifo<K, V, CAP> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, V, const CAP: usize> BoundedFifo<K, V, CAP> {
    pub(crate) fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.contains_key(key)
    }

    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.get(key)
    }

    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.get_mut(key)
    }

    /// Adds `key` as the newest with `value`, dropping the oldest past the cap; `false`,
    /// and nothing changed, when it was already held.
    pub(crate) fn insert(&mut self, key: K, value: V) -> bool {
        if self.map.contains_key(&key) {
            return false;
        }
        self.get_or_insert_with(key, || value);
        true
    }

    /// The value held for `key`; one not held is added as the newest with `value()`,
    /// dropping the oldest past the cap.
    pub(crate) fn get_or_insert_with(&mut self, key: K, value: impl FnOnce() -> V) -> &mut V {
        const { assert!(CAP > 0, "a BoundedFifo with no room grows without bound") };
        if !self.map.contains_key(&key) {
            self.order.push_back(key.clone());
            while self.order.len() > CAP {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
        self.map.entry(key).or_insert_with(value)
    }

    /// `false` when `key` was not held.
    pub(crate) fn remove<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.map.remove(key).is_none() {
            return false;
        }
        self.order
            .retain(|held| <K as Borrow<Q>>::borrow(held) != key);
        true
    }

    /// Keeps only the entries `keep` holds to, the survivors in their order.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        self.map.retain(|key, value| keep(key, value));
        let map = &self.map;
        self.order.retain(|key| map.contains_key(key));
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    /// Oldest first.
    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.order.iter()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Fifo = BoundedFifo<String, u32, 3>;

    fn keys(fifo: &Fifo) -> Vec<&str> {
        fifo.keys().map(String::as_str).collect()
    }

    fn filled(keys: &[&str]) -> Fifo {
        let mut fifo = Fifo::default();
        for (value, key) in (0..).zip(keys) {
            assert!(fifo.insert(key.to_string(), value));
        }
        fifo
    }

    #[test]
    fn the_cap_holds_and_one_past_it_drops_the_oldest_alone() {
        let mut fifo = filled(&["a", "b", "c"]);
        assert_eq!(keys(&fifo), ["a", "b", "c"]);
        assert_eq!(fifo.len(), 3);

        assert!(fifo.insert("d".to_string(), 3));
        assert_eq!(keys(&fifo), ["b", "c", "d"]);
        assert_eq!(fifo.len(), 3);
        assert!(!fifo.contains("a"));
        assert_eq!(fifo.get("b"), Some(&1));
    }

    #[test]
    fn a_key_inserted_again_keeps_its_place_and_its_value() {
        let mut fifo = filled(&["a", "b", "c"]);
        assert!(!fifo.insert("a".to_string(), 9));
        assert_eq!(fifo.get("a"), Some(&0));
        assert_eq!(*fifo.get_or_insert_with("a".to_string(), || 9), 0);
        assert_eq!(keys(&fifo), ["a", "b", "c"]);

        *fifo.get_or_insert_with("d".to_string(), || 3) += 10;
        assert_eq!(keys(&fifo), ["b", "c", "d"]);
        assert_eq!(fifo.get("d"), Some(&13));
    }

    #[test]
    fn remove_and_retain_leave_no_place_behind() {
        let mut fifo = filled(&["a", "b", "c"]);
        assert!(fifo.remove("b"));
        assert!(!fifo.remove("b"));
        assert_eq!(keys(&fifo), ["a", "c"]);
        assert!(fifo.insert("d".to_string(), 3));
        assert_eq!(keys(&fifo), ["a", "c", "d"]);

        fifo.retain(|key, _| key != "c");
        assert_eq!(keys(&fifo), ["a", "d"]);
        assert!(fifo.insert("e".to_string(), 4));
        assert!(fifo.insert("f".to_string(), 5));
        assert_eq!(keys(&fifo), ["d", "e", "f"]);
        assert_eq!(fifo.len(), 3);

        if let Some(value) = fifo.get_mut("e") {
            *value = 40;
        }
        assert_eq!(fifo.get("e"), Some(&40));

        fifo.clear();
        assert!(fifo.is_empty());
        assert_eq!(keys(&fifo), Vec::<&str>::new());
    }
}
