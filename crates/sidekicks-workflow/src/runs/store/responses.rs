//! The run and step records as the client reads them. Each status has its own members on
//! the wire, so a settled step never carries a live wait and a parked run never gains a duration.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowEdge;
use sidekicks_contracts::workflow::definition::handle::{
    WorkflowHandleType, parse_workflow_handle,
};
use sidekicks_contracts::workflow::run::attention::{
    WorkflowRunAttentionEntry, WorkflowRunAttentionListResponse,
};
use sidekicks_contracts::workflow::run::list::{
    WorkflowAccountWaitingRunSummary, WorkflowEndedRunSummary, WorkflowFailedRunSummary,
    WorkflowGoingRunSummary, WorkflowPersonWaitingRunSummary, WorkflowRunSummary,
    WorkflowStoppedRunSummary, WorkflowTimerWaitingRunSummary, WorkflowWaitingRunSummary,
};
use sidekicks_contracts::workflow::run::records::{
    WorkflowEdgeItemCount, WorkflowEndedRunReadResponse, WorkflowFailedRunReadResponse,
    WorkflowGoingRunReadResponse, WorkflowRunReadResponse, WorkflowStoppedRunReadResponse,
    WorkflowSucceededRunReadResponse,
};
use sidekicks_contracts::workflow::run::status::{
    WorkflowRunStatus, WorkflowStepStatus, WorkflowWaitCause,
};
use sidekicks_contracts::workflow::run::step::record::{
    WorkflowAccountWaitingStep, WorkflowApprovalWaitingStep, WorkflowChainWaitingStep,
    WorkflowFailedStep, WorkflowFormWaitingStep, WorkflowReplyWaitingStep, WorkflowSettledStep,
    WorkflowSpentAccount, WorkflowStep, WorkflowTimerWaitingStep, WorkflowWaitingStep,
};

use super::methods::{ProviderWords, ReadError};
use super::{StoredWorkflowRunListEntry, StoredWorkflowRunRead};
use crate::runs::attention::{StoredWorkflowRunAttentionEntry, StoredWorkflowRunAttentionList};
use crate::runs::record::StoredWorkflowStep;
use crate::runs::spent_account::SpentAccountColumns;

/// The first run of the chain, the graph's counts and every step of the run, in order.
pub(super) fn read_response(
    record: StoredWorkflowRunRead,
    words: &ProviderWords,
) -> Result<WorkflowRunReadResponse, ReadError> {
    let StoredWorkflowRunRead {
        run,
        steps,
        chain_root,
        chain_question,
        fix_session_id,
        execution_context_captured,
        review,
        edges,
        cost,
        live_step,
    } = record;
    let edge_item_counts = count_edge_items(edges, &steps)?;
    let steps = steps
        .into_iter()
        .map(|step| step_response(step, words))
        .collect::<Result<_, _>>()?;
    macro_rules! read {
        ($record:ident, $live:expr, $review:expr, $ended:expr, $error:expr) => {
            $record {
                workflow_run_id: run.workflow_run_id,
                session_id: run.session_id,
                definition_id: run.definition_id,
                workflow_version_id: run.workflow_version_id,
                mode: run.mode,
                trigger_kind: run.trigger_kind,
                missed_fire: run.missed_fire,
                started_by: run.started_by,
                keep: run.keep,
                started_at: run.started_at,
                summary: run.summary,
                chain_root,
                chain_question,
                execution_context_captured,
                fix_session_id,
                steps,
                cost,
                edge_item_counts,
                live_step: $live,
                review: $review,
                finished_at: $ended,
                error: $error,
            }
        };
    }
    let finished = run.finished_at;
    Ok(match run.status {
        WorkflowRunStatus::New | WorkflowRunStatus::Running | WorkflowRunStatus::Waiting => {
            let going = read!(WorkflowGoingRunReadResponse, live_step, None, None, None);
            if run.status == WorkflowRunStatus::Waiting {
                WorkflowRunReadResponse::Waiting(going)
            } else if run.status == WorkflowRunStatus::Running {
                WorkflowRunReadResponse::Running(going)
            } else {
                WorkflowRunReadResponse::New(going)
            }
        }
        WorkflowRunStatus::Stopped => WorkflowRunReadResponse::Stopped(read!(
            WorkflowStoppedRunReadResponse,
            None,
            None,
            None,
            None
        )),
        WorkflowRunStatus::Failed => WorkflowRunReadResponse::Failed(read!(
            WorkflowFailedRunReadResponse,
            None,
            review,
            finished,
            run.error
        )),
        WorkflowRunStatus::Succeeded => WorkflowRunReadResponse::Succeeded(read!(
            WorkflowSucceededRunReadResponse,
            None,
            review,
            finished.ok_or(ReadError::Invalid("missing end instant"))?,
            None
        )),
        WorkflowRunStatus::Canceled | WorkflowRunStatus::Crashed => {
            let ended = read!(
                WorkflowEndedRunReadResponse,
                None,
                review,
                finished.ok_or(ReadError::Invalid("missing end instant"))?,
                run.error
            );
            if run.status == WorkflowRunStatus::Canceled {
                WorkflowRunReadResponse::Canceled(ended)
            } else {
                WorkflowRunReadResponse::Crashed(ended)
            }
        }
    })
}

