//! The settings a Codex session's conversation is started and resumed with: its folder, level,
//! profile folders with the person's own Codex settings, the commands' environment, its helpers'
//! role files, its tool servers and its memory switch, resolved afresh at every start and resume,
//! with the session's step bound read beside them.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::SessionSpawnContext;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, ResumeSessionParams, SessionToolServer, SubagentPolicy,
};
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, SessionEnvironment, build_conversation_command_environment,
};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::git::worktree::reads::read_record_named_by;

use crate::DESCRIPTOR;
use crate::compaction::bound::{CodexCompactionRequest, CodexCompactionSettings};
use crate::config_read::permission_profiles::resolve_active_denies;
use crate::config_read::{read_codex_config, read_codex_requirements};
use crate::exec_relay::compose_codex_command_channel_folder;
use crate::permission_level::{CodexPersonalDeny, CodexProfileFolders, CodexProfileId};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::context_reading::read_codex_kept_context;
use crate::session::errors::CodexError;
use crate::session::establishment::CodexSessionEstablishment;
use crate::session::helper_roles::write_codex_helper_roles;
use crate::session::starting_level::CodexSessionConfig;
use crate::thread::settings::CodexThreadSettings;

/// What a start or a resume composes the conversation's settings from.
pub(super) struct CodexSettingsRequest<'params> {
    pub(super) session_id: SessionId,
    pub(super) agent_settings:
        Option<&'params sidekicks_provider::driver::agent_run::AgentSettings>,
    pub(super) model: &'params str,
    pub(super) larger_window: Option<SafeInt<1>>,
    pub(super) auto_compact_percent: Option<CompactionSetting>,
    pub(super) fixed_start_tokens: Option<u64>,
    pub(super) effort: Option<&'params RequestedEffort>,
    pub(super) execution_posture: Option<&'params ExecutionPosture>,
    pub(super) subagent_policy: Option<&'params SubagentPolicy>,
    pub(super) tool_servers: Option<&'params [SessionToolServer]>,
    pub(super) provider_account_id: &'params ProviderAccountId,
}

/// A conversation's settings, and the session's own bound on the steps one turn may take, both
/// read from one resolve of where the session runs.
pub(super) struct CodexComposedSettings {
    pub(super) guest: Option<Arc<GuestHome>>,
    pub(super) thread_settings: CodexThreadSettings,
    pub(super) step_bound: Option<SafeInt<1>>,
}

