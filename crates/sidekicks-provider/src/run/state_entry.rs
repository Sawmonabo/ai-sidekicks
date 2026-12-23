//! The run state change a driver reports: the state the run enters with what that state's event
//! carries, and the expected state, failure category and recovery condition the driver decided it
//! from. The run engine builds the whole write from it.

use std::fmt;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::orchestration::InterruptReason;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::{ProcessExit, RunFailureCategory, StopTrigger};
use sidekicks_contracts::run::events::RunStateChangeState;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::text::FreeFormText;

/// A provider's JSON answer, shared across delivery retries and kept out of diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct StructuredRunOutput(Arc<str>);

impl StructuredRunOutput {
    /// The complete JSON document, including a literal `null` when the provider returned it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&Value> for StructuredRunOutput {
    fn from(value: &Value) -> Self {
        Self(value.to_string().into())
    }
}

impl TryFrom<&str> for StructuredRunOutput {
    type Error = serde_json::Error;

    fn try_from(text: &str) -> Result<Self, Self::Error> {
        let document = serde_json::from_str::<&serde_json::value::RawValue>(text)?;
        Ok(Self(document.get().into()))
    }
}

impl fmt::Debug for StructuredRunOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StructuredRunOutput")
            .finish_non_exhaustive()
    }
}

/// The state a change enters, with what that state's event carries beyond the transition itself.
#[derive(Clone, Debug, PartialEq)]
pub enum RunStateEntry {
    /// Into `starting`.
    Starting,
    /// Into `running`, stamped with the effective posture where it is final.
    Running {
        /// The effective posture, with the workspace root resolved.
        execution_posture: Option<ExecutionPosture>,
    },
    /// Into `waitingForApproval`.
    WaitingForApproval,
    /// Into `waitingForInput`.
    WaitingForInput,
    /// Into `pausing`.
    Pausing,
    /// Into `paused`.
    Paused,
    /// Into `completed`.
    Completed {
        /// Set only on a terminal the daemon itself closed.
        intended_close: Option<True>,
        /// The run's schema-constrained answer, stored locally beside the completion.
        structured_output: Option<StructuredRunOutput>,
    },
    /// Into `interrupted`.
    Interrupted {
        /// Set only on a terminal the daemon itself closed.
        intended_close: Option<True>,
        /// Why the daemon itself interrupted the run; `None` for a person's interrupt.
        trigger: Option<InterruptReason>,
    },
    /// Into `stopped`.
    Stopped {
        /// Set only on a terminal the daemon itself closed.
        intended_close: Option<True>,
        /// Why the daemon itself stopped the run.
        trigger: Option<StopTrigger>,
    },
    /// Into `failed`.
    Failed {
        /// Set only on a terminal the daemon itself closed.
        intended_close: Option<True>,
        /// The run's typed failure cause.
        failure_cause: Option<RunFailureCause>,
        /// The provider's own words on why it failed the run.
        provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// The provider process that ended on its own under the turn, and how it ended where that
        /// was read; boxed, as the largest member of any state's entry.
        process_exit: Option<Box<ProviderProcessExit>>,
    },
}

/// A provider process that ended on its own under a run: whose process it was, and how it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderProcessExit {
    /// The provider whose process ended.
    pub provider: ProviderId,
    /// How it ended; `None` where how it ended could not be read.
    pub exit: Option<ProcessExit>,
}

/// One state change a driver reports on a run: the state it enters with what that state's event
/// carries, and the failure category and recovery condition it carries. With `expected_state`, the
/// change is refused unless the run is in that state when it is read.
#[derive(Clone, Debug, PartialEq)]
pub struct RunStateReport {
    /// The run.
    pub run_id: RunId,
    /// The state the run must be in when it is read, where the driver decided from one.
    pub expected_state: Option<RunState>,
    /// Why the run failed.
    pub failure_category: Option<RunFailureCategory>,
    /// Why the run needs recovery before it can go on.
    pub recovery_condition: Option<RecoveryCondition>,
    /// The state it enters and that state's own members.
    pub entry: RunStateEntry,
}

impl RunStateReport {
    /// A change of `run_id` into `entry`, from whatever state it is in, with no failure category
    /// or recovery condition.
    pub fn new(run_id: RunId, entry: RunStateEntry) -> Self {
        Self {
            run_id,
            expected_state: None,
            failure_category: None,
            recovery_condition: None,
            entry,
        }
    }
}

impl RunStateEntry {
    /// The state the change enters.
    pub fn state(&self) -> RunStateChangeState {
        match self {
            Self::Starting => RunStateChangeState::Starting,
            Self::Running { .. } => RunStateChangeState::Running,
            Self::WaitingForApproval => RunStateChangeState::WaitingForApproval,
            Self::WaitingForInput => RunStateChangeState::WaitingForInput,
            Self::Pausing => RunStateChangeState::Pausing,
            Self::Paused => RunStateChangeState::Paused,
            Self::Completed { .. } => RunStateChangeState::Completed,
            Self::Interrupted { .. } => RunStateChangeState::Interrupted,
            Self::Stopped { .. } => RunStateChangeState::Stopped,
            Self::Failed { .. } => RunStateChangeState::Failed,
        }
    }
}
