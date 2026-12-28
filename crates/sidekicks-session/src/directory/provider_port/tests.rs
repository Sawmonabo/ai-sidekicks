use rstest::rstest;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::repo::mount::{ExecutionMode, VcsType, WorkspaceState};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_mcp::binding::resolver::McpAttributionTable;
use sidekicks_mcp::binding::session_tool_servers::McpSessionToolServers;
use sidekicks_mcp::binding::store::{MCP_BINDING_STORE_STATEMENT_CAPACITY, McpBindingStore};
use sidekicks_mcp::status::open_test_tracker;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::ports::SessionRelaunchListener;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::driver::stand_in_providers::stand_in_descriptor_of;
use sidekicks_provider::driver::test_registry::{first_provider, second_provider};
use sidekicks_provider::left_conversations::read_left_conversations;
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RUNTIME_BINDING_STORE_STATEMENT_CAPACITY, RuntimeBindingSpawnConfig,
    RuntimeBindingStore, mint_runtime_binding_id,
};
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, resumable_binding_input, spawn_config_on, spawned_build,
    test_provider_account_id,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{
    TestDatabase, insert_lead, test_run_id, test_session_id,
};
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_workspace::git::process::{GitLimits, GitRunner, test_git_runner};
use sidekicks_workspace::machine_settings::{FixedMachineSettings, MachineSettingsReader};
use sidekicks_workspace::project::records::{
    PROJECT_RECORDS_STATEMENT_CAPACITY, ProjectRecords, ProjectSessionActivity, ProjectSessionFacts,
};
use sidekicks_workspace::project::test_doubles::FoldersThere;
use sidekicks_workspace::test_rows::project_and_mount_rows;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use super::{
    GitFolderUnavailable, SESSION_DIRECTORY_PROVIDER_PORT_STATEMENT_CAPACITY,
    SessionDirectoryProviderPort, SessionDirectoryProviderPortDeps, SessionGitFolder,
};
use crate::agent_tree::schema::schema_parts;
use crate::run::binding_cursors::{RUN_BINDING_CURSORS_STATEMENT_CAPACITY, RunBindingCursors};
use crate::run::engine::test_fixture::{insert_run, queue_on_test_account};
use crate::run::epochs::ExecutionEpochs;
use crate::run::stored_leg::read_lead_leg;

// A destination can reconnect before its first turn commits the switch. The source must
// still be available for fallback even if the destination changed conversations.
#[rstest]
#[case::moved_to_a_new_conversation("conversation-2", Some("conversation-1"))]
#[case::kept_its_conversation("conversation-1", None)]
#[tokio::test]
async fn a_relaunch_records_its_binding_and_the_conversation_it_left(
    #[case] resumed_handle: &str,
    #[case] left: Option<&str>,
) {
    let database = TestDatabase::new(schema_parts());
    let session_id = test_session_id();
    let PortOverLeg {
        port,
        pool,
        epochs,
        lead,
        leg_id,
    } = port_over_a_leg(
        &database,
        session_id,
        test_git_runner(),
        spawn_config_on(test_provider_account_id()),
        Arc::new(FixedMachineSettings(MachineSettings::default())),
    )
    .await;
    let destination = test_run_id();
    insert_run(&database, session_id, destination, "starting");
    queue_on_test_account(&database, session_id, &lead, destination, 2);
    port.deps
        .binding_cursors
        .create(
            session_id,
            resumable_binding_input(destination, second_provider()),
            None,
        )
        .await
        .expect("the destination opens before the switch commits");
    let binding_id = mint_runtime_binding_id();

    port.open_relaunch_binding(session_id, second_provider(), binding_id.clone())
        .await
        .expect("the relaunch's cursor opens");
    assert!(lock(&epochs).binding(&binding_id).is_ok());
    port.session_relaunched(
        session_id,
        second_provider(),
        resumed_on(binding_id.clone(), resumed_handle),
    )
    .await
    .expect("the relaunch is recorded");

    let bound = port.deps.read_damaged_from_sequence.as_ref();
    let source = read_lead_leg(&pool, bound, session_id, None)
        .await
        .expect("the source reads")
        .expect("the committed provider keeps its leg");
    assert_eq!(source.id, leg_id);
    let leg = read_lead_leg(&pool, bound, session_id, Some(second_provider()))
        .await
        .expect("the leg reads")
        .expect("the destination has a leg");
    assert_eq!(leg.id, binding_id);
    assert_eq!(leg.run_id, destination);
    let left_conversations = read_left_conversations(&database.reader(), &session_id)
        .expect("the left conversations read");
    assert_eq!(
        left_conversations
            .iter()
            .map(|record| record.conversation.conversation_id.as_str())
            .collect::<Vec<_>>(),
        left.into_iter().collect::<Vec<_>>(),
    );
}

