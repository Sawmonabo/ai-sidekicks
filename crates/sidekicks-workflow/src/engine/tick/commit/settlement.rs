//! How the commit ends a step: a completed step's outputs, log and kept values stored; a failed
//! step's row and events, then what its node's failure route decides; a wait on a person stored
//! before anyone is asked; a wait on a spent account; a cancel; and a stop the daemon's stop cut.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::events::WorkflowGateReachedPayload;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_contracts::workflow::run::step::events::suspended::WorkflowPhaseSuspendedPayload;
use sidekicks_contracts::workflow::run::step::events::{
    WorkflowPassedOnOutput, WorkflowPhaseCancellationReason, WorkflowPhaseCompletedPayload,
    WorkflowPhaseFailedPayload, WorkflowStepCanceledPayload, WorkflowStepCompletedPayload,
    WorkflowStepFailedPayload, WorkflowStepPublication, WorkflowStepStoppedPayload,
};
use sidekicks_contracts::workflow::run::step::record::{
    WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP, WorkflowCost, WorkflowPayloadRef, WorkflowStepKey,
};

use super::{
    ReportedStep, RunTurnCommit, SettlementAnswer, SettlementWriteFailure, StepMove,
    held_milliseconds,
};
use crate::definitions::kept_values::kept_value_statements;
use crate::engine::event_record::StepEnding;
use crate::engine::payload_reservations::ReservedPayloadError;
use crate::engine::tick::dispatch::error_members;
use crate::engine::tick::run_status::whole_milliseconds_between;
use crate::engine::tick::step_failure::{StepFailureRoute, route_step_failure, step_failure_error};
use crate::engine::tick::{ParkedAgentRun, StepSettlement};
use crate::engine::waits::{open_person_wait, suspended_payload};
use crate::kinds::records::{StepRecords, StepRunVariable};
use crate::kinds::{PersonAsk, PersonWait, StepFailure};
use crate::runs::record::summary_statement;
use crate::runs::step_payload::{StepPayloadWriteError, join_step_outputs};
use crate::runs::step_rows::{
    FailedStepRow, cancel_step, fail_step, stop_step, succeed_step, wait_step_on_account,
    wait_step_on_chain_or_timer, wait_step_on_person,
};

/// One run variable as a step's stored run variables hold it, one item each.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredRunVariable {
    /// The variable's name.
    pub(crate) name: String,
    /// Its value.
    pub(crate) value: Value,
    /// Whether later runs of the workflow read it too.
    pub(crate) is_kept: bool,
}

/// The refs of a parked step's log lines and run variables, each `None` where it holds none.
type ParkedRecordRefs = (Option<WorkflowPayloadRef>, Option<WorkflowPayloadRef>);

/// A completed step's output ref, its log ref, its run variables' ref where it set any, and each
/// variable it keeps by name beside the reference JSON a value above the inline cap is kept as and
/// the artifact that names.
type CompletedPayloads<'variables> = (
    WorkflowPayloadRef,
    WorkflowPayloadRef,
    Option<WorkflowPayloadRef>,
    Vec<(
        &'variables str,
        &'variables StepRunVariable,
        Option<(Value, ArtifactId)>,
    )>,
);

