//! A pending switch belongs to one agent. Replacing it or picking back the current binding
//! leaves no event. Applying it appends exactly one event while it still owns the row.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::{AgentConfigUpdateRequest, AgentConfigUpdateResponse};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingSwitchDisposition, AgentBindingSwitchPending, AgentBindingSwitchTarget,
    PendingSwitchStatus, mint_switch_id,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::agent::agent_not_found;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::binding_switch::target_binding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::PermissionCheck;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStoreError;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_session::agents::projection::{
    AgentRow, InterruptDispatch, StoredPendingSwitch, clear_pending_switch, read_agent_row,
    write_pending_switch,
};
use sidekicks_session::run::agent::{
    FirstSendAction, LeadModelOrigin, first_send_guard, lead_model_origin,
};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraftError,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::process::GitRunner;

use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::hand_over::TranscriptFileWriter;
use crate::ipc::handlers::agent::subscribe::AgentRowChanges;

pub(crate) mod apply;
mod carry;
mod immediate;
mod last_used;
mod rearm;

/// The acceptance and settlement of agents' binding switches, one for the daemon; see the module
/// doc.
pub(crate) struct ProviderSwitches {
    /// A lead leaving its provider must finish the old conversation's media first.
    pub(crate) voice: Arc<sidekicks_provider::voice::state::VoiceActivity>,
    /// The first unreadable sequence, if any, of a damaged session.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The process owner composes the old conversation for a hand-over export.
    pub(crate) sessions: Arc<ProviderSessions>,
    /// Writes the transcript the brief points at.
    pub(crate) transcripts: TranscriptFileWriter,
    /// Reads the working folder when composing a brief.
    pub(crate) git: GitRunner,
    /// Wakes subscribers when a pending write changes the row without an event.
    pub(crate) agent_changes: AgentRowChanges,
    /// The daemon's read connections, which read the agent's row, its own leg and the session's
    /// lead.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The one writer, which stores or clears the pending switch.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The session log's appender, whose terminal event settles a switch and clears it.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// The accounts, whose current one a switch lands on in a session that has not run.
    pub(crate) account_reader: Arc<dyn ProviderAccountReader>,
    /// The drivers, whose declared vocabulary each axis is checked against.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// One lock per agent, held from the second read of its row until its write commits.
    pub(crate) locks: KeyedLock<AgentId>,
    /// Keeps a queued start from settling a switch while its interrupt is in flight.
    pub(crate) interrupts: KeyedLock<AgentId>,
    /// The machine settings file, which keeps the binding a settled switch moves the lead to as
    /// the last-used pick.
    pub(crate) settings_file: Arc<MachineSettingsFile>,
}

