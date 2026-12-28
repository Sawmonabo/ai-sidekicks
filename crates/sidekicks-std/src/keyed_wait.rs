//! A wait per key, armed before the action whose result settles it, so a result that lands while
//! the action runs still finds its waiter.
//!
//! - A key holds any number of waiters; a settlement reaches every waiter of its key, or of every
//!   key a predicate picks, and takes them out.
//! - A wait dropped before it settles withdraws itself alone and settles no one.
//!   An exclusive waiter can leave its key reserved for a pending settlement.
//! - The map's lock is held only while the map changes, never across an await or a send, so a
//!   settler on another task never waits on a waiter.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use futures::stream::{self, BoxStream, StreamExt as _};
use tokio::sync::oneshot;

use crate::mutex_lock::lock;

/// Each key's waiters by their id, and the id the next waiter takes.
struct ArmedWaits<Key, Settlement, Context> {
    /// Each key's waiters and any context reserved until settlement.
    by_key: HashMap<Key, Waiters<Settlement, Context>>,
    /// The id the next armed waiter takes.
    next_waiter_id: u64,
}

struct Waiters<Settlement, Context> {
    context: Context,
    senders: HashMap<u64, oneshot::Sender<Settlement>>,
}

/// Why an exclusive waiter cannot take a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitInUse {
    /// Another waiter holds the key.
    Armed,
    /// An existing settlement must finish before the key can be used again.
    Settling,
}

/// The armed waits on keys of one kind; clones share the same waits.
pub struct KeyedWaits<Key, Settlement, Context = ()> {
    /// The waits every clone shares. No holder panics while it changes the map, so a poisoned
    /// lock still holds whole waits.
    waits: Arc<Mutex<ArmedWaits<Key, Settlement, Context>>>,
}

/// One armed wait. Dropping it before it settles withdraws it without settling any other waiter,
/// so a caller drops it when the action failed or answered first, and awaits [`Self::settled`]
/// otherwise.
#[must_use = "dropping the wait withdraws it"]
pub struct ArmedWait<Key: Eq + Hash, Settlement, Context = ()> {
    /// The waits this one is registered in.
    waits: Arc<Mutex<ArmedWaits<Key, Settlement, Context>>>,
    /// The key the wait was armed on.
    key: Key,
    /// This waiter's id among the key's waiters.
    waiter_id: u64,
    // Only a synchronously recognized settlement may outlive an exclusive waiter.
    retain_until_settled: fn(&Context) -> bool,
    /// Where the settlement arrives; taken once the wait is awaited.
    receiver: Option<oneshot::Receiver<Settlement>>,
}

impl<Key, Settlement, Context> Clone for KeyedWaits<Key, Settlement, Context> {
    fn clone(&self) -> Self {
        Self {
            waits: Arc::clone(&self.waits),
        }
    }
}

impl<Key, Settlement, Context> Default for KeyedWaits<Key, Settlement, Context> {
    fn default() -> Self {
        Self {
            waits: Arc::new(Mutex::new(ArmedWaits {
                by_key: HashMap::new(),
                next_waiter_id: 0,
            })),
        }
    }
}

impl<Key: Eq + Hash + Clone + Send + 'static> KeyedWaits<Key, ()> {
    /// Follow changes to one key. Arm before the first read and before every later read.
    /// Changes while a wake is pending coalesce into the snapshot taken after that wake.
    pub fn follow(&self, key: Key) -> BoxStream<'static, ()> {
        let waits = self.clone();
        let first = waits.arm(key.clone());
        stream::unfold((waits, first, key), |(waits, pending, key)| async move {
            pending.settled().await;
            let next = waits.arm(key.clone());
            Some(((), (waits, next, key)))
        })
        .boxed()
    }
}

impl<Key: Eq + Hash + Clone, Settlement: Clone> KeyedWaits<Key, Settlement> {
    /// Arms a wait on `key`. Arm before the action whose result settles it: a settlement sent
    /// before the wait is armed finds no waiter.
    pub fn arm(&self, key: Key) -> ArmedWait<Key, Settlement> {
        self.arm_held(&mut lock(&self.waits), key, (), |()| false)
    }
}

impl<Key: Eq + Hash + Clone, Settlement: Clone, Context> KeyedWaits<Key, Settlement, Context> {
    /// Attach context for the settler under the same lock that admits the first waiter.
    /// A later waiter cannot replace that context. If the waiter drops,
    /// `retain_until_settled` may reserve the key until an explicit settlement.
    /// It runs under the map lock and must not block or enter the waits.
    pub fn arm_unless_armed(
        &self,
        key: Key,
        context: Context,
        retain_until_settled: fn(&Context) -> bool,
    ) -> Result<ArmedWait<Key, Settlement, Context>, WaitInUse> {
        let mut waits = lock(&self.waits);
        if let Some(previous) = waits.by_key.get(&key) {
            return Err(if retain_until_settled(&previous.context) {
                WaitInUse::Settling
            } else {
                WaitInUse::Armed
            });
        }
        Ok(self.arm_held(&mut waits, key, context, retain_until_settled))
    }

    /// Snapshot the context of the current wait without holding the map lock for delivery.
    pub fn context(&self, key: &Key) -> Option<Context>
    where
        Context: Clone,
    {
        lock(&self.waits)
            .by_key
            .get(key)
            .map(|waiters| waiters.context.clone())
    }

