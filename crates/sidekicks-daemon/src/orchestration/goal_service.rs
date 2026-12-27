//! Routes a person's goal command to the addressed provider conversation. Only the provider's
//! confirmed changes write goal rows. A command to an independent agent never wakes the lead.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FALLBACK_ACTION_MAX_LEN;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::controls::methods::SessionAcknowledgment;
use sidekicks_contracts::session::goal::{
    SessionGoalClearRequest, SessionGoalControl, SessionGoalControlRequest, SessionGoalEdit,
    SessionGoalEditResult, SessionGoalUpdateRequest, SessionGoalUpdateResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::agent::agent_not_found;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::ports::{GoalConversation, LeadFreeRunner, LeadWake};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, RuntimeBindingStoreError};
use sidekicks_queue::error::{QueueError, driver_failure_answer};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::controls::NoticeWriteError;
use sidekicks_session::agents::projection::{AgentRow, read_agent_row};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

/// Routes goal changes to their provider, waking a sleeping lead when needed.
pub(crate) struct SessionGoals {
    /// The first unreadable sequence of each damaged session.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The daemon's read connections, which read the session, the agent, the lead and the leg.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The drivers, whose capability snapshot gates a goal and whose legs carry it.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The queue holds commands outside undo and compaction. Only a lead can wake.
    pub(crate) lead_free_runner: Arc<dyn LeadFreeRunner>,
}

