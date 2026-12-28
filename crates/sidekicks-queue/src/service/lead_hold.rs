//! The release every hold on a session's lead ends with, an undo's or a compaction's: once the
//! session's last hold lets go, the lead's next turn is opened once, as a send would open it, and
//! each run whose resume the holds held back is resumed; the release of a hold whose holder went
//! away without letting it go; and driver calls run outside every such hold.

use std::error::Error;
use std::future::Future;
use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;

use sidekicks_contracts::run::control::AgentRunResumeRequest;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::directory::ScratchSessionFailure;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::ports::{
    GoalConversation, LeadFreeRunner, LeadWake, LeadWork, StartAccount,
};
use sidekicks_session::create::SessionCreateError;
use sidekicks_session::create::scratch::{ScratchChange, ScratchUpdates, scratch_refused};
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord};
use sidekicks_session::run::read::{read_run_through, safe_run_version};
use sidekicks_session::run::stored_leg::read_lead_leg;
use sidekicks_std::keyed_lock::KeyHold;

use crate::delivery::LeadHoldId;
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::service::RunQueue;

/// The queue's [`LeadFreeRunner`] for the drivers, holding the queue weakly, since the drivers'
/// ports would otherwise keep alive the queue that holds the drivers.
pub(super) struct QueueLeadFreeRunner(pub(super) Weak<RunQueue>);

impl LeadFreeRunner for QueueLeadFreeRunner {
    fn run_with_lead_free<'a>(
        &'a self,
        session_id: SessionId,
        wake: LeadWake,
        work: LeadWork<'a>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let queue = self.0.upgrade().ok_or(QueueError::Stopped)?;
            Ok(queue.run_with_lead_free(session_id, wake, work).await?)
        }
        .boxed()
    }
}

fn scratch_busy(cause: impl Error + Send + Sync + 'static) -> SessionCreateError {
    let error = scratch_refused(ScratchSessionFailure::ScratchBusy);
    if let SessionCreateError::Refused(refusal) = error {
        refusal.with_source(cause).into()
    } else {
        error
    }
}

impl ScratchUpdates for RunQueue {
    fn apply_scratch(
        &self,
        change: ScratchChange,
    ) -> BoxFuture<'_, Result<SafeInt<0>, SessionCreateError>> {
        async move {
            let session_id = change.session_id;
            let _queue = self
                .delivery
                .hold_session_with_lead_free(&self.session_lock, session_id, None)
                .await
                .map_err(scratch_busy)?;
            // Neither a provider switch nor a transition can wait under the queue lock.
            let _provider = self
                .provider_sessions
                .try_hold_start_provider(session_id, change.provider.clone())
                .map_err(scratch_busy)?;
            let transition = self
                .provider_sessions
                .try_hold_existing(session_id)
                .await
                .map_err(scratch_busy)?;
            if (self.read_damaged_from_sequence)(&session_id).is_some() {
                return Err(scratch_refused(ScratchSessionFailure::HistoryDamaged));
            }
            if !self
                .provider_sessions
                .release_scratch(&transition, &change)
                .await?
            {
                return Err(scratch_refused(ScratchSessionFailure::ScratchBusy));
            }
            change.commit().await
        }
        .boxed()
    }
}

