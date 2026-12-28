//! The writer hands off only record keys. Repeated state changes share a key until the
//! reader gets credit. A deleted id is never reused, and each schedule occurrence gets
//! its own place even when the schedule is replaced or the same instant is rearmed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::runs::cost::ChargeSource;
use serde_json::Value;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::streaming::{STREAM_BEHIND_MAX_BYTES, STREAM_BEHIND_MAX_EVENTS};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::{WorkflowDefinitionId, WorkflowNodeId};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::subscription::{
    WorkflowScheduleChange, WorkflowSubscribeRequest,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::latest_value::{KeyedLatestValueFeed, KeyedLatestValueOutlet};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::followers::{CommittedEvent, SessionEventFollowers};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A pending change to one row or to the steps a single cancellation settled together.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Row {
    /// A changed listener or a saved workflow's latest token or fire.
    Webhook(Option<WorkflowDefinitionId>),
    /// A changed summary in the library.
    Definition(WorkflowDefinitionId),
    /// A workflow deleted from the library.
    RemovedDefinition(WorkflowDefinitionId),
    /// A changed summary in the runs table.
    Run(WorkflowRunId),
    /// A run deleted from history.
    RemovedRun(WorkflowRunId),
    /// One execution in the run's graph.
    Step(WorkflowRunId, u64),
    /// A charge whose step and workflow are resolved by the reader.
    Charge(SessionId, ChargeSource),
    /// Steps that settled without individual events.
    CanceledSteps(WorkflowRunId),
}

/// The key decides whether a change may replace another.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    /// A row's later revision replaces the earlier one.
    Row(Row),
    /// A schedule transition has its own place, including across a disarm and rearm.
    Schedule(u64),
}

/// A reader loads rows by key and forwards schedule occurrences as they were committed.
pub(super) enum Change {
    /// The key of a changed row.
    Row(Row),
    /// One committed schedule transition.
    Schedule {
        /// The owning definition.
        definition_id: WorkflowDefinitionId,
        /// The trigger at the occurrence.
        node_id: WorkflowNodeId,
        /// The committed transition.
        event: WorkflowScheduleChange,
        /// Time of the occurrence.
        scheduled_at: WireInstant,
        /// The next armed occurrence at that time.
        next_fire_at: Option<WireInstant>,
    },
}