    // Arms a wait on `key` in `waits`, the map's lock held by the caller.
    fn arm_held(
        &self,
        waits: &mut ArmedWaits<Key, Settlement, Context>,
        key: Key,
        context: Context,
        retain_until_settled: fn(&Context) -> bool,
    ) -> ArmedWait<Key, Settlement, Context> {
        let (sender, receiver) = oneshot::channel();
        let waiter_id = waits.next_waiter_id;
        waits.next_waiter_id += 1;
        waits
            .by_key
            .entry(key.clone())
            .or_insert_with(|| Waiters {
                context,
                senders: HashMap::new(),
            })
            .senders
            .insert(waiter_id, sender);
        ArmedWait {
            waits: Arc::clone(&self.waits),
            key,
            waiter_id,
            retain_until_settled,
            receiver: Some(receiver),
        }
    }

    /// Settles every waiter on `key` with `settlement`; a no-op with none armed.
    pub fn settle_all<Lookup>(&self, key: &Lookup, settlement: Settlement)
    where
        Key: Borrow<Lookup>,
        Lookup: Eq + Hash + ?Sized,
    {
        let waiters = lock(&self.waits).by_key.remove(key);
        send_to_each(
            waiters
                .into_iter()
                .flat_map(|waiters| waiters.senders.into_values()),
            &settlement,
        );
    }

    /// Settles every waiter on each key `is_settled` picks with `settlement`; a no-op with none.
    pub fn settle_where(&self, mut is_settled: impl FnMut(&Key) -> bool, settlement: Settlement) {
        let mut waits = lock(&self.waits);
        let settled_keys: Vec<Key> = waits
            .by_key
            .keys()
            .filter(|key| is_settled(*key))
            .cloned()
            .collect();
        let waiters: Vec<_> = settled_keys
            .iter()
            .filter_map(|key| waits.by_key.remove(key))
            .flat_map(|waiters| waiters.senders.into_values())
            .collect();
        drop(waits);
        send_to_each(waiters, &settlement);
    }

    /// Whether `key` is awaiting settlement, including a reserved key.
    pub fn is_armed<Lookup>(&self, key: &Lookup) -> bool
    where
        Key: Borrow<Lookup>,
        Lookup: Eq + Hash + ?Sized,
    {
        lock(&self.waits).by_key.contains_key(key)
    }
}

impl<Key: Eq + Hash, Settlement, Context> ArmedWait<Key, Settlement, Context> {
    /// Waits for the wait's settlement. Dropping the future before it ends withdraws the wait.
    pub async fn settled(mut self) -> Settlement {
        let receiver = self
            .receiver
            .take()
            .expect("the receiver is taken only here, which consumes the wait");
        receiver.await.expect(
            "a registration's sender is dropped only after it sends or when this waiter withdraws",
        )
    }
}

impl<Key: Eq + Hash, Settlement, Context> Drop for ArmedWait<Key, Settlement, Context> {
    fn drop(&mut self) {
        let mut waits = lock(&self.waits);
        if let Some(waiters) = waits.by_key.get_mut(&self.key) {
            waiters.senders.remove(&self.waiter_id);
            if waiters.senders.is_empty() && !(self.retain_until_settled)(&waiters.context) {
                waits.by_key.remove(&self.key);
            }
        }
    }
}

// Sends `settlement` to each of `waiters`, the map's lock already released.
fn send_to_each<Settlement: Clone>(
    waiters: impl IntoIterator<Item = oneshot::Sender<Settlement>>,
    settlement: &Settlement,
) {
    for sender in waiters {
        // A send fails only for a waiter dropping at this moment, which has withdrawn.
        let _withdrawn = sender.send(settlement.clone());
    }
}

#[cfg(test)]
mod tests {
    use futures::poll;

    use super::KeyedWaits;

    // Every waiter of a key is settled together, a predicate settles every key it picks, and a
    // dropped wait withdraws only itself, its key no longer armed once its last wait drops. Killed
    // by settling one waiter per key, by a drop that takes out the whole key, and by a drop that
    // leaves its emptied key in the map.
    #[tokio::test]
    async fn a_settlement_reaches_every_waiter_it_names_and_a_drop_withdraws_one() {
        let waits = KeyedWaits::<(u8, u8), &str>::default();
        let first = waits.arm((1, 1));
        let second = waits.arm((1, 1));
        let withdrawn = waits.arm((1, 1));
        let same_run = waits.arm((1, 2));
        let other_run = waits.arm((2, 1));
        let alone = waits.arm((3, 1));
        drop(withdrawn);
        drop(alone);
        assert!(waits.is_armed(&(1, 1)));
        assert!(!waits.is_armed(&(3, 1)));

        waits.settle_all(&(1, 1), "row");
        assert_eq!(first.settled().await, "row");
        assert_eq!(second.settled().await, "row");

        waits.settle_where(|(run, _)| *run == 1, "ended");
        assert_eq!(same_run.settled().await, "ended");
        let mut other_run = std::pin::pin!(other_run.settled());
        assert!(poll!(other_run.as_mut()).is_pending());
        assert!(waits.is_armed(&(2, 1)));
    }
}
