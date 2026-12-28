//! Building a plan in its own planning session, under the plan's lock the verdict's entry took.
//!
//! A plan whose provider holds a request open has the driver answer it, then settles `accepted`,
//! then stores mode Build for a lead only. A plan holding no request moves the session to Build,
//! stores the mode before the build message is queued, since a resting process opens in the stored
//! mode, and settles `accepted` in the same write as the message. A refusal restores Plan.

use std::error::Error;

use sidekicks_artifact::plans::verdict::{
    PlanSettleOutcome, PlanSettleVerdict, PlanVerdicts, StoredPlan,
};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::plan::{PlanId, PlanState};
use sidekicks_contracts::run::queue::{MessageContent, PlanMessage, PlanMessageKind};
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, BuildAuthority, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::session_control::UpdateSessionModeParams;
use sidekicks_queue::error::QueueError;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::controls::BuildPermission;
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::queue_store::plan_message::PlanPrompt;
use sidekicks_std::keyed_lock::KeyHold;

use crate::plan_verdict::resolve::PlanResolveError;

/// The checked session transition or the independent owner of a held request.
pub(super) enum HeldBuild<'a> {
    /// The lead's checked transition stays locked through its mode write.
    Lead(Box<BuildPermission<'a>>),
    /// A held request on this agent's own process.
    Agent(AgentId),
}

/// A waiting plan being built in its planning session: what the build reads and writes through,
/// with the plan's lock held for the whole build.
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
    /// The device whose verdict it is.
    pub(super) device_id: DeviceId,
}

impl PlanBuild<'_, '_> {
    /// Builds a plan whose provider holds a request open: the driver answers it with the build,
    /// whose answer moves the provider's own mode; then the plan settles `accepted` with
    /// `plan.accepted`. Only a lead changes the session's stored mode. A request withdrawn
    /// meanwhile closes the card without accepting it.
    pub(super) async fn build_held(
        &self,
        mut permission: HeldBuild<'_>,
    ) -> Result<PlanSettleOutcome, PlanResolveError> {
        let answer = match &mut permission {
            HeldBuild::Lead(lead) => self.answer_driver(lead).await?,
            HeldBuild::Agent(agent) => {
                self.driver
                    .answer_plan(AnswerPlanParams {
                        session_id: self.plan.session_id,
                        plan_id: *self.hold.key(),
                        holds_request: true,
                        verdict: PlanVerdict::Build {
                            authority: BuildAuthority::HeldAgent(*agent),
                        },
                    })
                    .await?
            }
        };
        match answer {
            PlanVerdictAnswer::Answered { .. } => {}
            PlanVerdictAnswer::NotHeld {} => {
                return Ok(self
                    .verdicts
                    .request_withdrawn(self.hold, self.plan.session_id)
                    .await?);
            }
        }
        // Ending the run can settle the card before this write. The request was
        // already answered and the lead process has already left Plan either way.
        let settled = self.settle().await;
        if let HeldBuild::Lead(lead) = permission {
            lead.record_confirmed_mode().await?;
        }
        settled
    }

