//! The installed Claude Code build every process of the driver starts from, behind the one seam a
//! test replaces with a scripted process: the command resolved again at each start, so a relaunch
//! runs whatever build the command names now, and each start's build version read from that
//! very process.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{PathRules, ProgramFolder};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::capability::probe::CapabilityProbeExchange;
use sidekicks_provider::command_search::{ProviderCommandSearch, list_command_folders};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    GetCapabilitiesResult, SpawnedVersionBindingCarriers,
};
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::{DriverServices, ReportedVersionReading};
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::spawned_version::{
    ProviderVersionHandshakeRequest, ResolvedProviderExecutable, read_spawned_version,
    resolve_provider_executable, to_binding_version_carriers,
};
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::ClaudeProbeFolders;
use crate::agent_sdk::call::ClaudeAgentSdkCalls;
use crate::capabilities::read_claude_capabilities;
use crate::mcp::ClaudeMcpProcess;
use crate::mcp::connectors::{ClaudeAccountServerProcess, ClaudeAccountServersReadRequest};
use crate::mcp::machine_probe::ClaudeMcpProbeProcessRequest;
use crate::mcp::organization::has_readable_managed_mcp_file;
use crate::mcp::sign_in::ClaudeMcpSignInStart;
use crate::session::errors::ClaudeSessionError;
use crate::session::process::{ClaudeLaunchToken, ClaudeProcessOutput};
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::readings::{
    ClaudeCatalogRead, ClaudeCommandChoicesReading, ClaudeCreationFiguresReading,
    ClaudeModelCatalogReading, ClaudeReplyReserveReads, ClaudeSessionFolderReadRequest,
};
use crate::spawn::environment::claude_config_folder;
use crate::spawn::launch::bring_up::{
    ClaudeBringUpRequest, ClaudeSettingsReadback, bring_up_claude_process,
};
use crate::spawn::launch::control_only::{
    CLAUDE_CONTROL_ONLY_ARGUMENTS, ClaudeShortProcess, read_claude_model_catalog,
};
use crate::spawn::launch::conversation_rename::rename_claude_conversation;
use crate::spawn::launch::figures::{
    read_claude_creation_figures, read_claude_reply_reserve, read_claude_settings_choices,
};
use crate::spawn::launch::one_turn::{
    ClaudeOneTurnOutcome, ClaudeOneTurnRequest, run_claude_one_turn,
};
use crate::spawn::launch::session_listing::{ClaudeSessionListing, read_claude_session_listing};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::spawn::one_shot_command::compose_claude_subcommand_arguments;
use crate::spawn::settings::ClaudeSpawnSettings;
use crate::spawn::settings::launch_held::ClaudeLaunchHeldRules;
use crate::version::read_reported_version;

// Each capability probe sent on a process that keeps nothing, its reply in the wire's own shape.
struct ClaudeProbeExchange<'a> {
    channel: &'a dyn ClaudeProcessChannel,
}

/// A session's process brought up, with what it declared and the build that runs it.
pub(crate) struct ClaudeStartedSession {
    /// The local entries the process reports as dynamic.
    pub(crate) local_server_names: Vec<String>,
    /// The process.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// The `env` of the settings document it started with, which a flag-settings `env` patch
    /// carries over, since the patch replaces it whole.
    pub(crate) document_environment: BTreeMap<Cow<'static, str>, String>,
    /// Its identity in the daemon's spawn count.
    pub(crate) identity: ProviderProcessIdentity,
    /// What its `initialize` reply declared.
    pub(crate) initialize: ClaudeInitializeDeclaration,
    /// What its settings read back.
    pub(crate) settings_readback: ClaudeSettingsReadback,
    /// The rules and sandbox it holds from its launch.
    pub(crate) launch_held_rules: ClaudeLaunchHeldRules,
    /// The build's version and path, read from this process.
    pub(crate) spawned_version: SpawnedVersionBindingCarriers,
    /// The build as resolved for this process, in its environment, which the session's other
    /// commands run on.
    pub(crate) executable: ResolvedProviderExecutable,
}

