//! Recovery and the race between a held child start and another session answering its chain.

use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::{EngineTick, LiveRun, RunTurn, StepFailure, step_failure};
use crate::engine::chain::raise_chain_card;
use crate::engine::ports::PortError;
use crate::engine::tick::{StepReport, StepReportKind, StepSettlement};

impl EngineTick {
    /// A decision can predate this turn's wait or its reload. Lift an approved wait in this
    /// write, or ask under the shared root after the waiting rows commit.
    pub(super) async fn check_chain(
        &self,
        live: &mut LiveRun,
        turn: &mut RunTurn,
        dispatches: &mut Vec<WorkflowStepKey>,
    ) -> Option<WorkflowRunId> {
        let steps = held_children(live);
        if steps.is_empty() {
            return None;
        }
        let run_id = live.scope.run_id;
        let result = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PortError>(
                    connection
                        .prepare_cached(
                            "SELECT root.id, root.chain_kept_going
                 FROM workflow_runs AS child
                 JOIN workflow_runs AS root ON child.chain_root_run_id = root.id
                 WHERE child.id = ?1",
                        )?
                        .query_row([run_id.text().as_str()], |row| {
                            Ok((
                                text_column(row, 0, |text| WorkflowRunId::new(&text))?,
                                row.get::<_, bool>(1)?,
                            ))
                        })?,
                )
            })
            .await;
        match result {
            Ok((_, true)) => {
                let at = WireInstant::now();
                for step in steps {
                    turn.commit
                        .resume_step(&step, None, WorkflowWaitCause::Chain, &at);
                    resume_child(live, &step);
                    dispatches.push(step);
                }
                None
            }
            Ok((root, false)) => Some(root),
            Err(error) => {
                fail_waits(live, steps, error.as_ref());
                None
            }
        }
    }

    /// Asks once for every child still held by this run.
    pub(super) async fn ask_chain(&self, live: &mut LiveRun, root: WorkflowRunId) {
        if let Err(error) =
            raise_chain_card(&self.pool, self.person_waits.cards.as_ref(), root).await
        {
            fail_waits(live, held_children(live), error.as_ref());
        }
    }
}

fn held_children(live: &LiveRun) -> Vec<WorkflowStepKey> {
    let mut steps: Vec<_> = live
        .steps
        .values()
        .filter(|step| step.wait_cause == Some(WorkflowWaitCause::Chain))
        .map(|step| step.step.clone())
        .collect();
    steps.sort_by_key(|step| step.execution_index.get());
    steps
}

/// Continues the same execution. A held start made no child, and its original driver has exited.
pub(super) fn resume_child(live: &mut LiveRun, step: &WorkflowStepKey) {
    let index = step.execution_index.get();
    live.move_step(index, WorkflowStepStatus::Running, None);
    live.steps
        .get_mut(&index)
        .expect("a resumed child step is live")
        .cancel = None;
}

fn fail_waits(live: &mut LiveRun, steps: Vec<WorkflowStepKey>, error: &dyn std::error::Error) {
    for step in steps {
        let failure = step_failure(
            live,
            &step,
            StepFailure::Failed,
            format!("Could not ask whether to keep the workflow chain going. {error}"),
        );
        live.next_batch.push(StepReport {
            step,
            at: WireInstant::now(),
            kind: StepReportKind::Settled(StepSettlement::Failed {
                failure,
                log_lines: Vec::new(),
            }),
        });
    }
}