// A relaunch that failed, or that the process already up on the leg answered, records nothing
// and forgets the cursor its opening opened, the leg's kept. Killed by the leg check dropped
// (the leg's binding, already open, is opened again and the relaunch fails, or it is recorded a
// second time), and by the opened cursor kept.
#[rstest]
#[case::answered_on_the_leg(true)]
#[case::failed(false)]
#[tokio::test]
async fn a_relaunch_that_records_nothing_forgets_its_opened_cursor(#[case] is_answered: bool) {
    let database = TestDatabase::new(schema_parts());
    let session_id = test_session_id();
    let PortOverLeg {
        port,
        pool,
        epochs,
        leg_id,
        ..
    } = port_over_a_leg(
        &database,
        session_id,
        test_git_runner(),
        spawn_config_on(test_provider_account_id()),
        Arc::new(FixedMachineSettings(MachineSettings::default())),
    )
    .await;
    let opened_id = mint_runtime_binding_id();

    port.open_relaunch_binding(session_id, first_provider(), opened_id.clone())
        .await
        .expect("the relaunch's cursor opens");
    let result = if is_answered {
        resumed_on(leg_id.clone(), "conversation-1")
    } else {
        DriverResumeResult::Failed {
            carried_continue: None,
            recovery_condition: RecoveryCondition::RecoveryNeeded,
            failure: "the test's resume fails".to_owned(),
            provider_failure_detail: None,
        }
    };
    port.session_relaunched(session_id, first_provider(), result)
        .await
        .expect("the relaunch's result is taken");

    let leg = read_lead_leg(
        &pool,
        port.deps.read_damaged_from_sequence.as_ref(),
        session_id,
        None,
    )
    .await
    .expect("the leg reads")
    .expect("the session has a leg");
    assert_eq!(leg.id, leg_id, "the leg stays the session's leg");
    assert!(
        read_left_conversations(&database.reader(), &session_id)
            .expect("the left conversations read")
            .is_empty(),
        "no conversation is left"
    );
    let epochs = lock(&epochs);
    assert!(
        epochs.binding(&opened_id).is_err(),
        "the opened cursor is forgotten"
    );
    assert!(
        epochs.binding(&leg_id).is_ok(),
        "the leg's cursor stays open"
    );
}