/// Every Claude Code process the driver starts, each on the build the command names at that start.
pub(crate) trait ClaudeProcessStarts: Send + Sync {
    /// Brings a session's process up. Fails as the command's resolution, the bring-up or the
    /// version read fails, the process then ended.
    fn start_session<'a>(
        &'a self,
        request: ClaudeBringUpRequest<'a>,
    ) -> BoxFuture<'a, Result<ClaudeStartedSession, ClaudeLaunchError>>;

    /// Asks the installed build before a saved agent's notes can enter a system prompt.
    fn allows_agent_memory<'a>(
        &'a self,
        legs: &'a crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs,
    ) -> BoxFuture<'a, Result<bool, ClaudeLaunchError>>;

    /// Reads Settings' local command replies without checking any model.
    fn read_settings_choices(
        &self,
        place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeCommandChoicesReading, ClaudeLaunchError>>;

    /// Reads a session's creation figures in one process that keeps nothing.
    fn read_creation_figures(
        &self,
        place: ClaudeSessionFolderReadRequest,
        read_models: HashSet<String>,
    ) -> BoxFuture<'static, Result<ClaudeCreationFiguresReading, ClaudeLaunchError>>;

    /// Reads one model's reply reserve in one process that keeps nothing.
    fn read_reply_reserve(
        &self,
        place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'static, Result<ClaudeReplyReserveReads, ClaudeLaunchError>>;

    /// Runs one unkept turn, answering its reply or failure with its process's spend.
    fn run_one_turn<'a>(
        &'a self,
        request: ClaudeOneTurnRequest<'a>,
    ) -> BoxFuture<'a, ClaudeOneTurnOutcome>;

    /// Reads the commands and agents a session at rest lists from a process that keeps nothing,
    /// started in `environment` in `working_directory` on `provider_account_id`'s account and
    /// offered `definitions` as its agents, in the reply's order. Fails as the command's
    /// resolution, the start or `initialize` fails.
    fn read_session_listing(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        working_directory: PathBuf,
        provider_account_id: ProviderAccountId,
        definitions: Vec<SubagentDefinition>,
        pack: Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    ) -> BoxFuture<'static, Result<ClaudeSessionListing, ClaudeLaunchError>>;

    /// Renames the stopped `conversation` to `title` through Claude Code's own rename, on one
    /// process that resumes it in its environment and folder. Fails as the command's resolution or
    /// the start fails, and in Claude Code's words as it refuses the resume or the rename.
    fn rename_conversation(
        &self,
        conversation: ClaudeEndedConversation,
        title: String,
    ) -> BoxFuture<'_, Result<(), ClaudeLaunchError>>;

    /// Reads the model catalog from a process that keeps nothing, started in `environment` on
    /// `provider_account_id`'s account. A draft reads its settings in that same process.
    fn read_model_catalog(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        provider_account_id: ProviderAccountId,
        request: ClaudeCatalogRead,
    ) -> BoxFuture<'_, Result<ClaudeModelCatalogReading, ClaudeLaunchError>>;

    /// Reads the installed build's version and probes its capabilities, both from one process
    /// that runs in `temporary` with no account. Fails with the driver's error.
    fn read_capabilities(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        temporary: ReadFolderSelection,
    ) -> BoxFuture<'_, Result<GetCapabilitiesResult, DriverError>>;

    /// Starts one account's read process, which keeps nothing, as `request` names, its folder made
    /// where absent, and sends its `initialize`, handing back the process to send the read's
    /// requests on and close. Fails with `ControlOnlyFolder` when the folder cannot be made, and as
    /// the start or `initialize` does, the process then closed.
    fn start_account_servers_read(
        &self,
        request: ClaudeAccountServersReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeAccountServerProcess, ClaudeLaunchError>>;

    /// Brings up, initialized, the one process that keeps nothing of an MCP server's sign-in,
    /// started as `start` names and loading the server its file declares, that one alone where
    /// `start` says so, handing back the process with what it writes; the caller drives it, reads
    /// what it writes and closes it.
    fn start_mcp_sign_in(
        &self,
        start: ClaudeMcpSignInStart,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>>;

    /// Starts a hook-free probe and returns its channel and any validation reports.
    /// A failed start or initialization closes the process.
    fn start_mcp_probe(
        &self,
        request: ClaudeMcpProbeProcessRequest,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>>;

    /// Stops every live process, each killed by `deadline` at the latest, and starts none after.
    fn stop_every_process(&self, deadline: Instant) -> BoxFuture<'_, ()>;
}

/// The build the configured command names, resolved at every start, run through one launcher, how
/// each read of its version ends noted for the Agent SDK's calls.
pub(crate) struct ClaudeInstalledBuild {
    launcher: Arc<ClaudeProcessLauncher>,
    command_search: Arc<ProviderCommandSearch>,
    home_folder: PathBuf,
    shell_lines: Arc<ShellLineReadingBound>,
    agent_sdk: Arc<ClaudeAgentSdkCalls>,
}

impl ClaudeInstalledBuild {
    /// Finds the build through the driver's command search and checks one-turn shell calls
    /// under the same reading bound as live sessions.
    pub(crate) fn new(
        launcher: Arc<ClaudeProcessLauncher>,
        services: &DriverServices,
        agent_sdk: Arc<ClaudeAgentSdkCalls>,
    ) -> Self {
        Self {
            launcher,
            command_search: Arc::clone(&services.command_search),
            home_folder: services.home_folder.clone(),
            shell_lines: Arc::clone(&services.shell_lines),
            agent_sdk,
        }
    }

    // Hands `step`, a step of a read of the build's version, back, noting its failure to the Agent
    // SDK's calls.
    fn note_failed_version_read<T, E: Error + 'static>(
        &self,
        native: bool,
        step: Result<T, E>,
    ) -> Result<T, E> {
        step.inspect_err(|failure| {
            if native {
                self.agent_sdk.note_version_read_failure(failure);
            }
        })
    }

    // Start on the selected account or private probe store. Close on failed initialization.
    async fn start_initialized(
        &self,
        executable: &ResolvedProviderExecutable,
        arguments: Vec<String>,
        working_folder: PathBuf,
        provider_account_id: Option<ProviderAccountId>,
        token: Option<ClaudeLaunchToken>,
    ) -> Result<ClaudeShortProcess, ClaudeLaunchError> {
        let launch = ClaudeShortProcess::compose_launch(
            executable,
            arguments,
            working_folder,
            provider_account_id,
            token,
            None,
        );
        let short =
            ClaudeShortProcess::open(&self.launcher, launch, ClaudeProcessOutput::OrderedStream)
                .await?;
        if let Err(error) = short.initialize().await {
            let arrivals = short.finish_arrivals().await;
            short.close().await;
            arrivals?;
            return Err(error.into());
        }
        Ok(short)
    }
}

/// The Claude Code build the configured command names in `environment` now, found below
/// `home_folder` when the environment's `PATH` holds none. Fails as the command cannot be resolved.
pub(crate) async fn resolve_claude_build(
    command_search: &ProviderCommandSearch,
    home_folder: &std::path::Path,
    environment: Vec<(String, String)>,
) -> Result<ResolvedProviderExecutable, DriverError> {
    let search_folders = list_command_folders(&DESCRIPTOR, home_folder, &environment);
    resolve_claude_build_in_folders(command_search, environment, search_folders).await
}

// The build the configured command names along `environment`'s `PATH`, else the newest in
// `search_folders`, each of those read for its version with the export-off settings document, so
// the read starts with its updates off as every other Claude Code process does.
async fn resolve_claude_build_in_folders(
    command_search: &ProviderCommandSearch,
    environment: Vec<(String, String)>,
    search_folders: Vec<ProgramFolder>,
) -> Result<ResolvedProviderExecutable, DriverError> {
    let command = command_search.native_command(&DESCRIPTOR).await?;
    resolve_provider_executable(
        command_search,
        &DESCRIPTOR.provider_id(),
        command,
        environment,
        search_folders,
        &compose_claude_subcommand_arguments(&ClaudeSpawnSettings::export_off(), &[]),
    )
    .await
}

/// Resolves the distribution's installed command with the same update policy as native reads.
pub(crate) async fn resolve_guest_build(
    spawner: &sidekicks_platforms::Spawner,
    guest: &Arc<sidekicks_provider::wsl::GuestHome>,
    environment: &[(String, String)],
) -> Result<ResolvedProviderExecutable, DriverError> {
    guest
        .resolve_build(
            spawner,
            &DESCRIPTOR,
            environment,
            compose_claude_subcommand_arguments(&ClaudeSpawnSettings::export_off(), &[]),
        )
        .await
}

impl ClaudeProcessLauncher {
    /// Resolves the configured build where this process will run.
    pub(crate) async fn resolve_session_build(
        &self,
        search: &ProviderCommandSearch,
        home: &std::path::Path,
        guest: Option<&Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        if let Some(guest) = guest {
            return resolve_guest_build(&self.spawner, guest, &environment).await;
        }
        resolve_claude_build(search, home, environment).await
    }
}

/// Whether the selected installation has an administrator's MCP file.
pub(crate) async fn has_managed_mcp_file(executable: &ResolvedProviderExecutable) -> bool {
    let managed_folder = match &executable.guest {
        Some(guest) => guest
            .managed_settings
            .as_ref()
            .map(|folder| guest.host_path(folder)),
        None => DESCRIPTOR.managed_settings_folder(),
    };
    has_readable_managed_mcp_file(managed_folder.as_deref()).await
}

impl ClaudeProcessStarts for ClaudeInstalledBuild {
    fn start_session<'a>(
        &'a self,
        request: ClaudeBringUpRequest<'a>,
    ) -> BoxFuture<'a, Result<ClaudeStartedSession, ClaudeLaunchError>> {
        async move {
            let environment = request.spawn.legs.spawn_environment.clone();
            let native = request.spawn.legs.guest.is_none();
            let executable = self.note_failed_version_read(
                native,
                self.launcher
                    .resolve_session_build(
                        &self.command_search,
                        &self.home_folder,
                        request.spawn.legs.guest.as_ref(),
                        environment,
                    )
                    .await,
            )?;
            let brought_up = bring_up_claude_process(&self.launcher, &executable, request).await?;
            let process = brought_up.process;
            let handshake_process = Arc::clone(&process);
            let handshake = ProviderVersionHandshakeRequest {
                provider: DESCRIPTOR.provider_id(),
                executable,
                client_name: DESCRIPTOR.id,
            };
            let version = read_spawned_version(
                &handshake,
                async move |_request: &ProviderVersionHandshakeRequest| {
                    read_version_text(&*handshake_process).await
                },
            )
            .await;
            match version {
                Ok(version) => {
                    if native {
                        self.agent_sdk.note_installed_version(&version.report).await;
                    }
                    Ok(ClaudeStartedSession {
                        local_server_names: brought_up.local_server_names,
                        identity: process.identity(),
                        document_environment: process.document_environment().clone(),
                        channel: process,
                        initialize: brought_up.initialize,
                        settings_readback: brought_up.settings_readback,
                        launch_held_rules: brought_up.launch_held_rules,
                        spawned_version: to_binding_version_carriers(&version),
                        executable: handshake.executable,
                    })
                }
                Err(error) => {
                    if native {
                        self.agent_sdk.note_version_read_failure(&error);
                    }
                    process.terminate().await;
                    Err(error.into())
                }
            }
        }
        .boxed()
    }

    fn allows_agent_memory<'a>(
        &'a self,
        legs: &'a crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs,
    ) -> BoxFuture<'a, Result<bool, ClaudeLaunchError>> {
        async move {
            let environment = crate::spawn::environment::without_interrupted_turn_resume(
                legs.spawn_environment.clone(),
            );
            let executable = self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    legs.guest.as_ref(),
                    environment,
                )
                .await?;
            let has_managed_mcp_file = has_managed_mcp_file(&executable).await;
            super::control_only::read_agent_memory_switch(
                &self.launcher,
                &executable,
                legs.working_directory.clone(),
                legs.auto_memory,
                has_managed_mcp_file,
            )
            .await
        }
        .boxed()
    }

    fn read_settings_choices(
        &self,
        place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeCommandChoicesReading, ClaudeLaunchError>> {
        async move {
            let executable = self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    place.guest.as_ref(),
                    place.spawn_environment.clone(),
                )
                .await?;
            read_claude_settings_choices(&self.launcher, &executable, &place).await
        }
        .boxed()
    }

    fn read_creation_figures(
        &self,
        place: ClaudeSessionFolderReadRequest,
        read_models: HashSet<String>,
    ) -> BoxFuture<'static, Result<ClaudeCreationFiguresReading, ClaudeLaunchError>> {
        let (launcher, command_search) =
            (Arc::clone(&self.launcher), Arc::clone(&self.command_search));
        let home_folder = self.home_folder.clone();
        async move {
            let executable = launcher
                .resolve_session_build(
                    &command_search,
                    &home_folder,
                    place.guest.as_ref(),
                    place.spawn_environment.clone(),
                )
                .await?;
            read_claude_creation_figures(&launcher, &executable, &place, read_models).await
        }
        .boxed()
    }

    fn read_reply_reserve(
        &self,
        place: ClaudeSessionFolderReadRequest,
    ) -> BoxFuture<'static, Result<ClaudeReplyReserveReads, ClaudeLaunchError>> {
        let (launcher, command_search) =
            (Arc::clone(&self.launcher), Arc::clone(&self.command_search));
        let home_folder = self.home_folder.clone();
        async move {
            let executable = launcher
                .resolve_session_build(
                    &command_search,
                    &home_folder,
                    place.guest.as_ref(),
                    place.spawn_environment.clone(),
                )
                .await?;
            read_claude_reply_reserve(&launcher, &executable, &place).await
        }
        .boxed()
    }

    fn run_one_turn<'a>(
        &'a self,
        request: ClaudeOneTurnRequest<'a>,
    ) -> BoxFuture<'a, ClaudeOneTurnOutcome> {
        async move {
            let environment = request.spawn.legs.spawn_environment.clone();
            match self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    request.spawn.legs.guest.as_ref(),
                    environment,
                )
                .await
            {
                Ok(executable) => {
                    run_claude_one_turn(&self.launcher, &executable, &self.shell_lines, request)
                        .await
                }
                Err(error) => ClaudeOneTurnOutcome {
                    reply: Err(error.into()),
                    spend: None,
                },
            }
        }
        .boxed()
    }

    fn read_session_listing(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        working_directory: PathBuf,
        provider_account_id: ProviderAccountId,
        definitions: Vec<SubagentDefinition>,
        pack: Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    ) -> BoxFuture<'static, Result<ClaudeSessionListing, ClaudeLaunchError>> {
        let (launcher, command_search) =
            (Arc::clone(&self.launcher), Arc::clone(&self.command_search));
        let home_folder = self.home_folder.clone();
        async move {
            let executable = launcher
                .resolve_session_build(&command_search, &home_folder, guest.as_ref(), environment)
                .await?;
            let has_managed_mcp_file = has_managed_mcp_file(&executable).await;
            read_claude_session_listing(
                &launcher,
                &executable,
                working_directory,
                provider_account_id,
                has_managed_mcp_file,
                &definitions,
                &pack,
            )
            .await
        }
        .boxed()
    }

    fn rename_conversation(
        &self,
        conversation: ClaudeEndedConversation,
        title: String,
    ) -> BoxFuture<'_, Result<(), ClaudeLaunchError>> {
        async move {
            let executable = self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    conversation.guest.as_ref(),
                    conversation.spawn_environment.clone(),
                )
                .await?;
            let has_managed_mcp_file = has_managed_mcp_file(&executable).await;
            rename_claude_conversation(
                &self.launcher,
                &executable,
                has_managed_mcp_file,
                conversation,
                title,
            )
            .await
        }
        .boxed()
    }

    fn read_model_catalog(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        provider_account_id: ProviderAccountId,
        request: ClaudeCatalogRead,
    ) -> BoxFuture<'_, Result<ClaudeModelCatalogReading, ClaudeLaunchError>> {
        async move {
            let executable = self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    guest.as_ref(),
                    environment,
                )
                .await?;
            read_claude_model_catalog(&self.launcher, &executable, provider_account_id, request)
                .await
        }
        .boxed()
    }

    fn read_capabilities(
        &self,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
        environment: Vec<(String, String)>,
        temporary: ReadFolderSelection,
    ) -> BoxFuture<'_, Result<GetCapabilitiesResult, DriverError>> {
        async move {
            let native = guest.is_none();
            let executable = self.note_failed_version_read(
                native,
                self.launcher
                    .resolve_session_build(
                        &self.command_search,
                        &self.home_folder,
                        guest.as_ref(),
                        environment,
                    )
                    .await,
            )?;
            // A passive guest must never create or inspect a working folder through the host.
            let rules = executable
                .guest
                .as_ref()
                .map_or(PathRules::NATIVE, |_| PathRules::Posix);
            let working_folder = claude_config_folder(&executable.environment, rules)
                .filter(|folder| folder.as_os_str() == temporary.path().as_os_str())
                .ok_or_else(|| {
                    crate::lifecycle::internal(io::Error::from(io::ErrorKind::InvalidInput))
                })?;
            let request = ProviderVersionHandshakeRequest {
                provider: DESCRIPTOR.provider_id(),
                client_name: DESCRIPTOR.id,
                executable,
            };
            let short = self.note_failed_version_read(
                native,
                ClaudeShortProcess::start_control_only(
                    &self.launcher,
                    &request.executable,
                    Some(working_folder),
                    None,
                    None,
                    Some(ClaudeLaunchToken::for_probe(
                        ClaudeProbeFolders::without_account(temporary.clone()),
                        None,
                    )),
                )
                .await,
            )?;
            let read = async {
                self.note_failed_version_read(
                    native,
                    short.initialize().await.map_err(ClaudeLaunchError::from),
                )?;
                let process = Arc::clone(&short.process);
                let version = self.note_failed_version_read(
                    native,
                    read_spawned_version(
                        &request,
                        async move |_request: &ProviderVersionHandshakeRequest| {
                            read_version_text(&*process).await
                        },
                    )
                    .await,
                )?;
                if native {
                    temporary
                        .verify()
                        .await
                        .map_err(crate::lifecycle::internal)?;
                    self.agent_sdk.note_installed_version(&version.report).await;
                }
                read_claude_capabilities(
                    &version,
                    &mut ClaudeProbeExchange {
                        channel: &*short.process,
                    },
                )
                .await
            }
            .await;
            short.close().await;
            read
        }
        .boxed()
    }

    fn start_account_servers_read(
        &self,
        request: ClaudeAccountServersReadRequest,
    ) -> BoxFuture<'_, Result<ClaudeAccountServerProcess, ClaudeLaunchError>> {
        async move {
            let executable =
                resolve_claude_build(&self.command_search, &self.home_folder, request.environment)
                    .await?;
            tokio::fs::create_dir_all(&request.working_folder)
                .await
                .map_err(ClaudeLaunchError::ControlOnlyFolder)?;
            let short = ClaudeShortProcess::start_control_only(
                &self.launcher,
                &executable,
                Some(request.working_folder),
                None,
                Some(request.provider_account_id),
                None,
            )
            .await?;
            let sign_in = match short
                .initialize()
                .await
                .map_err(ClaudeLaunchError::from)
                .and_then(crate::spawn::launch::control_only::read_sign_in_sources)
            {
                Ok(sign_in) => sign_in,
                Err(error) => {
                    short.close().await;
                    return Err(error);
                }
            };
            Ok(ClaudeAccountServerProcess {
                channel: short.process,
                has_subscription: sign_in.has_subscription(),
            })
        }
        .boxed()
    }

    fn start_mcp_sign_in(
        &self,
        start: ClaudeMcpSignInStart,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>> {
        async move {
            let executable =
                resolve_claude_build(&self.command_search, &self.home_folder, start.environment)
                    .await?;
            let servers_file = start.servers_file.into_iter().flat_map(|servers_file| {
                [
                    "--strict-mcp-config".to_owned(),
                    "--mcp-config".to_owned(),
                    servers_file.to_string_lossy().into_owned(),
                ]
            });
            let arguments = CLAUDE_CONTROL_ONLY_ARGUMENTS
                .into_iter()
                .map(str::to_owned)
                .chain(servers_file)
                .collect();
            let short = self
                .start_initialized(
                    &executable,
                    arguments,
                    start.folder,
                    Some(start.provider_account_id),
                    None,
                )
                .await?;
            Ok(ClaudeMcpProcess::from(short))
        }
        .boxed()
    }

    fn start_mcp_probe(
        &self,
        request: ClaudeMcpProbeProcessRequest,
    ) -> BoxFuture<'_, Result<ClaudeMcpProcess, ClaudeLaunchError>> {
        async move {
            let executable = self
                .launcher
                .resolve_session_build(
                    &self.command_search,
                    &self.home_folder,
                    request.guest.as_ref(),
                    request.environment,
                )
                .await?;
            let account = request.home.account();
            let token = request
                .home
                .checked_token(&executable.environment, executable.guest.as_deref())
                .await
                .map_err(ClaudeLaunchError::Spawn)?;
            let short = self
                .start_initialized(
                    &executable,
                    request.arguments,
                    request.working_folder,
                    account,
                    Some(token),
                )
                .await?;
            Ok(ClaudeMcpProcess::from(short))
        }
        .boxed()
    }

    fn stop_every_process(&self, deadline: Instant) -> BoxFuture<'_, ()> {
        self.launcher.stop_every_process(deadline).boxed()
    }
}

