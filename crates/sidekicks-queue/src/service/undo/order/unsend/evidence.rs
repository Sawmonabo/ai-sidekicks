//! Evidence that the just-interrupted turn is still the lead's one unanswered
//! prompt. Read the log in order and never skip an unrecognized or damaged row.

use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::event::declared_variants::AgentOutputPayload;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::events::InterventionActor;
use sidekicks_contracts::run::intervention::InterventionType;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::stamped_source_of;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_session::checkpoints::store::kept::{
    lead_message_checkpoint_before, turn_start_checkpoint,
};
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::checkpoints::store::{
    Checkpoint, CheckpointBoundary, failed_edits, versions_after,
};
use sidekicks_session::messaging::exchanges::exchanges_of;
use sidekicks_session::messaging::paused_queue::held_for;
use sidekicks_session::queue_store::{QueueItemReader, RecordedQueueItemState};
use sidekicks_session::run::engine::undo::{RollbackCheckError, RollbackCompanions};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventFilter, SessionEventReads, SessionLogReadError,
};

use super::{Stop, UndoService};
use crate::error::QueueError;

/// The active opening and the end of the exact range checked before preview.
pub(super) struct Candidate {
    /// The message's first checkpoint.
    pub(super) point: Checkpoint,
    /// The original, admitted queue item.
    pub(super) item: QueueItemId,
    head: i64,
    stop: Stop,
}

impl UndoService {
    /// Rule out other work before taking an undo hold or contacting the provider.
    pub(super) async fn candidate(
        &self,
        session: SessionId,
        stop: &Stop,
    ) -> Result<Option<Candidate>, QueueError> {
        let damaged = Arc::clone(&self.queue.read_damaged_from_sequence);
        let stop = stop.clone();
        self.queue
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if damaged(&session).is_some() || !idle(&snapshot, session, &stop)? {
                    return Ok(None);
                }
                let reads = SessionEventReads::new(&snapshot, &*damaged);
                let Some(head) = reads.read_head(&session)? else {
                    return Ok(None);
                };
                let Some(before) = u64::try_from(head + 1).ok().and_then(SafeInt::<0>::new) else {
                    return Ok(None);
                };
                let Some((stored, item)) =
                    lead_message_checkpoint_before(&snapshot, &*damaged, session, before)?
                else {
                    return Ok(None);
                };
                let point = stored.checkpoint;
                if point.run_id != stop.run
                    || point.boundary != CheckpointBoundary::BeforeMessage
                    || !turn_start_checkpoint(&snapshot, session, stop.run, point.turn_number)?
                        .is_some_and(|start| {
                            start.checkpoint == point && start.turn_opening_id.is_none()
                        })
                {
                    return Ok(None);
                }
                let Some(queued) = QueueItemReader::new(&snapshot).get(&item)? else {
                    return Ok(None);
                };
                let Some(body) = queued.person_message() else {
                    return Ok(None);
                };
                if queued.session_id != session
                    || queued.target_run_id != Some(stop.run)
                    || queued.device_id.as_ref() != Some(&stop.device)
                    || queued.child_handle.is_some()
                    || queued.state != RecordedQueueItemState::Admitted
                    || body.followup.is_some()
                    || body.answers_question_id.is_some()
                    || body.bridge_task.is_some()
                {
                    return Ok(None);
                }
                let selected = Candidate {
                    point,
                    item,
                    head,
                    stop,
                };
                Ok(selected
                    .only_prompt(&snapshot, &*damaged)?
                    .then_some(selected))
            })
            .await
    }
}

fn idle(reader: &Connection, session: SessionId, stop: &Stop) -> rusqlite::Result<bool> {
    let runs = RunStateReader::new(reader);
    let items = QueueItemReader::new(reader);
    Ok(runs.read_run(&stop.run)?.is_some_and(|run| {
        run.session_id == session
            && run.state == RunState::Interrupted
            && run.version == i64::from(stop.version)
    }) && items
        .read_current_lead_run(&session)?
        .is_some_and(|lead| lead.run_id == stop.run)
        && runs.read_open_turn(&stop.run)?.is_none()
        && items.waiting_targets(&session)?.is_empty()
        && items.list_waiting_for_run(&stop.run)?.is_empty()
        && exchanges_of(reader, session, false)?.is_empty()
        && held_for(reader, session, None)?.is_empty())
}

impl Candidate {
    /// Check the selection again in the queue's final rollback preflight. The
    /// preview cannot authorize a cut once even a single new event has arrived.
    pub(super) fn guards(
        self,
        identity: &RestoreIdentity,
        damaged: Arc<DamagedFromSequenceReader>,
    ) -> RollbackCompanions {
        let mut companions = RollbackCompanions::default();
        companions.write.statements.push(identity.record(None));
        companions.check = Arc::new(move |reader| {
            let session = self.point.session_id;
            let snapshot = reader.unchecked_transaction()?;
            let head = SessionEventReads::new(&snapshot, &*damaged)
                .read_head(&session)
                .map_err(|error| match error {
                    SessionLogReadError::Database(error) => RollbackCheckError::Database(error),
                    SessionLogReadError::Malformed(_) => {
                        RollbackCheckError::CompanionRefused { companion_index: 0 }
                    }
                })?;
            if damaged(&session).is_some()
                || head != Some(self.head)
                || !idle(&snapshot, session, &self.stop)?
                || !versions_after(&snapshot, session, &self.point, &[])?.is_empty()
                || !failed_edits(&snapshot, session, &self.point, &[])?.is_empty()
            {
                return Err(RollbackCheckError::CompanionRefused { companion_index: 0 });
            }
            Ok(())
        });
        companions
    }

