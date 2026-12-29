//! What a run's end leaves of its place at the memory gate and of the lead's messages still
//! waiting for it: the place parked for an interrupted run that rests for its continue, else
//! released, and the messages moved on to the run before it resting again, else a next run queued
//! for them on the current choice. A lead run opened since, such as a
//! turn its provider started, takes them instead.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, read_message_words};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::port::run_pause::ContinuedMessages;
use sidekicks_session::agent_tree::store::read_node;
use sidekicks_session::queue_store::{
    CurrentLeadRun, QueueItemBody, QueueItemOutcome, QueueItemReader, QueueItemRecord,
};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::pause::RunPauseError;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{MovedLeftovers, QueueRunLifecycle, log_failure};
use crate::admission::agent::{HelperParent, helper_followup};
use crate::admission::next_lead_run::NextLeadRun;
use crate::delivery::run_end::{failed_delivery, outcome_companions};
use crate::error::QueueError;
use crate::read;
use crate::recorder::{QueueRecordError, RetargetRun, session_agent_queued};

enum ChildOpening {
    Continue,
    ForwardToInterrupted,
    NewRun,
}

impl QueueRunLifecycle {
    pub(super) fn defer_end(&self, session_id: SessionId, run_id: RunId) {
        self.lock()
            .deferred_ends
            .entry(session_id)
            .or_default()
            .insert(run_id);
    }

    /// Retry a failed receipt read or write on the next queue hold. Moving the
    /// work out first prevents the drain's own holds from scheduling it again.
    pub(crate) fn retry_kept(self: &Arc<Self>, session_id: SessionId) {
        let pending = self.lock().kept_unsettled.remove(&session_id);
        if let Some(pending) = pending {
            self.schedule(session_id, |work| work.kept_settles.extend(pending));
        }
    }

