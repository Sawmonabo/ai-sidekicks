//! Guard narration on the original process and account. An approval also needs the
//! result of its write even when the engine must retain a possibly running turn.

use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{DaemonTurnBinding, DenialOverrideOutcome};
use sidekicks_provider::outbound_text::OutboundText;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRunStart, OpeningSource};
use crate::run::routes::ClaudeBoundRun;
use crate::session::state::LiveClaudeSession;

/// An initiating lead's process and uninterrupted payer admission.
#[derive(Clone)]
pub(crate) struct ClaudeNarrationTarget {
    /// The process that received the command or reviewer denial.
    pub(crate) owner: Weak<LiveClaudeSession>,
    /// Retired by any account move.
    pub(crate) account: Weak<()>,
    /// An approval needs the write result separately from the engine's turn admission.
    pub(crate) approval: Option<Arc<ClaudeApprovalReceipt>>,
}

impl ClaudeNarrationTarget {
    /// Verify the exact process and its uninterrupted account admission.
    pub(super) fn owns(&self, live: &Arc<LiveClaudeSession>) -> bool {
        self.owner.ptr_eq(&Arc::downgrade(live))
            && live
                .account
                .admission()
                .is_some_and(|(_, active)| active.ptr_eq(&self.account))
    }

    /// A queued writer must still target the same process, payer and turn.
    pub(crate) fn owns_turn(&self, start: &ClaudeRunStart, session: SessionId, run: RunId) -> bool {
        start
            .slots
            .live_session(session)
            .is_some_and(|live| self.owns(&live))
            && start
                .routes
                .lead_run_on(session)
                .is_some_and(|lead| lead.run_id == run)
    }
}

/// A daemon start only reports the admitted posture. Retain the approval's own
/// receipt across that call so a cut write and an accepted turn remain distinct.
#[derive(Default)]
pub(crate) struct ClaudeApprovalReceipt {
    opening: Mutex<Option<Result<(), DriverError>>>,
}

impl ClaudeApprovalReceipt {
    /// Record the write before the engine settles the new turn.
    pub(super) fn record(&self, result: Result<(), DriverError>) {
        *lock(&self.opening) = Some(result);
    }

    /// Once the write may have reached the process, a racing turn cannot take it again.
    pub(crate) fn attempted(&self) -> bool {
        lock(&self.opening).is_some()
    }

    /// A steer answers directly. An opening can start a run on a cut write, or
    /// successfully write the approval before the engine fails to record the run.
    pub(crate) fn outcome(
        &self,
        started: Result<(), DriverError>,
    ) -> Result<DenialOverrideOutcome, DriverError> {
        match lock(&self.opening).take() {
            None => started.map(|()| DenialOverrideOutcome::Delivered),
            Some(Err(uncertain)) => Err(uncertain),
            Some(Ok(())) => Ok(match started {
                Ok(()) => DenialOverrideOutcome::Delivered,
                Err(error) => DenialOverrideOutcome::ContinuationFailed(error),
            }),
        }
    }
}

impl ClaudeRunStart {
    /// The queue already opened and bound this independent turn. A process move before
    /// the input reaches its writer invalidates the guarded narration.
    pub(crate) async fn open_approved_turn(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        binding: &DaemonTurnBinding,
        target: ClaudeNarrationTarget,
        text: &OutboundText,
        uuid: String,
    ) -> Result<(), DriverError> {
        self.open_turn(
            live,
            ClaudeBoundRun {
                run_id,
                binding_id: binding.binding_id.clone(),
            },
            text,
            uuid,
            Vec::new(),
            OpeningSource::Narration(target, &binding.delivery),
        )
        .await
        .map(drop)
    }
}