// A session with no folder named yet and one whose folder git refuses, as once its worktree is
// deleted, read as unavailable, a refusal; any other failure, here git not found, fails the read.
// Killed by either unavailable case answered as a failure, and by every failure answered as
// unavailable.
#[rstest]
#[case::no_folder_named(false, true, Some("noRunFolder"))]
#[case::folder_gone(true, true, Some("refused"))]
#[case::git_not_found(true, false, None)]
#[tokio::test]
async fn a_git_folder_that_is_gone_or_not_named_is_unavailable(
    #[case] is_folder_named: bool,
    #[case] is_git_found: bool,
    #[case] unavailable: Option<&str>,
) {
    let database = TestDatabase::new(schema_parts());
    let session_id = test_session_id();
    let git = if is_git_found {
        test_git_runner()
    } else {
        GitRunner::new(
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts"),
            sidekicks_platforms::LoginEnvironment::fixed([]),
            GitLimits::DAEMON,
        )
    };
    let PortOverLeg { port, .. } = port_over_a_leg(
        &database,
        session_id,
        git,
        spawn_config_on(test_provider_account_id()),
        Arc::new(FixedMachineSettings(MachineSettings::default())),
    )
    .await;
    let connection = database.reader();
    for row in project_and_mount_rows(PROJECT_AND_MOUNT_ID, None) {
        connection
            .execute_batch(&row)
            .expect("the project and its mount are stored");
    }
    let folder = tempfile::tempdir().expect("the test makes a folder");
    if is_folder_named {
        let fs_root = folder.path().to_string_lossy().into_owned();
        insert_workspace(
            &connection,
            session_id,
            "live",
            WorkspaceState::Ready,
            Some(&fs_root),
            &json!({}),
            "2026-10-14T09:30:00.000Z",
        );
    }
    if is_git_found {
        folder.close().expect("the folder is removed");
    }

    let read = port.read_git_folder(session_id).await;

    let answered = match &read {
        Ok(SessionGitFolder::Unavailable(GitFolderUnavailable::NoRunFolder)) => Some("noRunFolder"),
        Ok(SessionGitFolder::Unavailable(GitFolderUnavailable::Refused(_))) => Some("refused"),
        Ok(SessionGitFolder::Available(_) | SessionGitFolder::Plain) | Err(_) => None,
    };
    assert_eq!(answered, unavailable, "{read:?}");
    if unavailable.is_none() {
        assert!(read.is_err(), "{read:?}");
        // Without git installed, a plain project still opens at its stored permission level.
        connection
            .execute(
                "UPDATE repo_mounts SET vcs_type = ?1 WHERE id = ?2",
                params![<&'static str>::from(VcsType::None), PROJECT_AND_MOUNT_ID],
            )
            .expect("the project is a plain folder");
        connection
            .execute(
                "UPDATE sessions SET permission_level = ?1 WHERE id = ?2",
                params![
                    <&'static str>::from(PermissionLevel::Sandboxed),
                    session_id.text().as_str()
                ],
            )
            .expect("the session runs at Sandboxed");
        let opening = port
            .read_standing_opening(session_id, None)
            .await
            .expect("a plain folder opens");
        assert!(opening.git_folder.is_none());
        assert_eq!(
            opening.execution_posture.permission_level(),
            PermissionLevel::Sandboxed
        );
        assert_eq!(opening.execution_posture.writable_roots(), []);
    }
}

// The id of the project and of its mount, which a project's reads parse as ids.
const PROJECT_AND_MOUNT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e80";

// Stores a workspace `id` of `session_id` in `state`, prepared at `fs_root` where it names one.
fn insert_workspace(
    connection: &Connection,
    session_id: SessionId,
    id: &str,
    state: WorkspaceState,
    fs_root: Option<&str>,
    metadata: &Value,
    at: &str,
) {
    connection
        .execute(
            "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, \
             state, metadata, created_at, updated_at) \
             VALUES (?1, ?2, ?8, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                id,
                session_id.text().as_str(),
                <&'static str>::from(ExecutionMode::BoundRoot),
                fs_root,
                <&'static str>::from(state),
                metadata.to_string(),
                at,
                PROJECT_AND_MOUNT_ID
            ],
        )
        .expect("the test stores a workspace");
}

// A relaunch reads no project's sessions.
struct Unread;

impl ProjectSessionActivity for Unread {
    fn read_session_facts(
        &self,
        _reader: &Connection,
        _project_ids: Option<&[ProjectId]>,
    ) -> rusqlite::Result<Vec<ProjectSessionFacts>> {
        Ok(Vec::new())
    }
}

// A port over a session whose leg runs on `conversation-1`.
struct PortOverLeg {
    port: SessionDirectoryProviderPort,
    pool: Arc<DatabaseReadPool>,
    epochs: Arc<Mutex<ExecutionEpochs>>,
    lead: AgentId,
    leg_id: RuntimeBindingId,
}

