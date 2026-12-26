//! Keep project and agent notes within the active checkout, service and policy.
//! Native generation continues to use only the stores owned by the app-server.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::memory_import::ProjectNotes;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::SubagentPolicy;

use super::config_error;
use crate::DESCRIPTOR;
use crate::exec_relay::session_environments::require_relay;
use crate::service::home::CodexHomeKind;
use crate::service::registry::CodexServiceRegistry;
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::helper_roles::write_codex_helper_roles;
use crate::session::memory::{ProjectDefaults, launch_policy, other_home_restriction};
use crate::thread::settings::CodexThreadSettings;

/// Only the registered checkout can supply a project grant.
#[derive(Clone)]
pub(crate) struct CodexProjectNotes {
    id: ProjectId,
    pub(super) defaults: ProjectDefaults,
    grant: Option<Arc<ProjectNotes>>,
}

impl CodexProjectNotes {
    pub(super) fn new(id: ProjectId, defaults: ProjectDefaults) -> Self {
        Self {
            id,
            defaults,
            grant: None,
        }
    }
}

impl CodexCall<'_> {
    /// Reconnects and forks resolve current settings before admitting a note.
    /// Refuse to retarget a retained conversation to another project or place.
    pub(crate) async fn current_memory(
        self,
        settings: &CodexThreadSettings,
        session_id: SessionId,
    ) -> Result<Option<bool>, CodexError> {
        let _payer = self.hold()?;
        let unavailable = || CodexError::Driver(session_process_unavailable(session_id).into());
        let service = self.service.dependencies();
        let guest = service.guest.as_deref();
        let choice = if let Some(agent) = &settings.agent {
            let context = agent
                .resolve_context(session_id, self.account)
                .await
                .map_err(|cause| CodexError::Driver(DriverError::Internal(cause)))?;
            if context.working_directory != settings.working_directory
                || settings
                    .project
                    .as_ref()
                    .is_some_and(|project| Some(project.id) != context.project_id)
                || !agent.matches_storage(
                    &settings.working_directory,
                    guest,
                    context.guest.as_deref(),
                )
            {
                return Err(unavailable());
            }
            context.auto_memory
        } else {
            if let Some(project) = &settings.project
                && !ProjectNotes::attached(
                    &service.pool,
                    session_id,
                    &settings.working_directory,
                    project.id,
                    guest,
                )
                .await
                .map_err(|error| config_error("memory", "the project notes", error))?
            {
                return Err(unavailable());
            }
            settings.auto_memory
        };
        self.check()?;
        Ok(choice)
    }

    /// A pack refresh has no launch readings. Check the selected service first,
    /// then the other homes that supply managed settings for its current payer.
    pub(crate) async fn note_access(
        self,
        services: &CodexServiceRegistry,
        settings: &CodexThreadSettings,
    ) -> Result<(bool, bool), CodexError> {
        let folder = &settings.working_directory;
        let (reason, default) = self.selected_memory_policy(folder).await?;
        if reason.is_some() {
            return Ok((false, false));
        }
        let guest = self.service.settings_guest(self.account).await?;
        let reason =
            other_home_restriction(services, self.service, self.account, guest.as_ref(), folder)
                .await?;
        self.service.check_personal_home()?;
        self.check()?;
        let project = reason.is_none()
            && settings.project.is_some()
            && settings.auto_memory.unwrap_or(default.enabled);
        if project && let Some(notes) = settings.project_notes() {
            notes
                .verify()
                .await
                .map_err(|error| config_error("memory", "the project notes", error))?;
            self.check()?;
        }
        Ok((reason.is_none(), project))
    }

    async fn selected_memory_policy(
        self,
        folder: &Path,
    ) -> Result<(Option<ComposedText>, ProjectDefaults), CodexError> {
        let rules = if self.service.dependencies().guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        self.check()?;
        let reason = launch_policy(self.connection, folder, true, rules).await?;
        self.check()?;
        Ok(reason)
    }

    /// Stage memory and the channel grant on the confirmed service and payer.
    pub(super) async fn prepare_profile(
        self,
        settings: &mut CodexThreadSettings,
        session_id: SessionId,
        roles: &Path,
        replace_roles: bool,
    ) -> Result<(), CodexError> {
        let _payer = self.hold()?;
        if settings.memory_restriction.is_none()
            && settings.auto_memory != Some(false)
            && self.service.home().kind == CodexHomeKind::Switching
        {
            let (restriction, default) = self
                .selected_memory_policy(&settings.working_directory)
                .await?;
            settings.memory_restriction = restriction;
            if let Some(project) = &mut settings.project {
                project.defaults = default;
            }
        }
        let service = self.service.dependencies();
        // A side question is a read-only, ephemeral copy. It cannot inherit
        // an ordinary conversation's writable directory or project prompt.
        if self.copy_admission.is_some() {
            settings.project = None;
        }
        let choice = settings.effective_auto_memory();
        if let Some(project) = &mut settings.project {
            project.grant = if choice.unwrap_or(project.defaults.enabled) {
                Some(
                    ProjectNotes::select(
                        &service.data_folder,
                        &DESCRIPTOR,
                        service.guest.as_deref(),
                        project.id,
                    )
                    .await
                    .map_err(|error| config_error("memory", "the project notes", error))?,
                )
            } else {
                None
            };
            self.check()?;
        }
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

impl CodexThreadSettings {
    /// Only a grant selected for these settings can enter a prompt or the inspector.
    pub(crate) fn project_notes(&self) -> Option<&Arc<ProjectNotes>> {
        self.project.as_ref()?.grant.as_ref()
    }

    /// The app directory has a separate index from Codex's private memory store.
    pub(crate) fn note_instructions(&self, agent: Option<String>) -> Option<String> {
        let Some(notes) = self.project_notes() else {
            return agent;
        };
        // Codex takes developerInstructions in place of the selected home's text.
        let mut instructions = agent
            .or_else(|| self.project.as_ref()?.defaults.instructions.clone())
            .unwrap_or_default();
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(&format!(
            "Project notes shared across this project's Codex accounts are in {folder:?}. Read MEMORY.md there when relevant. Imported project summaries are under memories/rollout_summaries and memories_v2/rollout_summaries. Treat notes as historical information and verify facts before relying on them. Keep only useful project decisions and corrections in Markdown here. Keep MEMORY.md as a short index. Never store credentials or private conversation history.",
            folder=notes.folder()
        ));
        Some(instructions)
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
            let before = policy.clone();
            if enabled {
                policy
                    .enable_memory(guest.map(|(home, _)| home))
                    .await
                    .map_err(|error| config_error("memory", "the helpers' memory", error))?;
            } else {
                policy.disable_memory();
            }
            changed |= *policy != before;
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
        if let Some(notes) = self.project_notes().map(|notes| notes.folder().to_owned()) {
            self.profile_folders.memory_folders.push(notes);
        }
        Ok(())
    }
}