    /// Moves to Build and commits the follow-up and acceptance together under the plan's id.
    /// A failure before the commit returns the session to Plan and leaves the decision open.
    pub(super) async fn build_holding_no_request(
        &self,
        mut permission: BuildPermission<'_>,
        queue: &RunQueue,
    ) -> Result<PlanSettleOutcome, PlanResolveError> {
        let plan_id = *self.hold.key();
        let moving = permission.was_planning();
        let answer = if moving {
            self.answer_driver(&mut permission).await?
        } else {
            PlanVerdictAnswer::start_build()
        };
        let text = match answer {
            PlanVerdictAnswer::Answered {
                follow_up_message: Some(text),
            } => text,
            PlanVerdictAnswer::Answered {
                follow_up_message: None,
            }
            | PlanVerdictAnswer::NotHeld {} => {
                if moving {
                    self.return_process_to_plan().await;
                }
                return Err(PlanResolveError::FollowUpMissing { plan_id });
            }
        };
        let content = match MessageContent::new(text) {
            Ok(content) => content,
            Err(refused) => {
                if moving {
                    self.return_process_to_plan().await;
                }
                return Err(PlanResolveError::FollowUpInvalid(refused));
            }
        };
        let session_id = self.plan.session_id;
        // A send can open a resting process. Store Build and release the transition lock first.
        let transition = match permission.record_mode().await {
            Ok(transition) => transition,
            Err(failure) => {
                if moving {
                    self.return_process_to_plan().await;
                }
                return Err(failure.into());
            }
        };
        drop(permission);
        let sent = queue
            .send_plan_message(
                session_id,
                PlanMessage {
                    plan_id,
                    kind: PlanMessageKind::Build,
                    seed_artifact_id: None,
                    source_session_id: None,
                },
                PlanPrompt::Build(content),
                ClientUuid::new(plan_id.text().as_str().to_owned())
                    .expect("a plan's id is a client UUID"),
                self.device_id.clone(),
                PlanVerdicts::verdict_write(
                    self.hold,
                    session_id,
                    PlanSettleVerdict::Build,
                    self.device_id.clone(),
                    Vec::new(),
                ),
            )
            .await;
        if let Err(failure) = sent {
            // A read-back or continuation can fail after the queue and verdict committed.
            let Some(stored) = self.verdicts.read_plan(plan_id).await? else {
                return Ok(PlanSettleOutcome::Gone);
            };
            if stored.state == PlanState::Accepted {
                tracing::warn!(
                    %plan_id,
                    error = &failure as &(dyn Error + 'static),
                    "the build was queued but its delivery did not finish"
                );
                return Ok(PlanSettleOutcome::Settled);
            }
            if let Some(transition) = transition
                && let Err(error) = transition.rollback(self.sessions, plan_id).await
            {
                tracing::warn!(
                    %plan_id,
                    error = &error as &(dyn Error + 'static),
                    "the session of a plan whose build was not queued did not move back to Plan"
                );
            }
            if stored.state != PlanState::Waiting {
                return Ok(PlanSettleOutcome::Unchanged(stored));
            }
            if let QueueError::Refused(refusal) = failure {
                return Err(PlanResolveError::Refused(refusal));
            }
            return Err(PlanResolveError::Queue(failure));
        }
        Ok(PlanSettleOutcome::Settled)
    }

    // Keep driver failures on the same refusal path as the other verdicts.
    async fn answer_driver(
        &self,
        permission: &mut BuildPermission<'_>,
    ) -> Result<PlanVerdictAnswer, PlanResolveError> {
        permission
            .answer_plan(self.driver, *self.hold.key(), self.plan.holds_request)
            .await
            .map_err(|error| {
                if let ProviderSessionError::Driver(driver) = error {
                    PlanResolveError::Driver(driver)
                } else {
                    PlanResolveError::ProviderSession(error)
                }
            })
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

    // Returns a running process the driver moved to Build back to Plan through the driver's own
    // update, for a build that stops before its mode is stored; a failed move is logged with the
    // plan, since the build's own failure is what the verdict answers.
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
                check: None,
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
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_provider::driver::contract::plan_verdict::{
        BuildAuthority, PlanVerdict, PlanVerdictAnswer,
    };
    use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
    use sidekicks_provider::driver::test_registry::registry_of_first_provider;
    use sidekicks_queue::provider_session::test_opening::{
        OrphanedAnswersStandIn, RecordedResumedRuns, test_execution_postures,
        test_provider_sessions,
    };
    use sidekicks_session::console_state::{read_session_mode, session_mode_change_statement};

    use super::{HeldBuild, PlanBuild};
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
        fixture
            .store
            .writer
            .write(vec![session_mode_change_statement(
                &session_id,
                stored_mode,
                WireInstant::now().as_str(),
            )])
            .await
            .expect("the test stores the session's mode");
        let plan_id = fixture.take(true).await;
        let mut mock = MockProviderDriver::new();
        mock.expect_answer_plan()
            .withf(|params| {
                params.holds_request
                    && params.verdict
                        == PlanVerdict::Build {
                            authority: BuildAuthority::Lead {
                                level: PermissionLevel::Ask,
                                check: None,
                            },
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
            fixture
                .store
                .database
                .path()
                .parent()
                .expect("the database has a folder"),
            Arc::clone(&fixture.store.reads),
            (&fixture.store.event_log, &fixture.store.writer),
            providers,
            test_execution_postures(),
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
            device_id: device("device-a"),
        }
        .build_held(HeldBuild::Lead(Box::new(
            sessions
                .hold_build(session_id)
                .await
                .expect("the session allows a build"),
        )))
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
