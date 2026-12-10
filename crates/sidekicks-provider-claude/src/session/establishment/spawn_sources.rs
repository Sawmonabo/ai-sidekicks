//! The daemon's services every process the driver starts reads: where a spawn builds its legs and
//! context, and the environment each process composes from them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::{
    AccountFoldersError, ProviderAccountFolders, SessionSpawnContext,
};
use sidekicks_provider::port::repository_reader::RepositoryReading;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::spawn_environment::{ReservedEnvironmentNames, SessionEnvironment};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use crate::DESCRIPTOR;
use crate::agent_sdk::call::ClaudeAgentSdkCalls;
use crate::delivery::commands::ClaudeCommandChannels;
use crate::delivery::requests::answers::{claude_project_folder, read_claude_repository};
use crate::mcp::config::ClaudePersonConfigFiles;
use crate::session::establishment::context::{
    ClaudeSpawnContextError, resolve_session_spawn_context,
};
use crate::session::permission_level::ClaudeCommandSandboxCheck;
use crate::session::settings_file::ClaudeSettingsSources;
use crate::session::state::LiveClaudeSession;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome, claude_config_folder,
    compose_claude_environment_without_home, compose_claude_person_config_environment,
    compose_claude_process_environment,
};

/// The daemon's services a spawn reads where it builds its legs and context.
pub(crate) struct ClaudeSpawnSources {
    /// The one thread every child is spawned from, which also checks the command sandbox.
    pub(crate) spawner: Spawner,
    /// How the command sandbox is checked: the descriptor's check in production.
    pub(crate) command_sandbox_check: ClaudeCommandSandboxCheck,
    /// Points the session's binding at the conversation it moved onto.
    pub(crate) runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    /// The read pool, for the session's stored settings.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Each posture's credential list.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// The login shell's environment, every process's base.
    pub(crate) base_environment: Arc<[(String, String)]>,
    /// Finds the Claude Code build a command the driver runs once names.
    pub(crate) command_search: Arc<ProviderCommandSearch>,
    /// The names no environment row may set.
    pub(crate) reserved_names: Arc<ReservedEnvironmentNames>,
    /// Every provider's background work, which a process's settings deny.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// The daemon's data folder.
    pub(crate) data_folder: PathBuf,
    /// The providers' scratch folder, which holds each home's scratch folder.
    pub(crate) provider_scratch_folder: PathBuf,
    /// The person's home folder.
    pub(crate) home_folder: PathBuf,
    /// Which process runs each session.
    pub(crate) processes: Arc<ProviderProcessRegistry>,
    /// Every session's command channel.
    pub(crate) command_channels: Arc<ClaudeCommandChannels>,
    /// The handles the daemon registers after the drivers.
    pub(crate) ports: Arc<DriverPorts>,
    /// The Agent SDK's calls, which read a conversation's messages as Claude Code does.
    pub(crate) agent_sdk: Arc<ClaudeAgentSdkCalls>,
}

/// Where a session's Claude Code settings are read from, read once for one process's environment
/// and working folder; `sources` lends them.
pub(crate) struct ClaudeSettingsSourcesReading {
    managed_settings_folder: Option<PathBuf>,
    working_folder: PathBuf,
    repository: Option<(RepositoryReading, bool)>,
    home_folder: PathBuf,
    person_settings_file: PathBuf,
    config_folder: PathBuf,
}

