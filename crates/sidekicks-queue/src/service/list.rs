//! A queue in delivery order, or the input to one held or failed lead turn. A retry re-reads
//! this input under the session lock and guards the same failure in the enqueue transaction.

use std::sync::Arc;

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::queue::summary::{
    AgentQueueItemListRequest, AgentQueueItemListResponse, LeadTurnRetry,
};
use sidekicks_contracts::run::queue::{AgentQueueItemCreateRequest, QueueItemState};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::draft_store::draft_of_messages;
use sidekicks_session::queue_store::summary::read_queue_item_summaries;
use sidekicks_session::queue_store::{
    QueueItemReader, QueueItemRecord, RecordedQueueItemState, current_failed_lead_statement,
};
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::read::{RunStateReader, read_run_failure_cause, read_run_provider};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::events::session::read::session_read_bound;

use super::RunQueue;
use super::undo::reach::refused_turn::read_lead_turn;
use crate::error::QueueError;
use crate::run_lifecycle::hand_back::refused_turn_error;
use crate::send::run_changed;

struct TurnInput {
    items: Vec<QueueItemRecord>,
    provider: ProviderId,
    failure: Option<RunFailureCause>,
}

impl RunQueue {
    /// Read the editable queue in delivery order.
    pub(super) async fn read_queue(
        &self,
        session_id: SessionId,
        child_handle: Option<ChildHandle>,
        state: Option<QueueItemState>,
    ) -> Result<Vec<QueueItemRecord>, QueueError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).list(
                    &session_id,
                    child_handle.as_ref(),
                    state,
                )?)
            })
            .await
    }

    /// Read each message's files together. A missing session answers `session.notFound`. An
    /// expired turn or incompatible queue filters select no messages.
    pub async fn list(
        &self,
        request: AgentQueueItemListRequest,
    ) -> Result<AgentQueueItemListResponse, QueueError> {
        let AgentQueueItemListRequest {
            session_id,
            child_handle,
            state,
            retry_turn,
        } = request;
        if read_session_state_through::<QueueError>(&self.pool, session_id)
            .await?
            .is_none()
        {
            return Err(session_not_found(&session_id).into());
        }
        let items = match retry_turn {
            None => self.read_queue(session_id, child_handle, state).await?,
            Some(_) if child_handle.is_some() || state.is_some() => Vec::new(),
            Some(turn) => self
                .turn_input(session_id, turn)
                .await?
                .map_or_default(|input| input.items),
        };
        Ok(AgentQueueItemListResponse {
            items: read_queue_item_summaries(
                self.attachments.as_ref(),
                &session_id,
                items,
                &self.admission.compacting_items(),
            )
            .await?,
        })
    }

    /// A live turn may be read for a failed model change's hand-back, but it can never be
    /// resent through the queue. The failure's id also identifies a repeated press.
    pub(super) async fn require_failed_turn(
        &self,
        request: &AgentQueueItemCreateRequest,
        provider: &ProviderId,
        turn: LeadTurnRetry,
    ) -> Result<(), QueueError> {
        let refused = || QueueError::from(run_changed(request.session_id));
        if request.first_send.is_some()
            || request.replaces_queue_item_id.is_some()
            || request.to.is_some()
            || request.answers_question_id.is_some()
            || request.client_idempotency_key.as_str() != turn.run_id.text().as_str()
        {
            return Err(refused());
        }
        let input = self
            .turn_input(request.session_id, turn)
            .await?
            .ok_or_else(refused)?;
        let messages = input
            .items
            .iter()
            .filter_map(QueueItemRecord::person_message)
            .collect::<Vec<_>>();
        let draft = draft_of_messages(&messages);
        let speed_matches = match input.failure {
            Some(RunFailureCause::FlexCapacityUnavailable {
                output_speed,
                standard_output_speed,
                ..
            }) => request
                .output_speed_for_turn
                .as_ref()
                .is_some_and(|speed| speed == &output_speed || speed == &standard_output_speed),
            Some(_) => request.output_speed_for_turn == draft.extras.output_speed_for_turn,
            None => false,
        };
        if !speed_matches
            || &input.provider != provider
            || request.content.as_str() != draft.text
            || request.attachments != draft.extras.attachments
            || request.mentions != draft.extras.mentions
            || request.skills != draft.extras.skills
            || request.workspace_id != draft.extras.workspace_id
        {
            return Err(refused());
        }
        Ok(())
    }

    async fn turn_input(
        &self,
        session_id: SessionId,
        turn: LeadTurnRetry,
    ) -> Result<Option<TurnInput>, QueueError> {
        let read_damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let run_id = turn.run_id;
                let Some(run) = RunStateReader::new(&snapshot).read_run(&run_id)? else {
                    return Ok::<_, QueueError>(None);
                };
                if run.session_id != session_id
                    || read_damaged(&session_id).is_some()
                    || run.version != i64::from(turn.expected_run_version)
                {
                    return Ok(None);
                }
                let Some(current) =
                    QueueItemReader::new(&snapshot).read_current_lead_run(&session_id)?
                else {
                    return Ok(None);
                };
                // A withdrawn automatic opening can still be the current run. Only the
                // enqueue guard can establish that it left this failed turn untouched.
                if current.run_id != run_id {
                    let guard = current_failed_lead_statement(&session_id, turn);
                    if run.state != RunState::Failed
                        || current.state != RunState::Stopped
                        || current.run_id < run_id
                        || run_statement(&snapshot, &guard)?.row_count != 1
                    {
                        return Ok(None);
                    }
                }
                let bound = session_read_bound(&*read_damaged, &session_id, None);
                let failure = match run.state {
                    RunState::Running => None,
                    RunState::Failed => {
                        let cause =
                            read_run_failure_cause(&snapshot, &session_id, &run_id, bound)?.cause;
                        if !matches!(
                            cause,
                            Some(
                                RunFailureCause::RetriesExhausted { .. }
                                    | RunFailureCause::PlanAllowanceExhausted { .. }
                                    | RunFailureCause::WorkspaceCreditsDepleted { .. }
                                    | RunFailureCause::FlexCapacityUnavailable { .. }
                            )
                        ) {
                            return Ok(None);
                        }
                        cause
                    }
                    RunState::Queued
                    | RunState::Starting
                    | RunState::WaitingForApproval
                    | RunState::WaitingForInput
                    | RunState::Pausing
                    | RunState::Paused
                    | RunState::Completed
                    | RunState::Interrupted
                    | RunState::Stopped => return Ok(None),
                };
                let Some(binding) = read_run_provider(&snapshot, &run_id)? else {
                    return Ok(None);
                };
                let Some(lead) = read_session_lead(&snapshot, &session_id, bound)? else {
                    return Ok(None);
                };
                if lead.binding.provider_name != binding.provider
                    || failure.is_some()
                        && read_agent_row(&snapshot, &lead.agent_id)?
                            .is_none_or(|agent| agent.pending_switch.is_some())
                {
                    return Ok(None);
                }
                let Some(input) = read_lead_turn(&snapshot, &*read_damaged, session_id, run_id)
                    .map_err(refused_turn_error)?
                else {
                    return Ok(None);
                };
                if input.messages.is_empty()
                    || input.messages.iter().any(|item| {
                        item.state != RecordedQueueItemState::Admitted
                            || item.target_run_id != Some(run_id)
                            || item.session_id != session_id
                    })
                {
                    return Ok(None);
                }
                Ok(Some(TurnInput {
                    items: input.messages,
                    provider: binding.provider,
                    failure,
                }))
            })
            .await
    }
}
