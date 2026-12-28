use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::params;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::machine::settings::{MachineSettings, ProviderKnobs};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::declaration::{
    ProviderDeclarationId, ProviderOptionSetting, ProviderOptionSettings, ProviderValue,
};
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::directory::{
    ChatBindingKind, ProjectBindingKind, SessionChatBinding, SessionCreateChatRequest,
    SessionCreateProjectRequest, SessionCreateRequest, SessionCreateResponse, SessionLead,
    SessionProjectBinding,
};
use sidekicks_contracts::session::groups::SessionGroupId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::real_path;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::session_control::StartingLevel;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::{
    first_provider, registry_of_first_provider, second_provider,
};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_store::events::log_service::{
    EVENT_LOG_STATEMENT_CAPACITY, EventLogService, EventLogServiceDependencies,
};
use sidekicks_store::events::session::appender::{SessionEventAppender, UnsequencedEventEnvelope};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_workspace::clone::service::CloneAttachedListener;
use sidekicks_workspace::event_emitter::WorkspaceEventEmitter;
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::process::test_repository::make_test_repository;
use sidekicks_workspace::git::worktree::occupancy::MountOccupancyReader;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::managed::service::{
    ManagedWorkspaceService, ManagedWorkspaceSignals, SessionListRefresh,
};
use sidekicks_workspace::repo::mount::service::RepoMountService;
use sidekicks_workspace::repo::root_resolver::RepoRootResolver;
use sidekicks_workspace::service::{WorkspaceService, WorkspaceServiceDeps};
use sidekicks_workspace::test_rows::project_and_mount_rows;
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::{SessionCreateError, SessionCreation, SessionCreationDeps};
use crate::agents::projection::agents_projection_statements;
use crate::directory::row::{DirectoryEvent, directory_statements_for};
use crate::questions::schema::schema_parts;

mod unfinished;

/// The project the fixture stores, its id its attached mount's too.
pub(super) const PROJECT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e81";
const OTHER_PROJECT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e91";
/// The lead's provider's current account as the fixture stores it.
pub(super) const FIRST_ACCOUNT: &str = "account-a";
/// The lead's provider's other account.
pub(super) const SECOND_ACCOUNT: &str = "account-b";

// Long enough for a create that is not held by its key's lock to reach the append.
const UNHELD_REACH_BOUND: Duration = Duration::from_millis(500);

// The words the fixture's driver answers as the provider's refusal of its settings.
const PROVIDER_WARNING: &str = "the provider refused its settings file";

/// The machine's settings as a test sets them.
struct StoredSettings(Mutex<MachineSettings>);

impl MachineSettingsReader for StoredSettings {
    fn read_machine_settings(
        &self,
    ) -> BoxFuture<'_, Result<MachineSettings, Box<dyn Error + Send + Sync>>> {
        let settings = self
            .0
            .lock()
            .expect("the settings are not poisoned")
            .clone();
        async move { Ok(settings) }.boxed()
    }
}

/// A sessions list nothing reads.
struct UnreadList;

impl SessionListRefresh for UnreadList {
    fn refresh_session(&self, _session_id: SessionId) {}
}

/// The creation over a database whose events write the sessions' rows, holding the project
/// `PROJECT_ID` attached at a repository, and the lead's provider with two accounts, the first
/// current, its driver starting every session read-only in Plan with a provider warning and picking
/// an advisor wherever the app set one of its rows.
pub(super) struct Fixture {
    pub(super) database: TestDatabase,
    /// Writes rows straight to the database, as a service outside the creation does.
    pub(super) writer: Arc<DatabaseWriter>,
    /// The log the creation appends through, which the session changes append through too.
    event_log: Arc<EventLogService>,
    _scratch: TempDir,
    _writes: mpsc::Receiver<sidekicks_workspace::managed::write_watcher::ManagedWorkspaceReport>,
    managed_workspaces: Arc<ManagedWorkspaceService>,
    // The settings the creation reads, which a test changes.
    settings: Arc<StoredSettings>,
    pub(super) creation: Arc<SessionCreation>,
}

