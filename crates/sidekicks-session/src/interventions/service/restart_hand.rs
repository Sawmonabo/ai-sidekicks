//! The interrupts a restart found pending on a run whose provider kept its turn, handed again
//! through the live path once the run's conversation is resumed. For a person's, the queue's hold,
//! which lived in memory and ended with the old process, is taken again, a `requested` row is
//! accepted against the run as a live request is, and an `accepted` row is dispatched as its
//! accept left it; a limit's `accepted` row, whose hand ended with the old process, is carried out
//! once as its live hand would. An undo's row is handed nothing: the undo it served ended with the
//! old process, so its turn runs on. A row the hand leaves pending, or one handed nothing, is
//! settled by the run's end or the turn's end.

use std::error::Error;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, InterruptInterventionRecord, InterruptScope,
    InterventionInterruptRequest, InterventionType,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::interventions::interrupt_queue::{InterruptChoice, SendNowOrder};
use crate::interventions::service::errors::{DispatchError, InterventionError};
use crate::interventions::service::request::{interrupt_choice_of, person_request_of};
use crate::interventions::service::{Dispatched, InterventionService, InterventionTarget};
use crate::interventions::store::UnresolvedInterventionState;
use crate::interventions::unresolved::choice_of;
use crate::run::restart::{PendingInterrupt, read_pending_interrupts};

