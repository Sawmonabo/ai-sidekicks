//! Every process start answered by a script instead of a Claude Code program: a session's process
//! is the next scripted channel, declaring the next scripted `initialize` reply; a one-turn process
//! answers the next scripted reply. Catalog and figures reads use their scripted readings.
//! Account reads and MCP probes use the next scripted channels.
//! An MCP sign-in's process is the next scripted channel, the next scripted saved sign-ins kept
//! where it was scripted to keep them: its credential folder's file, or the keychain item named
//! for that folder.
//! Each start is recorded with what it asked for. The stop of every process records its deadline
//! and marks it in each channel started, where the order of the channel's writes shows it.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{
    ProgramStart, StandInKeychain, harness_test_name, run_keychain_tool_stand_in,
};
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::GetCapabilitiesResult;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::runtime_binding::test_store::spawned_build;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use super::SCRIPTED_PROVIDER_SESSION_ID;
use super::channel::{ScriptedAnswer, ScriptedChannel};
use crate::account::credentials::{
    CLAUDE_CREDENTIALS_FILE, SECURE_STORAGE_FOLDER_VARIABLE, claude_keychain_account,
    claude_keychain_service,
};
use crate::mcp::ClaudeMcpProcess;
use crate::mcp::connectors::{ClaudeAccountServerProcess, ClaudeAccountServersReadRequest};
use crate::mcp::loads::ClaudeMcpRestrictions;
use crate::mcp::machine_probe::ClaudeMcpProbeProcessRequest;
use crate::mcp::sign_in::ClaudeMcpSignInStart;
use crate::session::answered_commands::ClaudeAttachedAdvisor;
use crate::session::errors::{ClaudeSessionError, ClaudeUnansweredCause};
use crate::session::ignored_settings::ClaudeSettingsReport;
use crate::session::inspector_reads::ClaudeMemoryAnswer;
use crate::session::process::ClaudeProcessListener;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlSubtype, ClaudePermissionMode};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::readings::{
    ClaudeCatalogRead, ClaudeCommandChoicesReading, ClaudeCreationFiguresReading,
    ClaudeModelCatalogReading, ClaudeReplyReserveReads, ClaudeSessionFolderReadRequest,
};
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::bring_up::{ClaudeBringUpRequest, ClaudeSettingsReadback};
use crate::spawn::launch::initialize_reply::ClaudeListedCommand;
use crate::spawn::launch::installed_build::{ClaudeProcessStarts, ClaudeStartedSession};
use crate::spawn::launch::one_turn::{ClaudeOneTurnOutcome, ClaudeOneTurnRequest};
use crate::spawn::settings::launch_held::ClaudeLaunchHeldRules;
use crate::spawn::settings::{ClaudePreApprovals, ClaudeSessionAdvisor};

/// The program a scripted session's doctor run starts: one that prints nothing and exits 0.
const SILENT_PROGRAM: &str = "/usr/bin/true";

/// The build every scripted process reports.
pub(super) const SCRIPTED_BUILD_VERSION: &str = "2.1.0";

/// One session start the driver asked for.
pub(crate) struct ScriptedStartRecord {
    /// The provider conversation this specific start runs, including a new fork's own id.
    pub(crate) provider_session_id: String,
    /// The conversation it asked to start.
    pub(crate) conversation: ClaudeConversationStart,
    /// Where its frames, requests and exit go.
    pub(crate) listener: Arc<dyn ClaudeProcessListener>,
    /// The account its readers would name, as the launch hands it to them.
    pub(crate) account: ClaudeProcessAccount,
    /// The environment it starts with.
    pub(crate) environment: Vec<(String, String)>,
}

impl ScriptedStartRecord {
    /// Resolve only the fixture's placeholder. A missing or conflicting id is wire evidence.
    pub(crate) fn frame_text(&self, frame: &Value) -> String {
        if frame.get("session_id").and_then(Value::as_str) != Some(SCRIPTED_PROVIDER_SESSION_ID) {
            return frame.to_string();
        }
        let mut frame = frame.clone();
        frame["session_id"] = Value::String(self.provider_session_id.clone());
        frame.to_string()
    }
}

