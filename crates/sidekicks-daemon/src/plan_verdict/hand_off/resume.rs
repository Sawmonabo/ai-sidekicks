//! A recorded hand-off can finish, fail at a named step, or end before its first admission.
//! An interactive retry and daemon startup follow the same path under the plan lock.

use std::error::Error;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::OptionalExtension;
use sidekicks_artifact::plans::verdict::HandOffEnd;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::{PlanHandOffFailedPayload, PlanHandOffStep, PlanId};
use sidekicks_contracts::run::queue::PlanMessageKind;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::text::{FreeFormText, is_blank};
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_queue::service::withdrawal::CancelOutcome;
use sidekicks_session::changes::change_refused;
use sidekicks_session::create::SessionCreateError;
use sidekicks_session::create::hand_off::{HandOffEnding, read_hand_off_by_session};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use tokio::time::Instant;

use super::{
    HAND_OFF_STEPS_BOUND, HandOffStepFailed, PlanHandOff, StepsUnderWayEntry, within_bound,
};
use crate::plan_verdict::resolve::{PlanResolveError, hand_off_unfinished};

const PROGRESS: &str = "SELECT seed_queued, end_requested FROM session_hand_offs
    WHERE session_id = ?1";

impl PlanHandOff {
    /// A press navigates to its destination on success. A withdrawal is a successful recovery
    /// at startup, but must never take the person to a session they just archived or closed.
    pub(crate) async fn finish_for_press(
        &self,
        hold: &KeyHold<'_, PlanId>,
        planning: SessionId,
        fresh: SessionId,
    ) -> Result<(), PlanResolveError> {
        self.run_steps(hold, planning, fresh).await?;
        self.reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let ending = snapshot
                    .prepare_cached(PROGRESS)?
                    .query_row([fresh.text().as_str()], |row| row.get::<_, bool>(1))
                    .optional()?;
                if ending == Some(false) {
                    return Ok(());
                }
                Err(match read_session_state(&snapshot, &fresh)? {
                    Some(state) => change_refused(&fresh, state),
                    None => session_not_found(&fresh),
                }
                .into())
            })
            .await
    }

    /// Runs the steps within a single bound and records the same failure for every caller.
    /// Rechecks the destination under the lock so a late retry cannot recreate a withdrawn seed.
    pub(super) async fn run_steps(
        &self,
        hold: &KeyHold<'_, PlanId>,
        planning: SessionId,
        fresh: SessionId,
    ) -> Result<(), PlanResolveError> {
        let plan_id = *hold.key();
        let deadline = Instant::now() + HAND_OFF_STEPS_BOUND;
        lock(&self.steps_under_way).insert(plan_id, PlanHandOffStep::Birth);
        let _entry = StepsUnderWayEntry {
            steps_under_way: &self.steps_under_way,
            plan_id,
        };
        let attempt = within_bound(
            deadline,
            || PlanHandOffStep::Birth,
            self.reads.read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(record) = read_hand_off_by_session(&snapshot, fresh)?.filter(|record| {
                    record.plan_id == plan_id && record.planning_session_id == planning
                }) else {
                    return Ok::<_, PlanResolveError>(None);
                };
                let (queued, ending): (bool, bool) = snapshot
                    .prepare_cached(PROGRESS)?
                    .query_row([fresh.text().as_str()], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                let gone = match read_session_state(&snapshot, &fresh)? {
                    Some(
                        SessionState::Archived
                        | SessionState::Closed
                        | SessionState::PurgeRequested,
                    ) => true,
                    Some(SessionState::Active | SessionState::Provisioning) => false,
                    None => queued,
                };
                Ok(Some((record, queued, ending || gone)))
            }),
        )
        .await;
        let failure = match attempt {
            Ok(None) => return Ok(()),
            Ok(Some((_, _, true))) => return self.end_under_lock(hold, fresh).await,
            Ok(Some((_, true, false))) => return Ok(()),
            Ok(Some((record, false, false))) => {
                match self.run_steps_within(deadline, &record).await {
                    Ok(()) => return Ok(()),
                    Err(failure) => failure,
                }
            }
            Err(failure) => failure,
        };
        if failure.step == PlanHandOffStep::Birth
            && matches!(
                failure.cause.downcast_ref::<SessionCreateError>(),
                Some(SessionCreateError::Refused(refusal)) if refusal.code == RefusalCode::ProjectNotFound
            )
        {
            self.end_under_lock(hold, fresh).await?;
            let creation = failure
                .cause
                .downcast::<SessionCreateError>()
                .expect("the birth refused its project");
            return Err((*creation).into());
        }
        self.report_failure(hold, planning, fresh, failure).await
    }

    async fn report_failure(
        &self,
        hold: &KeyHold<'_, PlanId>,
        planning: SessionId,
        fresh_session_id: SessionId,
        failure: HandOffStepFailed,
    ) -> Result<(), PlanResolveError> {
        let plan_id = *hold.key();
        let step = failure.step;
        let description = describe_error(failure.cause.as_ref()).replace('\0', "�");
        let bounded = cut_to_code_points(&description, ERROR_MESSAGE_MAX_LEN);
        let description = if is_blank(bounded) {
            failure.to_string()
        } else {
            bounded.to_owned()
        };
        let cause = FreeFormText::new(description).expect("a visible, bounded failure without NUL");
        let event = PlanHandOffFailedPayload {
            plan_id,
            fresh_session_id,
            step,
            cause,
        };
        tracing::error!(
            %plan_id,
            %fresh_session_id,
            step = <&'static str>::from(step),
            error = failure.cause.as_ref() as &(dyn Error + 'static),
            "a plan hand-off did not finish"
        );
        if self
            .verdicts
            .record_hand_off_failure(hold, planning, event)
            .await?
        {
            return Err(hand_off_unfinished(fresh_session_id, step)
                .with_source(failure)
                .into());
        }
        // The seed's transaction completed after the timeout, or the session was withdrawn.
        Ok(())
    }

    async fn end_under_lock(
        &self,
        hold: &KeyHold<'_, PlanId>,
        fresh: SessionId,
    ) -> Result<(), PlanResolveError> {
        let withdrawn = self
            .queue
            .withdraw_plan_message(fresh, *hold.key(), PlanMessageKind::Seed)
            .await
            .map_err(PlanResolveError::Queue)?;
        if !matches!(withdrawn, Some(CancelOutcome::Taken))
            && self.verdicts.end_hand_off(hold, fresh).await? == HandOffEnd::NotHandedOff
        {
            self.creation.forget_orphaned_hand_off(fresh).await?;
        }
        Ok(())
    }
}

impl HandOffEnding for PlanHandOff {
    fn end_hand_off(
        &self,
        fresh_session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let record = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, PlanResolveError>(read_hand_off_by_session(reader, fresh_session_id)?)
                })
                .await?;
            if let Some(record) = record {
                let hold = self.verdicts.plan_lock().acquire(record.plan_id).await;
                self.end_under_lock(&hold, fresh_session_id).await?;
            }
            Ok(())
        }
        .boxed()
    }
}