/// One list row with a duration only where the run has actually ended.
pub(super) fn summary(entry: StoredWorkflowRunListEntry) -> Result<WorkflowRunSummary, ReadError> {
    let StoredWorkflowRunListEntry {
        run,
        definition_name,
        live_step,
        wait_cause,
        resume_at,
        step_count,
        needed_by_another_run,
        cost,
    } = entry;
    let duration = run
        .finished_at
        .as_ref()
        .map(|end| {
            let start = run
                .started_at
                .unix_millisecond()
                .ok_or(ReadError::Invalid("start instant"))?;
            let end = end
                .unix_millisecond()
                .ok_or(ReadError::Invalid("end instant"))?;
            SafeInt::new(u64::try_from(end - start).unwrap_or(0))
                .ok_or(ReadError::Invalid("duration"))
        })
        .transpose()?;
    macro_rules! row {
        ($record:ident, $duration:expr, $live:expr, $resume:expr $(, $cause:expr)?) => {
            $record {
                workflow_run_id: run.workflow_run_id,
                session_id: run.session_id,
                definition_id: run.definition_id,
                definition_name,
                mode: run.mode,
                trigger_kind: run.trigger_kind,
                started_by: run.started_by,
                started_at: run.started_at,
                step_count, cost, keep: run.keep, summary: run.summary,
                is_needed_by_another_run: needed_by_another_run.then(Default::default),
                duration_ms: $duration, live_step: $live, resume_at: $resume,
                $(wait_cause: $cause,)?
            }
        };
    }
    Ok(match run.status {
        WorkflowRunStatus::New => {
            WorkflowRunSummary::New(row!(WorkflowGoingRunSummary, None, live_step, None, None))
        }
        WorkflowRunStatus::Running => {
            WorkflowRunSummary::Running(row!(WorkflowGoingRunSummary, None, live_step, None, None))
        }
        WorkflowRunStatus::Waiting => WorkflowRunSummary::Waiting(
            match wait_cause.ok_or(ReadError::Invalid("waiting run without a wait"))? {
                WorkflowWaitCause::Timer => WorkflowWaitingRunSummary::Timer(row!(
                    WorkflowTimerWaitingRunSummary,
                    None,
                    live_step,
                    resume_at.ok_or(ReadError::Invalid("timer without a resume instant"))?
                )),
                WorkflowWaitCause::Account => WorkflowWaitingRunSummary::Account(row!(
                    WorkflowAccountWaitingRunSummary,
                    None,
                    live_step,
                    resume_at
                )),
                WorkflowWaitCause::Approval => WorkflowWaitingRunSummary::Approval(row!(
                    WorkflowPersonWaitingRunSummary,
                    None,
                    live_step,
                    None
                )),
                WorkflowWaitCause::Form => WorkflowWaitingRunSummary::Form(row!(
                    WorkflowPersonWaitingRunSummary,
                    None,
                    live_step,
                    None
                )),
                WorkflowWaitCause::Reply => WorkflowWaitingRunSummary::Reply(row!(
                    WorkflowPersonWaitingRunSummary,
                    None,
                    live_step,
                    None
                )),
                WorkflowWaitCause::Chain => WorkflowWaitingRunSummary::Chain(row!(
                    WorkflowPersonWaitingRunSummary,
                    None,
                    live_step,
                    None
                )),
            },
        ),
        WorkflowRunStatus::Failed => {
            WorkflowRunSummary::Failed(row!(WorkflowFailedRunSummary, duration, None, None, None))
        }
        WorkflowRunStatus::Stopped => {
            WorkflowRunSummary::Stopped(row!(WorkflowStoppedRunSummary, None, None, None, None))
        }
        WorkflowRunStatus::Canceled | WorkflowRunStatus::Succeeded | WorkflowRunStatus::Crashed => {
            let elapsed = duration.ok_or(ReadError::Invalid("finished run without a duration"))?;
            let ended = row!(WorkflowEndedRunSummary, elapsed, None, None, None);
            if run.status == WorkflowRunStatus::Succeeded {
                WorkflowRunSummary::Succeeded(ended)
            } else if run.status == WorkflowRunStatus::Canceled {
                WorkflowRunSummary::Canceled(ended)
            } else {
                WorkflowRunSummary::Crashed(ended)
            }
        }
    })
}

