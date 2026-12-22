//! What has to stay in order, in lanes: everything of one chat is worked off one after the
//! other, by one task, and a slow chat holds up nobody but itself.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

pub(crate) struct Lanes<T> {
    /// A lane is here while somebody works on it.
    waiting: Mutex<HashMap<String, VecDeque<T>>>,
}

impl<T> Default for Lanes<T> {
    fn default() -> Self {
        Lanes { waiting: Mutex::default() }
    }
}

impl<T> Lanes<T> {
    fn lanes(&self) -> MutexGuard<'_, HashMap<String, VecDeque<T>>> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Put `item` in the lane `key`. When nobody works on that lane the caller gets it back,
    /// and works on it and then on what [`next`](Self::next) returns, until that is `None`.
    #[must_use]
    pub fn enter(&self, key: &str, item: T) -> Option<T> {
        let mut lanes = self.lanes();
        match lanes.get_mut(key) {
            Some(waiting) => {
                waiting.push_back(item);
                None
            }
            None => {
                lanes.insert(key.to_string(), VecDeque::new());
                Some(item)
            }
        }
    }

    /// Work on a lane without an item of its own. False when somebody does already.
    #[must_use]
    pub fn occupy(&self, key: &str) -> bool {
        let mut lanes = self.lanes();
        let free = !lanes.contains_key(key);
        if free {
            lanes.insert(key.to_string(), VecDeque::new());
        }
        free
    }

    /// The next item of a lane; `None` ends the work on it.
    pub fn next(&self, key: &str) -> Option<T> {
        let mut lanes = self.lanes();
        let next = lanes.get_mut(key)?.pop_front();
        if next.is_none() {
            lanes.remove(key);
        }
        next
    }

    /// Whether somebody works on this lane.
    pub fn active(&self, key: &str) -> bool {
        self.lanes().contains_key(key)
    }

    /// Give an item back that was taken and not worked on.
    pub fn put_back(&self, key: &str, item: T) {
        self.lanes().entry(key.to_string()).or_default().push_front(item);
    }

    /// Take everything that waits. Of one lane it comes in order.
    pub fn take_all(&self) -> Vec<T> {
        self.lanes().values_mut().flat_map(std::mem::take).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_worker_per_lane_and_everything_in_order() {
        let lanes = Lanes::default();
        assert_eq!(lanes.enter("a", 1), Some(1), "the first one is worked on by who brought it");
        assert_eq!(lanes.enter("a", 2), None);
        assert_eq!(lanes.enter("a", 3), None);
        assert_eq!(lanes.enter("b", 9), Some(9), "another lane has its own worker");
        assert!(!lanes.occupy("a"));
        assert_eq!((lanes.next("a"), lanes.next("a"), lanes.next("a")), (Some(2), Some(3), None));
        assert!(!lanes.active("a") && lanes.active("b"));
        assert!(lanes.occupy("a"), "free again");
        assert_eq!(lanes.enter("a", 5), None);
        lanes.put_back("a", 4);
        assert_eq!(lanes.take_all(), vec![4, 5]);
        assert_eq!(lanes.next("a"), None);
    }
}
