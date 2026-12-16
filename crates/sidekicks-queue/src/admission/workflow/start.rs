//! The queue's first opening and the next turn of an interrupted step use the same agent,
//! account, workspace, and checked setup gates.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_agent::definition::run_start_resolution::prepare_agent_tools;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::WorkflowAgentOpening;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_workflow::engine::ports::{AgentStepRefusal, PortError};

use super::{QueueAdmission, WorkflowTurn};
use crate::admission::agent::AgentStart;

impl QueueAdmission {
    /// Resolves the step's own tool catalog before recording its run, including across providers.
    pub(super) async fn prepare_agent(
        &self,
        session_id: SessionId,
        agent: &AgentSubscribeEntry,
        account: ProviderAccountId,
        opening: &WorkflowAgentOpening,
    ) -> Result<SessionProviderOpening, PortError> {
        let mut prepared = self
            .deps
            .provider_sessions
            .compose(
                session_id,
                Some(SessionLead {
                    agent_id: agent.agent_id,
                    binding: agent.binding.clone(),
                }),
                account,
                OpeningSource::Workflow(opening.step.workflow_run_id),
            )
            .await?;
        let session = &mut prepared.create_params;
        session.execution_posture = Some(compose_execution_posture(
            opening.permission_level,
            prepared.git_folder.clone(),
        ));
        session.output_schema = opening.output_schema.as_ref().map(|schema| {
            schema
                .as_map()
                .iter()
                .map(|(name, value)| (name.clone(), value.0.clone()))
                .collect()
        });
        let working_folder = PathBuf::from(opening.working_folder.as_str());
        prepare_agent_tools(&self.deps.providers, agent, session, &working_folder)
            .await
            .map_err(|error| AgentStepRefusal(error.into_step_error()))?;
        // A workflow has no session callbacks unless it explicitly lists them.
        if agent
            .resolved_configuration
            .as_ref()
            .is_none_or(|saved| saved.tool_allowlist.is_none())
            && let Some(tools) = &mut session.callback_tools
        {
            tools.clear();
        }
        Ok(prepared)
    }
}

impl WorkflowTurn {
    /// Runs setup and starts the provider before marking the opening delivered.
    pub(super) async fn start(self: &Arc<Self>, is_continue: bool) -> Result<(), PortError> {
        let prepared = self
            .prepared
            .get_or_try_init(|| async {
                self.admission
                    .prepare_agent(
                        self.session_id,
                        &self.agent,
                        self.account.clone(),
                        &self.opening,
                    )
                    .await
                    .map(Arc::new)
            })
            .await?;
        let workflow_run_id = self.opening.step.workflow_run_id;
        Arc::new(AgentStart {
            admission: Arc::clone(&self.admission),
            driver: Arc::clone(&self.driver),
            session_id: self.session_id,
            run_id: self.run_id,
            agent: self.agent.clone(),
            message: self.message.clone(),
            prepared: Arc::clone(prepared),
            working_folder: PathBuf::from(self.opening.working_folder.as_str()),
            parent: RunId::new(workflow_run_id.text().as_str())?,
            workflow_run_id: Some(workflow_run_id),
        })
        .start(is_continue)
        .await
    }
}