impl Fixture {
    /// The fixture as the type's doc says.
    pub(super) async fn new() -> Self {
        let database =
            TestDatabase::new(schema_parts().with_parts(crate::agents::schema::schema_parts()));
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        );
        let event_log = Arc::new(EventLogService::new(EventLogServiceDependencies {
            writer: Arc::clone(&writer),
            pool: Arc::new(DatabaseReadPool::new(
                database.path(),
                EVENT_LOG_STATEMENT_CAPACITY,
            )),
            followers: Arc::new(SessionEventFollowers::default()),
            projection_statements: Some(Box::new(|envelope: &UnsequencedEventEnvelope| {
                let mut statements = directory_statements_for(&DirectoryEvent::from(envelope))?;
                statements.extend(agents_projection_statements(envelope)?);
                Ok(statements)
            })),
            refuse_session_write: None,
            read_damaged_from_sequence: None,
        }));
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let scratch_root = real_path(scratch.path()).expect("the scratch folder resolves");
        let repository = make_test_repository(&test_git_runner(), &scratch_root, "app").await;
        let rows = database.reader();
        for row in project_and_mount_rows(PROJECT_ID, None) {
            rows.execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        rows.execute(
            "UPDATE repo_mounts SET local_path = ?1, canonical_root = ?1 WHERE id = ?2",
            params![repository.to_string_lossy(), PROJECT_ID],
        )
        .expect("the mount points at the repository");
        for (account, is_default) in [(FIRST_ACCOUNT, 1), (SECOND_ACCOUNT, 0)] {
            rows.execute(
                "INSERT INTO provider_accounts (account_id, provider, credential_home_path, \
                 billing_mode, is_default, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, 'unknown', ?4, '2026-10-21T09:00:00.000Z', \
                 '2026-10-21T09:00:00.000Z')",
                params![
                    account,
                    STAND_IN_PROVIDERS[0].id,
                    scratch_root.join(account).to_string_lossy(),
                    is_default
                ],
            )
            .expect("the account is stored");
        }

        let reads = Arc::new(DatabaseReadPool::new(database.path(), 64));
        let events = Arc::new(WorkspaceEventEmitter::new(Arc::clone(&event_log)));
        let occupancy = MountOccupancyReader::new(Arc::clone(&reads));
        let workspaces = Arc::new(WorkspaceService::new(WorkspaceServiceDeps {
            reads: Arc::clone(&reads),
            events: Arc::clone(&events),
            resolver: RepoRootResolver::new(test_git_runner()),
            writer: Arc::clone(&writer),
            occupancy: occupancy.clone(),
        }));
        let mounts = Arc::new(RepoMountService::new(
            Arc::clone(&writer),
            Arc::clone(&reads),
            events,
            RepoRootResolver::new(test_git_runner()),
            MachineId::new("machine".to_owned()).expect("the id is short"),
            occupancy,
        ));
        let (writes_sender, writes) = mpsc::channel(64);
        let managed_workspaces = Arc::new(ManagedWorkspaceService::new(
            &scratch_root,
            None,
            mounts,
            test_git_runner(),
            writes_sender,
            ManagedWorkspaceSignals {
                list_feed: Arc::new(UnreadList),
                folder_watch: std::sync::Weak::new(),
            },
            std::time::SystemTime::now(),
        ));
        let mut driver = MockProviderDriver::new();
        driver.expect_list_models().returning(|_| {
            async {
                let model = lead().model_id;
                Ok(vec![ProviderModel {
                    id: model.clone(),
                    name: model,
                    capabilities: Vec::new(),
                    effort_levels_incomplete: false,
                    effort_toggle: None,
                    effort_levels: None,
                    output_speed_levels: None,
                    unlisted_output_speed: None,
                    review_on_selection: None,
                    yolo_note: None,
                    larger_window: false,
                    is_default: true,
                    context_window: None,
                }])
            }
            .boxed()
        });
        driver
            .expect_session_advisor_pick()
            .returning(|app_values| (!app_values.as_map().is_empty()).then(|| Some(opus())));
        driver.expect_read_starting_level().returning(|params| {
            async move {
                Ok(StartingLevel {
                    provider_warning: Some(
                        FreeFormText::new(PROVIDER_WARNING.to_owned()).expect("the words fit"),
                    ),
                    ..StartingLevel::new(
                        params.requested_level.unwrap_or(PermissionLevel::Readonly),
                        SessionMode::Plan,
                    )
                })
            }
            .boxed()
        });
        let settings = Arc::new(StoredSettings(Mutex::new(MachineSettings::default())));
        driver.expect_check_lead_binding().returning(|params| {
            ProviderAxisInvalid::check_options(params.agent_id, params.options.as_ref(), &[])
                .map_err(Into::into)
        });
        let creation = Arc::new(SessionCreation::new(SessionCreationDeps {
            writer: Arc::clone(&writer),
            reads,
            appender: Arc::new(SessionEventAppender::new(
                Arc::clone(&event_log),
                SESSION_EVENT_VERSION.clone(),
            )),
            providers: Arc::new(registry_of_first_provider(Arc::new(driver))),
            workspaces,
            managed_workspaces: Arc::clone(&managed_workspaces),
            settings: Arc::clone(&settings) as _,
        }));
        Self {
            database,
            writer,
            event_log,
            _scratch: scratch,
            _writes: writes,
            managed_workspaces,
            settings,
            creation,
        }
    }

