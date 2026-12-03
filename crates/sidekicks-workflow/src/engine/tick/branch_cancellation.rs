//! The wind-down of branches canceled together: a `firstToArrive` merge taking its winner, or a
//! park or an end stopping the run's other branches. The running losers settle as one wave; a loser
//! still in the entry line or held at the gate is canceled at once and settles on its own. A
//! member whose agent run settled on a spent account before its cancel landed hands that run back,
//! since the cancel no longer reaches it.

use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::step::events::WorkflowPhaseCancellationReason;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use tokio_util::sync::CancellationToken;

use crate::engine::ports::AgentStepRun;
use crate::engine::tick::{StepReport, StepReportKind, StepSettlement};

/// A step on a losing branch, with its cancel.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) struct BranchLoser {
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// Whether the step runs; false for a step still in the entry line or held at the gate.
    pub(crate) is_running: bool,
    /// The step's cancel.
    pub(crate) cancel: CancellationToken,
}

/// The running losers of one cancel, which settle together once the last of them has settled.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) struct BranchWave {
    /// The step whose turn decided the cancel.
    deciding: WorkflowStepKey,
    /// Why the branches were canceled.
    reason: WorkflowPhaseCancellationReason,
    /// The running losers, in loser order.
    members: Vec<WorkflowStepKey>,
    /// How many members have not settled yet.
    unsettled: usize,
}

/// What a wave answers for one report; a member's agent run handed back must be stopped.
#[must_use = "an agent run handed back keeps running until it is stopped"]
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) enum WaveSettle {
    /// A member settled and others are still winding down.
    Pending {
        /// The member's agent run, where it settled on a spent account, for the tick to stop.
        run_to_stop: Option<Box<dyn AgentStepRun>>,
    },
    /// The last member settled.
    Closed {
        /// The wave's `BranchesCanceled` on the deciding step, then each member's cancel in loser
        /// order.
        reports: Vec<StepReport>,
        /// The member's agent run, where it settled on a spent account, for the tick to stop.
        run_to_stop: Option<Box<dyn AgentStepRun>>,
    },
    /// The report is no member's settlement, handed back for the tick to write as it is.
    Passed(StepReport),
}

/// Cancels every loser of `deciding`'s turn for `reason`, answering a `Canceling` for each running
/// loser, and the wave of the running losers when there is one.
#[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
pub(crate) fn cancel_branches(
    deciding: WorkflowStepKey,
    reason: WorkflowPhaseCancellationReason,
    losers: Vec<BranchLoser>,
) -> (Vec<StepReport>, Option<BranchWave>) {
    let mut reports = Vec::new();
    let mut members = Vec::new();
    let canceled_at = WireInstant::now();
    for loser in losers {
        loser.cancel.cancel();
        if loser.is_running {
            reports.push(StepReport {
                step: loser.step.clone(),
                at: canceled_at.clone(),
                kind: StepReportKind::Canceling {
                    deciding: deciding.clone(),
                    reason,
                },
            });
            members.push(loser.step);
        }
    }
    let wave = (!members.is_empty()).then(|| BranchWave::new(deciding, reason, members));
    (reports, wave)
}

impl BranchWave {
    /// The wave of `members`, the running losers `deciding`'s turn canceled for `reason` in loser
    /// order, none of them settled yet: a cancel's own, or one the restart rebuilds from its log.
    #[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
    pub(crate) fn new(
        deciding: WorkflowStepKey,
        reason: WorkflowPhaseCancellationReason,
        members: Vec<WorkflowStepKey>,
    ) -> Self {
        Self {
            deciding,
            reason,
            unsettled: members.len(),
            members,
        }
    }

    /// Takes `report` into the wave. A member's settlement counts as canceled whatever it says, and
    /// its outputs are dropped, but an agent run kept on a spent account comes back to be stopped;
    /// every other report comes back as `Passed`.
    #[cfg_attr(not(test), expect(dead_code, reason = "the daemon's workflow engine"))]
    pub(crate) fn settle(&mut self, report: StepReport) -> WaveSettle {
        let is_member_settlement = matches!(report.kind, StepReportKind::Settled(_))
            && self.members.contains(&report.step);
        if !is_member_settlement {
            return WaveSettle::Passed(report);
        }
        let run_to_stop = if let StepReportKind::Settled(StepSettlement::AccountSpent {
            run, ..
        }) = report.kind
        {
            Some(run)
        } else {
            None
        };
        self.unsettled -= 1;
        if self.unsettled > 0 {
            return WaveSettle::Pending { run_to_stop };
        }
        let members = std::mem::take(&mut self.members);
        let branches_canceled = StepReport {
            step: self.deciding.clone(),
            at: report.at.clone(),
            kind: StepReportKind::BranchesCanceled {
                reason: self.reason,
                count: members.len(),
            },
        };
        let closed_at = report.at;
        let canceled = members.into_iter().map(|step| StepReport {
            step,
            at: closed_at.clone(),
            kind: StepReportKind::Settled(StepSettlement::Canceled {
                hold_started_at: None,
                cancellation_reason: Some(self.reason),
            }),
        });
        WaveSettle::Closed {
            reports: std::iter::once(branches_canceled).chain(canceled).collect(),
            run_to_stop,
        }
    }
}
