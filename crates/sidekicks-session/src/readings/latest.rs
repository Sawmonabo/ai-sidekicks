//! The keyed store the readings keep their latest reading and its subscribers in, in memory: a
//! reading loaded from where it was kept is held only while no published one is.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};

use sidekicks_ipc::stream::latest_value::{
    LatestValueOutlet, LatestValueOutletId, LatestValueOutlets,
};
use sidekicks_std::mutex_lock::lock;

/// The latest reading under each key and the subscribers following it. A publish replaces the
/// held reading and hands it to every subscriber, each of which keeps only the newest; a release
/// drops a key's reading and ends its subscribers' streams.
pub(crate) struct LatestReadings<Key, Reading> {
    held: Mutex<HeldReadings<Key, Reading>>,
}

// The readings held by key, each stamped so a detach from a released one never reaches the
// reading held after it under the same key.
struct HeldReadings<Key, Reading> {
    next_generation: u64,
    by_key: HashMap<Key, HeldReading<Reading>>,
}

// One key's latest reading and subscribers; kept while it holds either.
struct HeldReading<Reading> {
    generation: u64,
    latest: Option<Reading>,
    readers: LatestValueOutlets<Reading>,
}

impl<Key, Reading> Default for LatestReadings<Key, Reading> {
    fn default() -> Self {
        Self {
            held: Mutex::new(HeldReadings {
                next_generation: 0,
                by_key: HashMap::new(),
            }),
        }
    }
}

impl<Key: Copy + Eq + Hash + Send + 'static, Reading: Clone + Send + 'static>
    LatestReadings<Key, Reading>
{
    /// Holds `reading` as `key`'s latest, in place of the one held, and hands it to every
    /// subscriber of `key`; answers the reading it replaced, if any.
    pub(crate) fn publish(&self, key: Key, reading: Reading) -> Option<Reading> {
        let mut held = self.lock();
        let held_reading = held.held_reading(key);
        held_reading.readers.send(&reading);
        held_reading.latest.replace(reading)
    }

    /// Holds `reading` as `key`'s latest and hands it to every subscriber of `key`, unless `key`
    /// already holds one, which stays.
    pub(crate) fn publish_unless_held(&self, key: Key, reading: Reading) {
        let mut held = self.lock();
        let held_reading = held.held_reading(key);
        if held_reading.latest.is_none() {
            held_reading.readers.send(&reading);
            held_reading.latest = Some(reading);
        }
    }

    /// `key`'s held reading, `None` where it holds none.
    pub(crate) fn latest(&self, key: &Key) -> Option<Reading> {
        self.lock()
            .by_key
            .get(key)
            .and_then(|held_reading| held_reading.latest.clone())
    }

    /// Whether `key` holds a reading now.
    pub(crate) fn is_held(&self, key: &Key) -> bool {
        self.lock()
            .by_key
            .get(key)
            .is_some_and(|held_reading| held_reading.latest.is_some())
    }

    /// Changes `key`'s held reading in place with `change` and hands it to every subscriber of
    /// `key`; a no-op where `key` holds no reading.
    pub(crate) fn update_latest(&self, key: Key, change: impl FnOnce(&mut Reading)) {
        let mut held = self.lock();
        let Some(held_reading) = held.by_key.get_mut(&key) else {
            return;
        };
        let Some(latest) = &mut held_reading.latest else {
            return;
        };
        change(latest);
        held_reading.readers.send(latest);
    }

    /// Sends `key`'s held reading through `outlet` at once, if there is one, then each later
    /// one, until the answered detach runs or `key` is released.
    pub(crate) fn follow(
        self: &Arc<Self>,
        key: Key,
        outlet: LatestValueOutlet<Reading>,
    ) -> impl FnOnce() + Send + use<Key, Reading> {
        let (generation, id) = {
            let mut held = self.lock();
            let held_reading = held.held_reading(key);
            if let Some(latest) = &held_reading.latest {
                outlet.send(latest.clone());
            }
            (held_reading.generation, held_reading.readers.attach(outlet))
        };
        let readings = Arc::downgrade(self);
        move || {
            if let Some(readings) = readings.upgrade() {
                readings.detach(key, generation, id);
            }
        }
    }

    /// Drops `key`'s reading and its subscribers, whose streams then finish.
    pub(crate) fn release(&self, key: &Key) {
        let released = self.lock().by_key.remove(key);
        // Outside the lock: each dropped outlet wakes its feed.
        drop(released);
    }

    /// Drops the reading and subscribers of every key `is_released` picks.
    pub(crate) fn release_where(&self, is_released: impl Fn(&Key) -> bool) {
        let released: Vec<HeldReading<Reading>> = {
            let mut held = self.lock();
            let keys: Vec<Key> = held
                .by_key
                .keys()
                .copied()
                .filter(|key| is_released(key))
                .collect();
            keys.iter()
                .filter_map(|key| held.by_key.remove(key))
                .collect()
        };
        drop(released);
    }

    // Removes the subscriber `id` of `key`'s held reading stamped `generation`, and the entry
    // once it holds neither a reading nor a subscriber.
    fn detach(&self, key: Key, generation: u64, id: LatestValueOutletId) {
        let mut held = self.lock();
        let Some(held_reading) = held.by_key.get_mut(&key) else {
            return;
        };
        if held_reading.generation != generation {
            return;
        }
        held_reading.readers.detach(id);
        if held_reading.latest.is_none() && held_reading.readers.is_empty() {
            held.by_key.remove(&key);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HeldReadings<Key, Reading>> {
        // Every change keeps the held readings whole.
        lock(&self.held)
    }
}

impl<Key: Eq + Hash, Reading> HeldReadings<Key, Reading> {
    // `key`'s held reading, a new empty one stamped with the next generation when none is held.
    fn held_reading(&mut self, key: Key) -> &mut HeldReading<Reading> {
        let next_generation = &mut self.next_generation;
        self.by_key.entry(key).or_insert_with(|| {
            let generation = *next_generation;
            *next_generation += 1;
            HeldReading {
                generation,
                latest: None,
                readers: LatestValueOutlets::default(),
            }
        })
    }
}
