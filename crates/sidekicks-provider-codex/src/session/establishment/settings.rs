//! The settings a Codex session's conversation is started and resumed with: its folder, level,
//! profile folders with the person's own Codex settings, the commands' environment, its helpers'
//! role files, its tool servers and its memory switch, resolved afresh at every start and resume,
//! with the session's step bound read beside them.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::SessionSpawnContext;
use sidekicks_provider::driver::agent_run::AgentRunSettings;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::default_model::read_default_model;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, RequestedEffort, ResolvedModel, ResumeSessionParams, SelectedModel,
    SessionToolServer, SubagentPolicy,
};
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, SessionEnvironment, build_conversation_command_environment,
};
use sidekicks_provider::wsl::{GuestHome, GuestTarget, account_guest};

use crate::DESCRIPTOR;
use crate::capabilities::{read_codex_service_model_catalog, read_codex_turn_catalog};
use crate::compaction::bound::{CodexCompactionRequest, CodexCompactionSettings};
use crate::config_read::permission_profiles::{CodexPermissionRequirements, resolve_active_denies};
use crate::config_read::{FeatureRequirements, read_codex_config, read_codex_requirements};
use crate::exec_relay::session_environments::require_relay;
use crate::mcp::session_table::CodexLoadedServers;
use crate::output_speed::{
    choose_speed, compose_codex_service_tier, needs_speed_catalog, resolve_codex_output_speed_level,
};
use crate::permission_level::{CodexPersonalDeny, CodexProfileFolders, CodexProfileId};
use crate::service::command::catalog::CatalogSelection;
use crate::service::home::CodexHomeKind;
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::context_reading::read_codex_kept_context;
use crate::session::controls::update_codex_turn_defaults;
use crate::session::errors::CodexError;
use crate::session::establishment::CodexSessionEstablishment;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::helper_roles::write_codex_helper_roles;
use crate::session::memory::{MemoryPolicy, other_home_restriction, read_memory_restriction};
use crate::session::starting_level::CodexSessionConfig;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::{
    CodexServiceTierChange, CodexThreadSettings, compose_codex_collaboration_mode,
};
use crate::thread::view::read_thread_reasoning_effort;
use crate::transport::connection::CodexAppServerConnection;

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