/// What one one-turn process the driver asked for starts with, and how far it may act.
pub(crate) struct ScriptedOneTurnStart {
    /// The deny rules it carries in place of the person's settings files; `None` where it loads
    /// those files.
    pub(crate) deny_rules_only: Option<Vec<String>>,
    /// Whether it is handed the daemon's in-process tool servers.
    pub(crate) has_tool_servers: bool,
}

#[derive(Default)]
struct ScriptedStartTables {
    sessions: VecDeque<Result<Arc<ScriptedChannel>, ClaudeLaunchError>>,
    initializes: VecDeque<ClaudeInitializeDeclaration>,
    session_holds: VecDeque<oneshot::Receiver<()>>,
    catalogs: VecDeque<Value>,
    creation_figures: VecDeque<ClaudeCreationFiguresReading>,
    // Each scripted one turn's outcome, and what it waits for before answering it.
    one_turn_outcomes: VecDeque<(ClaudeOneTurnOutcome, OneTurnWait)>,
    one_turn_modes: Vec<Option<ClaudePermissionMode>>,
    one_turn_starts: Vec<ScriptedOneTurnStart>,
    account_server_channels: VecDeque<Arc<ScriptedChannel>>,
    sign_ins: VecDeque<ScriptedSignIn>,
    sign_in_starts: Vec<ScriptedSignInStart>,
    mcp_probes: VecDeque<Arc<ScriptedChannel>>,
    started: Vec<ScriptedStartRecord>,
    next_process_id: u32,
}

// What a scripted one turn waits for before it answers.
enum OneTurnWait {
    // Nothing: it answers at once.
    Nothing,
    // The test's release.
    Release(oneshot::Receiver<()>),
}

// One scripted MCP sign-in's process: its channel, the stored credentials it keeps and where, and
// what it writes once its `initialize` is answered.
struct ScriptedSignIn {
    channel: Arc<ScriptedChannel>,
    credentials: Value,
    place: ScriptedSignInPlace,
}

/// Where a scripted MCP sign-in's process keeps the sign-ins it saves.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ScriptedSignInPlace {
    /// Its credential folder's `.credentials.json`.
    File,
    /// The keychain item named for its credential folder, in the starts' keychain.
    Keychain,
}

/// One MCP sign-in's process the driver asked for.
pub(crate) struct ScriptedSignInStart {
    /// Its whole environment.
    pub(crate) environment: Vec<(String, String)>,
    /// The servers file it was handed, as read when it started; `None` where it was handed none.
    pub(crate) servers: Option<Value>,
}

/// Every start answered as scripted; a start with nothing scripted fails as a spawn would.
pub(crate) struct ScriptedStarts {
    tables: Mutex<ScriptedStartTables>,
    started: Notify,
    /// The keychain a scripted sign-in saves into, which the driver a test builds reads.
    pub(crate) keychain: StandInKeychain,
}

impl ScriptedStarts {
    /// Scripts the next session start to bring up `channel`.
    pub(crate) fn script_session(&self, channel: Arc<ScriptedChannel>) {
        self.lock().sessions.push_back(Ok(channel));
    }

    /// Scripts the next session start to fail with `reason`.
    pub(crate) fn script_failed_session(&self, reason: &str) {
        self.lock().sessions.push_back(Err(spawn_failure(reason)));
    }

    /// Scripts the next session start's process to end before it answers its `initialize`.
    pub(crate) fn script_session_ended_at_start(&self) {
        let ended = ClaudeSessionError::Unanswered {
            subtype: ClaudeControlSubtype::Initialize,
            cause: ClaudeUnansweredCause::ProcessExited,
        };
        self.lock().sessions.push_back(Err(ended.into()));
    }

    /// Scripts the next session start's process to declare `initialize`, in place of an empty
    /// declaration.
    pub(crate) fn script_initialize(&self, initialize: ClaudeInitializeDeclaration) {
        self.lock().initializes.push_back(initialize);
    }

