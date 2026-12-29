//! An agent step's conversation belongs to its run. Its resume can only come from that agent's
//! own leg, even when a lead has a newer leg in the same session.

use std::path::PathBuf;

use rusqlite::Connection;
use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, prepare_agent_tools,
};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::children::AgentChildRunControlRefusedReason;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::{
    AgentPayerChanged, OpenAgentRunParams, OpeningBinding, initial_goal_warning,
    stored_agent_handle,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_provider::driver::error_causes::{RecoveryOrigin, RecoveryTarget};
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
};
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, mint_runtime_binding_id,
};
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::directory::provider_port::SessionProviderOpening;
use sidekicks_session::queue_store::HelperFollowup;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workspace::run_setup_gates::{RunSetupContext, RunSetupGate as _};
use sidekicks_workspace::working_folder::read_working_folder;

use super::errors::ProviderSessionError;
use super::{ProviderSessions, spawn_config_of};
use crate::admission::agent::AgentOpening;
use crate::admission::followup_owner;
use crate::error::QueueError;
use crate::refusals::conversation_unavailable;

// Read the lead snapshot committed at birth or on another Try it. Its folder and
// memory switch follow the session across a move or a restart.
pub(super) struct LeadOpening {
    saved: Option<(AgentSubscribeEntry, PathBuf)>,
}

impl LeadOpening {
    pub(super) fn read(
        reader: &Connection,
        session_id: SessionId,
        agent_id: AgentId,
    ) -> Result<Self, ProviderSessionError> {
        let agent = read_agent_row(reader, &agent_id)?
            .filter(|row| row.session_id == session_id)
            .ok_or(ProviderSessionError::RunAgent {
                session_id,
                cause: RunAgentReadError::NoAgentBinding {
                    session_id,
                    agent_id,
                },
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
            Some((
                compose_agent_entry(agent, ObservedBinding::default()),
                folder,
            ))
        } else {
            None
        };
        Ok(Self { saved })
    }

    pub(super) async fn apply(
        self,
        sessions: &ProviderSessions,
        opening: &mut SessionProviderOpening,
    ) -> Result<(), ProviderSessionError> {
        let session = &mut opening.create_params;
        if let Some((mut agent, folder)) = self.saved {
            // A switch opens on its destination before it changes the saved binding.
            agent.binding.provider_name = opening.provider.clone();
            prepare_agent_tools(
                &sessions.deps.pool,
                &sessions.deps.providers,
                &agent,
                session,
                &folder,
            )
            .await
            .map_err(AgentResolutionError::into_refusal)?;
            sessions.apply_agent_settings(session, &agent, &folder);
        }
        Ok(())
    }
}

impl ProviderSessions {
    /// A new delivery must reach the agent whose current conversation still owns the helper.
    /// Receipts for earlier attempts remain valid even after a switch.
    pub(crate) async fn followup_recipient(
        &self,
        session: SessionId,
        run: RunId,
        helper: &HelperFollowup,
        driver: &dyn ProviderDriver,
    ) -> Result<AgentId, DriverError> {
        let unavailable =
            || conversation_unavailable(AgentChildRunControlRefusedReason::ProviderRefused);
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session, None);
        let original = helper.clone();
        let recipient = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let (agent, child) =
                    RunAgentReader::new(&snapshot).read_conversation_binding(&session, &run)?;
                let owner = followup_owner(&snapshot, session, &original, bound)?;
                Ok::<_, QueueError>(owner.filter(|id| child.is_none() && *id == agent.agent_id))
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let providers = &self.deps.providers;
        if !providers.matches_driver(&helper.provider, driver)?
            || driver.has_held_helper(helper.child_run_id)
        {
            return Err(unavailable().into());
        }
        recipient.ok_or_else(|| unavailable().into())
    }