impl RunTurnCommit {
    /// Ends `step` at `at` as `settlement` says, for `reported`, and answers what the tick keeps.
    pub(super) async fn settle(
        &mut self,
        step: WorkflowStepKey,
        at: &WireInstant,
        settlement: StepSettlement,
        reported: &ReportedStep<'_>,
    ) -> Result<SettlementAnswer, SettlementWriteFailure> {
        match settlement {
            StepSettlement::Completed {
                admission: _admission,
                outputs,
                cost,
                records,
                publication,
            } => {
                let answer = self
                    .complete(step, at, outputs, cost, records, publication)
                    .await?;
                self.counts.moved(
                    Some(reported.standing()),
                    (WorkflowStepStatus::Succeeded, None),
                );
                Ok(answer)
            }
            StepSettlement::Failed { failure, log_lines } => {
                self.fail(step, at, failure, log_lines, reported).await
            }
            StepSettlement::Stopped => {
                let session_id = self.keys.session_id;
                self.statements.push(stop_step(
                    &step,
                    at,
                    cut_hold_milliseconds(reported.last_hold_report_at, at),
                ));
                self.push(
                    at,
                    SessionEvent::WorkflowStepStopped(step_payload!(
                        WorkflowStepStoppedPayload,
                        session_id,
                        step,
                    )),
                );
                self.counts.moved(
                    Some(reported.standing()),
                    (WorkflowStepStatus::Stopped, None),
                );
                self.counts.stop_parked();
                self.moves
                    .push((step, StepMove::Settled(StepEnding::Stopped)));
                Ok(SettlementAnswer::Stopped)
            }
            StepSettlement::PersonWait {
                wait,
                admission,
                log_lines,
            } => {
                let PersonWait { ask, timeout } = wait;
                let opened = match open_person_wait(&ask, timeout, at.clone()) {
                    Ok(opened) => opened,
                    Err(failure) => return self.fail(step, at, failure, log_lines, reported).await,
                };
                let mut written = Vec::new();
                let log_ref = match self.write_log(&step, log_lines, &mut written).await {
                    Ok(log_ref) => log_ref,
                    Err(error) => return Err(write_failure(error, written)),
                };
                self.artifact_ids.extend(written);
                self.statements.push(wait_step_on_person(
                    &step,
                    opened.cause,
                    opened.wait_id,
                    &opened.started_at,
                    opened.deadline_at.as_ref(),
                    &log_ref,
                ));
                self.push(
                    at,
                    SessionEvent::WorkflowPhaseSuspended(suspended_payload(
                        self.keys.session_id,
                        &step,
                        &opened,
                        &ask,
                        &log_ref,
                    )),
                );
                if matches!(ask, PersonAsk::Approval { .. }) {
                    self.push(
                        at,
                        SessionEvent::WorkflowGateReached(run_payload!(
                            WorkflowGateReachedPayload,
                            self.keys,
                            step.workflow_run_id,
                        )),
                    );
                }
                self.counts.moved(
                    Some(reported.standing()),
                    (WorkflowStepStatus::Waiting, Some(opened.cause)),
                );
                let wait_opened = StepMove::WaitOpened {
                    cause: opened.cause,
                    deadline_at: opened.deadline_at.clone(),
                };
                self.moves
                    .push((step.clone(), StepMove::Settled(StepEnding::PersonWait)));
                self.moves.push((step, wait_opened));
                Ok(SettlementAnswer::PersonWait {
                    opened,
                    ask,
                    admission,
                })
            }
            StepSettlement::Timer(resume_at) => {
                self.statements
                    .push(wait_step_on_chain_or_timer(&step, at, Some(&resume_at)));
                self.push(
                    at,
                    SessionEvent::WorkflowPhaseSuspended(WorkflowPhaseSuspendedPayload::Timer {
                        session_id: self.keys.session_id,
                        workflow_run_id: step.workflow_run_id,
                        node_id: step.node_id.clone(),
                        attempt: step.attempt,
                        execution_index: step.execution_index,
                        provider_account_id: None,
                        resume_at: resume_at.clone(),
                        wait_deadline_at: None,
                        wait_id: None,
                        log_ref: None,
                        run_variables_ref: None,
                        prompt: None,
                        input_schema: None,
                    }),
                );
                self.counts.moved(
                    Some(reported.standing()),
                    (WorkflowStepStatus::Waiting, Some(WorkflowWaitCause::Timer)),
                );
                self.moves.push((
                    step,
                    StepMove::WaitOpened {
                        cause: WorkflowWaitCause::Timer,
                        deadline_at: None,
                    },
                ));
                Ok(SettlementAnswer::Timer(resume_at))
            }
            StepSettlement::ChainHeld => {
                self.statements
                    .push(wait_step_on_chain_or_timer(&step, at, None));
                self.push(
                    at,
                    SessionEvent::WorkflowPhaseSuspended(WorkflowPhaseSuspendedPayload::Chain {
                        session_id: self.keys.session_id,
                        workflow_run_id: step.workflow_run_id,
                        node_id: step.node_id.clone(),
                        attempt: step.attempt,
                        execution_index: step.execution_index,
                        provider_account_id: None,
                        resume_at: None,
                        wait_deadline_at: None,
                        wait_id: None,
                        log_ref: None,
                        run_variables_ref: None,
                        prompt: None,
                        input_schema: None,
                    }),
                );
                self.counts.moved(
                    Some(reported.standing()),
                    (WorkflowStepStatus::Waiting, Some(WorkflowWaitCause::Chain)),
                );
                self.moves.push((
                    step,
                    StepMove::WaitOpened {
                        cause: WorkflowWaitCause::Chain,
                        deadline_at: None,
                    },
                ));
                Ok(SettlementAnswer::ChainHeld)
            }
            StepSettlement::AccountSpent {
                provider_account_id,
                resets_at,
                run,
                records,
            } => {
                let mut written = Vec::new();
                let stored = self
                    .write_parked_records(&step, &records, &mut written)
                    .await;
                let refs = match stored {
                    Ok(refs) => refs,
                    Err(error) => return Err(write_failure(error, written)),
                };
                self.artifact_ids.extend(written);
                self.statements.push(wait_step_on_account(
                    &step,
                    &provider_account_id,
                    at,
                    resets_at.as_ref(),
                    cut_hold_milliseconds(reported.last_hold_report_at, at),
                ));
                let suspended =
                    account_suspended(self, &step, provider_account_id, resets_at.clone(), refs);
                self.push(at, suspended);
                self.counts.moved(
                    Some(reported.standing()),
                    (
                        WorkflowStepStatus::Waiting,
                        Some(WorkflowWaitCause::Account),
                    ),
                );
                self.moves
                    .push((step.clone(), StepMove::Settled(StepEnding::AccountSpent)));
                self.moves.push((
                    step,
                    StepMove::WaitOpened {
                        cause: WorkflowWaitCause::Account,
                        deadline_at: None,
                    },
                ));
                Ok(SettlementAnswer::AccountSpent {
                    parked: ParkedAgentRun { run, records },
                    resume_at: resets_at,
                })
            }
            StepSettlement::Canceled {
                hold_started_at,
                cancellation_reason: wave_reason,
            } => {
                let memory_wait_ms =
                    held_milliseconds(hold_started_at.as_ref(), reported.last_hold_report_at, at);
                // Only a running wave wrote a canceling phase. A held cancellation
                // records its cause on the step without failing a phase.
                let cancellation_reason = wave_reason.or(reported.held_cancellation);
                let readying_event = self.cancel(
                    step,
                    at,
                    memory_wait_ms,
                    cancellation_reason,
                    reported.standing(),
                    wave_reason.is_some(),
                );
                Ok(SettlementAnswer::Canceled {
                    readying_event,
                    cancellation_reason,
                })
            }
        }
    }

