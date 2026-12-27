//! The daemon's pause applies before a start changes a session or reserves space on the tick.
//! Interactive starts wait in their callers. The trigger worker persists occurrences and keeps
//! just their count and the next position here, so a paused webhook never blocks another source.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::new_run_hold::WorkflowNewRunHoldState;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::engine::WorkflowEngine;
use crate::engine::controls::WorkflowRunControlError;

#[derive(Default)]
struct Line {
    held: bool,
    last: u64,
    live: BTreeMap<u64, Arc<Notify>>,
    // A resend occupies its own position in case the first caller cancels, but it
    // requests the same run and counts only once.
    requests: HashMap<ClientUuid, usize>,
    unkeyed: usize,
    first_fire: Option<u64>,
    fires: usize,
    releasing: bool,
}

impl Line {
    fn first(&self) -> Option<u64> {
        if self.held || self.releasing {
            return None;
        }
        self.live
            .keys()
            .next()
            .copied()
            .into_iter()
            .chain(self.first_fire)
            .min()
    }

    fn state(&self) -> WorkflowNewRunHoldState {
        WorkflowNewRunHoldState {
            held: self.held,
            waiting_start_count: SafeInt::from_usize(
                self.requests.len() + self.unkeyed + self.fires,
            ),
        }
    }
}

/// Shared ordering of paused starts, regardless of how they reached the scheduler.
pub(crate) struct StartQueue {
    /// Both tool and socket starts serialize a receipt lookup and its transaction here.
    pub(crate) keys: Arc<KeyedLock<ClientUuid>>,
    line: Mutex<Line>,
    fire_ready: Notify,
    status: watch::Sender<WorkflowNewRunHoldState>,
    stop: CancellationToken,
}

/// One position in the queue. Dropping it withdraws a canceled request.
pub(crate) struct PendingStart {
    queue: Arc<StartQueue>,
    ready: Arc<Notify>,
    key: Option<ClientUuid>,
    counted: bool,
    /// The place recorded with a trigger's durable occurrence.
    pub(crate) position: u64,
}

/// Keeps a later start from passing a released start before its transaction finishes.
#[must_use]
pub(crate) struct ReleasedStart(Arc<StartQueue>);

impl StartQueue {
    /// Creates an open queue that abandons held callers on service shutdown.
    pub(crate) fn new(stop: CancellationToken) -> Self {
        let line = Line::default();
        Self {
            keys: Arc::default(),
            status: watch::Sender::new(line.state()),
            line: Mutex::new(line),
            fire_ready: Notify::new(),
            stop,
        }
    }

    fn edit<T>(&self, edit: impl FnOnce(&mut Line) -> T) -> T {
        let mut line = lock(&self.line);
        let before = line.first();
        let value = edit(&mut line);
        let state = line.state();
        self.status.send_if_modified(|prior| {
            if *prior == state {
                return false;
            }
            *prior = state;
            true
        });
        // Only the head can start. A permit survives a pause or cancellation between the
        // check and the await, without waking the rest of a large backlog.
        if let Some(first) = line.first()
            && before != Some(first)
        {
            if let Some(ready) = line.live.get(&first) {
                ready.notify_one();
            } else {
                self.fire_ready.notify_one();
            }
        }
        value
    }

    /// Sets the daemon-wide hold and returns the count at the same instant.
    pub(crate) fn set(&self, held: bool) -> WorkflowNewRunHoldState {
        self.edit(|line| {
            line.held = held;
            line.state()
        })
    }

    /// An ordinary start bypasses the line unless something is held or releasing.
    pub(crate) fn pending(self: &Arc<Self>, key: Option<&ClientUuid>) -> Option<PendingStart> {
        let mut line = lock(&self.line);
        if !line.held && !line.releasing && line.fires == 0 && line.live.is_empty() {
            return None;
        }
        line.last += 1;
        let position = line.last;
        let ready = Arc::new(Notify::new());
        line.live.insert(position, Arc::clone(&ready));
        // A keyed call first checks whether it is asking for an existing receipt.
        // Reserve its order now, but count it only if it really waits for a new run.
        if key.is_none() {
            line.unkeyed += 1;
            self.status.send_replace(line.state());
        }
        Some(PendingStart {
            queue: Arc::clone(self),
            position,
            ready,
            key: key.cloned(),
            counted: key.is_none(),
        })
    }