impl CodexSessionEstablishment {
    /// Where `session_id` runs on `provider_account_id`, its step bound among it, read through the
    /// registered spawn contexts. Fails while the port is unregistered and as the resolve fails.
    pub(super) async fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: &ProviderAccountId,
    ) -> Result<SessionSpawnContext, CodexError> {
        let spawn_contexts = &self.dependencies.spawn_contexts;
        let resolver = spawn_contexts
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        match &self.dependencies.agent {
            Some(agent) => resolver.resolve_agent_spawn_context(
                session_id,
                provider_account_id.clone(),
                agent.working_folder.clone(),
                agent.git_common_folder.clone(),
                agent.workspace.clone(),
            ),
            None => resolver.resolve_spawn_context(session_id, provider_account_id.clone()),
        }
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: spawn_contexts.port_name(),
            cause,
        })
    }

    /// The settings a session's conversation runs with and its step bound, resolved afresh at
    /// every start and resume, with its helpers' role files written again. Fails with
    /// `CodexError::DriverConfig` with no posture, since every conversation runs at a level, and as
    /// the context, the credential list, the read of the working folder's `.git` entry, the
    /// environment or the role files fail.
    pub(super) async fn compose_thread_settings(
        &self,
        request: CodexSettingsRequest<'_>,
    ) -> Result<CodexComposedSettings, CodexError> {
        let posture = require_execution_posture(request.execution_posture)?;
        let dependencies = &self.dependencies;
        let context = self
            .resolve_spawn_context(request.session_id, request.provider_account_id)
            .await?;
        let mut credential_policy = dependencies
            .execution_postures
            .resolve_credential_policy(posture.credential_policy_ref().as_str())
            .await
            .map_err(|error| config_error("credentialPolicy", "the credential list", error))?;
        let guest = context.guest.as_ref();
        if let Some(guest) = guest {
            credential_policy.deny_paths.clone_from(&guest.deny_paths);
        }
        let permissions = read_codex_personal_permissions(
            &dependencies.services,
            request.provider_account_id,
            guest,
            &context.working_directory,
            Some(CodexCompactionRequest {
                model: request.model,
                larger_window: request.larger_window.map(SafeInt::get),
                percent: request.auto_compact_percent,
                fixed_start_tokens: request.fixed_start_tokens,
                reported_window: None,
            }),
        )
        .await?;
        let worktree_record = if context.git_common_folder.is_some() {
            let git_entry = guest
                .map_or_else(
                    || context.working_directory.clone(),
                    |guest| guest.host_path(&context.working_directory),
                )
                .join(GIT_ENTRY_NAME);
            read_record_named_by(&git_entry)
                .await
                .map_err(|error| {
                    config_error("workingDirectory", "the worktree's own git folder", error)
                })?
                .map(|path| {
                    if guest.is_some()
                        && let Some(location) = sidekicks_platforms::distribution_of(&path)
                    {
                        return std::path::PathBuf::from(location.linux_path);
                    }
                    path
                })
        } else {
            None
        };
        // The account's own Codex home is the commands' too.
        let codex_home = guest
            .and_then(|guest| guest.account.as_ref())
            .map_or(&context.account_folders.configuration_folder, |account| {
                &account.local
            })
            .to_string_lossy()
            .into_owned();
        let credential_homes: Vec<(String, String)> = DESCRIPTOR
            .credential_home_environment_names
            .iter()
            .map(|name| ((*name).to_owned(), codex_home.clone()))
            .collect();
        let command_environment =
            build_conversation_command_environment(&ProviderEnvironmentRequest {
                session: SessionEnvironment {
                    base: guest.map_or(&dependencies.base_environment.snapshot()[..], |guest| {
                        guest.environment.as_slice()
                    }),
                    every_project_rows: &context.every_project_rows,
                    project_rows: &context.project_rows,
                    reserved_names: &dependencies.reserved_names,
                    rules: if guest.is_some() {
                        PathRules::Posix
                    } else {
                        PathRules::NATIVE
                    },
                },
                descriptor: &DESCRIPTOR,
                deny_env_vars: credential_policy.deny_env_vars,
                credential_homes: &credential_homes,
            })
            .map_err(|error| config_error("environment", "the commands' environment", error))?;
        let command_channel_folder = match guest {
            Some(guest) => PathRules::NATIVE
                .posix_form(&compose_codex_command_channel_folder(
                    &sidekicks_provider::command::channel::command_channel_root(&guest.data),
                    request.session_id,
                ))
                .into(),
            None => compose_codex_command_channel_folder(
                &dependencies.command_channel_root,
                request.session_id,
            ),
        };
        let mut thread_settings = CodexThreadSettings {
            skill_pack: Arc::default(),
            agent: dependencies.agent.clone(),
            agent_hooks: None,
            working_directory: context.working_directory.clone(),
            model: request.model.to_owned(),
            // A resume sends the recorded figure whatever the catalog offers now; Codex refuses
            // one it cannot run, and that failure surfaces like any other.
            model_context_window: request.larger_window.map(SafeInt::get),
            compaction: permissions.compaction,
            effort: request.effort.cloned(),
            level: posture.permission_level(),
            profile_folders: CodexProfileFolders {
                profile_id: CodexProfileId::new()?,
                working_directory: context.working_directory,
                git_common_folder: context.git_common_folder,
                worktree_record,
                // Codex denies a folder's whole tree and a file alike by its path.
                deny_paths: credential_policy
                    .deny_paths
                    .into_iter()
                    .map(|denied| denied.path)
                    .collect(),
                personal_denies: permissions.denies,
                additional_writable_folders: permissions.writable_roots,
                memory_folders: Vec::new(),
                command_channel_folder,
            },
            agent_settings: request.agent_settings.cloned(),
            command_environment: command_environment.into(),
            subagent_policy: request.subagent_policy.cloned(),
            helper_roles: Vec::new(),
            tool_servers: request.tool_servers.map_or_default(<[_]>::to_vec),
            // The daemon's spawn context carries no instructions for a conversation.
            base_instructions: None,
            auto_memory: context.auto_memory,
        };
        thread_settings
            .apply_agent_memory(
                request.session_id,
                &dependencies.helper_roles_folder,
                guest.map(|home| (home.as_ref(), dependencies.services.data_folder())),
                true,
            )
            .await?;
        Ok(CodexComposedSettings {
            guest: context.guest,
            thread_settings,
            step_bound: context.step_bound,
        })
    }
}