impl RunQueue {
    /// Runs `work` under the session's queue lock once no undo or compaction holds its lead.
    /// A call that needs the process wakes a previously opened conversation before taking
    /// the lock and holds it up through `work`. A call that must leave it asleep takes the
    /// same queue lock. `work` must not call the queue for that session.
    /// Fails without running `work` if the leg read or the requested wake fails.
    pub async fn run_with_lead_free<Output, Work: Future<Output = Output>>(
        &self,
        session_id: SessionId,
        wake: LeadWake,
        work: impl FnOnce(Option<StartAccount>) -> Work,
    ) -> Result<Output, QueueError> {
        // A resting conversation can need a service launch. Wait for its original
        // credentials outside both locks, as a normal opening does.
        let selected = if let LeadWake::Existing(
            GoalConversation::Stored(leg) | GoalConversation::Independent(leg),
        ) = &wake
        {
            let account = leg.spawn_config.provider_account_id.clone();
            let credentials = self
                .provider_sessions
                .hold_start_credentials(session_id, account.clone())
                .await?;
            Some((
                leg.provider_name.clone(),
                credentials.map(|lease| StartAccount { account, lease }),
            ))
        } else {
            None
        };
        let _awake = if matches!(wake, LeadWake::IfNeeded)
            && read_lead_leg(
                &self.pool,
                self.read_damaged_from_sequence.as_ref(),
                session_id,
                None,
            )
            .await
            .map_err(ProviderSessionError::from)?
            .is_some()
        {
            let awake = self.awake.hold_awake(session_id).await;
            Some(awake.map_err(QueueError::NotAwake)?)
        } else {
            None
        };
        let _hold = self
            .delivery
            .hold_session_with_lead_free(&self.session_lock, session_id, None)
            .await?;
        // Never hold the provider read while waiting for an undo that can need
        // a second reader behind a switch. Neither lock may wait under the queue.
        let (_holds, account) = if let Some((provider, account)) = selected {
            let provider = self
                .provider_sessions
                .try_hold_start_provider(session_id, provider)?;
            let held = self.provider_sessions.try_hold_existing(session_id).await?;
            self.provider_sessions.refuse_stopping(session_id)?;
            (Some((provider, held)), account)
        } else {
            (None, None)
        };
        Ok(work(account).await)
    }