impl InterventionService {
    /// Restore pending reservations on a kept turn before releasing the provider's events.
    /// A read failure prevents release. Dispatch runs separately since the caller holds
    /// the session and a run end needs the queue. A pending row the daemon's stop cuts
    /// is settled by the run's end.
    pub async fn hand_pending_interrupts_again(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), InterventionError> {
        let pending = self.read_pending(run_id).await?;
        if pending.is_empty() {
            return Ok(());
        }
        // A kept turn can deliver a tool completion as soon as the caller releases
        // buffered events. Restore its reservations before scheduling any driver call.
        for row in &pending {
            if let Some(choice) = choice_of(&row.record) {
                self.queue.restore_interrupt_hold(
                    session_id,
                    run_id,
                    row.intervention_id,
                    choice,
                    row.authorized && row.state == UnresolvedInterventionState::Accepted,
                );
            }
        }
        let service = self.clone();
        self.engine.hand_interrupt(run_id, async move {
            let result = service
                .carry_out_pending_interrupts(session_id, run_id, pending)
                .await;
            if let Err(error) = result {
                tracing::warn!(
                    run_id = %run_id,
                    error = &error as &(dyn Error + 'static),
                    "an interrupt pending at the restart could not be handed again; the run's end \
                     settles it"
                );
            }
        });
        Ok(())
    }

    /// Carries out each interrupt pending on `run_id`, oldest first, each under the run's interrupt
    /// lock, through the live path: a person's as its request would go, a limit's as its live hand
    /// would, recording its own failure; an undo's is left for the turn's end. Each row's state is
    /// read again under the lock, so one the live path carried out meanwhile is not sent again.
    /// Every row is tried, and the person's failures are returned together.
    pub(super) async fn carry_out_pending_interrupts(
        &self,
        session_id: SessionId,
        run_id: RunId,
        pending: Vec<PendingInterrupt>,
    ) -> Result<(), InterventionError> {
        let mut handed = Vec::new();
        for initial in pending {
            let intervention_id = initial.intervention_id;
            let _hold = self.interrupt_lock.acquire(run_id).await;
            let still_pending =
                match read_with_one_retry(|| self.read_pending(run_id), |_| true).await {
                    Ok(rows) => rows,
                    Err(failure) => {
                        handed.push(Err(failure));
                        continue;
                    }
                };
            let Some(PendingInterrupt {
                intervention_id,
                state,
                actor,
                record,
                expected_run_version,
                client_idempotency_key,
                authorized,
            }) = still_pending
                .into_iter()
                .find(|row| row.intervention_id == intervention_id)
            else {
                if choice_of(&initial.record).is_some() {
                    handed.push(
                        self.queue
                            .release_interrupt(
                                run_id,
                                intervention_id,
                                InterruptChoice::KEEP_WAITING,
                            )
                            .await
                            .map_err(InterventionError::Queue),
                    );
                }
                continue;
            };
            let target = InterventionTarget {
                session_id,
                intervention_id,
                target_run_id: run_id,
                intervention_type: InterventionType::Interrupt,
                actor,
            };
            if state == UnresolvedInterventionState::Accepted && !authorized {
                let expired = self
                    .resolve(&target, state, super::Resolution::Expired)
                    .await;
                handed.push(match expired {
                    Ok(_) => self
                        .queue
                        .release_interrupt(run_id, intervention_id, InterruptChoice::KEEP_WAITING)
                        .await
                        .map_err(InterventionError::Queue),
                    Err(error) => Err(error),
                });
                continue;
            }
            match record {
                InterruptInterventionRecord::Person(record) => {
                    let (interrupt, scope) = person_request_of(
                        run_id,
                        expected_run_version,
                        client_idempotency_key,
                        record,
                    );
                    handed.push(self.hand_again(&target, state, interrupt, scope).await);
                }
                // A limit's row is only ever written `accepted`, so its state is not read.
                InterruptInterventionRecord::Limit(record) => {
                    self.hand_limit_interrupt_again(
                        target,
                        record,
                        i64::from(expected_run_version),
                    )
                    .await;
                }
                // The pending read leaves an undo's row out: its undo ended with the old process,
                // so no cut would follow a stop handed now.
                InterruptInterventionRecord::Undo(_) => {}
            }
        }
        match settle_all(handed, "handing the pending interrupts again") {
            Ok(_) => Ok(()),
            Err(SettleFailures::One(failure)) => Err(failure),
            Err(many @ SettleFailures::Many { .. }) => {
                Err(InterventionError::Several(Box::new(many)))
            }
        }
    }

    /// The interrupts pending on `run_id`, oldest first.
    pub(super) async fn read_pending(
        &self,
        run_id: RunId,
    ) -> Result<Vec<PendingInterrupt>, InterventionError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, InterventionError>(read_pending_interrupts(reader, &run_id)?)
            })
            .await
    }

    // Takes the run queue's hold for the person's `interrupt` that `target` names, carries its
    // row out from `state` and lets the hold go as a live request does; the caller holds the run's
    // interrupt lock.
    async fn hand_again(
        &self,
        target: &InterventionTarget,
        state: UnresolvedInterventionState,
        interrupt: InterventionInterruptRequest,
        scope: Option<InterruptScope>,
    ) -> Result<(), InterventionError> {
        let choice = interrupt_choice_of(&interrupt);
        let request = AgentRunInterveneRequest::Interrupt(interrupt);
        // The reservation blocks fresh hands. Wait out an older hand under the queue
        // lock before carrying out the request, just as the live path does.
        read_with_one_retry(
            || {
                self.queue.hold_for_interrupt(
                    target.target_run_id,
                    target.intervention_id,
                    choice,
                    None,
                )
            },
            |_| true,
        )
        .await
        .map_err(InterventionError::Queue)?;
        // The run could have settled the row and released its old hold while this hand
        // waited for the queue. A failed read proves nothing about the earlier
        // dispatch, so the reservation remains for settlement at the turn's end.
        if self.read_settled(target).await? {
            return self
                .queue
                .release_interrupt(
                    target.target_run_id,
                    target.intervention_id,
                    InterruptChoice::KEEP_WAITING,
                )
                .await
                .map_err(InterventionError::Queue);
        }
        let applied = match state {
            UnresolvedInterventionState::Requested => {
                self.accept_and_apply(target, &request, scope, None).await
            }
            UnresolvedInterventionState::Accepted => {
                let dispatched = match self.reserve_send_now(target, &request).await {
                    Ok(SendNowOrder::Expired) => Dispatched::Answered(
                        super::DispatchOutcome::Unapplied(super::Resolution::Expired),
                    ),
                    Ok(SendNowOrder::First) => {
                        self.dispatch_once(target, &request, false, scope).await
                    }
                    Ok(SendNowOrder::Reorder) => {
                        self.dispatch_once(target, &request, true, scope).await
                    }
                    Ok(SendNowOrder::Refused(error)) => {
                        Dispatched::Threw(DispatchError::Refused(error))
                    }
                    // The old daemon may already have dispatched this acceptance.
                    // A failed queue read cannot establish a provider rejection.
                    Err(error) => return Err(InterventionError::Queue(error)),
                };
                self.settle_dispatched(target, &request, dispatched).await
            }
        };
        self.release_unless_settled(target, choice, applied)
            .await
            .map(drop)
    }

    /// A failed outcome read never authorizes a second dispatch or a release.
    pub(super) async fn read_settled(
        &self,
        target: &InterventionTarget,
    ) -> Result<bool, InterventionError> {
        read_with_one_retry(|| self.is_settled_since(target), |_| true).await
    }
}
