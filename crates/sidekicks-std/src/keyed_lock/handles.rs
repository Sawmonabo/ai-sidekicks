//! The map both keyed locks keep of each key's lock: a caller takes a handle on it when it joins
//! the key's line and gives it back when its hold ends, and the entry goes once only the map's own
//! handle is left, so the map never grows with every key ever locked.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;

use crate::mutex_lock::lock;

#[derive(Default)]
struct KeyEntry<Lock> {
    lock: Arc<Lock>,
    // Allocated only for a caller observing this key without taking a handle.
    idle: Option<Arc<Notify>>,
}

/// Each key's lock, `Lock` made at a key's first caller and removed once no caller keeps it.
pub struct KeyHandles<Key, Lock> {
    // Each key's lock, held by its holders and every waiter.
    locks: Mutex<HashMap<Key, KeyEntry<Lock>>>,
    // Told each time a caller joins a key's line, so a test awaits a waiter instead of polling.
    #[cfg(any(test, feature = "test-support"))]
    line_joined: Notify,
}

impl<Key: Eq + Hash + Clone, Lock: Default> Default for KeyHandles<Key, Lock> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Key: Eq + Hash + Clone, Lock: Default> KeyHandles<Key, Lock> {
    /// A map with no key held.
    pub fn new() -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            #[cfg(any(test, feature = "test-support"))]
            line_joined: Notify::new(),
        }
    }

    /// Takes a handle on `key`'s lock, made when no one holds or waits on it.
    pub fn join(&self, key: Key) -> KeyHandle<'_, Key, Lock> {
        let handle = Arc::clone(&self.lock_map().entry(key.clone()).or_default().lock);
        #[cfg(any(test, feature = "test-support"))]
        self.line_joined.notify_waiters();
        KeyHandle {
            handles: self,
            key,
            handle: Some(handle),
        }
    }

    /// Listen for removal of this entry, or return `None` if the key is already idle.
    pub(super) fn idle_notification(&self, key: &Key) -> Option<OwnedNotified> {
        let mut locks = self.lock_map();
        let entry = locks.get_mut(key)?;
        // Creating the future under the map lock captures even a wake before its first poll.
        Some(Arc::clone(entry.idle.get_or_insert_default()).notified_owned())
    }

    /// How many handles on `key`'s lock its holders and its waiters keep, beside the map's own; 0
    /// when no one holds or waits on it.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn handle_count(&self, key: &Key) -> usize {
        self.lock_map()
            .get(key)
            .map_or(0, |entry| Arc::strong_count(&entry.lock) - 1)
    }

    /// Waits until `key`'s lock holds more handles than `handles`, as once another caller joins its
    /// line; woken by each caller that joins a line, never by a timer.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn wait_for_handles_past(&self, key: &Key, handles: usize) {
        loop {
            let joined = self.line_joined.notified();
            let mut joined = std::pin::pin!(joined);
            // Registered before the count is read, so a join after the read still wakes it.
            joined.as_mut().enable();
            if self.handle_count(key) > handles {
                return;
            }
            joined.await;
        }
    }

    /// How many keys have a lock in the map.
    #[cfg(test)]
    pub(super) fn key_count(&self) -> usize {
        self.lock_map().len()
    }

    fn lock_map(&self) -> MutexGuard<'_, HashMap<Key, KeyEntry<Lock>>> {
        // The map holds no invariant a panicking holder could break.
        lock(&self.locks)
    }
}

/// One caller's handle on a key's lock, from joining its line to the end of its hold; a hold
/// declares its guard before it, so the guard drops first.
pub struct KeyHandle<'handles, Key: Eq + Hash + Clone, Lock> {
    handles: &'handles KeyHandles<Key, Lock>,
    key: Key,
    // Taken only by the drop, which gives it back under the map's lock.
    handle: Option<Arc<Lock>>,
}

impl<Key: Eq + Hash + Clone, Lock> KeyHandle<'_, Key, Lock> {
    /// The key this handle is on.
    pub(super) fn key(&self) -> &Key {
        &self.key
    }

    /// Borrow this key's lock for no longer than the handle itself.
    pub fn lock_ref(&self) -> &Lock {
        self.handle
            .as_deref()
            .expect("the handle is kept until its drop")
    }

    /// The key's lock. Keep this handle for at least as long as the returned
    /// lock and all its guards so later callers join the same lock.
    pub fn key_lock(&self) -> Arc<Lock> {
        Arc::clone(
            self.handle
                .as_ref()
                .expect("the handle is kept until its drop"),
        )
    }
}

impl<Key: Eq + Hash + Clone, Lock> Drop for KeyHandle<'_, Key, Lock> {
    fn drop(&mut self) {
        let mut locks = lock(&self.handles.locks);
        drop(self.handle.take());
        // A waiter or a new holder keeps its own handle, taken under the map's lock.
        if locks
            .get(&self.key)
            .is_some_and(|entry| Arc::strong_count(&entry.lock) == 1)
        {
            let idle = locks.remove(&self.key).and_then(|entry| entry.idle);
            drop(locks);
            if let Some(idle) = idle {
                idle.notify_waiters();
            }
        }
    }
}