    /// Writes the cancel of `step` for `cancellation_reason`, standing as `standing` before it, at
    /// `at` with `memory_wait_ms` added to its memory wait: its row, `workflow.phase.failed` where
    /// it `fails_phase` as part of a wave caused by failure or a person's cancel, then
    /// `workflow.step.canceled`, both carrying the cause, and answers the index of the last.
    pub(super) fn cancel(
        &mut self,
        step: WorkflowStepKey,
        at: &WireInstant,
        memory_wait_ms: u64,
        cancellation_reason: Option<WorkflowPhaseCancellationReason>,
        standing: (WorkflowStepStatus, Option<WorkflowWaitCause>),
        fails_phase: bool,
    ) -> usize {
        self.statements
            .push(cancel_step(&step, at, memory_wait_ms, cancellation_reason));
        let session_id = self.keys.session_id;
        if fails_phase
            && let Some(
                WorkflowPhaseCancellationReason::SiblingFailure
                | WorkflowPhaseCancellationReason::RunCanceled,
            ) = cancellation_reason
        {
            self.push(
                at,
                SessionEvent::WorkflowPhaseFailed(step_payload!(
                    WorkflowPhaseFailedPayload,
                    session_id,
                    step,
                    cancellation_reason: cancellation_reason,
                )),
            );
        }
        self.push(
            at,
            SessionEvent::WorkflowStepCanceled(step_payload!(
                WorkflowStepCanceledPayload,
                session_id,
                step,
                cancellation_reason: cancellation_reason,
                readied: Vec::new(),
            )),
        );
        let readying_event = self.events.len() - 1;
        self.counts
            .moved(Some(standing), (WorkflowStepStatus::Canceled, None));
        self.moves
            .push((step, StepMove::Settled(StepEnding::Canceled)));
        readying_event
    }