    /// Holds the next session start, once recorded, until the returned sender fires or drops.
    pub(crate) fn hold_next_session_start(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        self.lock().session_holds.push_back(held);
        release
    }

    /// Scripts the startup declaration and model list of the next catalog read.
    pub(crate) fn script_catalog(&self, catalog: Value) {
        self.lock().catalogs.push_back(catalog);
    }

    /// Scripts the next one-turn process to end as `outcome`.
    pub(crate) fn script_one_turn(&self, outcome: ClaudeOneTurnOutcome) {
        let wait = OneTurnWait::Nothing;
        self.lock().one_turn_outcomes.push_back((outcome, wait));
    }

    /// Scripts the next one-turn process to run until the answered sender sends or drops, then
    /// end as `outcome`, whether or not anyone still waits for it.
    pub(crate) fn script_one_turn_until_released(
        &self,
        outcome: ClaudeOneTurnOutcome,
    ) -> oneshot::Sender<()> {
        let (release, released) = oneshot::channel();
        let wait = OneTurnWait::Release(released);
        self.lock().one_turn_outcomes.push_back((outcome, wait));
        release
    }

    /// Scripts the next account read to answer `mcp_status` and `settings`, in place of answers
    /// that carry no list and no settings.
    pub(crate) fn script_account_servers(&self, mcp_status: Value, settings: Value) {
        let channel = Arc::new(ScriptedChannel::default());
        channel.answer("mcp_status", ScriptedAnswer::Reply(mcp_status));
        channel.answer("get_settings", ScriptedAnswer::Reply(settings));
        self.script_account_servers_read(channel);
    }

    /// Scripts the next account read's process to be `channel`.
    pub(crate) fn script_account_servers_read(&self, channel: Arc<ScriptedChannel>) {
        self.lock().account_server_channels.push_back(channel);
    }

    /// Scripts the next MCP sign-in's process to be `channel`, keeping `credentials` as Claude
    /// Code's stored credentials in `place` once it starts.
    pub(crate) fn script_mcp_sign_in(
        &self,
        channel: Arc<ScriptedChannel>,
        credentials: Value,
        place: ScriptedSignInPlace,
    ) {
        self.lock().sign_ins.push_back(ScriptedSignIn {
            channel,
            credentials,
            place,
        });
    }

    /// Takes each MCP sign-in's process start so far.
    pub(crate) fn take_sign_in_starts(&self) -> Vec<ScriptedSignInStart> {
        std::mem::take(&mut self.lock().sign_in_starts)
    }

    /// Scripts the next MCP server probe's process to be `channel`, which writes no frame.
    pub(crate) fn script_mcp_probe(&self, channel: Arc<ScriptedChannel>) {
        self.lock().mcp_probes.push_back(channel);
    }

    /// Takes every session start recorded so far.
    pub(crate) fn take_started(&self) -> Vec<ScriptedStartRecord> {
        std::mem::take(&mut self.lock().started)
    }

    /// Takes the mode of each one-turn process run so far.
    pub(crate) fn take_one_turn_modes(&self) -> Vec<Option<ClaudePermissionMode>> {
        std::mem::take(&mut self.lock().one_turn_modes)
    }

    /// Takes what each one-turn process run so far started with, and how far it may act.
    pub(crate) fn take_one_turn_starts(&self) -> Vec<ScriptedOneTurnStart> {
        std::mem::take(&mut self.lock().one_turn_starts)
    }