    // Turns `provider` off for new sessions, the only provider with a knob set.
    fn turn_off_for_new_sessions(&self, provider: ProviderId) {
        let knobs = ProviderKnobs {
            available_for_new_sessions: Some(false),
            ..ProviderKnobs::default()
        };
        self.settings
            .0
            .lock()
            .expect("the settings are not poisoned")
            .provider_knobs = Record::new(BTreeMap::from([(provider, knobs)]))
            .expect("a provider id is a record key");
    }

    /// The count `sql` reads.
    pub(super) fn count(&self, sql: &str) -> i64 {
        self.database
            .reader()
            .query_row(sql, [], |row| row.get(0))
            .expect("the test counts rows")
    }

    /// The one value `sql` reads.
    pub(super) fn text(&self, sql: &str) -> Option<String> {
        self.database
            .reader()
            .query_row(sql, [], |row| row.get(0))
            .expect("the test reads a value")
    }

    /// Runs `sql` straight on the database.
    pub(super) fn execute(&self, sql: &str) {
        self.database
            .reader()
            .execute_batch(sql)
            .expect("the test's change is stored");
    }

    /// Puts the project back to cloning, its folder detached.
    pub(super) fn start_cloning(&self) {
        self.execute(&format!(
            "UPDATE repo_mounts SET state = 'detached' WHERE id = '{PROJECT_ID}';
             UPDATE projects SET state = 'cloning', clone_url = 'https://example.com/app.git', \
             clone_outcome = 'running' WHERE id = '{PROJECT_ID}';"
        ));
    }

    /// Ends the project's clone, its folder attached again.
    pub(super) fn end_cloning(&self) {
        self.execute(&format!(
            "UPDATE projects SET state = 'active', clone_url = NULL, clone_outcome = NULL \
             WHERE id = '{PROJECT_ID}';
             UPDATE repo_mounts SET state = 'attached' WHERE id = '{PROJECT_ID}';"
        ));
    }
}

fn opus() -> String {
    "opus".to_owned()
}

/// A fresh idempotency key.
pub(super) fn new_key() -> ClientUuid {
    ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client UUID")
}

/// The lead every test session is made with.
pub(super) fn lead() -> SessionLead {
    SessionLead {
        provider_name: first_provider(),
        model_id: ProviderToken::new("model-a".to_owned()).expect("the model fits"),
        effort: None,
        output_speed: None,
        options: None,
        larger_window: None,
    }
}

/// A project session's create in the fixture's project, under `key`.
pub(super) fn project_request(
    key: ClientUuid,
    group_id: Option<SessionGroupId>,
) -> SessionCreateRequest {
    SessionCreateRequest::Project(SessionCreateProjectRequest {
        client_idempotency_key: key,
        binding: SessionProjectBinding {
            kind: ProjectBindingKind::Value,
            project_id: ProjectId::new(PROJECT_ID).expect("a project id"),
            execution_mode: ExecutionMode::BoundRoot,
            request_head: None,
        },
        lead: lead(),
        use_provider_model: None,
        effort_toggle: None,
        permission_level: None,
        session_mode: None,
        group_id,
    })
}

