//! The daemon's services every process the driver starts reads: where a spawn builds its legs and
//! context, and the environment each process composes from them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use sidekicks_contracts::session::id::SessionId;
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
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use crate::DESCRIPTOR;
use crate::delivery::commands::ClaudeCommandChannels;
use crate::delivery::requests::answers::{claude_project_folder, read_claude_repository};
use crate::mcp::config::ClaudePersonConfigFiles;
use crate::session::establishment::context::{
    ClaudeSpawnContextError, resolve_session_spawn_context,
};
use crate::session::settings_file::ClaudeSettingsSources;
use crate::session::state::LiveClaudeSession;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeEnvironmentSources, ClaudeProcessHome, claude_config_folder,
    compose_claude_person_config_environment,
};
use crate::spawn::own_setup::ClaudeOwnSetup;

/// The daemon's services a spawn reads where it builds its legs and context.
#[derive(Clone)]
pub(crate) struct ClaudeSpawnSources {
    /// What Claude Code loaded in each account and folder, shared by launches and inventory.
    pub(crate) mcp_loads: Arc<crate::mcp::loads::ClaudeMcpLoads>,
    /// The same managed settings copies used by live launches and individual commands.
    pub(crate) own_setup: Arc<ClaudeOwnSetup>,
    /// The fixed configuration of an agent working apart from the session's lead.
    pub(crate) agent:
        Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    /// The one thread every child is spawned from.
    pub(crate) spawner: Spawner,
    /// Points the session's binding at the conversation it moved onto.
    pub(crate) runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    /// The read pool, for the session's stored settings.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Each posture's credential list.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// The login shell's environment, every process's base.
    pub(crate) base_environment: sidekicks_platforms::LoginEnvironment,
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
}

/// Where a session's Claude Code settings are read from, read once for one process's environment
/// and working folder; `sources` lends them.
pub(crate) struct ClaudeSettingsSourcesReading {
    path_rules: PathRules,
    managed_settings_folder: Option<PathBuf>,
    working_folder: PathBuf,
    repository: Option<(RepositoryReading, bool)>,
    home_folder: PathBuf,
    person_settings_file: PathBuf,
    config_folder: PathBuf,
}

/// The environment every process the driver starts composes from the daemon's services.
impl ClaudeSpawnSources {
    /// The config folder used by terminal plugin commands and their file readers.
    pub(crate) fn plugin_folder(&self) -> PathBuf {
        crate::spawn::environment::claude_profile_places(
            &self.base_environment.snapshot(),
            PathRules::NATIVE,
            &self.home_folder,
        )
        .config_folder
    }

    /// The environment a process starts with on `home`, with a session's environment rows where
    /// given. Fails as the environment cannot be composed.
    pub(crate) fn process_environment(
        &self,
        home: ClaudeProcessHome<'_>,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        self.environment_sources()
            .compose_on(home, every_project_rows, project_rows, &[])
    }

