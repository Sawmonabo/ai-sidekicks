//! A direct agent's handle belongs to the caller's conversation across turns and restarts.

use std::sync::{Arc, Weak};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::agent_tree::latest_child_run;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use tokio_util::sync::CancellationToken;

use self::handles::BridgeHandle;

mod close;
mod handler;
pub(crate) mod handles;
mod wait;

type BridgeResult<T> = Result<T, CallbackToolPortError>;
type HandleKey = (SessionId, SafeInt<1>);

/// One bridge per daemon. The drivers retain the tool host, so its path back to them is weak.
pub(crate) struct AgentBridge {
    /// The run queue also used by the person's controls.
    pub(crate) queue: Weak<RunQueue>,
    /// The interrupt path used outside the tool server.
    pub(crate) interventions: Weak<InterventionService>,
    /// The providers the session's pack names.
    pub(crate) providers: Weak<ProviderRegistry>,
    /// Shares the session's foreground controls with the desktop.
    pub(crate) running: Arc<RunningCommandSets>,
    /// The daemon's read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// Writes handles with session-local numbers.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The session's log and change notifications.
    pub(crate) log: Arc<EventLogService>,
    /// The boundary of a damaged session's readable history.
    pub(crate) damage: Arc<DamagedFromSequenceReader>,
    /// Cancels outstanding waits on daemon stop.
    pub(crate) stop: CancellationToken,
    /// Changes to one handle run in order, independently of other handles and waits.
    pub(crate) operations: KeyedLock<HandleKey>,
}

struct Peer {
    session_id: SessionId,
    handle: BridgeHandle,
    name: String,
    run_id: RunId,
    state: RunState,
}

impl Peer {
    fn key(&self) -> HandleKey {
        (self.session_id, self.handle.number)
    }

    fn label(&self) -> String {
        format!("{} (h-{})", self.name, self.handle.number.get())
    }

    fn status(state: RunState) -> &'static str {
        match state {
            RunState::Queued => "queued",
            RunState::Starting => "starting",
            RunState::Running => "running",
            RunState::WaitingForApproval => "waiting for approval",
            RunState::WaitingForInput => "waiting for the person's answer",
            RunState::Pausing => "pausing",
            RunState::Paused => "paused",
            RunState::Completed => "finished",
            RunState::Failed => "failed",
            RunState::Interrupted => "interrupted",
            RunState::Stopped => "stopped",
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
                Ok(Some(Peer {
                    session_id,
                    handle,
                    run_id,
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
}