    /// Lets go the lead hold `hold_id` under `queue_hold`, the session's queue lock. Once the
    /// session's last hold went, the lead's next turn is opened as `open_after_hold` opens it,
    /// `resent` reserved as that run's opening where the run reads it later, the lock is let go,
    /// and each run whose resume the holds held back is resumed once, in the order the resumes
    /// came, at its version read then, while it is still pausing or paused; one moved on is
    /// dropped. Fails afterwards with the first failure.
    pub(super) async fn release_lead(
        &self,
        queue_hold: KeyHold<'_, SessionId>,
        hold_id: LeadHoldId,
        resent: Option<QueueItemRecord>,
    ) -> Result<(), QueueError> {
        let session_id = *queue_hold.key();
        let mut first_failure = None;
        let (opened, owed_resumes) = match self.delivery.release_lead_hold(session_id, hold_id) {
            Some(owed_resumes) => match self.open_after_hold(&queue_hold, resent).await {
                Ok(opened) => (opened, owed_resumes),
                Err(error) => {
                    first_failure = Some(error);
                    (None, owed_resumes)
                }
            },
            None => (None, Vec::new()),
        };
        drop(queue_hold);
        let opened_run_id = opened.map(|(run_id, _, _)| run_id);
        if let Some((run_id, run_version, reserved_id)) = opened {
            #[cfg(test)]
            self.resume_pause.pass().await;
            self.resume_paused_run(run_id, run_version, reserved_id)
                .await;
        }
        // The run the opening resumed is not resumed again.
        for run_id in owed_resumes {
            if Some(run_id) == opened_run_id {
                continue;
            }
            match read_run_through::<QueueError>(&self.pool, run_id).await {
                Ok(Some(run)) if matches!(run.state, RunState::Pausing | RunState::Paused) => {
                    self.resume_paused_run(run_id, run.version, None).await;
                }
                // The hold's work interrupted the run or it ended: its waiting messages go as it
                // moves.
                Ok(_) => {}
                Err(error) => {
                    first_failure.get_or_insert(error);
                }
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    /// Resume a send or a released hold off the session lock. A blocked resume left its
    /// opening intact for the last holder. A lost provider hold leaves the run active.
    /// Neither outcome licenses a second send of a message the queue already accepted.
    pub(super) async fn resume_paused_run(
        &self,
        run_id: RunId,
        run_version: i64,
        reserved_id: Option<QueueItemId>,
    ) {
        let request = AgentRunResumeRequest {
            target_run_id: run_id,
            expected_run_version: safe_run_version(run_version),
        };
        match self.pauses.resume(&request, &self.delivery).await {
            Ok(answer) if matches!(answer.new_state, RunState::Paused | RunState::Pausing) => {
                return;
            }
            Ok(answer) => {
                if answer.hold_lost.is_some() {
                    tracing::warn!(
                        %run_id,
                        "the run resumed after its provider withdrew the held call"
                    );
                }
            }
            Err(error) => {
                tracing::error!(
                    %run_id,
                    error = &error as &(dyn Error + 'static),
                    "resuming the paused run failed; the messages waiting for it wait"
                );
            }
        }
        if let Some(id) = reserved_id {
            self.admission.drop_reservation_naming(run_id, id);
        }
    }

    /// Lets go the lead hold `hold_id` on `session_id` whose holder was dropped unreleased: by
    /// `release` on a task of the queue's own, its failure logged, or, off the runtime, in place,
    /// without the session's lock, opening and resuming nothing.
    pub(super) fn let_go_dropped_hold<Release>(
        self: Arc<Self>,
        session_id: SessionId,
        hold_id: LeadHoldId,
        release: impl FnOnce(Arc<Self>) -> Release,
    ) where
        Release: Future<Output = Result<(), QueueError>> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err() {
            // Off the runtime nothing can open the lead's next turn or resume a run, so the hold
            // alone goes: the runs whose resume it held back are dropped, each paused run's pause
            // standing for the person's next press.
            let _owed_resumes = self.delivery.release_lead_hold(session_id, hold_id);
            return;
        }
        let releases = self.releases.clone();
        let released = release(self);
        releases.spawn(async move {
            if let Err(error) = released.await {
                tracing::error!(
                    session_id = %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "opening the lead's next turn after a dropped hold failed; the session's next \
                     send opens it"
                );
            }
        });
    }

    // Opens the lead's next turn as a send would, for the run the first lead item waiting in the
    // session waits for: handed into a live run, a continue of an interrupted one, a start of a
    // queued one; a paused or pausing one is answered with its version and the item reserved for
    // it, to resume once the session's lock is let go. A compaction first for a run waiting on the
    // person is left for the run's next wait or its end, so no release runs one. `resent`, when
    // that run's, is reserved as the opening of every run but a live one, which hands it first in
    // the queue's order. Called under `hold`.
    async fn open_after_hold(
        &self,
        hold: &KeyHold<'_, SessionId>,
        resent: Option<QueueItemRecord>,
    ) -> Result<Option<(RunId, i64, Option<QueueItemId>)>, QueueError> {
        let session_id = *hold.key();
        let first = self
            .read_queue(session_id, None, Some(QueueItemState::Queued))
            .await?
            .into_iter()
            .next();
        let Some((item, run_id)) =
            first.and_then(|item| item.target_run_id.map(|run_id| (item, run_id)))
        else {
            return Ok(None);
        };
        let Some(run) = read_run_through::<QueueError>(&self.pool, run_id).await? else {
            return Ok(None);
        };
        let does_read_opening_later = matches!(
            run.state,
            RunState::Queued | RunState::Interrupted | RunState::Pausing | RunState::Paused
        );
        let reserved_id = resent
            .filter(|resent| does_read_opening_later && resent.target_run_id == Some(run_id))
            .map(|resent| resent.id);
        if let Some(reserved_id) = reserved_id {
            self.admission.reserve_opening(run_id, reserved_id);
        }
        match run.state {
            RunState::Queued => self.admission.start(session_id, run_id),
            RunState::Interrupted => {
                self.lifecycle
                    .continue_interrupted_run(hold, run_id)
                    .await?;
                // A run left resting, with no continue under way, would keep the reservation.
                if let Some(reserved_id) = reserved_id
                    && !self.admission.is_starting(run_id)
                {
                    self.admission.drop_reservation_naming(run_id, reserved_id);
                }
            }
            // A compaction is no message of the run's next turn.
            RunState::WaitingForInput if matches!(item.body, QueueItemBody::Compaction {}) => {}
            RunState::Starting
            | RunState::Running
            | RunState::WaitingForApproval
            | RunState::WaitingForInput => {
                self.delivery.accept_send(hold, &item, run_id).await?;
            }
            RunState::Pausing | RunState::Paused => {
                self.delivery.accept_send(hold, &item, run_id).await?;
                return Ok(Some((run_id, run.version, reserved_id)));
            }
            // A message waiting for an ended run moves on with that run's end.
            RunState::Completed | RunState::Stopped | RunState::Failed => {}
        }
        Ok(None)
    }
}