    fn only_prompt(
        &self,
        reader: &Connection,
        damaged: &DamagedFromSequenceReader,
    ) -> Result<bool, QueueError> {
        const PAGE: i64 = 64;
        let point = &self.point;
        let session = point.session_id;
        let stop = &self.stop;
        let reads = SessionEventReads::new(reader, damaged);
        let mut after = point.stop_sequence() - 1;
        let mut admitted = false;
        let mut started = false;
        let mut turn_ended = false;
        let mut run_ended = false;
        let mut requested = false;
        let mut accepted = false;
        let mut applied = false;
        let mut thinking = None;
        while after < self.head {
            let page = reads.read_after(&session, after, PAGE, SessionEventFilter::default())?;
            if page.is_empty() {
                return Ok(false);
            }
            for row in page {
                after += 1;
                if i64::from(row.sequence) != after
                    || row.session_id != session
                    || stamped_source_of(&row.payload).is_some_and(|at| at != point.turn)
                {
                    return Ok(false);
                }
                let event = SessionEvent::from_envelope(&row)?;
                if event.run().is_some_and(|owner| owner.run_id != stop.run) {
                    return Ok(false);
                }
                if after == point.stop_sequence() {
                    let SessionEvent::UserMessageSent(sent) = event else {
                        return Ok(false);
                    };
                    if sent.queue_item_id != Some(self.item)
                        || sent.run_id != Some(stop.run)
                        || sent.device_id.as_ref() != Some(&stop.device)
                        || sent.origin.is_some()
                        || sent.answers_question_id.is_some()
                        || sent.plan_message.is_some()
                        || sent.cloud_task.is_some()
                    {
                        return Ok(false);
                    }
                    continue;
                }
                match event {
                    SessionEvent::AgentQueueItemAdmitted(entry)
                        if !admitted
                            && entry.queue_item_id == self.item
                            && entry.run_id == stop.run =>
                    {
                        admitted = true
                    }
                    SessionEvent::AgentTurnStarted(turn)
                        if !started
                            && turn.turn_number == point.turn_number
                            && turn
                                .position
                                .is_none_or(|position| position == point.turn.position) =>
                    {
                        started = true
                    }
                    SessionEvent::AgentInterventionRequested(request)
                        if started
                            && !requested
                            && request.intervention_id == stop.id
                            && request.target_run_id == stop.run
                            && request.intervention_type == InterventionType::Interrupt
                            && matches!(&request.actor, InterventionActor::Device(device) if device.device_id() == &stop.device) =>
                    {
                        requested = true
                    }
                    SessionEvent::AgentInterventionAccepted(confirmation)
                        if requested
                            && !accepted
                            && confirmation.intervention_id == stop.id
                            && confirmation.target_run_id == stop.run =>
                    {
                        accepted = true
                    }
                    SessionEvent::AgentInterventionApplied(result)
                        if accepted
                            && !applied
                            && result.intervention_id == stop.id
                            && result.target_run_id == stop.run =>
                    {
                        applied = true
                    }
                    SessionEvent::AgentTurnInterrupted(end)
                        if accepted
                            && !turn_ended
                            && end.turn_number == point.turn_number
                            && end.cause.is_none() =>
                    {
                        turn_ended = true
                    }
                    SessionEvent::AgentRunInterrupted(end)
                        if accepted
                            && !run_ended
                            && end.previous_state == RunState::Running
                            && end.trigger.is_none()
                            && end.intended_close.is_none()
                            && end.usage_limit.is_none() =>
                    {
                        run_ended = true
                    }
                    // A reasoning row remains open through its final fragment until the
                    // turn ends. A different block would leave an earlier row behind.
                    SessionEvent::AgentThinkingUpdated(AgentOutputPayload::Run(piece))
                        if started && !turn_ended =>
                    {
                        let Some(block) = piece.provider_block else {
                            return Ok(false);
                        };
                        let key = (piece.provider_message_id, block);
                        if thinking.get_or_insert_with(|| key.clone()) != &key {
                            return Ok(false);
                        }
                    }
                    SessionEvent::UsageApiRequestRetried(retry)
                        if started
                            && !turn_ended
                            && retry.run_id == Some(stop.run)
                            && thinking.is_none() => {}
                    // Run bookkeeping and usage readings do not produce conversation work.
                    SessionEvent::AgentRunQueued(_) | SessionEvent::AgentRunStarting(_)
                        if !started => {}
                    SessionEvent::AgentRunRunning(_) if !requested => {}
                    SessionEvent::AgentRunProviderInitialized(_)
                    | SessionEvent::AgentRunEffortReported(_)
                    | SessionEvent::SessionProviderStatusReported(_)
                    | SessionEvent::UsageContextWindowUpdated(_)
                    | SessionEvent::UsageRateLimitUpdated(_)
                    | SessionEvent::UsageTokenCountRecorded(_)
                    | SessionEvent::UsageCostUpdated(_)
                    | SessionEvent::SessionActivated(_)
                    | SessionEvent::SessionRenamed(_) => {}
                    _ => return Ok(false),
                }
            }
        }
        Ok(admitted && turn_ended && run_ended && applied)
    }
}