/// The version text a process's `get_binary_version` reply carries: the canonical version alone,
/// else the reply's text. Fails as the request does.
pub(crate) async fn read_version_text(
    channel: &dyn ClaudeProcessChannel,
) -> Result<String, DriverError> {
    let answer = channel
        .send_control_request(ClaudeControlRequest::GetBinaryVersion {})
        .await
        .map_err(DriverError::from)?;
    let reply = answer
        .response
        .and_then(|reply| serde_json::from_str::<Value>(reply.get()).ok())
        .unwrap_or(Value::Null);
    Ok(match read_reported_version(&reply) {
        ReportedVersionReading::Version(version) => version,
        ReportedVersionReading::UnreadableReply(text) if !text.is_empty() => text,
        ReportedVersionReading::UnreadableReply(_) => reply.to_string(),
    })
}

impl CapabilityProbeExchange for ClaudeProbeExchange<'_> {
    fn exchange(
        &mut self,
        probe_name: &'static str,
    ) -> BoxFuture<'_, Result<Value, Box<dyn std::error::Error + Send + Sync>>> {
        async move {
            let request = ClaudeControlRequest::probe(probe_name).ok_or_else(|| {
                format!("Claude Code has no control request for probe {probe_name}")
            })?;
            match self.channel.send_control_request(request).await {
                Ok(answer) => Ok(json!({
                    "subtype": "success",
                    "response": answer
                        .response
                        .and_then(|reply| serde_json::from_str::<Value>(reply.get()).ok())
                        .unwrap_or(Value::Null),
                })),
                Err(ClaudeSessionError::ControlRequestRefused { provider_error, .. }) => {
                    Ok(json!({"subtype": "error", "error": provider_error}))
                }
                Err(error) => Err(Box::new(error) as Box<dyn std::error::Error + Send + Sync>),
            }
        }
        .boxed()
    }
}