impl CodexThreadSettings {
    /// Stages prompts and writable folders together. Rewrites helper files when a changed
    /// memory switch affects their notes, or when the caller replaces their definitions.
    pub(crate) async fn apply_agent_memory(
        &mut self,
        session_id: SessionId,
        roles_folder: &Path,
        guest: Option<(&sidekicks_provider::wsl::GuestHome, &Path)>,
        replace_roles: bool,
    ) -> Result<(), CodexError> {
        let enabled = sidekicks_provider::driver::agent_run::memory::agent_memory_enabled(
            self.auto_memory,
            &self.command_environment,
        );
        if let Some(agent) = &mut self.agent_settings {
            agent
                .apply_memory_switch(enabled, guest.map(|(home, _)| home))
                .await
                .map_err(|error| config_error("memory", "the agent's memory", error))?;
        }
        let mut changed = replace_roles;
        if let Some(policy) = &mut self.subagent_policy {
            changed |= policy
                .definitions()
                .iter()
                .filter_map(|helper| helper.memory.as_ref())
                .any(|memory| memory.active_folder().is_some() != enabled);
            if enabled {
                policy
                    .enable_memory(guest.map(|(home, _)| home))
                    .await
                    .map_err(|error| config_error("memory", "the helpers' memory", error))?;
            } else {
                policy.disable_memory();
            }
        }
        let definitions = self
            .subagent_policy
            .as_ref()
            .map_or(&[][..], SubagentPolicy::definitions);
        if changed {
            self.helper_roles =
                write_codex_helper_roles(roles_folder, guest, session_id, definitions)
                    .await
                    .map_err(CodexError::Driver)?;
        }
        self.profile_folders.memory_folders =
            crate::agent_list::memory_folders(self.agent_settings.as_ref(), definitions);
        Ok(())
    }
}

/// The settings from Codex's own homes to carry into the session's profiles.
pub(crate) struct CodexPersonalPermissions {
    /// Each active deny from either home, including inherited entries.
    pub(crate) denies: Vec<CodexPersonalDeny>,
    /// Extra writable folders only the person's settings can add.
    pub(crate) writable_roots: Vec<FilesystemPath>,
    /// The window and compaction settings from the same account read.
    pub(crate) compaction: CodexCompactionSettings,
}

enum PermissionsHome<'model> {
    TerminalCopy,
    Account(Option<CodexCompactionRequest<'model>>),
    Personal,
}

/// The person's extra writable folders and both homes' denies, each deny included once.
/// Fails if either home cannot report its settings or managed requirements.
pub(crate) async fn read_codex_personal_permissions(
    services: &CodexServiceRegistry,
    provider_account_id: &ProviderAccountId,
    guest: Option<&Arc<GuestHome>>,
    working_directory: &Path,
    compaction: Option<CodexCompactionRequest<'_>>,
) -> Result<CodexPersonalPermissions, CodexError> {
    let read_account = |service| {
        read_selected_permissions_on(
            service,
            working_directory,
            PermissionsHome::Account(compaction),
        )
    };
    let read_personal = |service| {
        read_selected_permissions_on(service, working_directory, PermissionsHome::Personal)
    };
    let (account, mut personal) = if let Some(guest) = guest {
        (
            services
                .read_in_distribution(guest, Some(provider_account_id), read_account)
                .await?,
            services
                .read_in_distribution(guest, None, read_personal)
                .await?,
        )
    } else {
        (
            services
                .read_on_account_home(provider_account_id, read_account)
                .await?,
            services
                .read_on_personal_folder(PersonalFolderRead::Config, read_personal)
                .await?,
        )
    };
    personal.compaction = account.compaction;
    for deny in account.denies {
        if !personal.denies.contains(&deny) {
            personal.denies.push(deny);
        }
    }
    Ok(personal)
}