/// Converts a projected step to the same record for a run read and a live change.
pub(super) fn step_response(
    step: StoredWorkflowStep,
    words: &ProviderWords,
) -> Result<WorkflowStep, ReadError> {
    macro_rules! record {
        ($record:ident, $account:expr, $resume:expr, $deadline:expr, $question:expr,
            $process:expr, $resolution:expr $(, $name:ident: $value:expr)*) => {
            $record {
                workflow_run_id: step.workflow_run_id,
                node_id: step.node_id,
                execution_index: step.execution_index,
                attempt: step.attempt,
                source: step.source,
                workflow_version_id: step.workflow_version_id,
                is_active: step.is_active,
                reused_version_id: step.reused_version_id,
                pin_hash: step.pin_hash,
                permission_level: step.permission_level,
                started_at: step.started_at,
                finished_at: step.finished_at,
                input_ref: step.input_ref,
                output_ref: step.output_ref,
                output_item_counts: step.output_item_counts,
                log_ref: step.log_ref,
                cost: step.cost,
                error: step.error,
                advisories: step.advisories,
                resolved_configuration: step.resolved_configuration,
                review_pause: step.review_pause,
                child_workflow_run_id: step.child_workflow_run_id,
                total_memory_wait_ms: step.total_memory_wait_ms,
                wait_account: $account, resume_at: $resume, wait_deadline_at: $deadline,
                question: $question, process_exit: $process, resolution: $resolution,
                $($name: $value,)*
            }
        };
    }
    macro_rules! settled {
        () => {
            record!(
                WorkflowSettledStep,
                None,
                None,
                None,
                None,
                None,
                step.resolution,
                wait_cause: None
            )
        };
    }
    Ok(match step.status {
        WorkflowStepStatus::Waiting => WorkflowStep::Waiting(
            match step
                .wait_cause
                .ok_or(ReadError::Invalid("waiting step without a cause"))?
            {
                WorkflowWaitCause::Timer => WorkflowWaitingStep::Timer(record!(
                    WorkflowTimerWaitingStep,
                    None,
                    step.resume_at
                        .ok_or(ReadError::Invalid("timer without a resume instant"))?,
                    None,
                    None,
                    None,
                    None
                )),
                WorkflowWaitCause::Account => {
                    let id = step
                        .wait_account_id
                        .ok_or(ReadError::Invalid("missing spent account"))?;
                    let account = spent_account(id, step.wait_account, words)?;
                    WorkflowWaitingStep::Account(record!(
                        WorkflowAccountWaitingStep,
                        account,
                        step.resume_at,
                        None,
                        None,
                        None,
                        None
                    ))
                }
                cause @ (WorkflowWaitCause::Approval | WorkflowWaitCause::Form) => {
                    let (prompt, purpose) = step
                        .person_prompt
                        .ok_or(ReadError::Invalid("missing wait prompt"))?;
                    match (cause, purpose) {
                        (WorkflowWaitCause::Approval, Some(purpose)) => {
                            WorkflowWaitingStep::Approval(record!(
                                WorkflowApprovalWaitingStep, None, None, step.wait_deadline_at,
                                None, None, None, prompt: prompt, approval_purpose: purpose
                            ))
                        }
                        (WorkflowWaitCause::Form, None) => WorkflowWaitingStep::Form(record!(
                            WorkflowFormWaitingStep, None, None, step.wait_deadline_at,
                            None, None, None, prompt: prompt
                        )),
                        _ => return Err(ReadError::Invalid("approval purpose mismatches wait")),
                    }
                }
                WorkflowWaitCause::Reply => WorkflowWaitingStep::Reply(record!(
                    WorkflowReplyWaitingStep,
                    None,
                    None,
                    step.wait_deadline_at,
                    step.question,
                    None,
                    None
                )),
                WorkflowWaitCause::Chain => WorkflowWaitingStep::Chain(record!(
                    WorkflowChainWaitingStep,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None
                )),
            },
        ),
        WorkflowStepStatus::Failed => WorkflowStep::Failed(record!(
            WorkflowFailedStep,
            None,
            None,
            None,
            None,
            step.process_exit,
            step.resolution,
            wait_cause: None
        )),
        WorkflowStepStatus::Pending => WorkflowStep::Pending(settled!()),
        WorkflowStepStatus::Running => WorkflowStep::Running(settled!()),
        WorkflowStepStatus::WaitingMemory => WorkflowStep::WaitingMemory(settled!()),
        WorkflowStepStatus::Succeeded => WorkflowStep::Succeeded(settled!()),
        WorkflowStepStatus::Stopped => WorkflowStep::Stopped(settled!()),
        WorkflowStepStatus::Skipped => WorkflowStep::Skipped(settled!()),
        WorkflowStepStatus::Canceled => WorkflowStep::Canceled(settled!()),
    })
}