    /// Stores a completed step's outputs, log and cost, and each run variable it keeps for later
    /// runs, in the turn's write.
    async fn complete(
        &mut self,
        step: WorkflowStepKey,
        at: &WireInstant,
        outputs: Vec<Vec<WorkflowItem>>,
        cost: Option<WorkflowCost>,
        records: StepRecords,
        publication: Option<WorkflowStepPublication>,
    ) -> Result<SettlementAnswer, SettlementWriteFailure> {
        let advisories = records.advisories();
        let StepRecords {
            log_lines,
            run_variables,
            ..
        } = records;
        let mut written = Vec::new();
        let stored = self
            .write_completed(&step, &outputs, log_lines, &run_variables, &mut written)
            .await;
        let (output_ref, log_ref, run_variables_ref, kept) = match stored {
            Ok(stored) => stored,
            Err(error) => return Err(write_failure(error, written)),
        };
        self.artifact_ids.extend(written);
        let session_id = self.keys.session_id;
        let completed = step_payload!(
            WorkflowStepCompletedPayload,
            session_id,
            step,
            output_ref: output_ref,
            log_ref: log_ref,
            cost: cost,
            output_item_counts: outputs.iter().map(|items| SafeInt::from_usize(items.len())).collect(),
            run_variables_ref: run_variables_ref,
            publication: publication,
            advisories: advisories,
            readied: Vec::new(),
        );
        self.statements.push(succeed_step(&step, at, &completed));
        self.statements.extend(summary_statement(
            step.workflow_run_id,
            completed.publication.as_ref(),
        ));
        if let Some(kept_write) = kept_value_statements(
            self.keys.definition_id,
            step.workflow_run_id,
            kept.iter().map(|(name, variable, kept_in)| match kept_in {
                Some((reference, artifact_id)) => (*name, reference, Some(*artifact_id)),
                None => (*name, &variable.value, None),
            }),
            at,
        ) {
            self.kept_reads
                .extend_at(self.statements.len(), kept_write.reads);
            self.statements.extend(kept_write.statements);
        }
        self.push(
            at,
            SessionEvent::WorkflowPhaseCompleted(step_payload!(
                WorkflowPhaseCompletedPayload,
                session_id,
                step,
            )),
        );
        self.push(at, SessionEvent::WorkflowStepCompleted(completed));
        let readying_event = self.events.len() - 1;
        self.moves
            .push((step, StepMove::Settled(StepEnding::Completed)));
        Ok(SettlementAnswer::Completed {
            readying_event,
            outputs,
            run_variables,
        })
    }