/// Why a switch was not accepted or settled: refused, or its row, its own leg or the accounts
/// could not be read, or its pending switch or terminal event could not be written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderSwitchError {
    /// The agent names no row.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The target driver refused an axis, or its catalog could not be read.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// No read connection could be had.
    #[error("no connection could read the agent")]
    Read(#[from] DatabaseReadError),
    /// The agent's row could not be read.
    #[error("the agent's row could not be read")]
    Query(#[from] rusqlite::Error),
    /// An interrupt stored for a person named the daemon as its device.
    #[error("the agent's pending switch names no person")]
    MissingDevice,
    /// The pending switch could not be written or cleared.
    #[error("the agent's pending switch could not be written")]
    Write(#[from] WriteError),
    /// The row's stored change time does not read as an instant.
    #[error("the agent's row holds no readable change time")]
    UpdatedAt(#[from] NotAnInstant),
    /// The agent's own leg, whose account a switch lands on, could not be read.
    #[error("the agent's leg could not be read")]
    Leg(#[from] RuntimeBindingStoreError),
    /// The provider's current account could not be read.
    #[error("the provider's current account could not be read")]
    AccountRead(#[source] Box<dyn Error + Send + Sync>),
    /// A failed move left a process on the destination provider.
    #[error("the failed hand-over's destination could not be closed")]
    Close(#[source] Box<ProviderSessionError>),
    /// The provider's model and permission settings could not be applied together.
    #[error("the selected model's settings could not be applied")]
    Selection(#[source] Box<ProviderSessionError>),
    /// The terminal event breaks one of its type's checks.
    #[error("the switch's terminal event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The terminal event was not appended.
    #[error("the switch's terminal event was not appended")]
    Append(#[from] SessionEventAppendError),
}

impl ProviderSwitches {
    /// Accepts `request` from `actor`'s device: refused `agent.notFound` for an agent with no
    /// row, and as the target driver refuses an axis, with nothing written. A pick back answers
    /// `unchanged`, naming the pending switch it canceled; any other switch answers `pending` once
    /// stored, naming the one it replaced.
    pub(crate) async fn accept(
        &self,
        request: AgentConfigUpdateRequest,
        actor: DeviceId,
    ) -> Result<AgentConfigUpdateResponse, ProviderSwitchError> {
        let agent_id = request.agent_id;
        let toggle = request.effort_toggle.as_ref();
        let checked = self.read_row(agent_id).await?;
        let interrupt_requested = request.interrupt_and_switch == Some(true);
        let target = AgentBindingSwitchTarget {
            provider_name: request.provider_name,
            model_id: request.model_id,
            provider_account_id: None,
            effort: request.effort,
            output_speed: request.output_speed,
            options: request.options,
            larger_window: request.larger_window,
        };
        // A slow catalog read need not block another pick. A cancellation needs no
        // catalog at all, even when the old level can no longer be selected.
        let preliminary = if is_pick_back(&checked.binding, &target) {
            None
        } else {
            let to = target_binding(&checked.binding, &target, None);
            let landing = self.switch_landing(&checked, &to).await?;
            let answer = self
                .check_landing(&checked, &target, &landing, toggle)
                .await;
            Some((landing, answer))
        };
        let _hold = self.locks.acquire(agent_id).await;
        let row = self.read_row(agent_id).await?;
        let replaced_switch_id = row
            .pending_switch
            .as_ref()
            .map(|pending| pending.switch.switch_id.clone());
        let session_id = row.session_id;
        if let Some(selection) = toggle
            && (interrupt_requested
                || replaced_switch_id.is_some()
                || target.effort.is_none()
                || target
                    .provider_name
                    .as_ref()
                    .is_some_and(|name| name != &row.binding.provider_name)
                || selection.source_model_id != row.binding.model_id
                || (request.first_send.is_none()
                    && self.read_mode(session_id).await? != selection.mode))
        {
            return Err(PermissionCheck::expired().into());
        }
        // A retry edits a new draft once. It cannot interrupt or replace another pick,
        // even when picking back the visible binding would normally cancel that pick.
        if let Some(expected) = &request.first_send
            && (interrupt_requested
                || expected.pending_switch_id.is_some()
                || replaced_switch_id.is_some())
        {
            return Err(PermissionCheck::expired().into());
        }
        let pick_back = is_pick_back(&row.binding, &target);
        // Picking the displayed model for the first time fixes the selection,
        // even when its name and window happen to match the preview.
        let first_pick = pick_back
            && selects_model(&row.binding, &target)
            && self
                .pool
                .read(ReadLength::Short, move |reader| {
                    lead_model_origin(reader, &session_id, &agent_id)
                        .map_err(ProviderSwitchError::from)
                })
                .await?
                .is_some_and(|origin| origin != LeadModelOrigin::Selected);
        let switch = if pick_back && !first_pick && toggle.is_none() {
            let Some(canceled) = replaced_switch_id else {
                return Ok(AgentConfigUpdateResponse {
                    agent_id,
                    updated_at: WireInstant::try_from(row.updated_at)?,
                    switch: AgentBindingSwitchDisposition::Unchanged {
                        replaced_switch_id: None,
                    },
                });
            };
            self.check_source_writer(&row).await?;
            self.writer
                .write(vec![clear_pending_switch(&agent_id, &canceled)])
                .await?;
            AgentBindingSwitchDisposition::Unchanged {
                replaced_switch_id: Some(canceled),
            }
        } else {
            let to = target_binding(&row.binding, &target, None);
            let landing = self.switch_landing(&row, &to).await?;
            let applies_at = match preliminary {
                Some((before, answer)) if row.binding == checked.binding && before == landing => {
                    answer?
                }
                _ => {
                    let answer = self.check_landing(&row, &target, &landing, toggle).await;
                    self.verify_landing(&row, &to, &landing).await?;
                    answer?
                }
            }
            .applies_at;
            let mut changes = Vec::new();
            if target.output_speed.is_some() || toggle.is_some() {
                changes.extend(self.landing_guards(&row, &to, &landing));
            }
            let record = StoredPendingSwitch {
                effort_toggle: request.effort_toggle,
                switch: AgentBindingSwitchPending {
                    status: PendingSwitchStatus::Value,
                    switch_id: mint_switch_id(),
                    applies_at,
                    interrupt_requested,
                    pending_axes: target,
                    replaced_switch_id,
                },
                actor,
                interrupt_dispatch: interrupt_requested.then_some(InterruptDispatch::Requested),
            };
            if let Some(expected) = &request.first_send {
                changes.push(first_send_guard(
                    &session_id,
                    expected,
                    FirstSendAction::Switch(&agent_id),
                ));
            }
            let guard_count = changes.len();
            changes.push(write_pending_switch(&agent_id, &record));
            if let Err(error) = self.writer.write(changes).await {
                if error
                    .refused_statement_index()
                    .is_some_and(|index| index < guard_count)
                {
                    return Err(PermissionCheck::expired().into());
                }
                return Err(error.into());
            }
            pending_answer(record.switch)
        };
        self.agent_changes.raise(row.session_id);
        // The row as the write left it, still under the lock, for the time it recorded.
        let written = self.read_row(agent_id).await?;
        Ok(AgentConfigUpdateResponse {
            agent_id,
            updated_at: WireInstant::try_from(written.updated_at)?,
            switch,
        })
    }

    // The row of `agent_id`, refused `agent.notFound` when it has none.
    async fn read_row(&self, agent_id: AgentId) -> Result<AgentRow, ProviderSwitchError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                read_agent_row(connection, &agent_id).map_err(ProviderSwitchError::from)
            })
            .await?
            .ok_or_else(|| agent_not_found(&agent_id).into())
    }
}

fn pending_answer(pending: AgentBindingSwitchPending) -> AgentBindingSwitchDisposition {
    AgentBindingSwitchDisposition::Pending {
        switch_id: pending.switch_id,
        applies_at: pending.applies_at,
        interrupt_requested: pending.interrupt_requested,
        pending_axes: pending.pending_axes,
        replaced_switch_id: pending.replaced_switch_id,
    }
}

fn selects_model(binding: &AgentProviderBinding, target: &AgentBindingSwitchTarget) -> bool {
    target.model_id.is_some()
        || target.larger_window.is_some()
        || target
            .provider_name
            .as_ref()
            .is_some_and(|name| name != &binding.provider_name)
}

// Whether every member `target` names already holds its value on `binding`: an option matches the
// binding's own setting of that id, since an option left out does not move, and a window of `null`
// matches the default window.
fn is_pick_back(binding: &AgentProviderBinding, target: &AgentBindingSwitchTarget) -> bool {
    target
        .provider_name
        .as_ref()
        .is_none_or(|provider| *provider == binding.provider_name)
        && target
            .model_id
            .as_ref()
            .is_none_or(|model| *model == binding.model_id)
        && target
            .effort
            .as_ref()
            .is_none_or(|effort| binding.effort.as_ref() == Some(effort))
        && target
            .output_speed
            .as_ref()
            .is_none_or(|speed| binding.output_speed.as_ref() == Some(speed))
        && target
            .larger_window
            .is_none_or(|window| window == binding.larger_window)
        && target.options.as_ref().is_none_or(|options| {
            options.as_slice().iter().all(|setting| {
                binding
                    .options
                    .as_ref()
                    .is_some_and(|current| current.as_slice().contains(setting))
            })
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt as _;
    use rstest::rstest;
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sidekicks_contracts::agent::definition::AgentId;
    use sidekicks_contracts::agent::provider_binding::{
        AgentBindingSwitchBoundary, AgentBindingSwitchDisposition, AgentBindingSwitchPending,
        AgentBindingSwitchTarget, PendingSwitchStatus, SwitchId,
    };
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_ipc::stream::feed::{CreditGate, Feed as _};
    use sidekicks_provider::driver::CurrentProviderAccount;
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
    use sidekicks_provider::driver::registry::{ProviderRegistry, test_token};
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::{
        TestProviderAccounts, bind_run_to_first_provider, registry_of_first_provider,
    };
    use sidekicks_queue::provider_session::test_opening::{
        OrphanedAnswersStandIn, RecordedResumedRuns, test_execution_postures,
        test_provider_sessions,
    };
    use sidekicks_session::agents::projection::test_fixture::{
        binding, binding_changed, project, session_created, write_log_row,
    };
    use sidekicks_session::agents::projection::{
        AgentRow, StoredPendingSwitch, agents_projection_statements, read_agent_row,
    };
    use sidekicks_session::interventions::service::InterventionService;
    use sidekicks_session::interventions::service::test_fixture::test_intervention_service;
    use sidekicks_session::run::engine::test_fixture::test_engine;
    use sidekicks_std::keyed_lock::KeyedLock;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use sidekicks_store::events::log_service::{
        EVENT_LOG_STATEMENT_CAPACITY, EventLogService, EventLogServiceDependencies,
    };
    use sidekicks_store::events::session::appender::SessionEventAppender;
    use sidekicks_store::events::session::followers::SessionEventFollowers;
    use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
    use sidekicks_workspace::git::process::test_git_runner;
    use tempfile::TempDir;

    use super::{AgentRowChanges, ProviderSwitchError, ProviderSwitches, TranscriptFileWriter};
    use crate::daemon::machine_settings::file::{MachineSettingsFile, machine_settings_file_path};
    use crate::daemon::schema::schema_parts;
    use crate::ipc::handlers::agent::subscribe::AgentFeed;

    /// The model the agent's binding names.
    pub(super) const MODEL: &str = "model-a";

    // The statements the switches' pool prepares: the agent's row, its own leg (its runs, then
    // their newest resumable binding) and the session's lead.
    const READ_STATEMENT_CAPACITY: usize = 4;

    /// The agent a fixture's driver is built for, and the database file its rows are in.
    pub(super) struct SeededAgent {
        /// The database file, which a driver's own write opens.
        pub(super) path: PathBuf,
        /// The agent's session.
        pub(super) session_id: SessionId,
        /// The agent.
        pub(super) agent_id: AgentId,
    }

    /// One agent on the first provider, as the lead of its session, over a log that keeps the
    /// agents' rows in step; the provider's current account is `account-1`.
    pub(super) struct Fixture {
        pub(super) database: TestDatabase,
        pub(super) switches: ProviderSwitches,
        event_log: Arc<EventLogService>,
        pub(super) session_id: SessionId,
        pub(super) agent_id: AgentId,
        // The folder the switches' settings file is in, kept for the fixture's life.
        settings_folder: TempDir,
    }

    impl Fixture {
        // A provider with an empty catalog.
        async fn new() -> Self {
            Self::with_driver(|_| {
                let mut driver = MockProviderDriver::new();
                driver
                    .expect_list_models()
                    .returning(|_| async { Ok(Vec::new()) }.boxed());
                driver
                    .expect_observed_binding_for()
                    .returning(|_, _| ObservedBinding {
                        effort: Some(test_token("low")),
                        ..ObservedBinding::default()
                    });
                driver
            })
            .await
        }

        /// Over the driver `driver_of` builds for the seeded agent.
        pub(super) async fn with_driver(
            driver_of: impl FnOnce(SeededAgent) -> MockProviderDriver,
        ) -> Self {
            Self::with_providers(|agent| registry_of_first_provider(Arc::new(driver_of(agent))))
                .await
        }

        /// Seeds a lead and the providers its switches move between.
        pub(super) async fn with_providers(
            providers_of: impl FnOnce(SeededAgent) -> ProviderRegistry,
        ) -> Self {
            let database = TestDatabase::new(schema_parts());
            let writer = Arc::new(
                DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                    .await
                    .expect("the writer opens its database"),
            );
            let session_id = test_session_id();
            let agent_id = mint_uuid_v7().to_string();
            project(
                &database.reader(),
                session_id,
                &session_created(
                    session_id,
                    &agent_id,
                    &binding(STAND_IN_PROVIDERS[0].id, MODEL),
                ),
            );
            let agent_id = AgentId::new(&agent_id).expect("a minted UUID is an agent id");
            let providers = providers_of(SeededAgent {
                path: database.path(),
                session_id,
                agent_id,
            });
            let event_log = Arc::new(EventLogService::new(EventLogServiceDependencies {
                writer: Arc::clone(&writer),
                pool: Arc::new(DatabaseReadPool::new(
                    database.path(),
                    EVENT_LOG_STATEMENT_CAPACITY,
                )),
                followers: Arc::new(SessionEventFollowers::default()),
                projection_statements: Some(Box::new(agents_projection_statements)),
                refuse_session_write: None,
                read_damaged_from_sequence: None,
            }));
            let current = ProviderAccountId::new("account-1".to_owned()).expect("an account id");
            let settings_folder = tempfile::tempdir().expect("a scratch folder is made");
            let pool = Arc::new(DatabaseReadPool::new(
                database.path(),
                READ_STATEMENT_CAPACITY,
            ));
            let providers = Arc::new(providers);
            let switches = ProviderSwitches {
                voice: Arc::default(),
                read_damaged_from_sequence: Arc::new(|_| None),
                sessions: test_provider_sessions(
                    settings_folder.path(),
                    Arc::clone(&pool),
                    (&event_log, &writer),
                    Arc::clone(&providers),
                    test_execution_postures(),
                    Arc::new(RecordedResumedRuns::new(Box::new(|_| {}))).registered(),
                    Arc::new(OrphanedAnswersStandIn::default()),
                ),
                transcripts: TranscriptFileWriter::new(
                    Arc::clone(&pool),
                    Arc::new(|_: &SessionId| None),
                    settings_folder.path().to_path_buf(),
                ),
                agent_changes: AgentRowChanges::default(),
                git: test_git_runner(),
                pool,
                writer,
                appender: Arc::new(SessionEventAppender::new(
                    Arc::clone(&event_log),
                    SESSION_EVENT_VERSION.clone(),
                )),
                account_reader: Arc::new(TestProviderAccounts::new(
                    CurrentProviderAccount::Current(current),
                )),
                providers,
                locks: KeyedLock::new(),
                interrupts: KeyedLock::new(),
                settings_file: Arc::new(MachineSettingsFile::new(machine_settings_file_path(
                    settings_folder.path(),
                ))),
            };
            Self {
                database,
                switches,
                event_log,
                session_id,
                agent_id,
                settings_folder,
            }
        }

        /// Accepts the switch `members` names, from one device.
        pub(super) async fn accept(
            &self,
            members: Value,
        ) -> Result<AgentBindingSwitchDisposition, ProviderSwitchError> {
            let mut request = json!({ "agentId": self.agent_id });
            request
                .as_object_mut()
                .expect("the request is an object")
                .extend(
                    members
                        .as_object()
                        .expect("the members are an object")
                        .clone(),
                );
            let request = serde_json::from_value(request).expect("the test writes a request");
            let actor = serde_json::from_value(json!("device-1")).expect("the test names a device");
            Ok(self.switches.accept(request, actor).await?.switch)
        }

        /// Runs interrupts through the engine and the driver's actual intervention entry.
        pub(super) fn interventions(&self) -> Arc<InterventionService> {
            let engine = test_engine(
                &self.database,
                Arc::clone(&self.event_log),
                self.settings_folder.path(),
            );
            test_intervention_service(
                Arc::clone(&self.switches.pool),
                &engine,
                Arc::clone(&self.switches.providers),
            )
        }

        /// Records a queued run of the agent and gives it a binding on its provider.
        pub(super) fn bind_run(&self, run_id: RunId) -> RuntimeBindingId {
            write_log_row(
                &self.database.reader(),
                self.session_id,
                1,
                (
                    SessionEventType::AgentRunQueued,
                    &json!({
                        "sessionId": self.session_id,
                        "agentId": self.agent_id,
                        "runId": run_id,
                        "runVersion": 0,
                        "newState": "queued",
                        "admittedProviderAccountId": "account-2",
                    }),
                ),
                Some(run_id),
                "2026-10-28T09:02:00.000Z",
            );
            bind_run_to_first_provider(&self.database, run_id)
        }

        /// The agent's row.
        pub(super) fn row(&self) -> AgentRow {
            read_agent_row(&self.database.reader(), &self.agent_id)
                .expect("the row reads")
                .expect("the agent has a row")
        }

        /// The id of the switch the agent has pending.
        pub(super) fn pending_id(&self) -> Option<SwitchId> {
            self.row()
                .pending_switch
                .map(|pending| pending.switch.switch_id)
        }
    }

    /// A pending switch `switch_id` to the `low` effort, as another device's acceptance stores it.
    pub(super) fn newer_switch(switch_id: &SwitchId) -> StoredPendingSwitch {
        StoredPendingSwitch {
            effort_toggle: None,
            switch: AgentBindingSwitchPending {
                status: PendingSwitchStatus::Value,
                switch_id: switch_id.clone(),
                applies_at: AgentBindingSwitchBoundary::TurnBoundary,
                interrupt_requested: false,
                pending_axes: AgentBindingSwitchTarget {
                    provider_name: None,
                    model_id: None,
                    provider_account_id: None,
                    effort: Some(test_token("low")),
                    output_speed: None,
                    options: None,
                    larger_window: None,
                },
                replaced_switch_id: None,
            },
            actor: serde_json::from_value(json!("device-2")).expect("the test names a device"),
            interrupt_dispatch: None,
        }
    }

    /// The switch a `pending` answer names, and the one it replaced.
    pub(super) fn pending_ids(
        disposition: AgentBindingSwitchDisposition,
    ) -> (SwitchId, Option<SwitchId>) {
        match disposition {
            AgentBindingSwitchDisposition::Pending {
                switch_id,
                replaced_switch_id,
                ..
            } => (switch_id, replaced_switch_id),
            other @ (AgentBindingSwitchDisposition::Unchanged { .. }
            | AgentBindingSwitchDisposition::Applied { .. }
            | AgentBindingSwitchDisposition::Degraded { .. }
            | AgentBindingSwitchDisposition::Failed { .. }) => {
                unreachable!("a switch off the binding is pending: {other:?}")
            }
        }
    }

    // A second switch replaces the first and names it, and a switch the check refuses leaves the
    // second standing. Killed by the replaced id dropped, and by the write moved before the check.
    #[tokio::test]
    async fn a_later_switch_replaces_the_pending_one_and_a_refused_one_writes_nothing() {
        let fixture = Fixture::new().await;

        let (first, replaced) = pending_ids(
            fixture
                .accept(json!({ "effort": "high" }))
                .await
                .expect("the switch is accepted"),
        );
        assert_eq!(replaced, None);
        let (second, replaced) = pending_ids(
            fixture
                .accept(json!({ "effort": "low" }))
                .await
                .expect("the switch is accepted"),
        );
        assert_eq!(replaced, Some(first));
        assert_eq!(fixture.pending_id(), Some(second.clone()));

        let refused = fixture
            .accept(json!({ "providerName": STAND_IN_PROVIDERS[1].id }))
            .await;
        assert!(
            matches!(
                &refused,
                Err(ProviderSwitchError::Driver(
                    DriverError::ProviderAxisInvalid(_)
                ))
            ),
            "a provider no driver answers is refused: {refused:?}"
        );
        assert_eq!(fixture.pending_id(), Some(second));
    }

    // A pick back to the binding the agent is on cancels the pending switch and names it, and with
    // nothing pending writes nothing. Killed by a pick back writing a pending record.
    #[tokio::test]
    async fn a_pick_back_cancels_the_pending_switch_and_otherwise_writes_nothing() {
        let fixture = Fixture::new().await;
        let pick_back = json!({ "modelId": MODEL, "largerWindow": null });
        insert_session_row(
            &fixture.database.reader(),
            fixture.session_id.text().as_str(),
            None,
            None,
        );
        let (events, changes) = tokio::sync::watch::channel(0);
        let (initial, mut feed) = AgentFeed::open(&fixture.switches, fixture.session_id, changes)
            .await
            .expect("the session is known");
        assert_eq!(initial[0].observed_effort, Some(test_token("low")));
        let gate = CreditGate::with_credit(1);

        let (pending, _) = pending_ids(
            fixture
                .accept(json!({ "effort": "high" }))
                .await
                .expect("the switch is accepted"),
        );
        let stored = feed
            .next(&gate)
            .await
            .expect("the stream reads")
            .expect("the pick appears");
        assert_eq!(
            stored.pending_switch.expect("the pick waits").switch_id,
            pending
        );
        assert_eq!(
            fixture
                .accept(pick_back.clone())
                .await
                .expect("the switch is accepted"),
            AgentBindingSwitchDisposition::Unchanged {
                replaced_switch_id: Some(pending),
            }
        );
        assert_eq!(fixture.pending_id(), None);
        let cleared = feed
            .next(&gate)
            .await
            .expect("the stream reads")
            .expect("the clear appears");
        assert_eq!(cleared, initial[0]);

        let before = fixture.row().updated_at;
        assert_eq!(
            fixture
                .accept(pick_back)
                .await
                .expect("the switch is accepted"),
            AgentBindingSwitchDisposition::Unchanged {
                replaced_switch_id: None,
            }
        );
        let after = fixture.row();
        assert_eq!(after.pending_switch, None);
        assert_eq!(after.updated_at, before);

        // A log event that leaves the entries alone gives the reader nothing before shutdown.
        events.send_replace(1);
        drop(events);
        assert_eq!(feed.next(&gate).await.expect("the stream reads"), None);
    }

    // A binding moved between the first read and the one under the lock is checked again, and an
    // unmoved one is not. Killed by the second check dropped, and by it always run.
    #[rstest]
    #[case::binding_moved(true, 2)]
    #[case::binding_unmoved(false, 1)]
    #[tokio::test]
    async fn accept_checks_again_only_a_binding_moved_since_its_first_check(
        #[case] is_moved: bool,
        #[case] catalog_reads: usize,
    ) {
        let reads = Arc::new(AtomicUsize::new(0));
        let fixture = Fixture::with_driver(|seeded| {
            let reads = Arc::clone(&reads);
            let mut driver = MockProviderDriver::new();
            driver.expect_list_models().returning(move |_| {
                // Another switch lands between the two reads of the row.
                if reads.fetch_add(1, Ordering::SeqCst) == 0 && is_moved {
                    project(
                        &Connection::open(&seeded.path).expect("the test opens the database"),
                        seeded.session_id,
                        &binding_changed(
                            seeded.session_id,
                            seeded.agent_id.text().as_str(),
                            &mint_uuid_v7().to_string(),
                            &binding(STAND_IN_PROVIDERS[0].id, MODEL),
                            &binding(STAND_IN_PROVIDERS[0].id, "model-b"),
                            "account-1",
                        ),
                    );
                }
                async { Ok(Vec::new()) }.boxed()
            });
            driver
        })
        .await;

        pending_ids(
            fixture
                .accept(json!({ "modelId": "model-c", "largerWindow": null }))
                .await
                .expect("the switch is accepted"),
        );
        assert_eq!(reads.load(Ordering::SeqCst), catalog_reads);
    }
}
