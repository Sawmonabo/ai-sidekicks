//! The Claude driver over scripted process starts and a recording run engine, in a home, a working
//! folder and a database of its own: every session a test opens comes up through the driver's own
//! create.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures::FutureExt;
use futures::future::BoxFuture;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::credential_home::{CredentialHome, home_path};
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::command::channel::test_support::link_command_helpers;
use sidekicks_provider::command::running_set::unbound_running_command_sets;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::ports::SessionRelaunchListener;
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, CreateSessionParams, DriverResumeResult, ResumeSessionParams,
    SessionAccountPin, SessionCloseCause,
};
use sidekicks_provider::driver::test_registry::{new_agent_id, new_run_id, new_session_id};
use sidekicks_provider::driver::{
    AccountFoldersError, CurrentProviderAccount, DriverServices, ProviderAccountFolders,
    ProviderAccountReader, SessionSpawnContext, SessionSpawnContextResolver,
};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, mint_runtime_binding_id};
use sidekicks_provider::runtime_binding::test_store::{spawn_config_on, test_provider_account_id};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::data_folder::program_link_folder;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;
use tokio::sync::{Notify, watch};

use super::channel::ScriptedChannel;
use super::daemon_services::{
    RecordingPorts, RecordingUsage, ScriptedAttachments, TakenBindingWrites,
    register_scripted_ports, test_callback_tool_host,
};
use super::held_calls::init;
use super::starts::{ScriptedStartRecord, ScriptedStarts};
use super::{
    SCRIPTED_PROVIDER_SESSION_ID, binding_id, claude_test_driver_services, exit_scripted_process,
    hand_scripted_frame, scripted_posture, scripted_staged_changes,
};
use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;

/// The statements the driver's read pool caches.
const POOL_STATEMENT_CAPACITY: usize = 16;

// Each scripted account has the same generated home on the spawn port and in the registry.
type ScriptedAccounts =
    Mutex<HashMap<ProviderAccountId, (ProviderAccountFolders, Option<ProviderAuthMode>)>>;

struct FolderContexts {
    work: PathBuf,
    accounts: Arc<ScriptedAccounts>,
}

/// Each relaunch the driver reported, with the binding it resumed on, `None` for one that failed,
/// each binding it had opened before its resume and each it asked legs alone for, answered with
/// the status sink a test sets; every opening is refused once a test sets `is_open_refused`, and
/// every report once it sets `is_relaunch_refused`.
#[derive(Default)]
pub(crate) struct RecordedRelaunches {
    taken: Mutex<Vec<(SessionId, Option<RuntimeBindingId>)>>,
    opened: Mutex<Vec<(SessionId, RuntimeBindingId)>>,
    legs_opened: Mutex<Vec<(SessionId, RuntimeBindingId)>>,
    reported: Notify,
    /// The status sink each opening answers in its function legs; none until a test sets one.
    pub(crate) status_sink: Mutex<Option<McpServerStatusProducer>>,
    /// Whether each opening is refused.
    pub(crate) is_open_refused: AtomicBool,
    /// Whether each report is refused, after it is kept.
    pub(crate) is_relaunch_refused: AtomicBool,
}

/// The Claude driver over the daemon's shared services, every process scripted, its session pieces
/// composed over a recording run engine, in a home and a working folder of its own. Built inside a
/// Tokio runtime, since the spawner thread starts on it.
pub(crate) struct ScriptedDriver {
    /// The driver.
    pub(crate) driver: Arc<ClaudeDriver>,
    /// Every process start it makes.
    pub(crate) starts: Arc<ScriptedStarts>,
    /// The run engine.
    pub(crate) engine: Arc<RecordingRunEngine>,
    /// The approval ports and the queue's intake of taken messages.
    pub(crate) ports: Arc<RecordingPorts>,
    /// The usage record.
    pub(crate) usage: Arc<RecordingUsage>,
    /// The staged files.
    pub(crate) attachments: Arc<ScriptedAttachments>,
    /// The relaunches it reported.
    pub(crate) relaunches: Arc<RecordedRelaunches>,
    /// The accounts its sessions run on.
    accounts: Arc<ScriptedAccounts>,
    /// The binding writes the driver made.
    pub(crate) bindings: Arc<TakenBindingWrites>,
    /// The shared services it was built over.
    pub(crate) services: DriverServices,
    /// The wall clock its scheduler runs on, set to the present at the build; a job set for an
    /// instant falls due only once a test moves it there.
    pub(crate) wall_clock: Arc<TestWallClock>,
    /// The person's home.
    pub(crate) home: PathBuf,
    /// The folder every session runs in.
    pub(crate) work: PathBuf,
    /// The folder holding the home, the working folder and the data folder.
    pub(crate) folder: TempDir,
    /// The daemon's database.
    pub(crate) database: TestDatabase,
}

