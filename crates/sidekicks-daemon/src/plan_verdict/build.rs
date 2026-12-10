//! Building a plan in its own planning session, under the plan's lock the verdict's entry took.
//!
//! A plan whose provider holds a request open has the driver answer it, then settles `accepted`,
//! then stores mode Build. A plan holding no request has the driver move the session to Build,
//! stores the mode before the build message is queued, since a resting process opens in the stored
//! mode, and settles `accepted` only once the queue takes the message; a send that fails settles
//! nothing and moves the session back to Plan.

use std::error::Error;

use sidekicks_artifact::plans::verdict::{
    PlanSettleOutcome, PlanSettleVerdict, PlanVerdicts, StoredPlan,
};
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::run::queue::{MessageContent, PlanMessage, PlanMessageKind};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::session_control::UpdateSessionModeParams;
use sidekicks_queue::error::QueueError;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::service::RunQueue;
use sidekicks_std::keyed_lock::KeyHold;

use crate::plan_verdict::resolve::PlanResolveError;

/// A waiting plan being built in its planning session: what the build reads and writes through,
/// with the plan's lock held for the whole build.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the plan.resolve handler builds each person's plan through it"
    )
)]
pub(super) struct PlanBuild<'build, 'lock> {
    /// The plans' verdicts, which settle the plan.
    pub(super) verdicts: &'build PlanVerdicts,
    /// The provider sessions, which store the session's mode and move it back.
    pub(super) sessions: &'build ProviderSessions,
    /// The planning session's driver.
    pub(super) driver: &'build dyn ProviderDriver,
    /// The plan's lock, held from the entry's read to the settle.
    pub(super) hold: &'build KeyHold<'lock, PlanId>,
    /// The plan as the entry read it under the lock.
    pub(super) plan: &'build StoredPlan,
    /// The level the planning session runs at, which the build goes on at.
    pub(super) level: PermissionLevel,
    /// The device whose verdict it is.
    pub(super) device_id: DeviceId,
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the plan.resolve handler builds each person's plan through it"
    )
)]
impl PlanBuild<'_, '_> {
    /// Builds a plan whose provider holds a request open: the driver answers it with the build,
    /// whose answer moves the provider's own mode; then the plan settles `accepted` with
    /// `plan.accepted`; then the session's mode is stored Build, a store already reading Build
    /// taking no write. A request answered or withdrawn meanwhile writes nothing and answers the
    /// plan as it now reads, and a settle the guard refuses stores nothing and answers what the
    /// plan holds. Fails as the driver fails, nothing written, as the settle or a read fails, and
    /// as the mode's store fails after the plan settled.
    pub(super) async fn build_held(&self) -> Result<PlanSettleOutcome, PlanResolveError> {
        match self.answer_driver().await? {
            PlanVerdictAnswer::Answered { .. } => {}
            PlanVerdictAnswer::NotHeld {} => {
                return Ok(match self.verdicts.read_plan(*self.hold.key()).await? {
                    Some(stored) => PlanSettleOutcome::Unchanged(stored),
                    None => PlanSettleOutcome::Gone,
                });
            }
        }
        let settled = self.settle().await?;
        if settled == PlanSettleOutcome::Settled {
            self.sessions
                .record_mode(self.plan.session_id, SessionMode::Build)
                .await?;
        }
        Ok(settled)
    }