/// A chat's create under `key`.
pub(super) fn chat_request(key: ClientUuid) -> SessionCreateRequest {
    SessionCreateRequest::Chat(SessionCreateChatRequest {
        client_idempotency_key: key,
        binding: SessionChatBinding {
            kind: ChatBindingKind::Value,
        },
        lead: lead(),
        use_provider_model: None,
        effort_toggle: None,
        permission_level: None,
        session_mode: None,
        group_id: None,
    })
}

// Dies to the key lock removed: the second create, run while the first is held before its append,
// mints a session of its own and the first's record of the key is refused. Dies too to the
// driver's provider warning dropped, posted twice, or posted anywhere but right after
// `session.activated`.
#[tokio::test]
async fn two_creates_with_one_key_make_one_session() {
    let fixture = Fixture::new().await;
    let request = project_request(new_key(), None);
    let first_held = fixture.creation.created_append_pause.arm();
    let second_held = fixture.creation.created_append_pause.arm();

    let first = fixture.creation.create(request.clone(), None);
    let second = async {
        first_held
            .reached
            .await
            .expect("the first create reaches its append");
        let second = fixture.creation.create(request, None);
        let release = async {
            // Only a create the key's lock does not hold reaches its own append meanwhile.
            if tokio::time::timeout(UNHELD_REACH_BOUND, second_held.reached)
                .await
                .is_ok()
            {
                second_held
                    .release
                    .send(())
                    .expect("the second create waits");
            }
            first_held.release.send(()).expect("the first create waits");
        };
        tokio::join!(second, release).0
    };
    let (first, second) = tokio::join!(first, second);

    let first: SessionCreateResponse = first.expect("the first create lands");
    let second = second.expect("the second create answers the first's session");
    assert!(!first.is_replay);
    assert!(second.is_replay);
    assert_eq!(
        second,
        SessionCreateResponse {
            is_replay: true,
            ..first.clone()
        }
    );
    assert_eq!(first.permission_level, PermissionLevel::Readonly);
    assert_eq!(first.session_mode, SessionMode::Plan);
    assert_eq!(first.state, SessionState::Active);
    assert_eq!(fixture.count("SELECT count(*) FROM sessions"), 1);
    assert_eq!(provider_warnings(&fixture), 1);
    assert_eq!(
        fixture.count(&format!(
            "SELECT count(*) FROM session_events AS notice
              WHERE notice.type = 'session.notice.posted'
                AND json_extract(notice.payload, '$.kind') = 'providerWarning'
                AND json_extract(notice.payload, '$.source') = 'warning'
                AND json_extract(notice.payload, '$.text') = '{PROVIDER_WARNING}'
                AND notice.sequence = (SELECT activated.sequence + 1
                                         FROM session_events AS activated
                                        WHERE activated.session_id = notice.session_id
                                          AND activated.type = 'session.activated')"
        )),
        1
    );
}

// Dies to the group guard dropped from `session.created`'s prelude: the session is then born and
// its activation's placement silently writes nothing.
#[tokio::test]
async fn a_group_of_another_project_is_refused_and_nothing_lands() {
    let fixture = Fixture::new().await;
    let group_id = SessionGroupId::try_from(mint_uuid_v7()).expect("a minted UUID is a group id");
    for row in project_and_mount_rows(OTHER_PROJECT_ID, None)
        .iter()
        .take(1)
    {
        fixture.execute(row);
    }
    fixture.execute(&format!(
        "INSERT INTO session_groups (id, project_id, name, name_folded, created_at) \
         VALUES ('{group_id}', '{OTHER_PROJECT_ID}', 'Other', 'other', \
         '2026-10-21T09:00:00.000Z')"
    ));

    let refused = fixture
        .creation
        .create(project_request(new_key(), Some(group_id)), None)
        .await
        .expect_err("a group of another project is refused");

    assert_eq!(refusal_code(refused), RefusalCode::SessionGroupRefused);
    assert_eq!(fixture.count("SELECT count(*) FROM sessions"), 0);
    assert_eq!(
        fixture.count("SELECT count(*) FROM session_create_requests"),
        0
    );
}

