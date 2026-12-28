//! Cancellation while an event write is waiting to join the writer queue.

use std::fmt;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{ComposedWrite, EventAppendError, EventLogService, QueuedAppend, publish_on_commit};

/// The position of appends that can start work. Only the service knows which events those are.
/// A closed position refuses just those writes, leaving the rest of the drain intact.
pub struct AppendAdmission {
    starts_work: fn(SessionEventType) -> bool,
    position: Mutex<Option<u64>>,
    starting: watch::Sender<usize>,
}

/// Covers the interval where a caller may have started work but has not yet committed it.
pub struct StartingWork(Option<Arc<AppendAdmission>>);

impl Drop for StartingWork {
    fn drop(&mut self) {
        if let Some(gate) = &self.0 {
            gate.starting.send_modify(|count| *count -= 1);
        }
    }
}

impl AppendAdmission {
    /// Follow starts that can reach the outside world before they append.
    pub fn starting(&self) -> watch::Receiver<usize> {
        self.starting.subscribe()
    }

    /// Capture before a flush and a read of the admitted work. A closed queue has no position.
    pub fn position(&self) -> Option<u64> {
        *lock(&self.position)
    }

    /// Close if nothing joined between the capture and this decision.
    pub fn close_at(&self, expected: u64) -> bool {
        let mut position = lock(&self.position);
        if *position != Some(expected) || *self.starting.borrow() != 0 {
            return false;
        }
        *position = None;
        true
    }
}

impl EventLogService {
    /// Install the daemon's selection before serving calls.
    pub fn track_admission(
        &self,
        starts_work: fn(SessionEventType) -> bool,
    ) -> Arc<AppendAdmission> {
        Arc::clone(self.admissions.get_or_init(|| {
            Arc::new(AppendAdmission {
                starts_work,
                position: Mutex::new(Some(0)),
                starting: watch::Sender::new(0),
            })
        }))
    }

    /// Cover a start until its append or refusal. No lock follows the caller.
    pub(crate) fn begin_start(&self) -> Option<StartingWork> {
        let admission = self.admissions.get();
        if let Some(gate) = admission {
            let mut position = lock(&gate.position);
            *position.as_mut()? += 1;
            gate.starting.send_modify(|count| *count += 1);
        }
        Some(StartingWork(admission.cloned()))
    }

    /// Queue with no await, releasing the admission and session locks before the commit.
    /// The commit hook publishes all rows together, even if the caller goes away.
    pub(super) fn enqueue(&self, write: ComposedWrite) -> Result<QueuedAppend, EventAppendError> {
        let ComposedWrite {
            job,
            receipts,
            cancellations,
        } = write;
        let stored_envelopes = job
            .events
            .iter()
            .map(|row| Arc::clone(&row.envelope))
            .collect();
        let on_commit = publish_on_commit(stored_envelopes, Arc::clone(&self.followers));
        if cancellations.iter().any(AppendCancellation::is_canceled) {
            return Err(EventAppendError::Canceled);
        }
        let admission = self.admissions.get().filter(|gate| {
            job.events
                .iter()
                .any(|row| (gate.starts_work)(row.envelope.event_type()))
        });
        let mut position = admission.map(|gate| lock(&gate.position));
        if let Some(position) = position.as_deref_mut() {
            let open = position.as_mut().ok_or(EventAppendError::Canceled)?;
            *open += 1;
        }
        let pending = self.writer.enqueue(job, Some(on_commit))?;
        Ok(QueuedAppend { pending, receipts })
    }
}

/// Every append checks the token and any live authority at enqueue.
/// A batch also wakes on cancellation while waiting for its session locks.
#[derive(Clone)]
pub struct AppendCancellation {
    pub(super) token: CancellationToken,
    current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl AppendCancellation {
    /// Keep a live check alongside the wakeup. It must be safe to call
    /// synchronously while the relevant session append locks are held.
    pub fn while_current(
        token: CancellationToken,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            token,
            current: Some(Arc::new(current)),
        }
    }

    /// Keep the same token and require a second live fact at the same enqueue boundary.
    /// Like the original check, this runs synchronously under the append locks.
    #[must_use]
    pub fn requiring(self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self::while_current(self.token, move || {
            self.current.as_ref().is_none_or(|current| current()) && check()
        })
    }

    /// Stop a read-only preparation before it can resume on a lost grant.
    /// Never wrap the append itself: an admitted write must finish even on cancellation.
    pub async fn prepare<F: Future>(&self, work: F) -> Option<F::Output> {
        let mut work = std::pin::pin!(work);
        let mut lost = std::pin::pin!(self.token.cancelled());
        poll_fn(|cx| {
            if lost.as_mut().poll(cx).is_ready() || self.is_canceled() {
                return Poll::Ready(None);
            }
            work.as_mut().poll(cx).map(Some)
        })
        .await
    }

    /// Refuse a new write if canceled or if its live check no longer holds.
    pub fn is_canceled(&self) -> bool {
        self.token.is_cancelled() || self.current.as_ref().is_some_and(|current| !current())
    }
}

impl From<CancellationToken> for AppendCancellation {
    fn from(token: CancellationToken) -> Self {
        Self {
            token,
            current: None,
        }
    }
}

impl fmt::Debug for AppendCancellation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppendCancellation")
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}