    /// Waits until at least `count` session starts were recorded since the last take.
    pub(crate) async fn wait_for_starts(&self, count: usize) {
        loop {
            let notified = self.started.notified();
            if self.lock().started.len() >= count {
                return;
            }
            notified.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, ScriptedStartTables> {
        sidekicks_std::mutex_lock::lock(&self.tables)
    }
}

impl Default for ScriptedStarts {
    fn default() -> Self {
        Self {
            tables: Mutex::default(),
            started: Notify::new(),
            keychain: stand_in_keychain(),
        }
    }
}

impl ClaudeProcessStarts for ScriptedStarts {
    fn start_session<'a>(
        &'a self,
        request: ClaudeBringUpRequest<'a>,
    ) -> BoxFuture<'a, Result<ClaudeStartedSession, ClaudeLaunchError>> {
        async move {
            let (channel, initialize, process_id, hold) = {
                let mut tables = self.lock();
                let channel = match tables.sessions.pop_front() {
                    Some(Ok(channel)) => channel,
                    Some(Err(failure)) => return Err(failure),
                    None => return Err(spawn_failure("no session scripted")),
                };
                tables.next_process_id += 1;
                channel.hand_exit_to(Arc::clone(&request.listener));
                tables.started.push(ScriptedStartRecord {
                    provider_session_id: request.provider_session_id,
                    conversation: request.conversation,
                    listener: request.listener,
                    account: request.account,
                    environment: request.spawn.legs.spawn_environment.clone(),
                });
                (
                    channel,
                    tables.initializes.pop_front().unwrap_or_default(),
                    tables.next_process_id,
                    tables.session_holds.pop_front(),
                )
            };
            self.started.notify_one();
            if let Some(hold) = hold {
                // A dropped sender releases the start too.
                hold.await.unwrap_or(());
            }
            crate::spawn::launch::bring_up::confirm_requested_model(
                &*channel,
                &initialize,
                request
                    .confirm_model_for
                    .map(|agent| (agent, request.spawn.legs.model.as_str())),
            )
            .await?;
            let memory =
                ClaudeMemoryAnswer::ask(&*channel, request.spawn.legs.session_id, None).await;
            Ok(ClaudeStartedSession {
                local_server_names: Vec::new(),
                declaration_files: None,
                channel,
                document_environment: BTreeMap::new(),
                identity: ProviderProcessIdentity {
                    process_id,
                    spawn_sequence: u64::from(process_id),
                },
                initialize,
                settings_readback: ClaudeSettingsReadback {
                    memory,
                    mcp_restrictions: ClaudeMcpRestrictions::default(),
                    settings_report: ClaudeSettingsReport::default(),
                    attached_advisor: ClaudeAttachedAdvisor::Unreported,
                    resolved_advisor: ClaudeSessionAdvisor::Unpicked,
                    ultracode: None,
                    applied_effort: None,
                    added_folders: Vec::new(),
                },
                launch_held_rules: ClaudeLaunchHeldRules::default(),
                spawned_version: spawned_build(SCRIPTED_BUILD_VERSION, "/scripted/claude"),
                // A program that prints nothing, so the session's doctor run reports nothing.
                executable: ResolvedProviderExecutable {
                    selection: None,
                    guest: None,
                    requested_command: "claude".to_owned(),
                    resolved_executable_path: PathBuf::from(SILENT_PROGRAM),
                    start: ProgramStart {
                        program: PathBuf::from(SILENT_PROGRAM),
                        leading_arguments: Vec::new(),
                    },
                    environment: Vec::new(),
                },
            })
        }
        .boxed()
    }

    fn memory_for_launch<'a>(
        &'a self,
        legs: &'a crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs,
        _model: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::session::memory::ClaudeMemoryLaunch, ClaudeLaunchError>> {
        async move {
            Ok(crate::session::memory::ClaudeMemoryLaunch {
                agents: sidekicks_provider::driver::agent_run::memory::agent_memory_enabled(
                    legs.auto_memory,
                    &legs.spawn_environment,
                ),
                project: false,
            })
        }
        .boxed()
    }

    fn read_settings_choices(
        &self,
        place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeCommandChoicesReading, ClaudeLaunchError>> {
        async move {
            Ok(self
                .read_creation_figures(place, HashSet::new())
                .await?
                .commands)
        }
        .boxed()
    }

    fn read_creation_figures(
        &self,
        _place: ClaudeSessionFolderReadRequest,
        _read_models: HashSet<String>,
    ) -> BoxFuture<'static, Result<ClaudeCreationFiguresReading, ClaudeLaunchError>> {
        let reading = self.lock().creation_figures.pop_front();
        async move { reading.ok_or_else(|| spawn_failure("no figures scripted")) }.boxed()
    }

