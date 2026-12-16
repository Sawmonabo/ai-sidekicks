//! An agent step's conversation belongs to its run. Its resume can only come from that agent's
//! own leg, even when a lead has a newer leg in the same session.

use std::path::PathBuf;

use rusqlite::Connection;
use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, prepare_agent_tools,
};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{ProviderWarningSource, SessionNotice};
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::OpenAgentRunParams;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::contract::params_and_results::{
    ObservedBinding, SpawnedVersionBindingCarriers,
};
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverGoalResult, ProviderSessionHandle, SetSessionGoalParams,
};
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, mint_runtime_binding_id,
};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::console_state::read_session_auto_memory;
use sidekicks_session::console_state::read_session_mode;
use sidekicks_session::directory::provider_port::SessionProviderOpening;
use sidekicks_session::run::agent::RunAgentReadError;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workspace::working_folder::read_working_folder;

use super::errors::ProviderSessionError;
use super::{ProviderSessions, spawn_config_of};

// A definition's settings are fixed at the lead's birth. Its folder and memory switch
// follow the session across a move or a restart.
pub(super) struct LeadOpening {
    mode: SessionMode,
    saved: Option<(AgentSubscribeEntry, PathBuf, bool)>,
}

impl LeadOpening {
    pub(super) fn read(
        reader: &Connection,
        session_id: SessionId,
        agent_id: AgentId,
    ) -> Result<Self, ProviderSessionError> {
        let mode = read_session_mode(reader, &session_id)?;
        let agent = read_agent_row(reader, &agent_id)?
            .filter(|row| row.session_id == session_id)
            .ok_or(RunAgentReadError::NoAgentBinding {
                session_id,
                agent_id,
            })?;
        let saved = if agent.resolved_configuration.is_some() {
            let folder = read_working_folder(reader, &session_id)
                .map_err(|cause| ProviderSessionError::Compose {
                    session_id,
                    cause: Box::new(cause),
                })?
                .working_folder
                .ok_or_else(|| ProviderSessionError::Compose {
                    session_id,
                    cause: "the lead has no working folder".into(),
                })?;
            let auto_memory = read_session_auto_memory(reader, &session_id)?.unwrap_or(true);
            Some((
                compose_agent_entry(agent, ObservedBinding::default()),
                folder,
                auto_memory,
            ))
        } else {
            None
        };
        Ok(Self { mode, saved })
    }

    pub(super) async fn apply(
        self,
        sessions: &ProviderSessions,
        opening: &mut SessionProviderOpening,
    ) -> Result<(), ProviderSessionError> {
        let session = &mut opening.create_params;
        session.mode = self.mode;
        if let Some((mut agent, folder, auto_memory)) = self.saved {
            // A switch opens on its destination before it changes the saved binding.
            agent.binding.provider_name = opening.provider.clone();
            prepare_agent_tools(&sessions.deps.providers, &agent, session, &folder)
                .await
                .map_err(AgentResolutionError::into_refusal)?;
            sessions
                .apply_agent_settings(session, &agent, &folder, auto_memory)
                .await
                .map_err(|cause| ProviderSessionError::Compose {
                    session_id: session.session_id,
                    cause: Box::new(cause),
                })?;
        }
        Ok(())
    }
}

