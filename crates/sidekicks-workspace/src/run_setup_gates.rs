//! The checks a run passes between admission and its provider's start, and the hooks that release
//! what they hold once the run ends.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::settle_all::{SettleFailures, settle_all};

pub mod execution_root;

/// The run a setup gate checks. Its workspace is the session's own live one: the one the send
/// that started it named, else its parent's for a helper the provider started, else the session's
/// newest.
#[derive(Clone, Debug)]
pub struct RunSetupContext {
    /// The run.
    pub run_id: RunId,
    /// Its session.
    pub session_id: SessionId,
    /// The words of the queue item the run was admitted from, a message's or a plan message's;
    /// absent for a review and for a turn the daemon started itself.
    pub opening_words: Option<MessageContent>,
    /// The workspace the send that started the run bound it to; absent where none was named.
    pub workspace_id: Option<WorkspaceId>,
    /// A helper or workflow step inherits its parent's folder without starting a new checkout.
    pub parent_run: Option<ParentRun>,
    /// The posture the run runs at: the one it was requested at, or a daemon turn's session's.
    pub execution_posture: ExecutionPosture,
}

/// Which run supplies a child's permission and writable roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildPostureSource {
    /// A provider's native helper runs under its parent's current grant.
    Parent,
    /// An independent agent has its own admission, even in a shared checkout.
    Agent,
    /// A held run or direct retry rechecks the exact run's grant and checkout.
    Retained(RunId),
}

/// The run a child came from, and the authority for this admission.
#[derive(Clone, Copy, Debug)]
pub struct ParentRun {
    /// The child's authority is distinct from where it works.
    pub posture_source: ChildPostureSource,
    /// The workflow whose level and checkout are pinned, including for nested helpers.
    pub workflow_run_id: Option<sidekicks_contracts::workflow::run::id::WorkflowRunId>,
    /// The parent run.
    pub run_id: RunId,
    /// The inherited workspace, or the retained run's own, absent for an unbound run.
    pub workspace_id: Option<WorkspaceId>,
}

/// How a run ended, handed to every terminal hook as the cause of what it releases.
#[derive(Clone, Debug)]
pub struct RunTerminalContext {
    /// The run.
    pub run_id: RunId,
    /// Its session.
    pub session_id: SessionId,
    /// The state it ended in, a terminal one or `interrupted` after a failed continue.
    pub terminal_state: RunState,
    /// The run version that ended.
    pub run_version: i64,
}

/// Why a gate refused a run or a terminal hook failed.
#[derive(Debug, thiserror::Error)]
pub enum RunSetupGateError {
    /// A refusal with its code, which the run's failure cause carries with its words.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// Any other failure, which the run's failure cause carries by its words alone.
    #[error(transparent)]
    Failed(Box<dyn Error + Send + Sync>),
}

/// The terminal hooks that failed once a run ended, with the run and the state it ended in.
#[derive(Debug, thiserror::Error)]
#[error(
    "a terminal hook failed after run {} ended {}",
    .run_id,
    <&'static str>::from(*.terminal_state)
)]
pub struct RunTerminalReleaseError {
    /// The run that ended.
    pub(crate) run_id: RunId,
    /// The state it ended in.
    pub(crate) terminal_state: RunState,
    /// Every hook that failed.
    #[source]
    pub(crate) failures: Box<SettleFailures<RunSetupGateError>>,
}

/// A check a run must pass in `starting` before its provider starts it. A failure from
/// `assert_run_ready` ends the run `failed` with that failure as its cause; `on_run_terminal` runs
/// once for each run version that ends, whatever ended it, and again for an interrupted run whose
/// continue failed after the gates ran, which leaves it at that end.
pub trait RunSetupGate: Send + Sync {
    /// Checks the run, failing when it may not start.
    fn assert_run_ready<'a>(
        &'a self,
        context: &'a RunSetupContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>>;

    /// Releases what the gate held for the run once it ended; holds nothing by default. It runs
    /// with no hold of the run's session, so it may take a workspace's preparation hold.
    fn on_run_terminal<'a>(
        &'a self,
        _context: &'a RunTerminalContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The registered gates, in registration order; one entry per gate a feature registers at start.
#[derive(Default)]
pub struct RunSetupGates {
    /// The gates, in registration order.
    gates: Vec<Arc<dyn RunSetupGate>>,
}

impl RunSetupGates {
    /// Adds `gate` after every gate registered before it.
    pub fn register(&mut self, gate: Arc<dyn RunSetupGate>) {
        self.gates.push(gate);
    }

    /// Runs every gate in registration order; the first gate's failure stops the rest and is
    /// returned.
    pub async fn assert_run_ready(
        &self,
        context: &RunSetupContext,
    ) -> Result<(), RunSetupGateError> {
        for gate in &self.gates {
            gate.assert_run_ready(context).await?;
        }
        Ok(())
    }

    /// Runs every terminal hook in reverse registration order. A hook that fails does not stop the
    /// rest; once all have run, their failures return together, beside the run and how it ended.
    /// The caller holds no session's appends.
    pub async fn release_for_terminal(
        &self,
        context: &RunTerminalContext,
    ) -> Result<(), RunTerminalReleaseError> {
        let mut outcomes = Vec::with_capacity(self.gates.len());
        for gate in self.gates.iter().rev() {
            outcomes.push(gate.on_run_terminal(context).await);
        }
        settle_all(
            outcomes,
            "releasing what a run's setup gates held once it ended",
        )
        .map(drop)
        .map_err(|failures| RunTerminalReleaseError {
            run_id: context.run_id,
            terminal_state: context.terminal_state,
            failures: Box::new(failures),
        })
    }
}