    /// The refs of a completed step's outputs, log and run variables, the last `None` where it set
    /// none, and each variable it keeps beside the reference a value above the inline cap is kept
    /// as, writing every artifact into `written`.
    async fn write_completed<'variables>(
        &mut self,
        step: &WorkflowStepKey,
        outputs: &[Vec<WorkflowItem>],
        log_lines: Vec<String>,
        run_variables: &'variables BTreeMap<String, StepRunVariable>,
        written: &mut Vec<ArtifactId>,
    ) -> Result<CompletedPayloads<'variables>, ReservedPayloadError> {
        let output_ref = self
            .write_payload(step, &join_step_outputs(outputs), written)
            .await?;
        let log_ref = self.write_log(step, log_lines, written).await?;
        let run_variables_ref = self
            .write_run_variables(step, run_variables, written)
            .await?;
        let mut kept = Vec::new();
        for (name, variable) in run_variables {
            if !variable.is_kept {
                continue;
            }
            let measured_bytes =
                json_utf8_byte_length(&variable.value).map_err(StepPayloadWriteError::Json)?;
            let reference = if measured_bytes <= WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP {
                None
            } else {
                let item = WorkflowItem {
                    json: AnyValue(variable.value.clone()),
                    binary: None,
                    paired_item: None,
                    error: None,
                };
                let reference = self.write_payload(step, &[item], written).await?;
                let artifact_id = match &reference {
                    WorkflowPayloadRef::Artifact { artifact_id, .. } => Some(*artifact_id),
                    WorkflowPayloadRef::Inline { .. } => None,
                }
                .expect("a value above the inline cap is written as an artifact");
                Some((
                    serde_json::to_value(&reference)
                        .expect("a payload ref writes as JSON, its items being JSON values"),
                    artifact_id,
                ))
            };
            kept.push((name.as_str(), variable, reference));
        }
        Ok((output_ref, log_ref, run_variables_ref, kept))
    }

    /// The refs of the log lines and the run variables a parked step's `records` hold, each
    /// `None` where it holds none, writing every artifact into `written`.
    async fn write_parked_records(
        &mut self,
        step: &WorkflowStepKey,
        records: &StepRecords,
        written: &mut Vec<ArtifactId>,
    ) -> Result<ParkedRecordRefs, ReservedPayloadError> {
        let log_ref = if records.log_lines.is_empty() {
            None
        } else {
            Some(
                self.write_log(step, records.log_lines.clone(), written)
                    .await?,
            )
        };
        let run_variables_ref = self
            .write_run_variables(step, &records.run_variables, written)
            .await?;
        Ok((log_ref, run_variables_ref))
    }

    /// The ref of `run_variables`, one item each, `None` where there are none, writing any
    /// artifact into `written`.
    async fn write_run_variables(
        &mut self,
        step: &WorkflowStepKey,
        run_variables: &BTreeMap<String, StepRunVariable>,
        written: &mut Vec<ArtifactId>,
    ) -> Result<Option<WorkflowPayloadRef>, ReservedPayloadError> {
        if run_variables.is_empty() {
            return Ok(None);
        }
        let items: Vec<WorkflowItem> = run_variables
            .iter()
            .map(|(name, variable)| WorkflowItem {
                json: AnyValue(
                    serde_json::to_value(StoredRunVariable {
                        name: name.clone(),
                        value: variable.value.clone(),
                        is_kept: variable.is_kept,
                    })
                    .expect("a run variable writes as JSON, its value being a JSON value"),
                ),
                binary: None,
                paired_item: None,
                error: None,
            })
            .collect();
        Ok(Some(self.write_payload(step, &items, written).await?))
    }

    /// Writes a failed step's row and events, then answers what its node's failure route decides.
    async fn fail(
        &mut self,
        step: WorkflowStepKey,
        at: &WireInstant,
        failure: StepFailure,
        log_lines: Vec<String>,
        reported: &ReportedStep<'_>,
    ) -> Result<SettlementAnswer, SettlementWriteFailure> {
        let route = route_step_failure(
            reported.node,
            reported.spec,
            &step,
            &failure,
            reported.inputs,
        );
        let mut written = Vec::new();
        let log_ref = match self.write_log(&step, log_lines, &mut written).await {
            Ok(log_ref) => log_ref,
            Err(error) => return Err(write_failure(error, written)),
        };
        let output = match &route {
            StepFailureRoute::PassOn { outputs } => {
                match self
                    .write_payload(&step, &join_step_outputs(outputs), &mut written)
                    .await
                {
                    Ok(output_ref) => Some((output_ref, outputs.iter().map(Vec::len).collect())),
                    Err(error) => return Err(write_failure(error, written)),
                }
            }
            StepFailureRoute::Retry { .. } | StepFailureRoute::Park | StepFailureRoute::End => None,
        };
        self.artifact_ids.extend(written);
        let mut error = step_failure_error(&reported.node.id, &failure);
        let failed_item_index = *error_members(&mut error).2;
        let run_error = matches!(route, StepFailureRoute::End).then(|| error.clone());
        let (decline_reason, declined_at, process_exit) = match &failure {
            StepFailure::Declined { words, at } => (words.clone(), Some(at.clone()), None),
            StepFailure::Process { exit, .. } => (None, None, Some((**exit).clone())),
            StepFailure::Failed(_) | StepFailure::OutcomeUnknown(_) | StepFailure::EndsRun(_) => {
                (None, None, None)
            }
        };
        self.statements.push(fail_step(
            &step,
            &FailedStepRow {
                finished_at: at,
                error: &error,
                decline_reason: decline_reason.as_ref(),
                declined_at: declined_at.as_ref(),
                process_exit: process_exit.as_ref(),
                output: output
                    .as_ref()
                    .map(|(output_ref, output_lengths): &(_, Vec<usize>)| {
                        (output_ref, output_lengths.as_slice())
                    }),
                log_ref: &log_ref,
                memory_wait_ms: cut_hold_milliseconds(reported.last_hold_report_at, at),
            },
        ));
        let session_id = self.keys.session_id;
        self.push(
            at,
            SessionEvent::WorkflowPhaseFailed(step_payload!(
                WorkflowPhaseFailedPayload,
                session_id,
                step,
                cancellation_reason: None,
            )),
        );
        self.push(
            at,
            SessionEvent::WorkflowStepFailed(step_payload!(
                WorkflowStepFailedPayload,
                session_id,
                step,
                error: error,
                failed_item_index: failed_item_index,
                decline_reason: decline_reason,
                declined_at: declined_at,
                process_exit: process_exit,
                log_ref: log_ref,
                passed_on: output.map(|(output_ref, output_lengths)| WorkflowPassedOnOutput {
                    output_ref,
                    output_item_counts: output_lengths
                        .into_iter()
                        .map(SafeInt::from_usize)
                        .collect(),
                }),
                readied: Vec::new(),
            )),
        );
        let readying_event = self.events.len() - 1;
        self.counts.moved(
            Some(reported.standing()),
            (WorkflowStepStatus::Failed, None),
        );
        if matches!(route, StepFailureRoute::Park) {
            self.counts.parked();
        }
        self.moves
            .push((step, StepMove::Settled(StepEnding::Failed(failure))));
        Ok(match route {
            StepFailureRoute::Retry { wait } => SettlementAnswer::Retry { wait },
            StepFailureRoute::PassOn { outputs } => SettlementAnswer::PassOn {
                readying_event,
                outputs,
            },
            StepFailureRoute::Park => SettlementAnswer::Park,
            StepFailureRoute::End => SettlementAnswer::End {
                error: run_error.expect("an end keeps its step's error for the run"),
            },
        })
    }

    /// `log_lines` as `step`'s log ref, one item per line.
    async fn write_log(
        &mut self,
        step: &WorkflowStepKey,
        log_lines: Vec<String>,
        written: &mut Vec<ArtifactId>,
    ) -> Result<WorkflowPayloadRef, ReservedPayloadError> {
        let items: Vec<WorkflowItem> = log_lines
            .into_iter()
            .map(|line| WorkflowItem {
                json: AnyValue(json!({ "line": line })),
                binary: None,
                paired_item: None,
                error: None,
            })
            .collect();
        self.write_payload(step, &items, written).await
    }

    /// `items` as a payload ref of `step`, an artifact above the inline cap under a reserved id,
    /// which goes into `written`.
    async fn write_payload(
        &mut self,
        step: &WorkflowStepKey,
        items: &[WorkflowItem],
        written: &mut Vec<ArtifactId>,
    ) -> Result<WorkflowPayloadRef, ReservedPayloadError> {
        let payload = self.store_payload(step, items).await?;
        if let WorkflowPayloadRef::Artifact { artifact_id, .. } = &payload {
            written.push(*artifact_id);
        }
        Ok(payload)
    }
}