struct Pending {
    change: Change,
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

struct Listener {
    request: WorkflowSubscribeRequest,
    outlet: KeyedLatestValueOutlet<Key, Pending>,
    occurrence: AtomicU64,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Listener {
    fn follows(&self, id: WorkflowDefinitionId) -> bool {
        self.request.definition_id.is_none_or(|wanted| wanted == id)
    }

    // The outlet releases the replaced value's permits before send returns. One spare
    // slot lets a full reader replace an existing key without exceeding its budget.
    fn send(&self, change: Change) {
        let (key, extra) = match &change {
            Change::Row(row) => (Key::Row(*row), 0),
            Change::Schedule { node_id, .. } => (
                Key::Schedule(self.occurrence.fetch_add(1, Ordering::Relaxed)),
                node_id.as_str().len(),
            ),
        };
        let size = std::mem::size_of::<Pending>() + 2 * std::mem::size_of::<Key>() + extra;
        let bytes = u32::try_from(size).unwrap_or(u32::MAX);
        if let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned()
            && let Ok(bytes) = Arc::clone(&self.bytes).try_acquire_many_owned(bytes)
        {
            self.outlet.send(
                key,
                Pending {
                    change,
                    _slot: slot,
                    _bytes: bytes,
                },
            );
            if self.slots.available_permits() > 0 {
                return;
            }
        }
        self.outlet.fail(HandlerError::Internal(
            "The workflow stream fell behind.".into(),
        ));
    }

    fn row(&self, row: Row) {
        self.send(Change::Row(row));
    }

    fn committed(
        &self,
        event: &CommittedEvent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let envelope = &event.envelope;
        if self
            .request
            .session_id
            .is_some_and(|session| session != envelope.session_id())
        {
            return Ok(());
        }
        let kind = envelope.event_type();
        if matches!(
            kind,
            SessionEventType::UsageTokenCountRecorded
                | SessionEventType::UsageCostUpdated
                | SessionEventType::AgentRunParentCorrected
        ) {
            if let Some(run) = envelope.run() {
                self.row(Row::Charge(
                    envelope.session_id(),
                    ChargeSource::Run(run.run_id),
                ));
            } else if kind == SessionEventType::UsageCostUpdated {
                self.row(Row::Charge(
                    envelope.session_id(),
                    ChargeSource::Price(event.sequence),
                ));
            }
            return Ok(());
        }
        // Approvals and publications also name their producer, without changing a workflow row.
        if !matches!(
            kind.category(),
            EventCategory::WorkflowLifecycle
                | EventCategory::WorkflowPhaseLifecycle
                | EventCategory::WorkflowParallelCoordination
                | EventCategory::WorkflowGateResolution
        ) {
            return Ok(());
        }
        let payload = envelope.payload();
        let run = if let Some(id) = envelope.workflow_run_id() {
            WorkflowRunId::new(id.as_str())?
        } else if kind == SessionEventType::WorkflowChainRunJoined {
            WorkflowRunId::new(
                payload["chainRootRunId"]
                    .as_str()
                    .expect("the joined chain names its root"),
            )?
        } else {
            return Ok(());
        };
        let definition = payload
            .get("definitionId")
            .and_then(Value::as_str)
            .map(WorkflowDefinitionId::new)
            .transpose()?;
        if let Some(id) = definition {
            if !self.follows(id) {
                return Ok(());
            }
            // The library includes machine-wide run counts, beyond a session's history.
            if self.request.session_id.is_none() {
                self.row(Row::Definition(id));
            }
        }
        if kind == SessionEventType::WorkflowRunDeleted {
            self.row(Row::RemovedRun(run));
            return Ok(());
        }
        self.row(Row::Run(run));
        if let Some(index) = payload.get("executionIndex").and_then(Value::as_u64) {
            self.row(Row::Step(run, index));
        }
        if let Some(ready) = payload.get("readied").and_then(Value::as_array) {
            for step in ready {
                self.row(Row::Step(
                    run,
                    step["executionIndex"]
                        .as_u64()
                        .expect("a readied step has an execution index"),
                ));
            }
        }
        if kind == SessionEventType::WorkflowRunStarted && payload.contains_key("inputRef") {
            self.row(Row::Step(run, 0));
        }
        if matches!(
            kind,
            SessionEventType::WorkflowRunCanceled | SessionEventType::WorkflowRunCrashed
        ) {
            self.row(Row::CanceledSteps(run));
        }
        Ok(())
    }
}

/// Pending record keys and the detach that stops following both sources.
pub(super) struct Changes {
    feed: KeyedLatestValueFeed<Key, Pending, Box<dyn FnOnce() + Send>>,
}

impl Changes {
    /// Waits for a key once the IPC lane has credit.
    pub(super) async fn next(&mut self) -> Result<Option<Change>, HandlerError> {
        Ok(self.feed.recv().await?.map(|pending| pending.change))
    }
}

/// The definition store and trigger worker share these listeners. Each feed owns its
/// listener through its session attachment and lets it go synchronously on cancellation.
#[derive(Default)]
pub(crate) struct WorkflowChanges {
    listeners: Mutex<Vec<Weak<Listener>>>,
}

impl WorkflowChanges {
    /// Attaches before checking the filters so a write racing a successful open is visible.
    pub(super) async fn follow(
        &self,
        request: WorkflowSubscribeRequest,
        followers: &Arc<SessionEventFollowers>,
    ) -> Result<Changes, HandlerError> {
        let feed = KeyedLatestValueFeed::open(|outlet| async move {
            let listener = Arc::new(Listener {
                request,
                outlet,
                occurrence: AtomicU64::new(0),
                slots: Arc::new(Semaphore::new(STREAM_BEHIND_MAX_EVENTS + 1)),
                bytes: Arc::new(Semaphore::new(STREAM_BEHIND_MAX_BYTES)),
            });
            let mut listeners = lock(&self.listeners);
            listeners.retain(|subscriber| subscriber.strong_count() > 0);
            listeners.push(Arc::downgrade(&listener));
            let attachment = followers.follow_all(move |event| listener.committed(event));
            Ok(Box::new(move || drop(attachment)) as Box<dyn FnOnce() + Send>)
        })
        .await?;
        Ok(Changes { feed })
    }

    fn publish(&self, id: Option<WorkflowDefinitionId>, send: impl Fn(&Listener)) {
        lock(&self.listeners).retain(|weak| {
            if let Some(listener) = weak.upgrade() {
                if listener.request.session_id.is_none() && id.is_none_or(|id| listener.follows(id))
                {
                    send(&listener);
                }
                true
            } else {
                false
            }
        });
    }

    /// A missing id refreshes the shared listener in every open workflow inspector.
    pub(crate) fn webhook(&self, id: Option<WorkflowDefinitionId>) {
        self.publish(id, |listener| listener.row(Row::Webhook(id)));
    }

    /// Publishes a committed library change, including settings saved without a new version.
    pub(crate) fn definition(&self, id: WorkflowDefinitionId) {
        self.publish(Some(id), |listener| listener.row(Row::Definition(id)));
    }

    /// A delete has its own key so an older outstanding read cannot swallow it.
    pub(crate) fn removed(&self, id: WorkflowDefinitionId) {
        self.publish(Some(id), |listener| {
            listener.row(Row::RemovedDefinition(id));
        });
    }

    /// Publishes a committed schedule transition and the library row it changes. A reader
    /// that exhausts the stream budget ends explicitly, keeping the scheduler independent
    /// of that connection's credit and never reporting a later occurrence over a gap.
    pub(crate) fn schedule(
        &self,
        id: WorkflowDefinitionId,
        node: &WorkflowNodeId,
        event: WorkflowScheduleChange,
        scheduled_at: &WireInstant,
        next_fire_at: Option<&WireInstant>,
    ) {
        self.publish(Some(id), |listener| {
            listener.send(Change::Schedule {
                definition_id: id,
                node_id: node.clone(),
                event,
                scheduled_at: scheduled_at.clone(),
                next_fire_at: next_fire_at.cloned(),
            });
            listener.row(Row::Definition(id));
        });
    }
}