    // Settles, from the provider's record, the messages held for `run_ids`, and those of
    // every run of the session a settle before left kept: an unanswered read keeps the run for the
    // next settle, and one whose messages a live process still holds stays for the process's end.
    pub(super) async fn settle_kept_messages(&self, session_id: SessionId, run_ids: &[RunId]) {
        let mut runs: Vec<RunId> = self
            .lock()
            .kept_unsettled
            .remove(&session_id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        for run_id in run_ids {
            if !runs.contains(run_id) {
                runs.push(*run_id);
            }
        }
        let continued: &dyn ContinuedMessages = &self.deps.delivery;
        let mut still_kept = HashSet::new();
        for run_id in runs {
            let pending = self.deps.delivery.has_pending_receipt(run_id);
            if pending
                && let Err(error) = self.deps.delivery.record_replies(session_id, run_id).await
            {
                log_failure(session_id, &error, "a provider reply could not be recorded");
                still_kept.insert(run_id);
                continue;
            }
            let settled = self
                .deps
                .pauses
                .settle_kept_by_record(session_id, run_id, continued)
                .await;
            match settled {
                Ok(()) => {}
                Err(error @ RunPauseError::RecordUnanswered(_)) => {
                    log_failure(
                        session_id,
                        &error,
                        "a provider left a kept message's record unanswered",
                    );
                    still_kept.insert(run_id);
                    continue;
                }
                Err(error) => {
                    log_failure(
                        session_id,
                        &error,
                        "settling the messages a resume kept failed",
                    );
                }
            }
            // Release any waiting choice under a fresh lock after settling the receipts.
            let (hold, settled) = self.deps.session_lock.hold_settled(session_id).await;
            if self.deps.delivery.has_pending_receipt(run_id) {
                still_kept.insert(run_id);
            } else if pending
                && settled.is_ok()
                && let Err(error) = self.continue_interrupted_run(&hold, run_id).await
            {
                log_failure(
                    session_id,
                    &error,
                    "continuing after receipt settlement failed",
                );
            }
            if let Err(error) = settled {
                log_failure(
                    session_id,
                    &error,
                    "settling the choice after a receipt failed",
                );
            }
        }
        if !still_kept.is_empty() {
            self.lock()
                .kept_unsettled
                .entry(session_id)
                .or_default()
                .extend(still_kept);
        }
    }

    /// Settles an ended run's place and waiting messages under the session lock.
    pub(crate) async fn settle_end(
        self: &Arc<Self>,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let Some(run) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RunStateReader::new(reader).read_run_parentage(&run_id)?)
            })
            .await?
        else {
            return Ok(());
        };
        // A run continued since is handed its messages as it runs.
        if !run.state.is_terminal() {
            return Ok(());
        }
        let delivery = &self.deps.delivery;
        delivery.settle(session_id).await;
        if delivery.has_pending_receipt(run_id) {
            // Only after receipt settlement can a child restart or the lead move
            // its remaining messages to a successor. The next session hold drains it.
            self.defer_end(session_id, run_id);
            return Ok(());
        }
        // The child owns its transcript even when its conversation carries a follow-up.
        if let Some(parent) = run.parent_run_id {
            if run.reached_by == Some(ChildRunProvenance::WorkflowStep) {
                // The active step owns these messages and its cancellation on reattachment.
                return Ok(());
            }
            delivery.end_run(session_id, run_id);
            self.deps.admission.settle_opening(run_id).await?;
            let waiting: Vec<_> = read::public_waiting::<QueueError>(&self.deps.pool, run_id)
                .await?
                .into_iter()
                .filter(|item| !item.goes_to_lead())
                .collect();
            if run.state == RunState::Interrupted
                && self
                    .deps
                    .admission
                    .reached_limit(session_id)
                    .await?
                    .is_some()
            {
                return Ok(());
            }
            let token_stop = !waiting.is_empty()
                && run.state == RunState::Stopped
                && self
                    .deps
                    .admission
                    .end_trigger(session_id, run_id, SessionEventType::AgentRunStopped)
                    .await?
                    .as_deref()
                    == Some("tokenLimit");
            let mut continuation_error = None;
            if run.reached_by == Some(ChildRunProvenance::BridgeRun) {
                self.deps.admission.close_child(run_id).await?;
                if !waiting.is_empty() && (token_stop || run.state == RunState::Interrupted) {
                    let opening = if token_stop {
                        ChildOpening::NewRun
                    } else {
                        ChildOpening::Continue
                    };
                    return self
                        .restart_child(hold, run_id, parent, &waiting, opening)
                        .await;
                }
            } else if !waiting.is_empty()
                && run.state == RunState::Interrupted
                && run.reached_by == Some(ChildRunProvenance::ProviderSubagent)
                && self.deps.admission.has_held_helper(run_id).await?
            {
                let Err(error) = self
                    .deps
                    .engine
                    .continue_run_with_kept_messages(run_id)
                    .await
                else {
                    return Ok(());
                };
                if read::run_state(&self.deps.pool, run_id).await? != Some(RunState::Interrupted) {
                    return Err(error.into());
                }
                continuation_error = Some(error);
            }
            if continuation_error.is_none()
                && !waiting.is_empty()
                && run.reached_by == Some(ChildRunProvenance::ProviderSubagent)
                && (token_stop
                    || (run.state == RunState::Interrupted
                        && self
                            .deps
                            .admission
                            .interrupt_trigger(session_id, run_id)
                            .await?
                            .as_deref()
                            == Some("spendLimit")))
                && self
                    .forward_waiting(hold, run_id, &waiting, !token_stop)
                    .await?
            {
                return Ok(());
            }
            let outcome = match &continuation_error {
                Some(error) => {
                    failed_delivery(QueueItemDeliveryFailureCause::ContinueFailed, Some(error))
                }
                None => failed_delivery(QueueItemDeliveryFailureCause::RunStopped, None),
            };
            self.finish_waiting_messages(&waiting, outcome).await?;
            return match continuation_error {
                Some(error) => Err(error.into()),
                None => Ok(()),
            };
        }
        {
            let mut state = self.lock();
            if state.resting_run_by_session.get(&session_id) == Some(&run_id) {
                state.resting_run_by_session.remove(&session_id);
            }
            // Messages moved on to this run went with it, beyond an interrupt of the run they
            // left.
            state
                .moved_leftovers_by_run
                .retain(|_, moved| moved.to_run_id != run_id);
        }
        let current = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader).read_current_lead_run(&session_id)?,
                )
            })
            .await?;
        // Only the session's current lead run rests interrupted for a continue; an older one's
        // messages go on as any ended run's do.
        let is_resting = run.state == RunState::Interrupted
            && current
                .as_ref()
                .is_some_and(|current| current.run_id == run_id);
        let admission = &self.deps.admission;
        if is_resting {
            admission.park_interrupted(session_id, run_id);
        } else {
            admission.release(run_id);
        }
        // An opening an undo reserved goes with the run's leftovers, never admitted.
        admission.drop_reservation(run_id);
        admission.settle_opening(run_id).await?;
        delivery.end_run(session_id, run_id);
        // A turn too long for the context window goes back to the person before the rest moves,
        // whether the run failed on it or ended another way first, a Stop's end among them.
        if run.state != RunState::Completed {
            self.settle_hand_back(hold, run_id).await;
        }
        // A one-shot opening belongs only to this run. It cannot follow a takeover,
        // a pause or a restart into another turn.
        let (retired, remaining): (Vec<_>, Vec<_>) =
            read::public_waiting::<QueueError>(&self.deps.pool, run_id)
                .await?
                .into_iter()
                .partition(|item| item.body.is_quota_continuation());
        self.finish_waiting_messages(&retired, QueueItemOutcome::Canceled)
            .await?;
        if is_resting {
            self.rest(session_id, run_id);
            return self.continue_interrupted_run(hold, run_id).await;
        }
        // A message the provider's process keeps for its next turn is not sent again.
        let waiting: Vec<QueueItemRecord> = remaining
            .into_iter()
            .filter(|item| item.goes_to_lead() && !delivery.is_handed(&item.id))
            .collect();
        self.move_leftovers(hold, run_id, current, waiting).await
    }

    // Settle all messages before waking any successor, including a failed restart
    // that leaves the run interrupted and has no state change of its own.
    async fn finish_waiting_messages(
        &self,
        waiting: &[QueueItemRecord],
        outcome: QueueItemOutcome,
    ) -> Result<(), QueueError> {
        let Some(first) = waiting.first() else {
            return Ok(());
        };
        let ends = outcome_companions(
            waiting.iter().map(|item| (item, &outcome)),
            &WireInstant::now(),
        )
        .map_err(QueueRecordError::from)?;
        self.deps.recorder.record_ends(ends).await?;
        for item in waiting {
            self.deps.delivery.forget(&[item.id]);
        }
        self.deps.recorder.raise_committed(waiting, false);
        self.deps.admission.note_run_change(first.session_id);
        Ok(())
    }

    // A sibling may have taken the place since the send, including during recovery.
    // Keep the hold until either a new queued row or the pending continue owns it.
    async fn restart_child(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        parent: RunId,
        waiting: &[QueueItemRecord],
        opening: ChildOpening,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let admission = &self.deps.admission;
        if let Err(error) = admission.check_child_restart(hold, run_id).await {
            if !matches!(error, QueueError::Refused(_)) {
                return Err(error);
            }
            let outcome =
                failed_delivery(QueueItemDeliveryFailureCause::ContinueFailed, Some(&error));
            return self.finish_waiting_messages(waiting, outcome).await;
        }
        let next = match opening {
            ChildOpening::Continue => run_id,
            ChildOpening::ForwardToInterrupted => {
                self.deps
                    .recorder
                    .record_retarget(
                        RetargetRun::InterruptedChild(run_id),
                        waiting,
                        &WireInstant::now(),
                    )
                    .await?;
                run_id
            }
            ChildOpening::NewRun => {
                self.next_child_run(session_id, run_id, parent, waiting)
                    .await?
            }
        };
        admission.start_child(session_id, next, parent, None);
        Ok(())
    }

    async fn next_child_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
        parent: RunId,
        waiting: &[QueueItemRecord],
    ) -> Result<RunId, QueueError> {
        let agent = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    RunAgentReader::new(reader).read_agent_binding(&session_id, &run_id)?,
                )
            })
            .await?;
        let account = self
            .deps
            .admission
            .agent_account(session_id, agent.agent_id, &agent.binding)
            .await?;
        let next = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let config = self.deps.admission.lead_run_config(session_id).await?;
        let queued = session_agent_queued(
            session_id,
            next,
            agent.agent_id,
            Some(parent),
            account,
            config,
        );
        self.deps
            .recorder
            .record_next_run(queued, waiting, &WireInstant::now())
            .await?;
        Ok(next)
    }

    /// A continuation or Send now can own a helper's input past the run's end.
    pub(crate) fn helper_input_held(
        &self,
        session_id: SessionId,
        waiting: &[QueueItemRecord],
    ) -> bool {
        let delivery = &self.deps.delivery;
        let held = delivery.held_continue_messages(session_id);
        waiting.iter().any(|item| {
            held.contains(&item.id) || delivery.is_handed(&item.id) || delivery.is_reserved(item)
        })
    }

    // Only an unattempted device message left at a limit can follow the helper
    // through its owner. A lost hand or a peer message stays on the original run.
    async fn forward_waiting(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        waiting: &[QueueItemRecord],
        spend_limit: bool,
    ) -> Result<bool, QueueError> {
        let session_id = *hold.key();
        let delivery = &self.deps.delivery;
        if delivery.is_held_for_interrupt(run_id)
            || delivery.is_message_kept_for_run(session_id, run_id)
            || self.helper_input_held(session_id, waiting)
        {
            self.defer_end(session_id, run_id);
            return Ok(true);
        }
        let Some(handle) = waiting.iter().find_map(|item| {
            item.person_message()
                .and(item.child_handle.as_ref())
                .cloned()
        }) else {
            return Ok(false);
        };
        let ids = waiting.iter().map(|item| item.id).collect::<Vec<_>>();
        let (node, current, released, attempted) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let queue = QueueItemReader::new(&snapshot);
                let mut attempted = HashSet::new();
                for id in ids {
                    let dispatch = queue.dispatch(session_id, id)?;
                    if dispatch.provider_id.is_some() || dispatch.retry_used.is_some() {
                        attempted.insert(id);
                    }
                }
                Ok::<_, QueueError>((
                    read_node(&snapshot, &handle)?,
                    queue.read_current_lead_run(&session_id)?,
                    !spend_limit || queue.requests_continue(run_id)?,
                    attempted,
                ))
            })
            .await?;
        let Some(node) =
            node.filter(|node| node.session_id == session_id && node.own_run_id == run_id)
        else {
            return Ok(false);
        };
        let admission = &self.deps.admission;
        let Some((owner, driver)) = admission.helper_parent(&node).await? else {
            return Ok(false);
        };
        let (mut followups, left): (Vec<_>, Vec<_>) = waiting.iter().cloned().partition(|item| {
            item.session_id == session_id
                && item.child_handle.as_ref() == Some(&node.child_handle)
                && item.target_run_id == Some(run_id)
                && item
                    .person_message()
                    .is_some_and(|body| body.agent_message.is_none() && body.followup.is_none())
                && !attempted.contains(&item.id)
        });
        if followups.is_empty() {
            return Ok(false);
        }
        for item in &mut followups {
            let QueueItemBody::Message(message) = &mut item.body else {
                return Ok(false);
            };
            let Some(words) = read_message_words(&message.content) else {
                return Ok(false);
            };
            let Some(followup) = helper_followup(driver.as_ref(), &node, &words, &owner) else {
                return Ok(false);
            };
            message.followup = Some(Box::new(followup));
        }
        // A spend release authorizes exactly the interrupted version.
        if !released
            || driver.has_held_helper(run_id)
            || admission.reached_limit(session_id).await?.is_some()
        {
            self.defer_end(session_id, run_id);
            return Ok(true);
        }
        self.finish_waiting_messages(
            &left,
            failed_delivery(QueueItemDeliveryFailureCause::RunStopped, None),
        )
        .await?;
        self.wake_owner(hold, &owner, current, &node.provider_name, &followups)
            .await?;
        Ok(true)
    }

    async fn wake_owner(
        &self,
        hold: &KeyHold<'_, SessionId>,
        owner: &HelperParent,
        current: Option<CurrentLeadRun>,
        provider: &ProviderId,
        followups: &[QueueItemRecord],
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let admission = &self.deps.admission;
        match *owner {
            HelperParent::Lead => {
                if let Err(error) = admission.helper_lead_account(session_id, provider).await {
                    if !matches!(error, QueueError::Refused(_)) {
                        return Err(error);
                    }
                    return self
                        .finish_waiting_messages(
                            followups,
                            failed_delivery(
                                QueueItemDeliveryFailureCause::ContinueFailed,
                                Some(&error),
                            ),
                        )
                        .await;
                }
            }
            HelperParent::Agent {
                run_id,
                state,
                can_continue,
                ..
            } => {
                if state.is_terminal() {
                    let parent = self
                        .deps
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            Ok::<_, QueueError>(
                                RunStateReader::new(reader)
                                    .read_run_parentage(&run_id)?
                                    .and_then(|run| run.parent_run_id),
                            )
                        })
                        .await?;
                    let Some(parent) = parent else {
                        return self
                            .finish_waiting_messages(
                                followups,
                                failed_delivery(QueueItemDeliveryFailureCause::RunStopped, None),
                            )
                            .await;
                    };
                    let opening = if state == RunState::Interrupted && can_continue {
                        ChildOpening::ForwardToInterrupted
                    } else {
                        ChildOpening::NewRun
                    };
                    self.restart_child(hold, run_id, parent, followups, opening)
                        .await?;
                } else {
                    self.deps
                        .recorder
                        .record_retarget(RetargetRun::Live(run_id), followups, &WireInstant::now())
                        .await?;
                    self.hand_waiting(hold, run_id).await?;
                }
                return Ok(());
            }
        }
        if let Some(current) = current.filter(|lead| !lead.state.is_final()) {
            let target = if current.state == RunState::Interrupted {
                RetargetRun::Interrupted(current.run_id)
            } else {
                RetargetRun::Live(current.run_id)
            };
            self.deps
                .recorder
                .record_retarget(target, followups, &WireInstant::now())
                .await?;
            if current.state == RunState::Interrupted {
                self.continue_interrupted_run(hold, current.run_id).await?;
            } else {
                self.hand_waiting(hold, current.run_id).await?;
            }
        } else if let NextLeadRun::Queued(next) =
            admission.queue_next_lead_run(hold, followups).await?
        {
            admission.start(session_id, next);
        }
        Ok(())
    }

    // The ended run's leftovers go to the run before it resting interrupted again, else a next
    // run queued for them; a lead run that opened before that run's write takes them as a live one.
    async fn move_leftovers(
        self: &Arc<Self>,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        current: Option<CurrentLeadRun>,
        waiting: Vec<QueueItemRecord>,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let now = WireInstant::now();
        let recorder = &self.deps.recorder;
        // A lead run newer than the current one failed to start: the interrupted run before it is
        // current again, so it rests for its continue once more and takes this run's messages.
        let resting_again = current
            .filter(|current| current.state == RunState::Interrupted && current.run_id < run_id)
            .map(|current| current.run_id);
        if let Some(resting_again) = resting_again {
            if self.lock().resting_run_by_session.get(&session_id) != Some(&resting_again) {
                self.rest(session_id, resting_again);
            }
            if !waiting.is_empty() {
                recorder
                    .record_retarget(RetargetRun::Interrupted(resting_again), &waiting, &now)
                    .await?;
                self.note_moved(session_id, run_id, resting_again, &waiting);
            }
            return self.continue_interrupted_run(hold, resting_again).await;
        }
        if waiting.is_empty() {
            return Ok(());
        }
        let admission = &self.deps.admission;
        match admission.queue_next_lead_run(hold, &waiting).await? {
            NextLeadRun::Queued(next_run_id) => {
                self.note_moved(session_id, run_id, next_run_id, &waiting);
                admission.start(session_id, next_run_id);
            }
            NextLeadRun::Live(live_run_id) => {
                self.note_moved(session_id, run_id, live_run_id, &waiting);
            }
        }
        Ok(())
    }

    fn note_moved(
        &self,
        session_id: SessionId,
        from_run_id: RunId,
        to_run_id: RunId,
        moved: &[QueueItemRecord],
    ) {
        self.lock().moved_leftovers_by_run.insert(
            from_run_id,
            MovedLeftovers {
                session_id,
                to_run_id,
                item_ids: moved.iter().map(|item| item.id).collect(),
            },
        );
    }
}