/// Reads a checkout's Git protections for both a fresh profile and a refresh. Fails with the
/// working directory setting if the filesystem cannot answer.
pub(super) async fn read_git_paths(
    working: &Path,
    common: Option<&Path>,
    guest: Option<&GuestHome>,
) -> Result<Option<ProtectedGitNames>, CodexError> {
    ProtectedGitNames::read(working, common, guest)
        .await
        .map_err(|error| {
            config_error(
                "workingDirectory",
                "the checkout's protected Git paths",
                error,
            )
        })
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
        match &self.dependencies.agent {
            Some(agent) => agent.resolve_context(session_id, provider_account_id).await,
            None => {
                spawn_contexts
                    .require_port()
                    .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
                    .resolve_spawn_context(session_id, provider_account_id.clone())
                    .await
            }
        }
        .map_err(|cause| CodexError::PortFailed {
            port: spawn_contexts.port_name(),
            cause,
        })
    }

    /// Finish the conversation settings on the selected service before opening tools.
    pub(super) async fn prepare_launch(
        &self,
        settings: &mut CodexThreadSettings,
        session_id: SessionId,
        call: CodexCall<'_>,
    ) -> Result<(), CodexError> {
        call.bind_hooks(settings)?;
        call.prepare_profile(
            settings,
            session_id,
            &self.dependencies.helper_roles_folder,
            true,
        )
        .await?;
        call.refresh_settings(settings, session_id).await
    }

    /// A copy can be paid for by a different account from the stored conversation.
    /// Keep its source restrictions and also admit the current account before reading notes.
    pub(in crate::session) async fn prepare_copy_launch(
        &self,
        settings: &mut CodexThreadSettings,
        params: &ResumeSessionParams,
        call: CodexCall<'_>,
    ) -> Result<(), CodexError> {
        if call.account != &params.provider_account_id
            && settings.memory_restriction.is_none()
            && settings.auto_memory != Some(false)
        {
            let guest = call.service.settings_guest(call.account).await?;
            settings.memory_restriction = other_home_restriction(
                &self.dependencies.services,
                call.service,
                call.account,
                guest.as_ref(),
                &settings.working_directory,
            )
            .await?;
        }
        self.prepare_launch(settings, params.session_id, call).await
    }

    /// Resolve the conversation and its step bound before starting the service. Leave
    /// helper prompts and folder grants until the actual payer and service are confirmed.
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
        let git = read_git_paths(
            &context.working_directory,
            context.git_common_folder.as_deref(),
            context.guest.as_deref(),
        )
        .await?;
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
        let thread_settings = CodexThreadSettings {
            hook_admission: None,
            skill_pack: Arc::default(),
            agent: dependencies.agent.clone(),
            agent_hooks: None,
            working_directory: context.working_directory.clone(),
            model: request.model.to_owned(),
            // A resume sends the recorded figure whatever the catalog offers now; Codex refuses
            // one it cannot run, and that failure surfaces like any other.
            model_context_window: request.larger_window.map(SafeInt::get),
            compaction: permissions.refreshed.compaction,
            effort: request.effort.cloned(),
            applied_effort: None,
            personal_effort: permissions.refreshed.personal_effort,
            level: posture.permission_level(),
            profile_folders: CodexProfileFolders {
                profile_id: CodexProfileId::new()?,
                working_directory: context.working_directory,
                git,
                // Codex denies a folder's whole tree and a file alike by its path.
                deny_paths: credential_policy
                    .deny_paths
                    .into_iter()
                    .map(|denied| denied.path)
                    .collect(),
                personal_denies: permissions.denies,
                additional_writable_folders: permissions.writable_roots,
                memory_folders: Vec::new(),
                command_channel: None,
            },
            agent_settings: request.agent_settings.cloned(),
            command_environment: command_environment.into(),
            subagent_policy: request.subagent_policy.cloned(),
            helper_roles: Vec::new(),
            tool_servers: request.tool_servers.map_or_default(<[_]>::to_vec),
            // The daemon's spawn context carries no instructions for a conversation.
            base_instructions: None,
            auto_memory: context.auto_memory,
            memory_restriction: permissions.refreshed.memory_restriction,
        };
        Ok(CodexComposedSettings {
            guest: context.guest,
            thread_settings,
            step_bound: context.step_bound,
        })
    }
}

impl CodexCall<'_> {
    /// Reconnects and account moves can prepare a thread before its next run arrives.
    /// Fail if the payer, checkout or settings cannot be confirmed.
    pub(in crate::session) async fn current_agent_memory(
        self,
        agent: &AgentRunSettings,
        session_id: SessionId,
        directory: &Path,
    ) -> Result<Option<bool>, CodexError> {
        let _payer = self.hold()?;
        let context = agent
            .resolve_context(session_id, self.account)
            .await
            .map_err(|cause| CodexError::Driver(DriverError::Internal(cause)))?;
        self.check()?;
        if context.working_directory != directory
            || !agent.matches_storage(
                directory,
                self.service.dependencies().guest.as_deref(),
                context.guest.as_deref(),
            )
        {
            return Err(CodexError::Driver(
                session_process_unavailable(session_id).into(),
            ));
        }
        Ok(context.auto_memory)
    }

    /// A pack refresh has no launch readings. Check the selected service first,
    /// then the other homes that supply managed settings for its current payer.
    pub(crate) async fn allows_agent_memory(
        self,
        services: &CodexServiceRegistry,
        folder: &Path,
    ) -> Result<bool, CodexError> {
        if self.selected_memory_restriction(folder).await?.is_some() {
            return Ok(false);
        }
        let guest = self.service.settings_guest(self.account).await?;
        let reason =
            other_home_restriction(services, self.service, self.account, guest.as_ref(), folder)
                .await?;
        self.service.check_personal_home()?;
        self.check()?;
        Ok(reason.is_none())
    }

    /// Personal and account homes have already supplied their settings. A switching
    /// service also loads managed policy from the home that actually runs this thread.
    pub(crate) async fn switching_memory_restriction(
        self,
        folder: &Path,
    ) -> Result<Option<ComposedText>, CodexError> {
        if self.service.home().kind != CodexHomeKind::Switching {
            return Ok(None);
        }
        self.selected_memory_restriction(folder).await
    }

    async fn selected_memory_restriction(
        self,
        folder: &Path,
    ) -> Result<Option<ComposedText>, CodexError> {
        let rules = if self.service.dependencies().guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        self.check()?;
        let reason = read_memory_restriction(self.connection, folder, true, rules).await?;
        self.check()?;
        Ok(reason)
    }

    /// Stage memory and the channel grant on the confirmed service and payer.
    async fn prepare_profile(
        self,
        settings: &mut CodexThreadSettings,
        session_id: SessionId,
        roles: &Path,
        replace_roles: bool,
    ) -> Result<(), CodexError> {
        let _payer = self.hold()?;
        if settings.memory_restriction.is_none() && settings.auto_memory != Some(false) {
            settings.memory_restriction = self
                .switching_memory_restriction(&settings.working_directory)
                .await?;
        }
        let service = self.service.dependencies();
        // Agent notes use only the running distribution's mounted data root.
        let guest = service
            .guest
            .as_deref()
            .map(|home| (home, service.data_folder.as_path()));
        settings
            .apply_agent_memory(session_id, roles, guest, replace_roles)
            .await?;
        self.check()?;
        settings.profile_folders.command_channel = Some(
            require_relay(self.service)?.reserve_channel(session_id, service.guest.as_deref()),
        );
        Ok(())
    }
}

