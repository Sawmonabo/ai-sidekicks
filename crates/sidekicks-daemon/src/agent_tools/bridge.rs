//! Cross-provider calls are ordinary agent runs. Handles persist across daemon restarts and
//! the caller's wait and close timers are local to the active turn.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::agent_tree::latest_child_run;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};

use self::handles::BridgeHandle;

mod close;
mod handler;
pub(crate) mod handles;
pub(crate) mod schema;
mod wait;

type BridgeResult<T> = Result<T, CallbackToolPortError>;
type HandleKey = (SessionId, SafeInt<1>);

/// Changes to one handle run in order, independently of other handles and bounded waits.
#[derive(Default)]
pub(crate) struct Callers {
    operations: KeyedLock<HandleKey>,
    active: Mutex<HashMap<HandleKey, Caller>>,
}

struct Caller {
    waits: watch::Sender<usize>,
    _watcher: DropGuard,
}

impl Callers {
    fn waits(&self, key: HandleKey) -> Option<watch::Sender<usize>> {
        lock(&self.active)
            .get(&key)
            .map(|caller| caller.waits.clone())
    }
}

/// One bridge per daemon. The drivers retain the tool host, so its path back to them is weak.
pub(crate) struct AgentBridge {
    /// The run queue also used by the person's controls.
    pub(crate) queue: Weak<RunQueue>,
    /// The interrupt path used outside the tool server.
    pub(crate) interventions: Weak<InterventionService>,
    /// The providers the session's pack names.
    pub(crate) providers: Weak<ProviderRegistry>,
    /// The daemon's read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// Writes handles with session-local numbers.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The session's log and change notifications.
    pub(crate) log: Arc<EventLogService>,
    /// The boundary of a damaged session's readable history.
    pub(crate) damage: Arc<DamagedFromSequenceReader>,
    /// Restarts an armed close timer on wake.
    pub(crate) scheduler: Arc<Scheduler>,
    /// Cancels the waits and close timers on daemon stop.
    pub(crate) stop: CancellationToken,
    /// One watcher while each caller has a working agent.
    pub(crate) callers: Callers,
}

struct Peer {
    session_id: SessionId,
    handle: BridgeHandle,
    name: String,
    run_id: RunId,
    parent: RunId,
    state: RunState,
}

impl Peer {
    fn key(&self) -> HandleKey {
        (self.session_id, self.handle.number)
    }

    fn label(&self) -> String {
        format!("{} (h-{})", self.name, self.handle.number.get())
    }

    fn status(&self) -> &'static str {
        match self.state {
            RunState::Completed => "finished",
            RunState::Failed => "failed",
            RunState::Interrupted | RunState::Stopped => "interrupted",
            RunState::Queued
            | RunState::Starting
            | RunState::Running
            | RunState::WaitingForApproval
            | RunState::WaitingForInput
            | RunState::Pausing
            | RunState::Paused => "running",
        }
    }
}

impl AgentBridge {
    fn queue(&self) -> BridgeResult<Arc<RunQueue>> {
        self.queue
            .upgrade()
            .ok_or_else(|| "the run queue stopped".into())
    }

    fn bound(&self, session_id: SessionId) -> i64 {
        session_read_bound(&*self.damage, &session_id, None)
    }

    // A handle stays with the conversation that opened it. Native helpers share an agent
    // id with their parent, and a later turn can have a different run id.
    async fn peer(
        &self,
        session_id: SessionId,
        caller: RunId,
        handle: BridgeHandle,
    ) -> BridgeResult<Option<Peer>> {
        let bound = self.bound(session_id);
        self.reads
            .read(ReadLength::Short, move |reader| {
                let agents = RunAgentReader::new(reader);
                if !agents.same_conversation(&session_id, &caller, &handle.caller_run_id)? {
                    return Ok::<_, CallbackToolPortError>(None);
                }
                let (run_id, state, _) =
                    latest_child_run(reader, session_id, handle.bridged_agent_id, bound)?
                        .ok_or("the handle has no run")?;
                let agent = agents.read_agent_binding(&session_id, &run_id)?;
                let parent = RunStateReader::new(reader)
                    .read_run_parentage(&run_id)?
                    .and_then(|run| run.parent_run_id)
                    .ok_or("a bridged run has no parent")?;
                Ok(Some(Peer {
                    session_id,
                    handle,
                    run_id,
                    parent,
                    state,
                    // A pack alias may now name a different definition. Only the handle
                    // addresses this conversation once its first admission has committed.
                    name: format!(
                        "{} ({})",
                        agent.name.as_str().escape_debug(),
                        agent.binding.provider_name
                    ),
                }))
            })
            .await
    }

    async fn agent_id(&self, session_id: SessionId, run_id: RunId) -> BridgeResult<AgentId> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, CallbackToolPortError>(
                    RunAgentReader::new(reader).read_agent(&session_id, &run_id)?,
                )
            })
            .await
    }
}