impl SessionSpawnContextResolver for FolderContexts {
    fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn std::error::Error + Send + Sync>>> {
        self.resolve_agent_spawn_context(
            session_id,
            provider_account_id,
            self.work.clone(),
            None,
            None,
        )
    }

    fn resolve_agent_spawn_context(
        &self,
        _session_id: SessionId,
        provider_account_id: ProviderAccountId,
        working_directory: PathBuf,
        git_common_folder: Option<PathBuf>,
        _workspace: Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentWorkspace>>,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn std::error::Error + Send + Sync>>> {
        async move {
            Ok(SessionSpawnContext {
                git_hook: None,
                project_id: None,
                account_folders: self.resolve_account_folders(provider_account_id).await?,
                guest: None,
                working_directory,
                git_common_folder,
                every_project_rows: Vec::new(),
                project_rows: Vec::new(),
                step_bound: None,
                advisor_model: None,
                auto_memory: None,
                dictation_language: None,
            })
        }
        .boxed()
    }

    fn resolve_run_folder(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, Box<dyn std::error::Error + Send + Sync>>> {
        let run_folder = self.work.clone();
        async move { Ok(Some(run_folder)) }.boxed()
    }

    fn resolve_review_base(
        &self,
        _session_id: SessionId,
        _run_id: RunId,
    ) -> BoxFuture<'_, Result<GitObjectId, Box<dyn std::error::Error + Send + Sync>>> {
        async { Ok(GitObjectId::new("a".repeat(40)).expect("the scripted base commit")) }.boxed()
    }
}

impl ProviderAccountReader for FolderContexts {
    fn resolve_account_folders(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<ProviderAccountFolders, AccountFoldersError>> {
        async move {
            lock(&self.accounts)
                .get(&provider_account_id)
                .map(|(folders, _)| folders.clone())
                .ok_or(AccountFoldersError::NotFound)
        }
        .boxed()
    }

    fn current_account(
        &self,
        _provider: ProviderId,
    ) -> BoxFuture<'_, Result<CurrentProviderAccount, Box<dyn std::error::Error + Send + Sync>>>
    {
        async { Ok(CurrentProviderAccount::Current(test_provider_account_id())) }.boxed()
    }

    fn read_credential_generation(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<CredentialGeneration, Box<dyn std::error::Error + Send + Sync>>> {
        async { Ok(CredentialGeneration::new(1).expect("the registered generation")) }.boxed()
    }

    fn read_observed_auth_mode(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAuthMode>, Box<dyn std::error::Error + Send + Sync>>>
    {
        let auth_mode = lock(&self.accounts)
            .get(&provider_account_id)
            .and_then(|(_, auth_mode)| *auth_mode);
        async move { Ok(auth_mode) }.boxed()
    }

    fn read_sealed_token(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<SecretString>, Box<dyn std::error::Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }
}

impl RecordedRelaunches {
    /// The bindings opened so far, in the order the driver opened them.
    pub(crate) fn opened(&self) -> Vec<(SessionId, RuntimeBindingId)> {
        lock(&self.opened).clone()
    }

    /// The relaunches once `count` are reported, each after the process it started, which a start
    /// reader sees first.
    pub(crate) async fn reported(
        &self,
        count: usize,
    ) -> Vec<(SessionId, Option<RuntimeBindingId>)> {
        loop {
            let next = self.reported.notified();
            let taken = lock(&self.taken).clone();
            if taken.len() >= count {
                return taken;
            }
            next.await;
        }
    }
}

impl SessionRelaunchListener for RecordedRelaunches {
    fn open_relaunch_binding(
        &self,
        session_id: SessionId,
        _provider: ProviderId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn std::error::Error + Send + Sync>>> {
        lock(&self.opened).push((session_id, binding_id));
        let is_refused = self.is_open_refused.load(Ordering::SeqCst);
        let legs = ResumeFunctionLegs {
            on_mcp_server_status: lock(&self.status_sink).clone(),
        };
        async move {
            if is_refused {
                return Err("the test refuses the opening".into());
            }
            Ok(legs)
        }
        .boxed()
    }

    fn open_relaunch_legs(
        &self,
        session_id: SessionId,
        _provider: ProviderId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn std::error::Error + Send + Sync>>> {
        lock(&self.legs_opened).push((session_id, binding_id));
        let legs = ResumeFunctionLegs {
            on_mcp_server_status: lock(&self.status_sink).clone(),
        };
        async move { Ok(legs) }.boxed()
    }

    fn session_relaunched(
        &self,
        session_id: SessionId,
        _provider: ProviderId,
        result: DriverResumeResult,
    ) -> BoxFuture<'_, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
        let binding_id = match result {
            DriverResumeResult::Resumed { binding_id, .. } => Some(binding_id),
            DriverResumeResult::Failed { .. } | DriverResumeResult::Deferred { .. } => None,
        };
        lock(&self.taken).push((session_id, binding_id));
        self.reported.notify_waiters();
        let is_refused = self.is_relaunch_refused.load(Ordering::SeqCst);
        async move {
            if is_refused {
                return Err("the test refuses the relaunch's record".into());
            }
            Ok(())
        }
        .boxed()
    }
}

impl ScriptedDriver {
    /// Records running commands and installs the real helper links where Claude Code uses
    /// a channel.
    pub(crate) fn register_running_commands(&self) {
        drop(link_command_helpers(&program_link_folder(
            &self.services.data_folder,
        )));
        self.services
            .ports
            .command_output
            .register(unbound_running_command_sets())
            .expect("the running commands register once");
    }

    /// Registers the account in the scripted reader and on disk under the driver's data folder.
    pub(crate) fn register_account(
        &self,
        account: ProviderAccountId,
        auth_mode: Option<ProviderAuthMode>,
    ) -> ProviderAccountFolders {
        let path = home_path(&self.services.data_folder, &account);
        std::fs::create_dir_all(path.join("store")).expect("the account is made");
        let home = CredentialHome::existing(path, Some(&DESCRIPTOR))
            .expect("the account's own folders are identified");
        let folders = credential_home_folders(Some(&DESCRIPTOR), &home);
        let identity = home.identity().expect("the new home is recorded");
        self.database
            .reader()
            .execute(
                "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                       credential_home_identity, billing_mode, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'subscription', '2026-01-01T00:00:00.000Z',
                       '2026-01-01T00:00:00.000Z')",
                rusqlite::params![
                    account.as_str(),
                    DESCRIPTOR.id,
                    home.path().to_str().expect("the folder name is text"),
                    identity.to_stored().expect("the identity is recorded")
                ],
            )
            .expect("the account is registered");
        lock(&self.accounts).insert(account, (folders.clone(), auth_mode));
        folders
    }

    /// The registered folders of the default account.
    pub(crate) fn default_folders(&self) -> ProviderAccountFolders {
        lock(&self.accounts)[&test_provider_account_id()].0.clone()
    }

    /// A driver whose account folders live inside the fixture's data folder.
    pub(crate) fn new() -> Self {
        let folder = tempfile::tempdir().expect("the test makes a temporary folder");
        let database = TestDatabase::new(schema_parts());
        drop(
            (database.opener())()
                .expect("the test database opens with the provider drivers' schema"),
        );
        let home = folder.path().join("home");
        let work = folder.path().join("work");
        std::fs::create_dir_all(&work).expect("the working folder is made");
        let attachments = Arc::new(ScriptedAttachments::default());
        let bindings = Arc::new(TakenBindingWrites::default());
        let accounts = Arc::new(ScriptedAccounts::default());
        let wall_clock = Arc::new(TestWallClock::default());
        wall_clock.set_now(SystemTime::now());
        let base = DriverServices {
            attachments: attachments.clone(),
            staged_changes: scripted_staged_changes(),
            pool: Arc::new(DatabaseReadPool::new(
                database.path(),
                POOL_STATEMENT_CAPACITY,
            )),
            data_folder: folder.path().join("data"),
            provider_scratch_folder: folder.path().join("scratch"),
            home_folder: home.clone(),
            // Claude Code's home in every composed environment is the fixture's own.
            base_environment: sidekicks_platforms::LoginEnvironment::fixed([(
                "HOME".to_owned(),
                home.display().to_string(),
            )]),
            execution_postures: Arc::new(ExecutionPostureService::new(
                &home,
                folder.path().join("session-token"),
            )),
            runtime_bindings: Arc::clone(&bindings) as _,
            scheduler: Arc::new(Scheduler::start(
                Arc::clone(&wall_clock) as _,
                None,
                watch::channel(0).1,
            )),
            ..claude_test_driver_services()
        };
        let ports = &base.ports;
        let contexts = Arc::new(FolderContexts {
            work: work.clone(),
            accounts: Arc::clone(&accounts),
        });
        ports
            .spawn_contexts
            .register(Arc::clone(&contexts) as _)
            .expect("the spawn contexts register once");
        ports
            .provider_accounts
            .register(contexts)
            .expect("the provider accounts register once");
        let recording = Arc::new(RecordingPorts::default());
        let usage = Arc::new(RecordingUsage::default());
        let relaunches = Arc::new(RecordedRelaunches::default());
        ports
            .callback_tool_host
            .register(test_callback_tool_host())
            .expect("the host registers once");
        register_scripted_ports(ports, &recording);
        ports
            .usage
            .register(usage.clone())
            .expect("the usage record registers once");
        ports
            .session_relaunched
            .register(relaunches.clone())
            .expect("the relaunch listener registers once");
        let starts = Arc::new(ScriptedStarts::default());
        let engine = Arc::new(RecordingRunEngine::default());
        let host: Arc<dyn RunHost> = engine.clone();
        let dispatch: Arc<dyn InboundDispatch> = engine.clone();
        // Registered too, so a driver a test builds over these services composes on the same one.
        ports
            .run_engine
            .register(Arc::clone(&host))
            .expect("the run engine registers once");
        ports
            .inbound_dispatch
            .register(Arc::clone(&dispatch))
            .expect("the inbound dispatch registers once");
        let driver = ClaudeDriver::with_engine(
            &base,
            starts.clone(),
            starts.keychain.sign_in_move(),
            &host,
            &dispatch,
        )
        .expect("the session pieces compose");
        let fixture = Self {
            driver: Arc::new(driver),
            starts,
            engine,
            ports: recording,
            usage,
            attachments,
            relaunches,
            accounts,
            bindings,
            services: base,
            wall_clock,
            home,
            work,
            folder,
            database,
        };
        fixture.register_account(test_provider_account_id(), None);
        fixture
    }

    /// Waits until `channel` holds the hooks listing its process's start sends.
    pub(crate) async fn wait_for_hooks_listing(channel: &ScriptedChannel) {
        poll_until(
            || channel.control_requests(),
            |requests| (requests.iter()).any(|request| request["subtype"] == "get_hooks_listing"),
        )
        .await;
    }

    /// Opens a session on `channel` through the driver's create, once its start's hooks listing
    /// is written.
    pub(crate) async fn create(&self, channel: &Arc<ScriptedChannel>) -> SessionId {
        let session_id = new_session_id();
        self.starts.script_session(Arc::clone(channel));
        self.driver
            .create_session(create_params(session_id))
            .await
            .expect("the session opens");
        Self::wait_for_hooks_listing(channel).await;
        session_id
    }

    /// A session opened on a fresh process, which ran and was closed, with its next process
    /// scripted on `channel`, so a resume of it brings that process up.
    pub(crate) async fn closed_session_resumed_on(
        &self,
        channel: Arc<ScriptedChannel>,
    ) -> SessionId {
        let session_id = self.create(&Arc::new(ScriptedChannel::default())).await;
        self.next_start().await;
        self.driver
            .close_session(CloseSessionParams {
                session_id,
                cause: SessionCloseCause::Person,
            })
            .await
            .expect("the close succeeds");
        self.starts.script_session(channel);
        session_id
    }

    /// Records the leg of a session that ran and now rests, as the run engine reads it back: a
    /// binding that names conversation `resume_handle` on `provider_account_id`'s account, holding
    /// the provider's recovery data `runtime_metadata`.
    pub(crate) fn record_session_leg(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        resume_handle: &str,
        runtime_metadata: Map<String, Value>,
    ) {
        let recorded_at = "2026-01-01T00:00:00.000Z".to_owned();
        self.engine.set_session_leg(
            session_id,
            RuntimeBinding {
                id: binding_id("stored-leg"),
                run_id: new_run_id(),
                provider_name: DESCRIPTOR.provider_id(),
                contract_version: FreeFormText::new("1.0.0".to_owned())
                    .expect("a contract version fits"),
                cli_version: DriverCliVersionReport::from_reported_token(Some("1.0.0")),
                resume_handle: Some(resume_handle.to_owned()),
                resolved_executable_path: "/opt/provider/bin".to_owned(),
                spawn_config: spawn_config_on(provider_account_id),
                runtime_metadata,
                created_at: recorded_at.clone(),
                updated_at: recorded_at,
            },
        );
    }

    /// The next session start.
    pub(crate) async fn next_start(&self) -> ScriptedStartRecord {
        self.starts.wait_for_starts(1).await;
        self.starts
            .take_started()
            .pop()
            .expect("a start was recorded")
    }

    /// Ends the process `start` brought up, as its reader would on an exit nothing asked for.
    pub(crate) fn exit(start: &ScriptedStartRecord) {
        exit_scripted_process(&*start.listener);
    }

    /// Hands the lead `result` that ends the session's turn to the process `start` brought up,
    /// after a `system/init` naming the conversation it runs, as Claude Code's does.
    pub(crate) fn end_turn(&self, start: &ScriptedStartRecord, session_id: SessionId) {
        let mut init_frame = init();
        init_frame["session_id"] = json!(start.frame_session_id());
        end_turn_of(&self.driver, start, session_id, init_frame);
    }
}

/// Hands the turn's `system/init` frame `init` and then the lead `result` that ends the session's
/// turn to the process `start` brought up for `driver`.
pub(crate) fn end_turn_of(
    driver: &ClaudeDriver,
    start: &ScriptedStartRecord,
    session_id: SessionId,
    init: Value,
) {
    let routes = &driver.composed_parts().expect("composed").run_start.routes;
    for frame in [
        init,
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "done",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        }),
    ] {
        hand_scripted_frame(&*start.listener, routes, session_id, &frame);
    }
}

/// A create of `session_id` at Ask on `opus` in Build, with nothing else asked for.
pub(crate) fn create_params(session_id: SessionId) -> CreateSessionParams {
    CreateSessionParams {
        opening: None,
        session_id,
        agent_id: new_agent_id(),
        config: Map::new(),
        model: ProviderToken::new("opus".to_owned()).expect("the model fits"),
        use_provider_model: false,
        effort: None,
        larger_window: None,
        // The run engine opens every session with a posture.
        execution_posture: Some(scripted_posture()),
        mode: SessionMode::Build,
        output_speed: None,
        options: Vec::new(),
        row_values: Record::default(),
        callback_tools: None,
        subagent_policy: None,
        auto_compact_percent: None,
        tool_servers: None,
        agent_pack: Vec::new(),
        agent_settings: None,
        output_schema: None,
        provider_account_id: test_provider_account_id(),
        account_pin: SessionAccountPin::Pinned,
        on_mcp_server_status: None,
    }
}

/// A resume of `session_id`'s conversation `conversation` on a fresh binding, on `opus` in Build,
/// with no run in progress and nothing else asked for.
pub(crate) fn resume_params(session_id: SessionId) -> ResumeSessionParams {
    ResumeSessionParams {
        planning_transcript: None,
        admission: None,
        session_id,
        binding_id: mint_runtime_binding_id(),
        agent_id: new_agent_id(),
        resume_handle: "conversation".to_owned(),
        model: ProviderToken::new("opus".to_owned()).expect("the model fits"),
        larger_window: None,
        runtime_metadata: Map::new(),
        mode: SessionMode::Build,
        execution_posture: None,
        output_speed: None,
        effort: None,
        options: Vec::new(),
        row_values: Record::default(),
        callback_tools: None,
        subagent_policy: None,
        auto_compact_percent: None,
        tool_servers: None,
        agent_pack: Vec::new(),
        agent_settings: None,
        output_schema: None,
        provider_account_id: test_provider_account_id(),
        on_mcp_server_status: None,
        kept_schedules: Vec::new(),
        live_runs: Vec::new(),
        held_run_continue: None,
    }
}