    /// Builds a plan holding no request: the driver moves the session to Build, the mode is stored
    /// Build, the driver's follow-up is queued through `queue` under the plan's id, and only then
    /// does the plan settle `accepted`. A send that fails writes no settle, moves the session back
    /// to Plan, and fails as the send failed, the plan still waiting; a move back that fails on a
    /// session closed or gone meanwhile is logged with the plan. Fails as the driver fails,
    /// nothing written; with `FollowUpMissing` or `FollowUpInvalid` when the driver answers no
    /// message or one a message refuses, and as the mode's store fails, each with the process
    /// returned to Plan and nothing written; and as the settle fails.
    #[expect(
        dead_code,
        reason = "the plan.resolve handler builds each person's plan through it"
    )]
    pub(super) async fn build_holding_no_request(
        &self,
        queue: &RunQueue,
    ) -> Result<PlanSettleOutcome, PlanResolveError> {
        let plan_id = *self.hold.key();
        let text = match self.answer_driver().await? {
            PlanVerdictAnswer::Answered {
                follow_up_message: Some(text),
            } => text,
            PlanVerdictAnswer::Answered {
                follow_up_message: None,
            }
            | PlanVerdictAnswer::NotHeld {} => {
                self.return_process_to_plan().await;
                return Err(PlanResolveError::FollowUpMissing { plan_id });
            }
        };
        let content = match MessageContent::new(text) {
            Ok(content) => content,
            Err(refused) => {
                self.return_process_to_plan().await;
                return Err(PlanResolveError::FollowUpInvalid(refused));
            }
        };
        let session_id = self.plan.session_id;
        // A send can open a resting process, which starts in the stored mode.
        if let Err(failure) = self
            .sessions
            .record_mode(session_id, SessionMode::Build)
            .await
        {
            // The store still reads Plan, so only the driver's own update moves the process back.
            self.return_process_to_plan().await;
            return Err(failure.into());
        }
        let sent = queue
            .send_plan_message(
                session_id,
                PlanMessage {
                    plan_id,
                    kind: PlanMessageKind::Build,
                    source_session_id: None,
                },
                content,
                ClientUuid::new(plan_id.text().as_str().to_owned())
                    .expect("a plan's id is a client UUID"),
                self.device_id.clone(),
            )
            .await;
        if let Err(failure) = sent {
            self.move_back_to_plan().await;
            return Err(match failure {
                QueueError::Refused(refusal) => PlanResolveError::Refused(refusal),
                other => PlanResolveError::Queue(other),
            });
        }
        Ok(self.settle().await?)
    }

    // Hands the build to the planning session's driver.
    async fn answer_driver(&self) -> Result<PlanVerdictAnswer, PlanResolveError> {
        Ok(self
            .driver
            .answer_plan(AnswerPlanParams {
                session_id: self.plan.session_id,
                plan_id: *self.hold.key(),
                holds_request: self.plan.holds_request,
                verdict: PlanVerdict::Build { level: self.level },
            })
            .await?)
    }

    // Settles the plan `accepted` with `plan.accepted` naming the verdict's device.
    async fn settle(&self) -> Result<PlanSettleOutcome, PlanResolveError> {
        Ok(self
            .verdicts
            .settle(
                self.hold,
                self.plan.session_id,
                PlanSettleVerdict::Build,
                self.device_id.clone(),
                Vec::new(),
            )
            .await?)
    }

    // Moves the session back to Plan after a failed send; a move that fails is logged with the
    // plan, since the send's own failure is what the verdict answers.
    #[expect(
        dead_code,
        reason = "the plan.resolve handler builds each person's plan through it"
    )]
    async fn move_back_to_plan(&self) {
        if let Err(error) = self
            .sessions
            .change_mode(self.plan.session_id, SessionMode::Plan)
            .await
        {
            tracing::warn!(
                plan_id = self.hold.key().text().as_str(),
                error = &error as &(dyn Error + 'static),
                "the session of a plan whose build was not queued did not move back to Plan"
            );
        }
    }

    // Returns a running process the driver moved to Build back to Plan through the driver's own
    // update, for a build that stops before its mode is stored; a failed move is logged with the
    // plan, since the build's own failure is what the verdict answers.
    #[expect(
        dead_code,
        reason = "the plan.resolve handler builds each person's plan through it"
    )]
    async fn return_process_to_plan(&self) {
        let session_id = self.plan.session_id;
        match self.driver.session_process_state(&session_id) {
            SessionProcessState::Live | SessionProcessState::Restarting => {}
            // A process that is down opens in the stored mode, which still reads Plan.
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop => return,
        }
        if let Err(error) = self
            .driver
            .update_session_mode(UpdateSessionModeParams {
                session_id,
                mode: SessionMode::Plan,
                is_provider_reported: false,
            })
            .await
        {
            tracing::warn!(
                plan_id = self.hold.key().text().as_str(),
                error = &error as &(dyn Error + 'static),
                "the process of a plan whose build stopped did not move back to Plan"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::FutureExt as _;
    use rstest::rstest;
    use sidekicks_artifact::plans::service::test_fixture::Fixture;
    use sidekicks_artifact::plans::verdict::{PlanSettleOutcome, PlanVerdicts};
    use sidekicks_contracts::approval::ApprovalRequestId;
    use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
    use sidekicks_provider::driver::contract::plan_verdict::{PlanVerdict, PlanVerdictAnswer};
    use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
    use sidekicks_provider::driver::test_registry::registry_of_first_provider;
    use sidekicks_queue::provider_session::test_opening::{
        OrphanedAnswersStandIn, RecordedResumedRuns, test_provider_sessions,
    };
    use sidekicks_session::console_state::read_session_mode;

    use super::PlanBuild;
    use crate::plan_verdict::resolve::tests::{device, fixture_with_lead, plan_state};

    // A held build: the driver's answer is the only call it makes (the mock has no mode
    // expectation, so a level or mode call panics), the plan settles `accepted` before the mode's
    // notice, and a store already reading Build takes no write. Killed by a second mode call, by
    // `record_mode` run before the settle (the notice comes first), and by a store that writes
    // again at Build.
    #[rstest]
    #[case::stored_plan(SessionMode::Plan, 2)]
    #[case::stored_build(SessionMode::Build, 1)]
    #[tokio::test]
    async fn a_held_build_settles_accepted_then_stores_build_once(
        #[case] stored_mode: SessionMode,
        #[case] events_written: usize,
    ) {
        let fixture = fixture_with_lead().await;
        let session_id = fixture.store.session_id;
        let stored_word = match stored_mode {
            SessionMode::Build => "build",
            SessionMode::Plan => "plan",
        };
        fixture
            .store
            .database
            .reader()
            .execute(
                "INSERT INTO session_console_state (session_id, session_mode) VALUES (?1, ?2)
                 ON CONFLICT (session_id) DO UPDATE SET session_mode = excluded.session_mode",
                [session_id.text().as_str(), stored_word],
            )
            .expect("the test stores the session's mode");
        let plan_id = fixture.take(true).await;
        let mut mock = MockProviderDriver::new();
        mock.expect_answer_plan()
            .withf(|params| {
                params.holds_request
                    && params.verdict
                        == PlanVerdict::Build {
                            level: PermissionLevel::Ask,
                        }
            })
            .times(1)
            .returning(|_params| {
                async {
                    Ok(PlanVerdictAnswer::Answered {
                        follow_up_message: None,
                    })
                }
                .boxed()
            });
        let driver: Arc<dyn ProviderDriver> = Arc::new(mock);
        let providers = Arc::new(registry_of_first_provider(Arc::clone(&driver)));
        let sessions = test_provider_sessions(
            Arc::clone(&fixture.store.reads),
            Arc::clone(&fixture.store.event_log),
            Arc::clone(&fixture.store.writer),
            providers,
            Arc::new(RecordedResumedRuns::default()).registered(),
            Arc::new(OrphanedAnswersStandIn::<ApprovalRequestId>::default()) as Arc<_>,
        );
        let verdicts = PlanVerdicts::new(
            Arc::new(fixture.store.publisher()),
            Arc::clone(&fixture.store.appender),
            Arc::clone(&fixture.store.reads),
        );
        let hold = verdicts.plan_lock().acquire(plan_id).await;
        let plan = verdicts
            .read_plan(plan_id)
            .await
            .expect("the test reads the plan")
            .expect("the plan is stored");
        let sequence_before = last_sequence(&fixture);

        let outcome = PlanBuild {
            verdicts: &verdicts,
            sessions: &sessions,
            driver: driver.as_ref(),
            hold: &hold,
            plan: &plan,
            level: PermissionLevel::Ask,
            device_id: device("device-a"),
        }
        .build_held()
        .await
        .expect("the held build settles");

        assert_eq!(outcome, PlanSettleOutcome::Settled);
        assert_eq!(plan_state(&fixture, plan_id), "accepted");
        assert_eq!(
            read_session_mode(&fixture.store.database.reader(), &session_id)
                .expect("the test reads the session's mode"),
            SessionMode::Build
        );
        let written = event_types_after(&fixture, sequence_before);
        assert_eq!(written.len(), events_written, "events written: {written:?}");
        assert_eq!(written.first().map(String::as_str), Some("plan.accepted"));
    }

    fn last_sequence(fixture: &Fixture) -> i64 {
        fixture
            .store
            .database
            .reader()
            .query_row(
                "SELECT coalesce(max(sequence), 0) FROM session_events",
                [],
                |row| row.get(0),
            )
            .expect("the test reads the newest sequence")
    }

    fn event_types_after(fixture: &Fixture, sequence: i64) -> Vec<String> {
        let reader = fixture.store.database.reader();
        let mut statement = reader
            .prepare("SELECT type FROM session_events WHERE sequence > ?1 ORDER BY sequence")
            .expect("the test's read prepares");
        statement
            .query_map([sequence], |row| row.get(0))
            .expect("the test reads the events")
            .collect::<rusqlite::Result<_>>()
            .expect("each type reads as text")
    }
}