/// The environment every process the driver starts composes from the daemon's services.
impl ClaudeSpawnSources {
    /// The environment a process starts with on `home`, with a session's environment rows where
    /// given. Fails as the environment cannot be composed.
    pub(crate) fn process_environment(
        &self,
        home: ClaudeProcessHome<'_>,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        compose_claude_process_environment(
            ClaudeProcessEnvironmentRequest {
                session: self.session_environment(every_project_rows, project_rows),
                deny_env_vars: &[],
                home,
                provider_scratch_folder: &self.provider_scratch_folder,
            },
            &[],
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The environment a process that switches a server in the person's own config starts with,
    /// signed in nowhere through the empty `credential_store_folder`. Fails as the environment
    /// cannot be composed.
    pub(crate) fn person_config_environment(
        &self,
        credential_store_folder: &Path,
    ) -> Result<Vec<(String, String)>, DriverError> {
        compose_claude_person_config_environment(
            self.session_environment(&[], &[]),
            credential_store_folder,
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The environment a Claude Code process would start with on no home of the daemon's, with
    /// the environment rows given, which a read of a server's address fills its variables from.
    /// Fails as the environment cannot be composed.
    pub(crate) fn environment_without_home(
        &self,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        compose_claude_environment_without_home(
            self.session_environment(every_project_rows, project_rows),
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    // The base environment with the rows given, under the native path rules.
    fn session_environment<'rows>(
        &'rows self,
        every_project_rows: &'rows [EnvironmentRow],
        project_rows: &'rows [EnvironmentRow],
    ) -> SessionEnvironment<'rows> {
        SessionEnvironment {
            base: &self.base_environment,
            every_project_rows,
            project_rows,
            reserved_names: &self.reserved_names,
            rules: PathRules::NATIVE,
        }
    }

    /// The environment a process on an account's folders starts with, as `folders` give them.
    /// Fails as the environment cannot be composed.
    pub(crate) fn account_process_environment(
        &self,
        folders: &ProviderAccountFolders,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        let folders = ClaudeAccountFolders::from(folders);
        self.process_environment(
            ClaudeProcessHome::Account { folders: &folders },
            every_project_rows,
            project_rows,
        )
    }

    /// The environment a process that keeps nothing starts with on `provider_account_id`'s home,
    /// its folders read with no session. Fails `provider.account.notFound` or
    /// `provider.account.credentialHome.unavailable` as the account's folders answer, and as they
    /// cannot be read or the environment cannot be composed.
    pub(crate) async fn account_environment(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<Vec<(String, String)>, DriverError> {
        let folders = self.account_folders(provider_account_id).await?;
        self.account_process_environment(&folders, &[], &[])
    }

    /// The folders of `provider_account_id`'s home, read with no session. Fails with
    /// [`AccountFoldersError::NotFound`] or [`AccountFoldersError::CredentialHomeUnavailable`] as
    /// the account's folders answer, and with [`AccountFoldersError::Read`] as they or the
    /// accounts reader cannot be read.
    pub(crate) async fn account_folders(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<ProviderAccountFolders, AccountFoldersError> {
        self.ports
            .provider_accounts
            .require_port()
            .map_err(|error| AccountFoldersError::Read(Box::new(error)))?
            .resolve_account_folders(provider_account_id.clone())
            .await
    }

    /// The spawn context the daemon resolves now for `live`'s session on the account it runs on,
    /// which a process started from `live`'s legs takes its step bound and `Auto memory` switch
    /// from. Fails as the resolver is not registered or cannot resolve it.
    pub(crate) async fn resolve_live_spawn_context(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<SessionSpawnContext, ClaudeSpawnContextError> {
        resolve_session_spawn_context(
            &self.ports.spawn_contexts,
            live.session_id,
            live.admitted_provider_account_id(),
        )
        .await
    }

    /// The repository of `working_folder` as Claude Code places its project settings; `None`
    /// outside git, or before the daemon registers its repository reads. Fails with the refusal
    /// of a read that could not place the folder.
    pub(crate) async fn read_repository(
        &self,
        working_folder: &Path,
    ) -> Result<Option<(RepositoryReading, bool)>, DomainError> {
        let Some(repositories) = self.ports.repositories.port() else {
            return Ok(None);
        };
        read_claude_repository(&**repositories, working_folder).await
    }

    /// The person's own user settings file, where their Claude Code reads it, which every account
    /// folder holds a copy of.
    pub(crate) async fn person_settings_file(&self) -> PathBuf {
        ClaudePersonConfigFiles::resolve(&self.base_environment, &self.home_folder)
            .await
            .user_settings
    }

    /// Where the settings of a Claude Code process started with `environment` in
    /// `working_folder` are read from; a folder outside git reads with no repository. Fails as
    /// [`Self::read_repository`] does.
    pub(crate) async fn read_settings_sources(
        &self,
        environment: &[(String, String)],
        working_folder: &Path,
    ) -> Result<ClaudeSettingsSourcesReading, DomainError> {
        Ok(ClaudeSettingsSourcesReading {
            managed_settings_folder: DESCRIPTOR.managed_settings_folder(),
            working_folder: working_folder.to_path_buf(),
            repository: self.read_repository(working_folder).await?,
            home_folder: self.home_folder.clone(),
            person_settings_file: self.person_settings_file().await,
            config_folder: claude_account_config_folder(environment),
        })
    }
}

impl ClaudeSettingsSourcesReading {
    /// The settings sources this reading holds, spelled by the running system's path rules.
    pub(crate) fn sources(&self) -> ClaudeSettingsSources<'_> {
        ClaudeSettingsSources {
            managed_settings_folder: self.managed_settings_folder.as_deref(),
            project_folder: claude_project_folder(&self.working_folder, self.repository.as_ref()),
            home_folder: &self.home_folder,
            person_settings_file: &self.person_settings_file,
            config_folder: &self.config_folder,
            path_rules: PathRules::NATIVE,
        }
    }
}

/// The config folder a Claude Code process started with `environment` reads, which every home the
/// driver starts a process on names.
pub(crate) fn claude_account_config_folder(environment: &[(String, String)]) -> PathBuf {
    claude_config_folder(environment, PathRules::NATIVE)
        .expect("every Claude Code home names its config folder")
}
