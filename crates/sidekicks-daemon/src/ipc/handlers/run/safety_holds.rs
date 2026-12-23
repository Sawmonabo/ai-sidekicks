//! Live run-state deliveries. A new stream starts with the active holds and open sends.
//! Each stream keeps only the latest update of each run's hold and each call's message.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use sidekicks_contracts::jsonrpc::streaming::STREAM_BEHIND_MAX_EVENTS;
use sidekicks_contracts::run::control::{RunSessionSend, RunStateStreamEvent};
use sidekicks_contracts::session::controls::events::RunSafetyBufferingUpdatedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::run_state_publisher::RunStatePublisher;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

/// The live holds and outstanding sends each run stream follows.
pub(crate) struct RunSafetyHolds {
    sessions: Mutex<Sessions>,
}

/// Each session's live holds and open streams; a session with neither holds no entry.
#[derive(Default)]
struct Sessions {
    next_follow_id: u64,
    by_session: HashMap<SessionId, SessionHolds>,
}

/// One session's holds that are on, one per run, and its open streams by follow id.
#[derive(Default)]
struct SessionHolds {
    active: LiveUpdates,
    streams: HashMap<u64, Arc<WaitingHolds>>,
}

#[derive(Clone)]
enum LiveUpdate {
    Hold(RunSafetyBufferingUpdatedPayload),
    Send(RunSessionSend),
}

impl LiveUpdate {
    fn same_subject(&self, next: &Self) -> bool {
        match (self, next) {
            (Self::Hold(previous), Self::Hold(next)) => previous.run_id == next.run_id,
            (Self::Send(previous), Self::Send(next)) => {
                previous.run_id == next.run_id && previous.tool_call_id == next.tool_call_id
            }
            (Self::Hold(_), Self::Send(_)) | (Self::Send(_), Self::Hold(_)) => false,
        }
    }
}

#[derive(Clone, Default)]
struct LiveUpdates(Vec<LiveUpdate>);

struct WaitingHolds {
    behind: AtomicBool,
    holds: Mutex<LiveUpdates>,
    change_count: watch::Sender<u64>,
}

/// One stream's follow of its session's holds; dropping it stops the follow and drops the holds
/// still waiting.
pub(crate) struct SafetyHoldsFollow {
    // Weak, so a follow never keeps the intake alive.
    holds: Weak<RunSafetyHolds>,
    session_id: SessionId,
    id: u64,
    waiting: Arc<WaitingHolds>,
}

impl RunSafetyHolds {
    /// An intake with no hold on and no stream open.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(Sessions::default()),
        })
    }

    /// Follows `session_id`'s holds for one stream, starting with those on now, until the returned
    /// follow drops.
    pub(crate) fn follow(self: &Arc<Self>, session_id: SessionId) -> SafetyHoldsFollow {
        let mut sessions = self.lock();
        let id = sessions.next_follow_id;
        sessions.next_follow_id += 1;
        let session = sessions.by_session.entry(session_id).or_default();
        let waiting = Arc::new(WaitingHolds {
            behind: AtomicBool::new(false),
            holds: Mutex::new(session.active.clone()),
            change_count: watch::Sender::new(0),
        });
        session.streams.insert(id, Arc::clone(&waiting));
        SafetyHoldsFollow {
            holds: Arc::downgrade(self),
            session_id,
            id,
            waiting,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Sessions> {
        // The maps hold no invariant a panicking holder could break.
        lock(&self.sessions)
    }

    /// How many streams follow `session_id`'s holds.
    #[cfg(test)]
    pub(crate) fn follow_count(&self, session_id: &SessionId) -> usize {
        self.lock()
            .by_session
            .get(session_id)
            .map_or(0, |session| session.streams.len())
    }
}

impl RunStatePublisher for RunSafetyHolds {
    fn publish(&self, hold: RunSafetyBufferingUpdatedPayload) {
        self.update(hold.session_id, hold.active, &LiveUpdate::Hold(hold));
    }

    fn publish_session_send(&self, send: RunSessionSend, open: bool) {
        self.update(send.session_id, open, &LiveUpdate::Send(send));
    }
}

impl RunSafetyHolds {
    fn update(&self, session_id: SessionId, open: bool, update: &LiveUpdate) {
        let mut sessions = self.lock();
        let session = sessions.by_session.entry(session_id).or_default();
        if open {
            session.active.keep(update.clone());
        } else {
            session.active.0.retain(|kept| !kept.same_subject(update));
        }
        for stream in session.streams.values() {
            stream.add(update.clone(), &session.active);
        }
        if session.is_empty() {
            sessions.by_session.remove(&session_id);
        }
    }
}

impl SafetyHoldsFollow {
    /// Takes the next updates in order of first publication.
    pub(crate) fn take(&self, max: usize) -> Vec<RunStateStreamEvent> {
        let mut holds = self.waiting.lock();
        if self.is_behind() {
            return Vec::new();
        }
        let taken = holds.0.len().min(max);
        holds
            .0
            .drain(..taken)
            .map(|update| match update {
                LiveUpdate::Hold(hold) => RunStateStreamEvent::SafetyBuffering(hold),
                LiveUpdate::Send(send) => RunStateStreamEvent::SessionSend(send),
            })
            .collect()
    }

    /// A stalled subscriber needs a behind frame before it resumes at the current snapshot.
    pub(crate) fn is_behind(&self) -> bool {
        self.waiting.behind.load(Ordering::Acquire)
    }

    /// Re-arm the feed after the behind frame, even when no further update arrives.
    pub(crate) fn take_behind(&self) -> bool {
        if !self.waiting.behind.swap(false, Ordering::AcqRel) {
            return false;
        }
        self.waiting.change_count.send_modify(|count| *count += 1);
        true
    }

    /// The count raised on each live update that comes to this follow.
    pub(crate) fn change_count(&self) -> watch::Receiver<u64> {
        self.waiting.change_count.subscribe()
    }
}

impl Drop for SafetyHoldsFollow {
    fn drop(&mut self) {
        let Some(holds) = self.holds.upgrade() else {
            return;
        };
        let mut sessions = holds.lock();
        if let Some(session) = sessions.by_session.get_mut(&self.session_id) {
            session.streams.remove(&self.id);
            if session.is_empty() {
                sessions.by_session.remove(&self.session_id);
            }
        }
    }
}

impl SessionHolds {
    fn is_empty(&self) -> bool {
        self.active.0.is_empty() && self.streams.is_empty()
    }
}

impl LiveUpdates {
    fn keep(&mut self, update: LiveUpdate) {
        match self.0.iter_mut().find(|kept| kept.same_subject(&update)) {
            Some(kept) => *kept = update,
            None => self.0.push(update),
        }
    }
}

impl WaitingHolds {
    fn lock(&self) -> MutexGuard<'_, LiveUpdates> {
        // The list holds no invariant a panicking holder could break.
        lock(&self.holds)
    }

    fn add(&self, update: LiveUpdate, active: &LiveUpdates) {
        let mut waiting = self.lock();
        waiting.keep(update);
        // A reader without credit cannot accumulate an unbounded history of closed sends.
        if waiting.0.len() > active.0.len() + STREAM_BEHIND_MAX_EVENTS {
            waiting.clone_from(active);
            self.behind.store(true, Ordering::Release);
        }
        drop(waiting);
        self.change_count.send_modify(|count| *count += 1);
    }
}