impl CodexSessionRecord {
    /// Stages settings for a resume or fork. A failed permission read leaves the live record alone.
    pub(crate) async fn fresh_thread_settings(
        &self,
        services: &CodexServiceRegistry,
        call: CodexCall<'_>,
        destination: Option<&SelectedModel>,
    ) -> Result<CodexThreadSettings, CodexError> {
        let mut settings = self.thread_settings.clone();
        call.bind_hooks(&mut settings)?;
        if let Some(agent) = &settings.agent {
            settings.auto_memory = call
                .current_agent_memory(agent, self.session_id, &settings.working_directory)
                .await?;
        }
        if let Some(selected) = destination {
            settings.select_model(selected);
        }
        let selected = call.service.settings_guest(call.account).await?;
        let refreshed = settings
            .profile_folders
            .refresh_permissions(
                services,
                call.account,
                selected.as_ref(),
                Some(CodexCompactionRequest {
                    model: &settings.model,
                    larger_window: settings.model_context_window,
                    reported_window: settings.compaction.reported_window,
                    percent: settings.compaction.percent,
                    fixed_start_tokens: settings.compaction.fixed_start_tokens,
                }),
            )
            .await?;
        settings.compaction = refreshed.compaction;
        settings.personal_effort = refreshed.personal_effort;
        settings.memory_restriction = refreshed.memory_restriction;
        let roles = call
            .service
            .dependencies()
            .data_folder
            .join(crate::lifecycle::CODEX_HELPER_ROLES_FOLDER_NAME);
        call.prepare_profile(&mut settings, self.session_id, &roles, false)
            .await?;
        call.refresh_settings(&mut settings, self.session_id)
            .await?;
        Ok(settings)
    }

    /// Apply deferred choices before a native review can inherit the thread's
    /// settings. A rejected update leaves the opening subject to rollback.
    pub(super) async fn settle_opening_settings(
        &self,
        call: CodexCall<'_>,
        reply: &RawValue,
        deferred_speed: Option<&ProviderToken>,
    ) -> Result<Option<RequestedEffort>, CodexError> {
        let settings = &self.thread_settings;
        let reported = read_thread_reasoning_effort(reply, &settings.model);
        let requested = settings.thread_effort();
        let restore = requested.is_some() && requested != reported.as_ref();
        if !restore && deferred_speed.is_none() {
            return Ok(reported);
        }
        let _payer = call.hold()?;
        let speed = resolve_codex_output_speed_level(
            || {
                read_codex_service_model_catalog(
                    call.connection,
                    Some((call.service, &self.thread_id)),
                )
            },
            &settings.model,
            deferred_speed.map(|level| level.as_str().to_owned()),
        )
        .await
        .map_err(CodexError::Driver)?;
        let mode = restore.then(|| {
            compose_codex_collaboration_mode(
                self.session_mode,
                settings.model.clone(),
                settings.mode_effort(None),
            )
        });
        call.check()?;
        update_codex_turn_defaults(
            call.connection,
            &self.thread_id,
            mode,
            None,
            speed.as_deref(),
        )
        .await?;
        call.check()?;
        Ok(requested.cloned().or(reported))
    }
}