// Dies to a listener that answers `Ok` without finishing: the session stays provisioning.
#[tokio::test]
async fn a_session_made_while_its_project_clones_is_finished_when_the_clone_attaches() {
    let fixture = Fixture::new().await;
    fixture.start_cloning();

    let key = new_key();
    let SessionCreateRequest::Project(mut draft) = project_request(key.clone(), None) else {
        unreachable!("the fixture builds a project request")
    };
    draft.permission_level = Some(PermissionLevel::Ask);
    draft.session_mode = Some(SessionMode::Build);
    let created = fixture
        .creation
        .create(SessionCreateRequest::Project(draft), None)
        .await
        .expect("the create lands");
    assert_eq!(created.state, SessionState::Provisioning);

    fixture.end_cloning();
    fixture
        .creation
        .clone_attached(ProjectId::new(PROJECT_ID).expect("a project id"))
        .await
        .expect("the clone's sessions are finished");

    let replay = fixture
        .creation
        .create(project_request(key, None), None)
        .await
        .expect("a retry reads the controls kept at the first send");
    assert_eq!(replay.session_id, created.session_id);
    assert_eq!(replay.permission_level, PermissionLevel::Ask);
    assert_eq!(replay.session_mode, SessionMode::Build);

    let session = created.session_id;
    assert_eq!(
        fixture.text(&format!(
            "SELECT state FROM sessions WHERE id = '{session}'"
        )),
        Some("active".to_owned())
    );
    assert_eq!(
        fixture.count(&format!(
            "SELECT count(*) FROM workspaces WHERE session_id = '{session}'"
        )),
        1
    );
}

// Dies to the start's removal taking a folder another chat holds (the namesake's folder and mount
// gone), and to a removal that counts the founding chat's own hold as another's (the lone folder
// kept).
#[tokio::test]
async fn the_start_removes_an_unborn_chat_s_folder_only_while_no_other_chat_holds_it() {
    let fixture = Fixture::new().await;
    let new_session = || SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is an id");
    let (namesake, holder, alone) = (new_session(), new_session(), new_session());
    let held = fixture
        .managed_workspaces
        .create(namesake, None)
        .await
        .expect("the namesake's workspace is made");
    fixture.execute(&format!(
        "INSERT INTO managed_folder_holds (repo_mount_id, session_id) VALUES ('{}', '{holder}')",
        held.repo_mount_id
    ));
    let lone = fixture
        .managed_workspaces
        .create(alone, None)
        .await
        .expect("the lone chat's workspace is made");

    fixture
        .creation
        .finish_stopped_creates()
        .await
        .expect("the stopped creates are finished");

    let mounts_of = |session_id: SessionId| {
        fixture.count(&format!(
            "SELECT count(*) FROM repo_mounts WHERE managed_session_id = '{session_id}'"
        ))
    };
    assert!(held.path.exists());
    assert_eq!(mounts_of(namesake), 1);
    assert!(!lone.path.exists());
    assert_eq!(mounts_of(alone), 0);
}

// Dies to the driver's check of the lead's binding dropped: the session is then born on an axis
// its driver refuses, to fail at its first run.
#[tokio::test]
async fn a_lead_binding_its_driver_refuses_is_refused_and_nothing_lands() {
    let fixture = Fixture::new().await;
    let SessionCreateRequest::Project(mut request) = project_request(new_key(), None) else {
        unreachable!("the request is a project's");
    };
    request.lead.options = ProviderOptionSettings::new(vec![ProviderOptionSetting {
        id: ProviderDeclarationId::new("unknown".to_owned()).expect("the id fits"),
        value: ProviderValue::Switch(true),
    }]);

    let refusal = refusal_of(
        fixture
            .creation
            .create(SessionCreateRequest::Project(request), None)
            .await
            .expect_err("a binding the driver refuses is refused"),
    );

    assert_eq!(refusal.code, RefusalCode::AgentProviderAxisInvalid);
    assert_eq!(fixture.count("SELECT count(*) FROM sessions"), 0);
    assert_eq!(
        fixture.count("SELECT count(*) FROM session_create_requests"),
        0
    );
}