    /// Waits before a person, an agent or a parent workflow creates a new run.
    pub(crate) async fn enter(
        self: &Arc<Self>,
    ) -> Result<Option<ReleasedStart>, WorkflowRunControlError> {
        self.wait(self.pending(None)).await
    }

    /// Keeps the original queue position reserved before checking a receipt.
    pub(crate) async fn wait(
        &self,
        pending: Option<PendingStart>,
    ) -> Result<Option<ReleasedStart>, WorkflowRunControlError> {
        match pending {
            Some(pending) => pending.wait().await.map(Some),
            None if self.stop.is_cancelled() => Err(WorkflowRunControlError::EngineGone),
            None => Ok(None),
        }
    }

    /// Replaces the trigger portion after recovery, reconfiguration or disarming.
    pub(crate) fn restore(&self, count: usize, first: Option<u64>, last: Option<u64>) {
        self.edit(|line| {
            line.fires = count;
            line.first_fire = first;
            line.last = line.last.max(last.unwrap_or_default());
        });
    }

    /// Waits without taking the position until the worker actually selects this branch.
    pub(crate) async fn ready_fire(&self) -> u64 {
        loop {
            {
                let line = lock(&self.line);
                if let Some(first) = line.first_fire
                    && line.first() == Some(first)
                {
                    return first;
                }
            }
            self.fire_ready.notified().await;
        }
    }

    /// Checks the switch again after reading the queued occurrence from disk.
    pub(crate) fn release_fire(self: &Arc<Self>, number: u64) -> Option<ReleasedStart> {
        self.edit(|line| {
            if line.first() != Some(number) || line.first_fire != Some(number) {
                return None;
            }
            line.releasing = true;
            Some(ReleasedStart(Arc::clone(self)))
        })
    }

    /// The worker removed one durable occurrence in its start or refusal transaction.
    pub(crate) fn consumed(&self, next: Option<u64>) {
        self.edit(|line| {
            line.first_fire = next;
            line.fires -= 1;
        });
    }
}

impl PendingStart {
    fn withdraw(&self, line: &mut Line) {
        if line.live.remove(&self.position).is_none() || !self.counted {
            return;
        }
        if let Some(key) = &self.key {
            if let Some(callers) = line.requests.get_mut(key) {
                *callers -= 1;
                if *callers == 0 {
                    line.requests.remove(key);
                }
            }
        } else {
            line.unkeyed -= 1;
        }
    }

    /// Waits for this position without holding a run slot or an idempotency key.
    pub(crate) async fn wait(mut self) -> Result<ReleasedStart, WorkflowRunControlError> {
        let queue = Arc::clone(&self.queue);
        loop {
            if queue.stop.is_cancelled() {
                return Err(WorkflowRunControlError::EngineGone);
            }
            let admitted = queue.edit(|line| {
                if line.first() != Some(self.position) {
                    if let Some(key) = &self.key
                        && !self.counted
                    {
                        *line.requests.entry(key.clone()).or_default() += 1;
                        self.counted = true;
                    }
                    return false;
                }
                self.withdraw(line);
                line.releasing = true;
                true
            });
            if admitted {
                return Ok(ReleasedStart(queue));
            }
            tokio::select! {
                () = queue.stop.cancelled() => return Err(WorkflowRunControlError::EngineGone),
                () = self.ready.notified() => {}
            }
        }
    }

    /// Transfers this position to the worker once its occurrence and cursor commit.
    pub(crate) fn stored(self) {
        self.queue.edit(|line| {
            self.withdraw(line);
            line.first_fire.get_or_insert(self.position);
            line.fires += 1;
        });
    }
}

impl Drop for PendingStart {
    fn drop(&mut self) {
        self.queue.edit(|line| {
            self.withdraw(line);
        });
    }
}

impl Drop for ReleasedStart {
    fn drop(&mut self) {
        self.0.edit(|line| line.releasing = false);
    }
}

impl WorkflowEngine {
    /// The hold and the current count, followed by committed changes for every window.
    pub(crate) fn watch_new_run_hold(&self) -> watch::Receiver<WorkflowNewRunHoldState> {
        self.starts.status.subscribe()
    }
}