impl CodexService {
    /// A switching service retains the launch's guest even after its payer changes.
    /// Reuse the selected running distribution, resolving the requested account there.
    pub(in crate::session) async fn settings_guest(
        &self,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<GuestHome>>, CodexError> {
        let dependencies = self.dependencies();
        let Some(original) = &dependencies.guest else {
            return Ok(None);
        };
        let mut guest = Arc::clone(original);
        Arc::make_mut(&mut guest).require_running();
        if self.home().kind != CodexHomeKind::Switching {
            return Ok(Some(guest));
        }
        // Only the shared roots belong to this service. Its first account could be gone.
        Arc::make_mut(&mut guest).account = None;
        account_guest(
            &dependencies.spawner,
            &dependencies.command_search,
            &DESCRIPTOR,
            GuestTarget::Selected(&guest),
            Some((account, dependencies.account_registry.as_ref())),
        )
        .await
        .map(Some)
        .map_err(CodexError::Driver)
    }
}

impl CodexThreadSettings {
    /// Map a requested speed and compaction point on the service taking this attempt.
    /// A missing catalog cannot prevent a native start just to estimate a token limit.
    pub(super) async fn start_options(
        &self,
        params: &CreateSessionParams,
        service: &Arc<CodexService>,
        connection: &CodexAppServerConnection,
        loaded: &CodexLoadedServers,
    ) -> Result<(CodexCompactionSettings, Option<CodexServiceTierChange>), CodexError> {
        let speed = params.output_speed.as_ref().map(ProviderToken::as_str);
        let needs_tiers = needs_speed_catalog(speed);
        // A disabled project layer may select a different model at start. The
        // opening update resolves its tiers against the model in the actual reply.
        let pending = params.use_provider_model && loaded.model_pending;
        let model = if !params.use_provider_model {
            Some(&params.model)
        } else if pending {
            None
        } else {
            loaded.model.as_ref()
        };
        let estimate = !loaded.window.await_usage
            && !loaded.window.limit_unknown
            && params.auto_compact_percent.is_some();
        let catalog = if !pending && (needs_tiers || (model.is_none() && estimate)) {
            let read = if needs_tiers {
                read_codex_service_model_catalog(connection, None).await
            } else {
                read_codex_turn_catalog(connection, None, None)
                    .await
                    .map(|(rows, _)| rows)
            };
            match read {
                Ok(rows) => rows,
                Err(error) if needs_tiers => return Err(CodexError::Driver(error)),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Codex could not estimate the initial compaction point"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let model = model.or_else(|| {
            if catalog.is_empty() {
                return None;
            }
            read_default_model(&DESCRIPTOR.provider_id(), &catalog)
                .ok()
                .map(|row| &row.id)
        });
        let speed = match model {
            Some(model) => choose_speed(&catalog, model.as_str(), speed.map(str::to_owned)),
            None if needs_tiers => None,
            None => speed.map(str::to_owned),
        };
        let compaction = if !params.use_provider_model
            && !loaded.window.limit_unknown
            && (!loaded.window.await_usage || params.larger_window.is_some())
        {
            self.compaction
        } else if let Some(model) = model {
            CodexCompactionRequest {
                model: model.as_str(),
                larger_window: None,
                percent: params.auto_compact_percent,
                fixed_start_tokens: None,
                reported_window: None,
            }
            .resolve(service, loaded.window)
            .await
        } else {
            // Wait for native usage before a limit can require a configuration fork.
            let mut config = loaded.window;
            config.await_usage |= params.auto_compact_percent.is_some();
            CodexCompactionSettings {
                config,
                percent: params.auto_compact_percent,
                ..CodexCompactionSettings::default()
            }
        };
        Ok((
            compaction,
            compose_codex_service_tier(speed.as_deref()).map(CodexServiceTierChange),
        ))
    }