/// Why a goal change was not made: refused, failed by the provider, or its reads or wake failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionGoalError {
    /// The session, the agent or the provider refused the change.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The driver or its provider failed the change.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// No read connection could be had.
    #[error("no connection could read the session")]
    Read(#[from] DatabaseReadError),
    /// The session's or the agent's row could not be read.
    #[error("the session's rows could not be read")]
    Query(#[from] rusqlite::Error),
    /// The session's leg could not be read.
    #[error(transparent)]
    Leg(#[from] RuntimeBindingStoreError),
    /// The sleeping session could not be woken.
    #[error("the session could not be woken for its goal")]
    Wake(#[source] Box<dyn Error + Send + Sync>),
    /// The provider answered but the transcript could not keep the reply.
    #[error(transparent)]
    Notice(#[from] NoticeWriteError),
}

impl SessionGoals {
    /// A provider may open its editor instead of applying a change. A save always
    /// carries the original selection and can never be reinterpreted as a command.
    pub(crate) async fn update(
        &self,
        request: SessionGoalUpdateRequest,
    ) -> Result<SessionGoalUpdateResponse, SessionGoalError> {
        let SessionGoalUpdateRequest {
            session_id,
            agent_id,
            goal,
            edit_revision,
        } = request;
        let action = match edit_revision {
            Some(revision) => SessionGoalAction::Edit(SessionGoalEdit { goal, revision }),
            None => SessionGoalAction::Set {
                text: goal.text.into_string(),
                is_saved: false,
            },
        };
        let result = self.run(session_id, agent_id, action).await?;
        let edit = match result {
            DriverGoalResult::Edit(edit) => Some(edit),
            DriverGoalResult::Applied {} => None,
            DriverGoalResult::Read { .. } | DriverGoalResult::Degraded { .. } => {
                return Err(not_applied(None).into());
            }
        };
        Ok(SessionGoalUpdateResponse { session_id, edit })
    }

    /// Clears an agent's goal, succeeding when the lead has no conversation yet.
    pub(crate) async fn clear(
        &self,
        request: SessionGoalClearRequest,
    ) -> Result<SessionAcknowledgment, SessionGoalError> {
        let session_id = request.session_id;
        self.run(session_id, request.agent_id, SessionGoalAction::Clear)
            .await?;
        Ok(SessionAcknowledgment { session_id })
    }

    /// Reads or changes status. Only an explicit read posts an additional transcript row.
    pub(crate) async fn control(
        &self,
        request: SessionGoalControlRequest,
        sessions: &ProviderSessions,
    ) -> Result<SessionAcknowledgment, SessionGoalError> {
        let SessionGoalControlRequest {
            session_id,
            agent_id,
            control,
        } = request;
        if let DriverGoalResult::Read { output } = self
            .run(session_id, agent_id, SessionGoalAction::Control(control))
            .await?
        {
            let notice = SessionNotice::GoalRead {
                session_id,
                agent_id,
                output,
            };
            sessions
                .append_notice(session_id, notice, Vec::new(), None)
                .await?;
        }
        Ok(SessionAcknowledgment { session_id })
    }

    async fn run(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        action: SessionGoalAction,
    ) -> Result<DriverGoalResult, SessionGoalError> {
        let (row, is_lead) = self.read_agent_of_session(session_id, agent_id).await?;
        if row.pending_switch.is_some() {
            return Err(settings_changed());
        }
        let provider = &row.binding.provider_name;
        self.providers
            .check_capability(provider, DriverCapabilityFlag::SessionGoals)?;
        let driver = self.providers.lookup(provider)?;
        let target = SessionGoalTarget {
            session_id,
            independent_agent: (!is_lead).then_some(agent_id),
        };
        let action = action.resolve_status();
        let reading = matches!(action, SessionGoalAction::Control(SessionGoalControl::Read));
        let direct = matches!(
            action,
            SessionGoalAction::Set {
                is_saved: false,
                ..
            }
        );
        let editing = matches!(action, SessionGoalAction::Edit(_));
        let mut params = SessionGoalParams { target, action };
        let pausing = matches!(
            params.action,
            SessionGoalAction::Control(SessionGoalControl::Pause)
        );
        let answer = if is_lead || pausing {
            // Waking can itself resume the work the person wants to pause.
            let wake = if pausing {
                let selected = match self.agent_leg(&row).await? {
                    None => GoalConversation::Missing,
                    Some(leg) if !is_lead => GoalConversation::Independent(Arc::new(leg)),
                    Some(leg)
                        if driver.session_process_state(&session_id)
                            == SessionProcessState::Down =>
                    {
                        GoalConversation::Stored(Arc::new(leg))
                    }
                    Some(leg) => GoalConversation::Live(Arc::new(leg)),
                };
                params.action = SessionGoalAction::PauseSelected {
                    agent_id,
                    selected: selected.clone(),
                    start: None,
                };
                LeadWake::Existing(selected)
            } else {
                LeadWake::IfNeeded
            };
            let mut answer = None;
            let result = &mut answer;
            self.lead_free_runner
                .run_with_lead_free(
                    session_id,
                    wake,
                    Box::new(move |account| {
                        async move {
                            if let SessionGoalAction::PauseSelected { start, .. } =
                                &mut params.action
                            {
                                *start = account;
                            }
                            *result = Some(self.run_held(&row, driver.as_ref(), params).await);
                        }
                        .boxed()
                    }),
                )
                .await
                .map_err(SessionGoalError::Wake)?;
            answer.expect("the queue completed the goal operation")?
        } else {
            driver.run_session_goal(params).await?
        };
        match answer {
            DriverGoalResult::Read { .. } if reading => Ok(answer),
            DriverGoalResult::Edit(SessionGoalEditResult::Draft { .. }) if direct => Ok(answer),
            DriverGoalResult::Edit(SessionGoalEditResult::Saved { .. }) if editing => Ok(answer),
            DriverGoalResult::Applied {} if !reading && !editing => Ok(answer),
            DriverGoalResult::Degraded { fallback_action } => {
                Err(not_applied(fallback_action).into())
            }
            DriverGoalResult::Applied {}
            | DriverGoalResult::Edit(_)
            | DriverGoalResult::Read { .. } => Err(not_applied(None).into()),
        }
    }

    // A provider or account change while waiting for the lead must not redirect this press.
    async fn run_held(
        &self,
        row: &AgentRow,
        driver: &dyn ProviderDriver,
        params: SessionGoalParams,
    ) -> Result<DriverGoalResult, SessionGoalError> {
        let (current, is_lead) = self
            .read_agent_of_session(row.session_id, row.agent_id)
            .await?;
        if is_lead != params.target.independent_agent.is_none()
            || current.binding != row.binding
            || current.pending_switch.is_some()
        {
            return Err(settings_changed());
        }
        let current_leg = self.agent_leg(row).await?;
        if is_lead && let Some(leg) = &current_leg {
            driver
                .require_leg_writer(row.session_id, leg, WriterRead::Current)
                .await?;
        }
        if let SessionGoalAction::PauseSelected { selected, .. } = &params.action {
            let original = match selected {
                GoalConversation::Missing => None,
                GoalConversation::Live(leg)
                | GoalConversation::Stored(leg)
                | GoalConversation::Independent(leg) => Some(leg.as_ref()),
            };
            if current_leg.as_ref() != original
                || original.is_some_and(|leg| {
                    row.binding
                        .provider_account_id
                        .as_ref()
                        .is_some_and(|pinned| pinned != &leg.spawn_config.provider_account_id)
                })
            {
                return Err(settings_changed());
            }
        } else if matches!(params.action, SessionGoalAction::Clear) && current_leg.is_none() {
            return Ok(DriverGoalResult::Applied {});
        }
        Ok(driver.run_session_goal(params).await?)
    }

    async fn agent_leg(&self, row: &AgentRow) -> Result<Option<RuntimeBinding>, SessionGoalError> {
        Ok(read_agent_leg(
            &self.pool,
            &*self.read_damaged_from_sequence,
            row.session_id,
            row.agent_id,
            row.binding.provider_name.clone(),
        )
        .await?)
    }

    // The row of `agent_id` in `session_id`, refused `session.notFound` for a session with no row
    // and `agent.notFound` for an agent with no row in it.
    async fn read_agent_of_session(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
    ) -> Result<(AgentRow, bool), SessionGoalError> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                if !session_exists(reader, &session_id)? {
                    return Err(session_not_found(&session_id).into());
                }
                let row = read_agent_row(reader, &agent_id)?
                    .filter(|row| row.session_id == session_id)
                    .ok_or_else(|| agent_not_found(&agent_id))?;
                // Workflow sessions have independent agents and no lead.
                let lead = read_session_lead(reader, &session_id, bound)?;
                Ok((row, lead.is_some_and(|lead| lead.agent_id == agent_id)))
            })
            .await
    }
}

impl From<SessionGoalError> for HandlerError {
    /// A refusal answers by its code, a driver's failure as `driver_failure_answer` says, and a
    /// failed wake as the idle sleep's failure answers every caller; a failed read, or a wake
    /// failure from elsewhere, is a fault inside the daemon.
    fn from(error: SessionGoalError) -> Self {
        match error {
            SessionGoalError::Refused(refusal) => Self::Refused(refusal),
            SessionGoalError::Driver(error) => driver_failure_answer(error),
            SessionGoalError::Wake(cause) => match cause.downcast::<QueueError>() {
                Ok(error) => (*error).into(),
                Err(cause) => Self::Internal(cause),
            },
            SessionGoalError::Notice(NoticeWriteError::Refused(refusal)) => Self::Refused(*refusal),
            SessionGoalError::Notice(NoticeWriteError::Emit(error)) => Self::Internal(error),
            fault @ (SessionGoalError::Read(_)
            | SessionGoalError::Query(_)
            | SessionGoalError::Leg(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

fn settings_changed() -> SessionGoalError {
    not_applied(Some(
        FreeFormText::new("Session settings changed".to_owned()).expect("the explanation fits"),
    ))
    .into()
}

// `session.goal.notApplied`, carrying the provider's words where it gave any.
fn not_applied(
    fallback_action: Option<FreeFormText<PROVIDER_FALLBACK_ACTION_MAX_LEN>>,
) -> DomainError {
    let refusal = DomainError::new(
        "The session's provider did not confirm the goal command.",
        RefusalCode::SessionGoalNotApplied,
    );
    match fallback_action {
        Some(words) => refusal.with_detail(json!({ "fallbackAction": words.as_str() })),
        None => refusal,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::{Arc, Mutex};

    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::agent::definition::AgentId;
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::session::goal::{
        SessionGoal, SessionGoalClearRequest, SessionGoalUpdateRequest,
    };
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_provider::driver::capabilities::{
        DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
    };
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::ports::{LeadFreeRunner, LeadWake, LeadWork};
    use sidekicks_provider::driver::session_control::{
        DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
    };
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::{
        bind_run_to_first_provider, first_provider, new_agent_id, new_run_id,
        registry_of_first_provider,
    };
    use sidekicks_session::agents::projection::test_fixture::{
        binding, project, resolved_run_queued, session_created, write_log_row,
    };
    use sidekicks_std::mutex_lock::lock;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, insert_lead, test_session_id,
    };

    use super::{SessionGoalError, SessionGoals};
    use crate::daemon::schema::schema_parts;

    /// The model every agent's binding names.
    const MODEL: &str = "model-a";

    /// The goal every set sends.
    const GOAL: &str = "Ship the release notes";

    // What the queue and the driver were asked, in the order they were asked.
    type Calls = Arc<Mutex<Vec<&'static str>>>;

    // A queue that grants the lead hold immediately.
    struct RecordingQueue(Calls);

    impl LeadFreeRunner for RecordingQueue {
        fn run_with_lead_free<'a>(
            &'a self,
            _session_id: SessionId,
            _wake: LeadWake,
            work: LeadWork<'a>,
        ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
            lock(&self.0).push("hold");
            async {
                work(None).await;
                Ok(())
            }
            .boxed()
        }
    }

    // A session on the first provider, its lead, a helper of it, and the lead of another session.
    struct Fixture {
        database: TestDatabase,
        session_id: SessionId,
        lead: AgentId,
        helper: AgentId,
        stranger: AgentId,
        calls: Calls,
    }

    impl Fixture {
        // The session after its lead ran once.
        fn new() -> Self {
            let fixture = Self::never_ran();
            let reader = fixture.database.reader();
            // The lead's run, which the session's log names, bound to a conversation.
            let leg_run_id = new_run_id();
            write_log_row(
                &reader,
                fixture.session_id,
                1,
                (
                    SessionEventType::AgentRunQueued,
                    &json!({ "agentId": fixture.lead }),
                ),
                Some(leg_run_id),
                "2026-10-28T09:02:00.000Z",
            );
            let leg_id = bind_run_to_first_provider(&fixture.database, leg_run_id);
            reader
                .execute(
                    "UPDATE runtime_bindings SET resume_handle = 'conversation-1' WHERE id = ?1",
                    [leg_id.as_str()],
                )
                .expect("the test gives the lead's binding a conversation");
            fixture
        }

        // The session before any run, so it has no leg.
        fn never_ran() -> Self {
            let database = TestDatabase::new(schema_parts());
            // The daemon's own open creates the file and its schema, which every later read needs.
            let reader = database.opener()().expect("the test creates its database");
            let agent_binding = binding(STAND_IN_PROVIDERS[0].id, MODEL);
            let session_id = test_session_id();
            insert_session_row(&reader, session_id.text().as_str(), None, None);
            let lead = insert_lead(&database, session_id, STAND_IN_PROVIDERS[0].id);
            project(
                &reader,
                session_id,
                &session_created(session_id, lead.text().as_str(), &agent_binding),
            );
            let helper = new_agent_id();
            project(
                &reader,
                session_id,
                &resolved_run_queued(
                    session_id,
                    new_run_id().text().as_str(),
                    helper.text().as_str(),
                    &agent_binding,
                ),
            );
            let other_session_id = test_session_id();
            let stranger = new_agent_id();
            project(
                &reader,
                other_session_id,
                &session_created(other_session_id, stranger.text().as_str(), &agent_binding),
            );
            Self {
                database,
                session_id,
                lead,
                helper,
                stranger,
                calls: Calls::default(),
            }
        }

        // The service over `driver`, its provider's snapshot declaring goals as `keeps_goals`.
        fn goals(&self, driver: MockProviderDriver, keeps_goals: bool) -> SessionGoals {
            let providers = registry_of_first_provider(Arc::new(driver));
            providers
                .record_capabilities(
                    &first_provider(),
                    DriverCapabilities {
                        flags: DriverCapabilityFlags::from_fn(|flag| {
                            flag != DriverCapabilityFlag::SessionGoals || keeps_goals
                        }),
                        contract_version: FreeFormText::new("1".to_owned()).expect("valid text"),
                    },
                )
                .expect("the first provider is registered");
            SessionGoals {
                read_damaged_from_sequence: Arc::new(|_| None),
                // The statements it prepares: the session, the agent, the lead, the run ids and
                // the leg.
                pool: Arc::new(DatabaseReadPool::new(self.database.path(), 8)),
                providers: Arc::new(providers),
                lead_free_runner: Arc::new(RecordingQueue(Arc::clone(&self.calls))),
            }
        }

        fn event_count(&self) -> i64 {
            self.database
                .reader()
                .query_row("SELECT COUNT(*) FROM session_events", [], |row| row.get(0))
                .expect("the log counts")
        }

        fn calls(&self) -> Vec<&'static str> {
            lock(&self.calls).clone()
        }
    }

    fn goal() -> SessionGoal {
        SessionGoal {
            text: FreeFormText::new(GOAL.to_owned()).expect("the goal is valid text"),
        }
    }

    fn refusal_code<Output: std::fmt::Debug>(
        outcome: Result<Output, SessionGoalError>,
    ) -> RefusalCode {
        match outcome {
            Err(SessionGoalError::Refused(refusal)) => refusal.code,
            other => panic!("the goal change is refused: {other:?}"),
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Target {
        UnknownSession,
        OtherSessionsAgent,
        LeadWithoutGoals,
    }

    // Each check refuses before the session is woken or the provider is asked, and appends
    // nothing.
    #[rstest]
    #[case::unknown_session(Target::UnknownSession, RefusalCode::SessionNotFound)]
    #[case::agent_of_another_session(Target::OtherSessionsAgent, RefusalCode::AgentNotFound)]
    #[case::provider_without_goals(
        Target::LeadWithoutGoals,
        RefusalCode::ProviderCapabilityUnsupported
    )]
    #[tokio::test]
    async fn a_goal_change_the_checks_refuse_reaches_no_provider(
        #[case] target: Target,
        #[case] expected: RefusalCode,
    ) {
        let fixture = Fixture::new();
        let mut driver = MockProviderDriver::new();
        driver.expect_run_session_goal().times(0);
        let (session_id, agent_id) = match target {
            Target::UnknownSession => (test_session_id(), fixture.lead),
            Target::OtherSessionsAgent => (fixture.session_id, fixture.stranger),
            Target::LeadWithoutGoals => (fixture.session_id, fixture.lead),
        };
        let goals = fixture.goals(driver, !matches!(target, Target::LeadWithoutGoals));
        let events_before = fixture.event_count();

        let updated = goals
            .update(SessionGoalUpdateRequest {
                session_id,
                agent_id,
                goal: goal(),
                edit_revision: None,
            })
            .await;
        let cleared = goals
            .clear(SessionGoalClearRequest {
                session_id,
                agent_id,
            })
            .await;

        assert_eq!(refusal_code(updated), expected);
        assert_eq!(refusal_code(cleared), expected);
        assert!(fixture.calls().is_empty(), "nothing is woken");
        assert_eq!(fixture.event_count(), events_before);
    }

    // A change the provider did not take is refused with its words, never answered as success.
    // Killed by `Degraded` mapped to the response or the acknowledgment.
    #[tokio::test]
    async fn a_goal_change_the_provider_did_not_take_is_refused_not_applied() {
        let fixture = Fixture::new();
        let degraded = || {
            async {
                Ok(DriverGoalResult::Degraded {
                    fallback_action: Some(
                        FreeFormText::new("the goal was left as it was".to_owned())
                            .expect("valid text"),
                    ),
                })
            }
            .boxed()
        };
        let mut driver = MockProviderDriver::new();
        driver
            .expect_run_session_goal()
            .times(2)
            .returning(move |_| degraded());
        let goals = fixture.goals(driver, true);

        let updated = goals
            .update(SessionGoalUpdateRequest {
                session_id: fixture.session_id,
                agent_id: fixture.lead,
                goal: goal(),
                edit_revision: None,
            })
            .await;
        let cleared = goals
            .clear(SessionGoalClearRequest {
                session_id: fixture.session_id,
                agent_id: fixture.lead,
            })
            .await;

        assert_eq!(refusal_code(updated), RefusalCode::SessionGoalNotApplied);
        assert_eq!(refusal_code(cleared), RefusalCode::SessionGoalNotApplied);
    }

    #[rstest]
    #[case::own_leg(true, false, None, &["hold", "set"])]
    #[case::no_leg(false, false, None, &["hold", "set"])]
    #[case::unreadable_leg(true, false, Some(1), &["hold", "set"])]
    #[case::independent(true, true, None, &["set"])]
    #[tokio::test]
    async fn a_goal_set_takes_the_queue_hold_only_for_the_lead(
        #[case] has_leg: bool,
        #[case] independent: bool,
        #[case] damaged_from: Option<i64>,
        #[case] expected_calls: &[&str],
    ) {
        let fixture = if has_leg {
            Fixture::new()
        } else {
            Fixture::never_ran()
        };
        let agent_id = if independent {
            fixture.helper
        } else {
            fixture.lead
        };
        let expected = SessionGoalParams {
            target: SessionGoalTarget {
                session_id: fixture.session_id,
                independent_agent: independent.then_some(fixture.helper),
            },
            action: SessionGoalAction::Set {
                text: GOAL.to_owned(),
                is_saved: false,
            },
        };
        let calls = Arc::clone(&fixture.calls);
        let mut driver = MockProviderDriver::new();
        driver
            .expect_run_session_goal()
            .withf(move |params| *params == expected)
            .times(1)
            .returning(move |_| {
                lock(&calls).push("set");
                async { Ok(DriverGoalResult::Applied {}) }.boxed()
            });
        let mut goals = fixture.goals(driver, true);
        goals.read_damaged_from_sequence = Arc::new(move |_| damaged_from);
        let updated = goals
            .update(SessionGoalUpdateRequest {
                session_id: fixture.session_id,
                agent_id,
                goal: goal(),
                edit_revision: None,
            })
            .await
            .expect("the provider takes the goal");

        assert_eq!(updated.session_id, fixture.session_id);
        assert_eq!(fixture.calls(), expected_calls);
    }
}