    fn read_reply_reserve(
        &self,
        _place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'static, Result<ClaudeReplyReserveReads, ClaudeLaunchError>> {
        async { Err(spawn_failure("no reserve scripted")) }.boxed()
    }

    fn run_one_turn<'a>(
        &'a self,
        request: ClaudeOneTurnRequest<'a>,
    ) -> BoxFuture<'a, ClaudeOneTurnOutcome> {
        let outcome = {
            let mut tables = self.lock();
            tables.one_turn_modes.push(request.permission_mode);
            tables.one_turn_starts.push(ScriptedOneTurnStart {
                deny_rules_only: match request.pre_approvals {
                    ClaudePreApprovals::Kept => None,
                    ClaudePreApprovals::DenyRulesOnly(deny_rules) => Some(deny_rules.to_vec()),
                },
                has_tool_servers: request.spawn.in_process_servers.is_some(),
            });
            tables.one_turn_outcomes.pop_front()
        };
        let (outcome, wait) = outcome.unwrap_or_else(|| {
            let outcome = ClaudeOneTurnOutcome {
                reply: Err(spawn_failure("no one-turn reply scripted")),
                spend: None,
            };
            (outcome, OneTurnWait::Nothing)
        });
        async move {
            if let Some(opening) = request.staged {
                let initialize = self.lock().initializes.pop_front().unwrap_or_default();
                let channel = ScriptedChannel::default();
                let _permission = match opening
                    .admit(request.spawn.legs, &initialize, &channel)
                    .await
                {
                    Ok(permission) => permission,
                    Err(error) => {
                        return ClaudeOneTurnOutcome {
                            reply: Err(error),
                            spend: None,
                        };
                    }
                };
                opening.written();
            }
            match wait {
                OneTurnWait::Nothing => {}
                // A dropped sender releases the turn as a send does.
                OneTurnWait::Release(released) => {
                    let _is_sent = released.await.is_ok();
                }
            }
            outcome
        }
        .boxed()
    }

    fn read_session_listing(
        &self,
        _guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        _environment: Vec<(String, String)>,
        _working_directory: PathBuf,
        _provider_account_id: ProviderAccountId,
        _pack: Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    ) -> BoxFuture<'static, Result<Vec<ClaudeListedCommand>, ClaudeLaunchError>> {
        async { Err(spawn_failure("no session listing scripted")) }.boxed()
    }

    fn rename_conversation(
        &self,
        _conversation: ClaudeEndedConversation,
        _title: String,
    ) -> BoxFuture<'_, Result<(), ClaudeLaunchError>> {
        async { Err(spawn_failure("no rename scripted")) }.boxed()
    }

    fn read_model_catalog(
        &self,
        _guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        _environment: Vec<(String, String)>,
        _provider_account_id: ProviderAccountId,
        request: ClaudeCatalogRead,
    ) -> BoxFuture<'_, Result<ClaudeModelCatalogReading, ClaudeLaunchError>> {
        let catalog = self.lock().catalogs.pop_front();
        async move {
            let catalog = catalog.ok_or_else(|| spawn_failure("no catalog scripted"))?;
            let reply =
                serde_json::value::to_raw_value(&catalog).expect("a scripted reply serializes");
            Ok(ClaudeModelCatalogReading {
                sandbox: sidekicks_provider::driver::command_sandbox::SandboxReadiness::Ready,
                models: matches!(request, ClaudeCatalogRead::Models).then(|| reply.clone()),
                initialize: Some(reply),
                context_usage: None,
                settings: None,
            })
        }
        .boxed()
    }

    fn read_capabilities(
        &self,
        _guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        _environment: Vec<(String, String)>,
        _temporary: ReadFolderSelection,
    ) -> BoxFuture<'_, Result<GetCapabilitiesResult, DriverError>> {
        async { Err(DriverError::Internal("no capabilities scripted".into())) }.boxed()
    }

    fn start_account_servers_read(
        &self,
        _request: ClaudeAccountServersReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeAccountServerProcess, ClaudeLaunchError>> {
        let channel = self
            .lock()
            .account_server_channels
            .pop_front()
            .unwrap_or_default();
        async move {
            let channel: Arc<dyn ClaudeProcessChannel> = channel;
            Ok(ClaudeAccountServerProcess {
                channel,
                has_subscription: false,
            })
        }
        .boxed()
    }

    fn start_mcp_sign_in(
        &self,
        start: ClaudeMcpSignInStart,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>> {
        let scripted = self.lock().sign_ins.pop_front();
        async move {
            let servers =
                match &start.servers_file {
                    Some(servers_file) => {
                        let servers = tokio::fs::read(servers_file)
                            .await
                            .map_err(ClaudeLaunchError::Spawn)?;
                        Some(serde_json::from_slice(&servers).map_err(|error| {
                            ClaudeLaunchError::Spawn(std::io::Error::other(error))
                        })?)
                    }
                    None => None,
                };
            self.lock().sign_in_starts.push(ScriptedSignInStart {
                environment: start.environment.clone(),
                servers,
            });
            let ScriptedSignIn {
                channel,
                credentials,
                place,
            } = scripted.ok_or_else(|| spawn_failure("no sign-in process scripted"))?;
            match place {
                ScriptedSignInPlace::File => {
                    let credential_folder = start
                        .environment
                        .iter()
                        .find(|(name, _value)| name == SECURE_STORAGE_FOLDER_VARIABLE)
                        .map(|(_name, value)| value.clone())
                        .ok_or_else(|| spawn_failure("no credential folder in the environment"))?;
                    tokio::fs::write(
                        std::path::Path::new(&credential_folder).join(CLAUDE_CREDENTIALS_FILE),
                        credentials.to_string(),
                    )
                    .await
                    .map_err(ClaudeLaunchError::Spawn)?;
                }
                ScriptedSignInPlace::Keychain => self.keychain.put_item(
                    &claude_keychain_service(&start.environment),
                    &claude_keychain_account(&start.environment),
                    credentials.to_string().as_bytes(),
                ),
            }
            let channel: Arc<dyn ClaudeProcessChannel> = channel;
            Ok(ClaudeMcpProcess {
                channel,
                arrivals: mpsc::channel(1).1,
            })
        }
        .boxed()
    }

    fn start_mcp_probe(
        &self,
        request: ClaudeMcpProbeProcessRequest,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>> {
        async move {
            request
                .home
                .checked_token(&request.environment, request.guest.as_deref())
                .await
                .map_err(ClaudeLaunchError::Spawn)?;
            let probe = self.lock().mcp_probes.pop_front();
            let channel = probe.ok_or_else(|| spawn_failure("no probe scripted"))?;
            let channel: Arc<dyn ClaudeProcessChannel> = channel;
            Ok(ClaudeMcpProcess {
                channel,
                arrivals: mpsc::channel(1).1,
            })
        }
        .boxed()
    }

    fn stop_every_process(&self, _deadline: Instant) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }
}

// A start that fails as a spawn the system refused.
fn spawn_failure(reason: &str) -> ClaudeLaunchError {
    ClaudeLaunchError::Spawn(std::io::Error::other(reason.to_owned()))
}

/// A stand-in keychain whose tool is this module's stand-in test, answering every call as Apple's
/// keychain tool would.
pub(crate) fn stand_in_keychain() -> StandInKeychain {
    StandInKeychain::new(
        &harness_test_name(module_path!(), "the_keychain_tool_stand_in"),
        &[],
    )
}

/// The keychain tool's stand-in, run as `security` through a stand-in keychain's script; it does
/// nothing in any other run.
#[test]
#[ignore = "run only as the keychain tool's stand-in, through a stand-in keychain's script"]
fn the_keychain_tool_stand_in() {
    run_keychain_tool_stand_in();
}