    /// The start reply names the model but no window. Keep a configured larger
    /// window only when the actual model offers it on this login.
    pub(super) async fn settle_started_model(
        &mut self,
        service: &Arc<CodexService>,
        model_id: ProviderToken,
    ) -> ResolvedModel {
        let larger_window = if let Some(configured) = self.compaction.config.model_context_window
            && let Some(selection) = CatalogSelection::current(service)
        {
            let windows = service
                .dependencies()
                .model_windows
                .read(service, Some(&selection), None)
                .await;
            windows
                .get(model_id.as_str())
                .filter(|_| selection.is_current(service))
                .and_then(|row| row.configured_larger_window(configured))
        } else {
            None
        };
        self.model = model_id.as_str().to_owned();
        self.model_context_window = larger_window.map(SafeInt::get);
        ResolvedModel {
            model_id,
            larger_window,
        }
    }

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
            self.effective_auto_memory(),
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

/// The thread settings refreshed with its profiles on a resume or fork.
pub(crate) struct CodexProfileRefresh {
    /// Window and compaction from the active account.
    pub(crate) compaction: CodexCompactionSettings,
    /// Effort for this project in the person's home.
    pub(crate) personal_effort: Option<ProviderToken>,
    /// A managed setting that prevented memory access, if any.
    pub(crate) memory_restriction: Option<ComposedText>,
}

/// The settings from Codex's own homes to carry into the session's profiles.
pub(crate) struct CodexPersonalPermissions {
    /// Each active deny from either home, including inherited entries.
    pub(crate) denies: Vec<CodexPersonalDeny>,
    /// Extra writable folders only the person's settings can add.
    pub(crate) writable_roots: Vec<FilesystemPath>,
    /// The settings read alongside the profile folders.
    pub(crate) refreshed: CodexProfileRefresh,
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
    let account = services
        .read_on_account_home(provider_account_id, guest, read_account)
        .await?;
    let mut personal = services
        .read_on_personal_folder(guest, PersonalFolderRead::Config, read_personal)
        .await?;
    personal.refreshed.compaction = account.refreshed.compaction;
    personal.refreshed.memory_restriction = personal
        .refreshed
        .memory_restriction
        .or(account.refreshed.memory_restriction);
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

#[derive(Default, Deserialize)]
struct SessionRequirements {
    #[serde(flatten)]
    permissions: CodexPermissionRequirements,
    #[serde(flatten)]
    features: FeatureRequirements,
}

async fn read_selected_permissions_on(
    service: Arc<CodexService>,
    working_directory: &Path,
    home: PermissionsHome<'_>,
) -> Result<CodexPersonalPermissions, CodexError> {
    let connection = service.connection()?;
    // A terminal copy needs the same layer order to identify the active denies.
    let folder =
        read_codex_config::<CodexSessionConfig>(&connection, Some(working_directory), true).await?;
    let requirements = read_codex_requirements::<SessionRequirements>(&connection)
        .await?
        .unwrap_or_default();
    let denies = resolve_active_denies(
        &folder.config.permissions,
        folder.layers.as_deref(),
        &requirements.permissions,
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
        refreshed: CodexProfileRefresh {
            memory_restriction: MemoryPolicy::read(
                &folder.config.memory,
                &folder.origins,
                &requirements.features,
            )
            .explanation(
                true,
                &folder.origins,
                &requirements.features,
                if service.dependencies().guest.is_some() {
                    PathRules::Posix
                } else {
                    PathRules::NATIVE
                },
            ),
            personal_effort: None,
            compaction: CodexCompactionSettings::default(),
        },
    };
    match home {
        PermissionsHome::Account(Some(request)) => {
            let window = folder
                .config
                .window
                .for_thread(folder.layers.as_deref(), request.larger_window.is_some());
            settings.refreshed.compaction = request.resolve(&service, window).await;
        }
        PermissionsHome::Account(None) | PermissionsHome::TerminalCopy => {}
        PermissionsHome::Personal => {
            settings.writable_roots = folder.personal_writable_roots()?;
            settings.refreshed.personal_effort = folder.config.model_reasoning_effort;
        }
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
