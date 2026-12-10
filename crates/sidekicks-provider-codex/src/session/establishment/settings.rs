//! The settings a Codex session's conversation is started and resumed with: its folder, level,
//! profile folders with the person's own Codex denies, the commands' environment, its helpers'
//! role files, its tool servers and its memory switch, resolved afresh at every start and resume,
//! with the session's step bound read beside them.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::SessionSpawnContext;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, ResumeSessionParams, SessionToolServer, SubagentDefinition, SubagentPolicy,
};
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, SessionEnvironment, build_conversation_command_environment,
};
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::git::worktree::reads::read_record_named_by;

use crate::DESCRIPTOR;
use crate::config_read::permission_profiles::{
    read_codex_folder_permissions, resolve_active_denies,
};
use crate::exec_relay::compose_codex_command_channel_folder;
use crate::permission_level::{CodexPersonalDeny, CodexProfileFolders};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::establishment::CodexSessionEstablishment;
use crate::session::helper_roles::{
    read_codex_role_file_withheld_fields, write_codex_helper_roles,
};
use crate::thread::settings::CodexThreadSettings;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// What a start or a resume composes the conversation's settings from.
pub(super) struct CodexSettingsRequest<'params> {
    pub(super) session_id: SessionId,
    pub(super) model: &'params str,
    pub(super) larger_window: Option<SafeInt<1>>,
    pub(super) effort: Option<&'params RequestedEffort>,
    pub(super) execution_posture: Option<&'params ExecutionPosture>,
    pub(super) subagent_policy: Option<&'params SubagentPolicy>,
    pub(super) tool_servers: Option<&'params [SessionToolServer]>,
    pub(super) provider_account_id: &'params ProviderAccountId,
}

/// A conversation's settings, and the session's own bound on the steps one turn may take, both
/// read from one resolve of where the session runs.
pub(super) struct CodexComposedSettings {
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
        spawn_contexts
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
            .resolve_spawn_context(session_id, provider_account_id.clone())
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
        let credential_policy = dependencies
            .execution_postures
            .resolve_credential_policy(posture.credential_policy_ref().as_str())
            .await
            .map_err(|error| config_error("credentialPolicy", "the credential list", error))?;
        let personal_denies = read_codex_personal_denies(
            &dependencies.services,
            request.provider_account_id,
            &context.working_directory,
        )
        .await?;
        let git_entry = context.working_directory.join(GIT_ENTRY_NAME);
        let worktree_record = read_record_named_by(&git_entry).await.map_err(|error| {
            config_error("workingDirectory", "the worktree's own git folder", error)
        })?;
        // The account's own Codex home is the commands' too.
        let codex_home = context
            .account_folders
            .configuration_folder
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
                    base: &dependencies.base_environment,
                    every_project_rows: &context.every_project_rows,
                    project_rows: &context.project_rows,
                    reserved_names: &dependencies.reserved_names,
                    rules: PathRules::NATIVE,
                },
                descriptor: &DESCRIPTOR,
                deny_env_vars: credential_policy.deny_env_vars,
                credential_homes: &credential_homes,
            })
            .map_err(|error| config_error("environment", "the commands' environment", error))?;
        let definitions = match request.subagent_policy {
            Some(SubagentPolicy::Enabled { definitions, .. }) => definitions.as_slice(),
            Some(SubagentPolicy::Disabled {}) | None => &[],
        };
        let helper_roles = write_codex_helper_roles(
            &dependencies.helper_roles_folder,
            request.session_id,
            definitions,
        )
        .await
        .map_err(CodexError::Driver)?;
        report_withheld_definition_fields(definitions, request.provider_account_id);
        let thread_settings = CodexThreadSettings {
            working_directory: context.working_directory.clone(),
            model: request.model.to_owned(),
            // A resume sends the recorded figure whatever the catalog offers now; Codex refuses
            // one it cannot run, and that failure surfaces like any other.
            model_context_window: request.larger_window.map(SafeInt::get),
            effort: request.effort.cloned(),
            level: posture.permission_level(),
            profile_folders: CodexProfileFolders {
                working_directory: context.working_directory,
                git_common_folder: context.git_common_folder,
                worktree_record,
                // Codex denies a folder's whole tree and a file alike by its path.
                deny_paths: credential_policy
                    .deny_paths
                    .into_iter()
                    .map(|denied| denied.path)
                    .collect(),
                personal_denies,
                command_channel_folder: compose_codex_command_channel_folder(
                    &dependencies.command_channel_root,
                    request.session_id,
                ),
            },
            command_environment,
            subagent_policy: request.subagent_policy.cloned(),
            helper_roles,
            tool_servers: request.tool_servers.map_or_default(<[_]>::to_vec),
            // The daemon's spawn context carries no instructions for a conversation.
            base_instructions: None,
            auto_memory: context.auto_memory,
        };
        Ok(CodexComposedSettings {
            thread_settings,
            step_bound: context.step_bound,
        })
    }
}

// The denies of the profile Codex reports active for `working_directory`, on the account's own
// home and then on the person's own Codex folder, as the protected-path list reads them, each
// once, read through `config/read` and a throwaway conversation at each start: Codex merges the
// layers and picks the profile, and its `extends` chain is folded here. Fails as either read
// fails, Codex's own refusal of the profiles among them.
async fn read_codex_personal_denies(
    services: &CodexServiceRegistry,
    provider_account_id: &ProviderAccountId,
    working_directory: &Path,
) -> Result<Vec<CodexPersonalDeny>, CodexError> {
    let mut denies = services
        .read_on_account_home(provider_account_id, |service| {
            read_selected_denies_on(service, working_directory)
        })
        .await?;
    let personal_folder_denies = services
        .read_on_personal_folder(PersonalFolderRead::Probe, |service| {
            read_selected_denies_on(service, working_directory)
        })
        .await?;
    for deny in personal_folder_denies {
        if !denies.contains(&deny) {
            denies.push(deny);
        }
    }
    Ok(denies)
}

// The denies of the profile Codex reports active on `service`'s home for `working_directory`.
async fn read_selected_denies_on(
    service: Arc<CodexService>,
    working_directory: &Path,
) -> Result<Vec<CodexPersonalDeny>, CodexError> {
    let folder = read_codex_folder_permissions(&service, Some(working_directory)).await?;
    Ok(resolve_active_denies(&folder)?
        .into_iter()
        .map(|entry| CodexPersonalDeny {
            path: entry.path,
            subpath: entry.subpath,
        })
        .collect())
}

/// What a resume composes its conversation's settings from.
pub(super) fn compose_resume_settings_request(
    params: &ResumeSessionParams,
) -> CodexSettingsRequest<'_> {
    CodexSettingsRequest {
        session_id: params.session_id,
        model: params.model.as_str(),
        larger_window: params.larger_window,
        effort: params.effort.as_ref(),
        execution_posture: params.execution_posture.as_ref(),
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

// Reports each field of a helper definition its role file cannot carry, so the helper is known
// to run without it.
fn report_withheld_definition_fields(
    definitions: &[SubagentDefinition],
    provider_account_id: &ProviderAccountId,
) {
    for definition in definitions {
        for field in read_codex_role_file_withheld_fields(definition) {
            CodexTransportDiagnostic::SubagentDefinitionFieldWithheld {
                provider_account_id: Some(provider_account_id.clone()),
                definition_name: definition.name.clone(),
                field,
            }
            .report();
        }
    }
}