// Dies to the provisioning guard dropped from `session.activated`'s prelude: the session archived
// while its finish ran is then set active. Dies too to the driver's provider warning posted while
// the guard refuses the activation.
#[tokio::test]
async fn a_session_archived_while_its_finish_runs_stays_archived() {
    let fixture = Fixture::new().await;
    let held = fixture.creation.activated_append_pause.arm();
    let create = fixture
        .creation
        .create(project_request(new_key(), None), None);
    let archive = async {
        held.reached.await.expect("the finish reaches its append");
        fixture.execute("UPDATE sessions SET state = 'archived'");
        held.release.send(()).expect("the finish waits");
    };
    let (created, ()) = tokio::join!(create, archive);

    assert_eq!(
        created.expect("the create answers").state,
        SessionState::Archived
    );
    assert_eq!(
        fixture.text("SELECT state FROM sessions"),
        Some("archived".to_owned())
    );
    assert_eq!(
        fixture.count("SELECT count(*) FROM session_events WHERE type = 'session.activated'"),
        0
    );
    assert_eq!(provider_warnings(&fixture), 0);
}

// Dies to the create run in its caller's future: the caller dropped mid-way then drops the create
// with it, which leaves the session provisioning.
#[tokio::test]
async fn a_create_whose_caller_stops_waiting_still_activates_its_session() {
    let fixture = Fixture::new().await;
    let held = fixture.creation.activated_append_pause.arm();
    let key = new_key();
    let mut create = Box::pin(
        fixture
            .creation
            .create(project_request(key.clone(), None), None),
    );
    tokio::select! {
        created = &mut create => panic!("the create waits at its append: {created:?}"),
        reached = held.reached => reached.expect("the finish reaches its append"),
    }
    drop(create);
    held.release
        .send(())
        .expect("the create runs on without its caller");

    // The key is held until the create's own task ends.
    let _hold = fixture.creation.key_lock.acquire(key).await;
    assert_eq!(
        fixture.text("SELECT state FROM sessions"),
        Some("active".to_owned())
    );
}

// Dies to the check of the provider's knob dropped: the chat is then born, its folder made, on a
// provider turned off for new sessions.
#[tokio::test]
async fn a_lead_on_a_provider_turned_off_for_new_sessions_is_refused_and_nothing_lands() {
    let fixture = Fixture::new().await;
    fixture.turn_off_for_new_sessions(first_provider());

    let refused = fixture
        .creation
        .create(chat_request(new_key()), None)
        .await
        .expect_err("a provider turned off for new sessions is refused");

    assert_eq!(refusal_code(refused), RefusalCode::ProviderUnavailable);
    assert_eq!(fixture.count("SELECT count(*) FROM sessions"), 0);
    assert_eq!(
        fixture.count("SELECT count(*) FROM session_create_requests"),
        0
    );
    assert_eq!(
        fixture.count("SELECT count(*) FROM repo_mounts WHERE managed_session_id IS NOT NULL"),
        0
    );
}

// Dies to a check that applies another provider's knob: only the second provider is turned off.
#[tokio::test]
async fn a_lead_on_a_provider_with_no_knob_set_is_created() {
    let fixture = Fixture::new().await;
    fixture.turn_off_for_new_sessions(second_provider());

    let created = fixture
        .creation
        .create(project_request(new_key(), None), None)
        .await
        .expect("a provider with no knob set takes new sessions");

    assert_eq!(created.state, SessionState::Active);
    assert_eq!(fixture.count("SELECT count(*) FROM sessions"), 1);
}

fn refusal_of(error: SessionCreateError) -> DomainError {
    match HandlerError::from(error) {
        HandlerError::Refused(refusal) => refusal,
        other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            panic!("the create is refused, not failed: {other:?}")
        }
    }
}

// How many `session.notice.posted` of kind `providerWarning` the log holds.
fn provider_warnings(fixture: &Fixture) -> i64 {
    fixture.count(
        "SELECT count(*) FROM session_events WHERE type = 'session.notice.posted' \
         AND json_extract(payload, '$.kind') = 'providerWarning'",
    )
}

fn refusal_code(error: SessionCreateError) -> RefusalCode {
    refusal_of(error).code
}