    /// The environment a process that switches a server in the person's own config starts with,
    /// signed in nowhere through the empty `credential_store_folder`. Fails as the environment
    /// cannot be composed.
    pub(crate) fn person_config_environment(
        &self,
        credential_store_folder: &Path,
    ) -> Result<Vec<(String, String)>, DriverError> {
        compose_claude_person_config_environment(
            self.environment_sources().session_environment(&[], &[]),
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
        self.environment_sources()
            .compose_without_home(every_project_rows, project_rows)
    }

    // What every process's environment is composed over.
    fn environment_sources(&self) -> ClaudeEnvironmentSources<'_> {
        ClaudeEnvironmentSources {
            base_environment: self.base_environment.snapshot(),
            reserved_names: &self.reserved_names,
            provider_scratch_folder: &self.provider_scratch_folder,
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

    /// A capability read needs no account. Settings uses the same ordered
    /// installations it displays, including when the selected guest is offline.
    pub(crate) async fn passive_guest(
        &self,
        settings: Option<(&[ProviderPlaceReading], &ProviderAccountId)>,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        sidekicks_provider::account::command::passive_guest(
            &self.spawner,
            &self.pool,
            &self.command_search,
            &DESCRIPTOR,
            settings.map(|(places, _)| places),
            settings.map(|(_, id)| (id, self.ports.provider_account_registry.as_ref())),
        )
        .await
    }

    /// Chooses the session's own distribution, or the preferred installation for an unplaced read.
    pub(crate) async fn read_guest(
        &self,
        session: Option<SessionId>,
        account: Option<&ProviderAccountId>,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        if let (Some(session), Some(account)) = (session, account) {
            return sidekicks_provider::wsl::session_guest(
                &self.spawner,
                &self.pool,
                &self.command_search,
                &DESCRIPTOR,
                session,
                (account, &self.ports.provider_account_registry),
            )
            .await;
        }
        sidekicks_provider::account::command::preferred_guest(
            &self.spawner,
            &self.pool,
            &self.command_search,
            &DESCRIPTOR,
            account.map(|id| (id, self.ports.provider_account_registry.as_ref())),
        )
        .await
    }

    /// Builds a short process's environment on the same disk and login as its executable.
    pub(crate) fn read_environment(
        &self,
        guest: Option<&GuestHome>,
        home: ClaudeProcessHome<'_>,
    ) -> Result<Vec<(String, String)>, DriverError> {
        self.read_environment_with_rows(guest, home, &[], &[])
    }

    /// Keep the selected installation and the same session rows for sign-in reads.
    pub(crate) fn read_environment_with_rows(
        &self,
        guest: Option<&GuestHome>,
        home: ClaudeProcessHome<'_>,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        let Some(guest) = guest else {
            return self.process_environment(home, every_project_rows, project_rows);
        };
        crate::spawn::environment::compose_claude_process_environment(
            crate::spawn::environment::ClaudeProcessEnvironmentRequest {
                session: sidekicks_provider::spawn_environment::SessionEnvironment {
                    base: &guest.environment,
                    every_project_rows,
                    project_rows,
                    reserved_names: &self.reserved_names,
                    rules: PathRules::Posix,
                },
                provider_scratch_folder: &guest.scratch,
                home,
                deny_env_vars: &[],
            },
            &[],
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The named account's environment at the installation selected for this read.
    pub(crate) async fn account_read_environment(
        &self,
        account: &ProviderAccountId,
        guest: Option<&GuestHome>,
    ) -> Result<Vec<(String, String)>, DriverError> {
        let Some(guest) = guest else {
            return self.account_environment(account).await;
        };
        let folders =
            ClaudeAccountFolders::from(guest.account.as_ref().expect("an account was requested"));
        self.read_environment(
            Some(guest),
            ClaudeProcessHome::Account { folders: &folders },
        )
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

    /// Resolve current settings for a copy or fork on the original process's payer.
    /// A concurrent switch can move the live binding while the copy is being prepared.
    /// Fails as the resolver is not registered or cannot resolve the context.
    pub(crate) async fn resolve_live_spawn_context(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<SessionSpawnContext, ClaudeSpawnContextError> {
        if let Some(agent) = &self.agent {
            return agent
                .resolve_context(live.session_id, &live.spawn_bound_legs.payer.id)
                .await
                .map_err(ClaudeSpawnContextError::Place);
        }
        resolve_session_spawn_context(
            &self.ports.spawn_contexts,
            live.session_id,
            live.spawn_bound_legs.payer.id.clone(),
        )
        .await
    }

    /// A retained conversation can use the attached project's notes only in the
    /// same checkout and installation that the process was granted.
    pub(crate) async fn current_project_notes(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<bool, ClaudeSpawnContextError> {
        let legs = &live.spawn_bound_legs;
        let Some(notes) = &legs.project_notes else {
            return Ok(false);
        };
        notes
            .current(
                &self.pool,
                live.session_id,
                &legs.working_directory,
                legs.guest.as_deref(),
            )
            .await
            .map_err(|error| ClaudeSpawnContextError::Place(Box::new(error)))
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

    /// The distribution holding a session's files. A read or cleanup needs no signed-in account.
    pub(crate) async fn session_files_guest(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let Some(place) =
            sidekicks_provider::wsl::session_distribution(&self.spawner, &self.pool, session_id)
                .await?
        else {
            return Ok(None);
        };
        sidekicks_provider::wsl::account_guest(
            &self.spawner,
            &self.command_search,
            &DESCRIPTOR,
            &place,
            None,
        )
        .await
        .map(Some)
    }

    /// The person's own user settings file, where their Claude Code reads it, which every account
    /// folder holds a copy of.
    pub(crate) async fn person_settings_file(&self, guest: Option<&GuestHome>) -> PathBuf {
        if let Some(guest) = guest {
            return guest
                .host_path(&crate::plugins::command::guest_plugin_folder(guest))
                .join(crate::session::rules::CLAUDE_USER_SETTINGS_FILE);
        }
        ClaudePersonConfigFiles::resolve(&self.base_environment.snapshot(), &self.home_folder)
            .await
            .user_settings
    }

    /// The settings the daemon opens for this process. A guest resolves its repository and
    /// ownership itself, then the daemon reads the files through the distribution share.
    pub(crate) async fn read_settings_sources(
        &self,
        config_folder: PathBuf,
        working_folder: &Path,
        guest: Option<&GuestHome>,
    ) -> Result<ClaudeSettingsSourcesReading, DomainError> {
        if let Some(guest) = guest {
            use crate::session::distribution::Request;
            use sidekicks_contracts::jsonrpc::refusal::RefusalCode;

            let mut repository: Option<(RepositoryReading, bool)> =
                Request::Repository(working_folder.to_owned())
                    .send(&self.spawner, guest)
                    .await
                    .map_err(|error| {
                        DomainError::new(error.to_string(), RefusalCode::GitReadFailed)
                            .with_source(error)
                    })?;
            if let Some((reading, _)) = &mut repository {
                reading.root = guest.host_path(&reading.root);
                reading.common_git_folder = guest.host_path(&reading.common_git_folder);
            }
            return Ok(ClaudeSettingsSourcesReading {
                managed_settings_folder: guest
                    .managed_settings
                    .as_deref()
                    .map(|path| guest.host_path(path)),
                working_folder: guest.host_path(working_folder),
                repository,
                home_folder: guest.host_path(&guest.user_home),
                path_rules: PathRules::Posix,
                person_settings_file: self.person_settings_file(Some(guest)).await,
                config_folder,
            });
        }
        Ok(ClaudeSettingsSourcesReading {
            managed_settings_folder: DESCRIPTOR.managed_settings_folder(),
            working_folder: working_folder.to_path_buf(),
            repository: self.read_repository(working_folder).await?,
            home_folder: self.home_folder.clone(),
            path_rules: PathRules::NATIVE,
            person_settings_file: self.person_settings_file(None).await,
            config_folder,
        })
    }
}

impl ClaudeSettingsSourcesReading {
    /// The settings sources this reading holds, with the provider’s rules for locating project settings.
    pub(crate) fn sources(&self) -> ClaudeSettingsSources<'_> {
        ClaudeSettingsSources {
            managed_settings_folder: self.managed_settings_folder.as_deref(),
            project_folder: claude_project_folder(&self.working_folder, self.repository.as_ref()),
            home_folder: &self.home_folder,
            person_settings_file: &self.person_settings_file,
            config_folder: &self.config_folder,
            path_rules: self.path_rules,
        }
    }
}

/// The config folder a Claude Code process started with `environment` reads, which every home the
/// driver starts a process on names.
pub(crate) fn claude_account_config_folder(environment: &[(String, String)]) -> PathBuf {
    claude_config_folder(environment, PathRules::NATIVE)
        .expect("every Claude Code home names its config folder")
}