/// The `workflow.phase.suspended` of `step` waiting on the spent account `provider_account_id`,
/// resuming at `resume_at` where one is armed, with the refs of the records the step kept.
fn account_suspended(
    commit: &RunTurnCommit,
    step: &WorkflowStepKey,
    provider_account_id: ProviderAccountId,
    resume_at: Option<WireInstant>,
    (log_ref, run_variables_ref): ParkedRecordRefs,
) -> SessionEvent {
    SessionEvent::WorkflowPhaseSuspended(WorkflowPhaseSuspendedPayload::Account {
        session_id: commit.keys.session_id,
        workflow_run_id: step.workflow_run_id,
        node_id: step.node_id.clone(),
        attempt: step.attempt,
        execution_index: step.execution_index,
        provider_account_id,
        resume_at,
        wait_deadline_at: None,
        wait_id: None,
        log_ref,
        run_variables_ref,
        prompt: None,
        input_schema: None,
    })
}

/// The whole milliseconds since a hold's last report at `last_hold_report_at` to `at`, which a
/// settlement that cuts the hold adds to the step's memory wait; 0 for a step the gate was not
/// holding.
fn cut_hold_milliseconds(last_hold_report_at: Option<&WireInstant>, at: &WireInstant) -> u64 {
    last_hold_report_at.map_or(0, |since| whole_milliseconds_between(since, at))
}

/// The settlement's write failure, with each artifact it wrote before failing.
fn write_failure(error: ReservedPayloadError, written: Vec<ArtifactId>) -> SettlementWriteFailure {
    SettlementWriteFailure {
        error,
        artifact_ids: written,
    }
}

#[cfg(test)]
mod tests;