// A port over a session whose leg was stored with `spawn_config`.
async fn port_over_a_leg(
    database: &TestDatabase,
    session_id: SessionId,
    git: GitRunner,
    spawn_config: RuntimeBindingSpawnConfig,
    settings: Arc<dyn MachineSettingsReader>,
) -> PortOverLeg {
    // One writer for the file, as the daemon keeps one.
    let writer = Arc::new(
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database"),
    );
    insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
    let run_id = test_run_id();
    insert_run(database, session_id, run_id, "completed");
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        SESSION_DIRECTORY_PROVIDER_PORT_STATEMENT_CAPACITY
            + RUN_BINDING_CURSORS_STATEMENT_CAPACITY
            + PROJECT_RECORDS_STATEMENT_CAPACITY
            + MCP_BINDING_STORE_STATEMENT_CAPACITY
            + RUNTIME_BINDING_STORE_STATEMENT_CAPACITY,
    ));
    let store = RuntimeBindingStore::new(Arc::clone(&pool), Arc::clone(&writer));
    let epochs = Arc::new(Mutex::new(ExecutionEpochs::new(
        NonZeroUsize::new(8).expect("the cap is not zero"),
    )));
    let binding_cursors = Arc::new(RunBindingCursors::new(
        Arc::clone(&pool),
        Arc::new(|_: &SessionId| None),
        Arc::new(store),
        Arc::clone(&epochs),
    ));
    let leg = CreateRuntimeBindingInput {
        run_id,
        ..binding_input(spawn_config, spawned_build("1.0.0", "/opt/provider/bin"))
    };
    let lead = insert_lead(database, session_id, leg.provider_name.as_str());
    queue_on_test_account(database, session_id, &lead, run_id, 1);
    let leg_id = leg.id.clone();
    binding_cursors
        .create(session_id, leg, None)
        .await
        .expect("the leg is recorded");
    // The session is in no project, so its relaunch's leg attributes at no root.
    let (mcp_status, _subscriber, _first_observations) = open_test_tracker().await;
    let mcp_attribution = Arc::new(McpAttributionTable::default());
    let mcp_store = McpBindingStore::new(writer, Arc::clone(&pool));
    let provider_accounts = Arc::new(PortRegistration::new("provider accounts"));
    let port = SessionDirectoryProviderPort::new(SessionDirectoryProviderPortDeps {
        homes: sidekicks_provider::wsl::DistributionHomes::new(
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts"),
            Arc::new(PortRegistration::new("provider account registry")),
        ),
        resumed_runs: Arc::new(|_, _, runs| {
            assert!(runs.is_empty(), "this relaunch names no live runs");
            Box::pin(async { Ok(()) })
        }),
        pool: Arc::clone(&pool),
        read_damaged_from_sequence: Arc::new(|_: &SessionId| None),
        binding_cursors,
        git,
        settings,
        project_records: Arc::new(ProjectRecords::new(
            Arc::clone(&pool),
            Arc::new(Unread),
            Arc::new(FoldersThere),
        )),
        mcp_status,
        provider_accounts,
        mcp_attribution: Arc::clone(&mcp_attribution),
        mcp_tool_servers: Arc::new(McpSessionToolServers::new(mcp_attribution, mcp_store)),
        find_descriptor: Arc::new(stand_in_descriptor_of),
        callback_tools: Arc::new(|_| Vec::new()),
    });
    PortOverLeg {
        port,
        pool,
        epochs,
        lead,
        leg_id,
    }
}

// A relaunch's `Resumed` on `binding_id`, running conversation `resume_handle`, naming no runs.
fn resumed_on(binding_id: RuntimeBindingId, resume_handle: &str) -> DriverResumeResult {
    DriverResumeResult::Resumed {
        runs_settled: false,
        carried_continue: None,
        live_route: LiveRoutePatch::default(),
        binding_id,
        resume_handle: NonEmptyText::new(resume_handle.to_owned()).expect("a resume handle"),
        spawned_version: spawned_build("1.1.0", "/opt/provider/bin"),
        runs: Vec::new(),
    }
}