    /// Sets a saved lead's goal on its first running turn. The provider has already taken the
    /// opening message, so a refusal posts a notice without returning that message for a retry.
    pub(crate) async fn set_initial_goal(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
        goal: String,
    ) {
        let params = SessionGoalParams {
            selected: None,
            target: SessionGoalTarget::lead(session_id),
            action: SessionGoalAction::Set {
                text: goal,
                is_saved: true,
            },
        };
        let Some(notice) = initial_goal_warning(session_id, driver.run_session_goal(params).await)
        else {
            return;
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

    /// Applies the saved definition before admission weighs the requested process settings.
    pub(crate) fn apply_agent_settings(
        &self,
        session: &mut CreateSessionParams,
        agent: &AgentSubscribeEntry,
        folder: &std::path::Path,
    ) {
        if let Some(saved) = &agent.resolved_configuration {
            session.agent_settings = Some(sidekicks_agent::definition::memory::agent_settings(
                self.deps.data_folder.path(),
                folder,
                &agent.name,
                saved,
            ));
        }
    }

    /// Opens a run's isolated conversation with its cursor installed before provider output.
    /// None means a payer changed before opening and no input has been submitted.
    pub(crate) async fn open_agent(
        &self,
        driver: &dyn ProviderDriver,
        run_id: RunId,
        agent: &AgentSubscribeEntry,
        opening: &SessionProviderOpening,
        working_folder: PathBuf,
        source: AgentOpening<'_>,
    ) -> Result<Option<RuntimeBindingId>, PortError> {
        let (origin, expected_handle, reattach, launch) = match source {
            AgentOpening::Turn {
                origin,
                expected_handle,
                account,
                parent,
            } => (origin, expected_handle, None, Some((account, parent))),
            AgentOpening::Helper(leg) => (
                RecoveryOrigin::RunStart,
                Some(
                    leg.resume_handle
                        .as_deref()
                        .ok_or("the agent cannot resume")?,
                ),
                Some(leg),
                None,
            ),
        };
        let mut session = opening.create_params.clone();
        let session_id = session.session_id;
        let account = session.provider_account_id.clone();
        let provider = opening.provider.clone();
        // A helper reattaches inside run_with_lead_free. Never wait again for a
        // provider switch or a session transition while holding the queue.
        let holds = if let Some((held, parent)) = launch {
            if !held.covers(&provider, &account) {
                return Ok(None);
            }
            let transition = self.hold_start(session_id).await?;
            Some((transition, parent))
        } else {
            None
        };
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
        .await?;
        if resume
            .as_ref()
            .is_some_and(|leg| leg.spawn_config.provider_account_id != account)
        {
            if agent.binding.provider_account_id.is_none() {
                return Ok(None);
            }
            return Err("the agent's pinned conversation is no longer available".into());
        }
        if let Some(handle) = expected_handle
            && !resume.as_ref().is_some_and(|leg| {
                leg.resume_handle.as_deref() == Some(handle)
                    && reattach.is_none_or(|saved| leg.id == saved.id && leg.run_id == run_id)
            })
        {
            return Err("the agent's approved conversation is no longer available".into());
        }
        let resume = resume.and_then(stored_agent_handle);
        // The level may have changed while the account was busy. The transition
        // hold now keeps this opening stable while its process is selected.
        if let Some((_, parent)) = &holds {
            let postures = &self.deps.execution_postures;
            let current = postures
                .resolved_posture_for(&run_id)
                .ok_or(ProviderSessionError::NoPosture { session_id })?;
            if parent.workflow_run_id.is_some()
                && let Some(selected) = &session.execution_posture
                && selected.permission_level() != current.permission_level()
            {
                // The account changed during setup. Recheck just the step's own grant,
                // leaving the original checkout and every other gate intact.
                postures
                    .assert_run_ready(&RunSetupContext {
                        session_id,
                        run_id,
                        workspace_id: parent.workspace_id,
                        parent_run: Some(*parent),
                        opening_words: None,
                        execution_posture: selected.clone(),
                    })
                    .await?;
            }
            session.execution_posture = postures.resolved_posture_for(&run_id);
        }
        if session.execution_posture.is_none() {
            return Err(ProviderSessionError::NoPosture { session_id }.into());
        }
        let configuration = agent.resolved_configuration.as_ref();
        let binding_id = mint_runtime_binding_id();
        let cursors = &self.deps.binding_cursors;
        let unrecorded = if let Some(leg) = reattach {
            Some(
                cursors
                    .open_relaunch(session_id, leg, binding_id.clone())
                    .await?,
            )
        } else {
            cursors
                .open_binding(
                    session_id,
                    binding_id.clone(),
                    run_id,
                    provider.clone(),
                    account.clone(),
                )
                .await?;
            None
        };
        session.on_mcp_server_status =
            (opening.function_legs_for)(&binding_id).on_mcp_server_status;
        let spawn_config = spawn_config_of(&session);
        let admission = OpeningBinding::new(binding_id.clone());
        let params = OpenAgentRunParams {
            opening: admission.clone(),
            run_id,
            delivery: cursors.hold_agent_delivery(&binding_id)?,
            name: agent.name.clone(),
            session,
            working_folder,
            workspace: opening.workspace.clone(),
            git_common_folder: opening
                .git_folder
                .as_ref()
                .map(|path| PathBuf::from(path.as_str())),
            goal: configuration.and_then(|saved| saved.goal.clone()),
            resume,
        };
        if let Err(stopped) = self.refuse_stopping(session_id) {
            cursors.forget_binding(&binding_id);
            return Err(stopped.into());
        }
        let handle = match driver.open_agent_run(params).await {
            Ok(handle) => handle,
            Err(DriverError::Internal(error))
                if error.is::<AgentPayerChanged>()
                    && agent.binding.provider_account_id.is_none() =>
            {
                cursors.forget_binding(&binding_id);
                return Ok(None);
            }
            Err(error) => {
                cursors.forget_binding(&binding_id);
                drop(admission);
                if reattach.is_some() {
                    return Err(error.into());
                }
                drop(holds);
                self.post_open_action(
                    session_id,
                    &error,
                    RecoveryTarget::Independent(&agent.name),
                    origin,
                )
                .await;
                return Err(error.into());
            }
        };
        if expected_handle.is_some_and(|expected| expected != handle.resume_handle) {
            cursors.forget_binding(&binding_id);
            drop(admission);
            driver.close_agent_run(run_id).await?;
            return Err("the agent opened a different conversation".into());
        }
        // The epoch continues on the original run. Record today's composed
        // settings so a later redial cannot restore withdrawn access.
        let recorded = cursors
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
            .await;
        drop(admission);
        if let Err(unrecorded) = recorded {
            // Without the row, the run's end cannot look up the driver to close it.
            return Err(match driver.close_agent_run(run_id).await {
                Ok(()) => unrecorded.into(),
                Err(close) => {
                    CleanupFailures::new(unrecorded, vec![close], "recording the agent's binding")
                        .into()
                }
            });
        }
        drop(unrecorded);
        if let Err(error) = driver.settle_agent(agent.agent_id).await {
            if reattach.is_some() {
                driver.close_agent_run(run_id).await?;
            }
            return Err(error.into());
        }
        Ok(Some(binding_id))
    }
}