/// The account groups first, then one line per run waiting on a person.
pub(super) fn attention_response(
    list: StoredWorkflowRunAttentionList,
    words: &ProviderWords,
) -> Result<WorkflowRunAttentionListResponse, ReadError> {
    let entries = list
        .entries
        .into_iter()
        .map(|entry| {
            Ok::<_, ReadError>(match entry {
                StoredWorkflowRunAttentionEntry::Run {
                    workflow_run_id,
                    workflow_name,
                    wait_cause,
                    waiting_step_name,
                    waiting_since,
                } => WorkflowRunAttentionEntry::Run {
                    workflow_run_id,
                    workflow_name,
                    wait_cause,
                    waiting_step_name,
                    waiting_since,
                },
                StoredWorkflowRunAttentionEntry::Account {
                    provider_account_id,
                    account,
                    affected_run_count,
                    waiting_since,
                    resume_at,
                } => WorkflowRunAttentionEntry::Account {
                    account: spent_account(provider_account_id, account, words)?,
                    affected_run_count,
                    waiting_since,
                    resume_at,
                },
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(WorkflowRunAttentionListResponse {
        entries,
        waiting_on_person_count: list.waiting_on_person_count,
    })
}

fn spent_account(
    provider_account_id: ProviderAccountId,
    columns: Option<SpentAccountColumns>,
    words: &ProviderWords,
) -> Result<WorkflowSpentAccount, ReadError> {
    let (provider, label) = match columns {
        None => (None, None),
        Some(columns) => {
            let id = columns.provider.as_str();
            let (name, plans) = match words(id) {
                Some((name, plans)) => (name, plans),
                None => (id, Vec::new()),
            };
            let account = columns.name(name, &plans)?;
            (Some(account.provider), Some(account.label))
        }
    };
    Ok(WorkflowSpentAccount {
        provider_account_id,
        provider,
        label,
    })
}

// A slot names its actual feed. Joining on both ends counts the right branch on a switch,
// every pass around a loop and only the input a first-to-arrive join consumed.
fn count_edge_items(
    edges: Vec<WorkflowEdge>,
    steps: &[StoredWorkflowStep],
) -> Result<Vec<WorkflowEdgeItemCount>, ReadError> {
    let active = steps.iter().filter(|step| step.is_active);
    let outputs: HashMap<_, _> = active
        .clone()
        .map(|step| (step.execution_index, &step.output_item_counts))
        .collect();
    let mut counts = HashMap::new();
    // A retry can consume the same feed again. A loop or an edited upstream step
    // produces a new execution even when the receiving step keeps its attempt number.
    let mut deliveries = HashSet::new();
    for step in active {
        for (slot, source) in step.source.iter().enumerate() {
            let Some(source) = source else {
                continue;
            };
            if !deliveries.insert((
                source.execution_index,
                source.output_index,
                &step.node_id,
                slot,
            )) {
                continue;
            }
            let key = (&source.node_id, source.output_index, &step.node_id, slot);
            let index = usize::try_from(source.output_index.get())
                .map_err(|_overflow| ReadError::Invalid("output index"))?;
            if let Some(count) = outputs
                .get(&source.execution_index)
                .and_then(|outputs| outputs.get(index))
            {
                *counts.entry(key).or_insert(0_u64) += count.get();
            }
        }
    }
    let mut result = Vec::new();
    for edge in edges {
        let source = parse_workflow_handle(edge.source_handle.as_str());
        if source.handle_type != WorkflowHandleType::Main {
            continue;
        }
        let slot = parse_workflow_handle(edge.target_handle.as_str())
            .index
            .get();
        let slot = usize::try_from(slot).map_err(|_overflow| ReadError::Invalid("input index"))?;
        if let Some(&count) = counts.get(&(&edge.source, source.index, &edge.target, slot)) {
            result.push(WorkflowEdgeItemCount {
                edge_id: edge.id,
                item_count: SafeInt::new(count).ok_or(ReadError::Invalid("edge item count"))?,
            });
        }
    }
    Ok(result)
}