impl ProviderSessions {
    /// Sets a saved lead's goal on its first running turn. The provider has already taken the
    /// opening message, so a refusal posts a notice without returning that message for a retry.
    pub(crate) async fn set_initial_goal(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
        goal: String,
    ) {
        let params = SetSessionGoalParams::new(session_id, goal);
        let details = match driver.set_session_goal(params).await {
            Ok(DriverGoalResult::Applied {}) => return,
            Ok(DriverGoalResult::Degraded { fallback_action }) => {
                fallback_action.and_then(|words| read_provider_words(words.as_str()))
            }
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "the saved lead's goal failed"
                );
                read_provider_failure_words(&error)
                    .cloned()
                    .or_else(|| match &error {
                        DriverError::Refused(refusal) => read_provider_words(&refusal.message),
                        _ => None,
                    })
            }
        };
        let notice = SessionNotice::ProviderWarning {
            session_id,
            source: ProviderWarningSource::Warning,
            text: read_provider_words("The saved sidekick’s goal could not be set."),
            details,
        };
        if let Err(error) = self
            .append_notice(session_id, notice, Vec::new(), None)
            .await
        {
            tracing::error!(
                %session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "the notice of a refused goal could not be posted"
            );
        }
    }

    async fn apply_agent_settings(
        &self,
        session: &mut CreateSessionParams,
        agent: &AgentSubscribeEntry,
        folder: &std::path::Path,
        auto_memory: bool,
    ) -> std::io::Result<()> {
        if let Some(saved) = &agent.resolved_configuration {
            session.agent_settings = Some(
                sidekicks_agent::definition::memory::agent_settings(
                    &self.deps.data_folder,
                    folder,
                    &agent.name,
                    saved,
                    auto_memory,
                )
                .await?,
            );
        }
        Ok(())
    }

    /// Opens a run's isolated conversation with the cursor installed before provider output.
    pub(crate) async fn open_agent(
        &self,
        driver: &dyn ProviderDriver,
        run_id: RunId,
        agent: &AgentSubscribeEntry,
        opening: &SessionProviderOpening,
        working_folder: PathBuf,
        posture: ExecutionPosture,
    ) -> Result<RuntimeBindingId, PortError> {
        let mut session = opening.create_params.clone();
        let session_id = session.session_id;
        let account = session.provider_account_id.clone();
        let provider = opening.provider.clone();
        let _account = self
            .hold_start_account_free(session_id, provider.clone(), account.clone())
            .await?;
        let _transition = self.deps.transition_lock.acquire(session_id).await;
        self.refuse_ended(session_id).await?;
        self.refuse_stopping(session_id)?;
        let contract_version = self
            .deps
            .providers
            .contract_version(&provider)?
            .ok_or_else(|| ProviderSessionError::NoContractVersion {
                provider: provider.clone(),
            })?;
        let resume = read_agent_leg(
            &self.deps.pool,
            &*self.deps.read_damaged_from_sequence,
            session_id,
            agent.agent_id,
            provider.clone(),
        )
        .await?
        .and_then(|leg| {
            let resume_handle = leg.resume_handle?;
            Some(ProviderSessionHandle {
                provider_session_id: resume_handle.clone(),
                resume_handle,
                spawned_version: SpawnedVersionBindingCarriers {
                    cli_version: leg.cli_version,
                    resolved_executable_path: PathBuf::from(leg.resolved_executable_path),
                },
                runtime_metadata: leg.runtime_metadata,
            })
        });
        let configuration = agent.resolved_configuration.as_ref();
        if configuration.is_some() {
            let auto_memory = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, ProviderSessionError>(
                        read_session_auto_memory(reader, &session_id)?.unwrap_or(true),
                    )
                })
                .await?;
            self.apply_agent_settings(&mut session, agent, &working_folder, auto_memory)
                .await?;
        }
        let binding_id = mint_runtime_binding_id();
        let cursors = &self.deps.binding_cursors;
        cursors
            .open_binding(
                session_id,
                binding_id.clone(),
                run_id,
                provider.clone(),
                account.clone(),
            )
            .await?;
        session.execution_posture = Some(posture);
        session.on_mcp_server_status =
            (opening.function_legs_for)(&binding_id).on_mcp_server_status;
        let spawn_config = spawn_config_of(&session);
        let params = OpenAgentRunParams {
            run_id,
            binding_id: binding_id.clone(),
            session,
            working_folder,
            git_common_folder: opening
                .git_folder
                .as_ref()
                .map(|path| PathBuf::from(path.as_str())),
            goal: configuration.and_then(|saved| saved.goal.clone()),
            resume,
        };
        let handle = match driver.open_agent_run(params).await {
            Ok(handle) => handle,
            Err(error) => {
                cursors.forget_binding(&binding_id);
                return Err(error.into());
            }
        };
        cursors
            .record_opened_binding(CreateRuntimeBindingInput {
                id: binding_id.clone(),
                run_id,
                provider_name: provider,
                contract_version,
                spawned_version: handle.spawned_version,
                resume_handle: Some(handle.resume_handle),
                spawn_config,
                runtime_metadata: handle.runtime_metadata,
            })
            .await?;
        driver.settle_agent(agent.agent_id).await?;
        Ok(binding_id)
    }
}