/// Reads the terminal's own enforced denies without trusting the project on its copy.
pub(crate) async fn read_terminal_denies(
    service: Arc<CodexService>,
    folder: &Path,
) -> Result<Vec<CodexPersonalDeny>, CodexError> {
    Ok(
        read_selected_permissions_on(service, folder, PermissionsHome::TerminalCopy)
            .await?
            .denies,
    )
}

async fn read_selected_permissions_on(
    service: Arc<CodexService>,
    working_directory: &Path,
    home: PermissionsHome<'_>,
) -> Result<CodexPersonalPermissions, CodexError> {
    let connection = service.connection()?;
    let folder = read_codex_config::<CodexSessionConfig>(
        &connection,
        Some(working_directory),
        !matches!(home, PermissionsHome::TerminalCopy),
    )
    .await?;
    let requirements = read_codex_requirements(&connection)
        .await?
        .unwrap_or_default();
    let denies = resolve_active_denies(
        &folder.config.permissions,
        folder.layers.as_deref(),
        &requirements,
    )?
    .into_iter()
    .map(|entry| CodexPersonalDeny {
        path: entry.path,
        subpath: entry.subpath,
    })
    .collect();
    let mut settings = CodexPersonalPermissions {
        denies,
        writable_roots: Vec::new(),
        compaction: CodexCompactionSettings::default(),
    };
    match home {
        PermissionsHome::Account(Some(request)) => {
            settings.compaction = request.resolve(&service, folder.config.window).await;
        }
        PermissionsHome::Account(None) | PermissionsHome::TerminalCopy => {}
        PermissionsHome::Personal => settings.writable_roots = folder.personal_writable_roots()?,
    }
    Ok(settings)
}

/// What a resume composes its conversation's settings from.
pub(super) fn compose_resume_settings_request(
    params: &ResumeSessionParams,
) -> CodexSettingsRequest<'_> {
    CodexSettingsRequest {
        session_id: params.session_id,
        model: params.model.as_str(),
        larger_window: params.larger_window,
        auto_compact_percent: params.auto_compact_percent,
        fixed_start_tokens: read_codex_kept_context(&params.runtime_metadata).fixed_start_tokens,
        effort: params.effort.as_ref(),
        execution_posture: params.execution_posture.as_ref(),
        agent_settings: params.agent_settings.as_ref(),
        subagent_policy: params.subagent_policy.as_ref(),
        tool_servers: params.tool_servers.as_deref(),
        provider_account_id: &params.provider_account_id,
    }
}

/// The session's posture. Fails with `CodexError::DriverConfig` with none: every conversation
/// runs at a level.
pub(super) fn require_execution_posture(
    posture: Option<&ExecutionPosture>,
) -> Result<ExecutionPosture, CodexError> {
    posture.cloned().ok_or_else(|| CodexError::DriverConfig {
        field: "executionPosture".to_owned(),
        detail: "a Codex conversation always runs at a permission level, so the session needs an \
                 execution posture"
            .to_owned(),
        cause: None,
    })
}

fn config_error(
    field: &str,
    what: &str,
    error: impl std::error::Error + Send + Sync + 'static,
) -> CodexError {
    CodexError::DriverConfig {
        field: field.to_owned(),
        detail: format!("{what} could not be composed"),
        cause: Some(Box::new(error)),
    }
}
