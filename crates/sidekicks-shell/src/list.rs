//! Who follows one session's shell list, and the sending of it. Each list is the whole list, read
//! once every holder in it has settled: every follower gets it after a change, and a follower that
//! just joined gets its first one without the others getting anything for the joining. What comes
//! while a list is being read makes one more read, never two at once.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;
use sidekicks_contracts::terminal::TerminalListUpdate;
use sidekicks_ipc::stream::latest_value::{
    LatestValueOutlet, LatestValueOutletId, LatestValueOutlets,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

/// Reads a session's whole shell list once every holder in it has settled.
pub(crate) type ShellListRead =
    Arc<dyn Fn() -> BoxFuture<'static, TerminalListUpdate> + Send + Sync>;

/// The followers and whether a read is due or running.
struct Followers {
    outlets: LatestValueOutlets<TerminalListUpdate>,
    /// Followers that joined since the list was last sent and have not had their first one.
    awaiting_first: HashSet<LatestValueOutletId>,
    is_stale: bool,
    is_sending: bool,
}

/// The followers of one session's shell list, each through its own newest-value feed.
#[derive(Clone)]
pub(crate) struct ShellListFollowers {
    /// Shared with each shell's input to wake a restart when its last pending write ends.
    pub(crate) activity: watch::Sender<()>,
    followers: Arc<Mutex<Followers>>,
    read_list: ShellListRead,
}

impl ShellListFollowers {
    /// Followers of the list `read_list` reads; nobody follows yet.
    pub(crate) fn new(read_list: ShellListRead, activity: watch::Sender<()>) -> Self {
        Self {
            activity,
            followers: Arc::new(Mutex::new(Followers {
                outlets: LatestValueOutlets::default(),
                awaiting_first: HashSet::new(),
                is_stale: false,
                is_sending: false,
            })),
            read_list,
        }
    }

    /// How many follow the list.
    pub(crate) fn follower_count(&self) -> usize {
        self.lock().outlets.len()
    }

    /// Sends the whole list through `outlet` now and after every change, until
    /// [`Self::unfollow`] with the id answered, which the feed's detach calls.
    pub(crate) fn follow(
        &self,
        outlet: LatestValueOutlet<TerminalListUpdate>,
    ) -> LatestValueOutletId {
        let id = {
            let mut followers = self.lock();
            let id = followers.outlets.attach(outlet);
            followers.awaiting_first.insert(id);
            id
        };
        self.send();
        id
    }

    /// Stops sending to the follower `id`.
    pub(crate) fn unfollow(&self, id: LatestValueOutletId) {
        let mut followers = self.lock();
        followers.outlets.detach(id);
        followers.awaiting_first.remove(&id);
    }

    /// Marks the list changed and sends it to every follower.
    pub(crate) fn mark_changed(&self) {
        self.note_activity();
        self.refresh();
    }

    /// A newly readable range changes the picker without changing restart readiness.
    pub(crate) fn refresh(&self) {
        self.lock().is_stale = true;
        self.send();
    }

    /// Input can hold a restart without changing any visible tab.
    pub(crate) fn note_activity(&self) {
        if self.activity.receiver_count() != 0 {
            self.activity.send_replace(());
        }
    }

    /// Starts the one sending task unless it runs; it reads until nothing is due.
    fn send(&self) {
        {
            let mut followers = self.lock();
            if followers.is_sending {
                return;
            }
            followers.is_sending = true;
        }
        let sender = self.clone();
        tokio::spawn(async move { sender.send_until_current().await });
    }

    /// Reads and sends the list while a change or a new follower waits for it.
    async fn send_until_current(&self) {
        loop {
            // A new follower must see a read started after it joined. In particular, an
            // open reply can arrive while an earlier list is still reading its holders.
            let recipients: Vec<LatestValueOutletId> = {
                let mut followers = self.lock();
                if !followers.is_stale && followers.awaiting_first.is_empty() {
                    followers.is_sending = false;
                    return;
                }
                if std::mem::take(&mut followers.is_stale) {
                    followers.outlets.ids().collect()
                } else {
                    followers.awaiting_first.iter().copied().collect()
                }
            };
            let update = (self.read_list)().await;
            let mut followers = self.lock();
            for id in recipients {
                followers.awaiting_first.remove(&id);
                followers.outlets.send_to(id, &update);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Followers> {
        lock(&self.followers)
    }
}
