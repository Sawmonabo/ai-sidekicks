//! The queue's first opening and the next turn of an interrupted step use the same agent,
//! workspace, and checked setup gates. Account changes refresh only the launch settings.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_agent::definition::run_start_resolution::check_agent_tools;
use sidekicks_contracts::agent::definition::ToolName;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::WorkflowAgentOpening;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::callback_tool::SessionCallbacks;
use sidekicks_provider::driver::contract::params_and_results::LeadReadParams;
use sidekicks_provider::driver::session_control::{StartingLevel, permission_level_not_offered};
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_session::agent_tree::agent_queue_handle;
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::queue_store::{
    NewQueueItem, QueueItemBody, QueueItemRecord, QueueMessageBody,
};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workflow::engine::ports::attached::AgentStepTools;
use sidekicks_workflow::engine::ports::{AgentStepRefusal, PortError};

use super::{QueueAdmission, WorkflowTurn};
use crate::admission::agent::{AgentInput, AgentStart};
use crate::recorder::{RecordedSend, SendRoute};
use crate::send::continue_words;

impl QueueAdmission {
    /// Resolves the step's own tool catalog before recording its run, including across providers.
    pub(in crate::admission) async fn prepare_agent(
        &self,
        session_id: SessionId,
        agent: &AgentSubscribeEntry,
        account: ProviderAccountId,
        opening: &WorkflowAgentOpening,
        tools: Option<&dyn AgentStepTools>,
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
        let working_folder = PathBuf::from(opening.working_folder.as_str());
        // The session may have been created on another mount. Ask about the workspace
        // selected for this step, including when restoring or starting a helper.
        let requested = opening.permission_level;
        let level = if requested == PermissionLevel::Reviewed {
            let workspace = prepared
                .workspace
                .as_ref()
                .ok_or("the workflow workspace is unavailable")?;
            let lead = self
                .deps
                .providers
                .lookup(&prepared.provider)?
                .read_lead(LeadReadParams {
                    requested_level: Some(requested),
                    place: workspace.place.clone(),
                    provider_account_id: session.provider_account_id.clone(),
                    working_folder: Some(working_folder.clone()),
                    model_id: Some(session.model.clone()),
                    larger_window: session.larger_window,
                    auto_compact_percent: None,
                })
                .await?
                .response;
            StartingLevel::confirmed_level(
                requested,
                &lead.modes,
                lead.sandbox_unavailable_reason.is_none(),
            )
            .ok_or_else(|| permission_level_not_offered(requested))?
        } else {
            requested
        };
        session.execution_posture = Some(compose_execution_posture(
            level,
            prepared.git_folder.clone(),
        ));
        session.output_schema = opening.output_schema.as_ref().map(|schema| {
            schema
                .as_map()
                .iter()
                .map(|(name, value)| (name.clone(), value.0.clone()))
                .collect()
        });
        let allowed = check_agent_tools(
            &self.deps.pool,
            &self.deps.providers,
            agent,
            session,
            &working_folder,
        )
        .await
        .map_err(|error| AgentStepRefusal(error.into_step_error()))?;
        super::tools::prepare(
            &self.deps.pool,
            session_id,
            &allowed,
            &mut session.callback_tools,
            opening,
            tools,
        )
        .await?;
        self.deps
            .provider_sessions
            .apply_agent_settings(session, agent, &working_folder);
        // The workflow's additional tools belong only to this launch.
        if let Some(list) = session
            .agent_settings
            .as_mut()
            .and_then(|settings| settings.tool_allowlist.as_mut())
        {
            for tool in session
                .callback_tools
                .iter()
                .flat_map(SessionCallbacks::allowed)
            {
                if let Some(name) = allowed.workflow_callback(&tool.name, true)
                    && !list.iter().any(|listed| listed.as_str() == name)
                {
                    list.push(ToolName::new(name)?);
                }
            }
        }
        Ok(prepared)
    }
}

impl WorkflowTurn {
    // One step owns the tools and workspace even if it changes accounts while queued.
    pub(in crate::admission) async fn prepare_on(
        &self,
        account: ProviderAccountId,
    ) -> Result<Arc<SessionProviderOpening>, PortError> {
        if let Some(prepared) = lock(&self.prepared)
            .as_ref()
            .filter(|prepared| prepared.create_params.provider_account_id == account)
        {
            return Ok(Arc::clone(prepared));
        }
        self.refresh_on(account).await
    }

    // A restored login can change Reviewed eligibility even on the same account.
    pub(in crate::admission) async fn refresh_on(
        &self,
        account: ProviderAccountId,
    ) -> Result<Arc<SessionProviderOpening>, PortError> {
        let prepared = Arc::new(
            self.admission
                .prepare_agent(
                    self.session_id,
                    &self.agent,
                    account,
                    &self.opening,
                    self.scope.tools.as_deref(),
                )
                .await?,
        );
        *lock(&self.prepared) = Some(Arc::clone(&prepared));
        Ok(prepared)
    }

    async fn opening_after_raise(&self) -> Result<QueueItemRecord, PortError> {
        let session_id = self.session_id;
        let run_id = self.run_id;
        let deps = &self.admission.deps;
        let _hold = deps.session_lock.hold_session(session_id).await;
        if let Some(waiting) = self
            .admission
            .read_waiting(run_id)
            .await?
            .into_iter()
            .next()
        {
            return Ok(waiting);
        }
        let (device_id, key) = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, PortError>(reader.query_row(
                    "SELECT b.spend_released_by, e.id FROM session_budgets b
                 JOIN session_events e ON e.session_id = b.session_id
                 WHERE b.session_id = ?1 AND e.run_id = ?2 AND e.type = ?3
                 ORDER BY e.sequence DESC LIMIT 1",
                    [
                        session_id.text().as_str(),
                        run_id.text().as_str(),
                        SessionEventType::AgentRunInterrupted.as_str(),
                    ],
                    |row| {
                        Ok((
                            text_column(row, 0, closed_word::<DeviceId>)?,
                            text_column(row, 1, ClientUuid::new)?,
                        ))
                    },
                )?)
            })
            .await?;
        let item = NewQueueItem {
            id: QueueItemId::try_from(mint_uuid_v7())?,
            session_id,
            child_handle: Some(agent_queue_handle(self.agent.agent_id)),
            target_run_id: run_id,
            body: QueueItemBody::Message(QueueMessageBody::words(continue_words())),
            device_id: Some(device_id),
            request_digest: None,
            client_idempotency_key: Some(key),
            replaces_queue_item_id: None,
            now: WireInstant::now(),
        };
        Ok(deps
            .recorder
            .record_send(RecordedSend {
                is_resend: false,
                cancel_before_queue: None,
                first_send: None,
                release: None,
                verdict: None,
                spend_limit: None,
                item,
                route: SendRoute::InterruptedChild,
                retries: None,
                attachments: Vec::new(),
            })
            .await?)
    }

    /// Runs setup and starts the provider before marking the opening delivered.
    pub(super) async fn start(self: &Arc<Self>, is_continue: bool) -> Result<(), PortError> {
        let account = self
            .admission
            .agent_account(self.session_id, self.agent.agent_id, &self.agent.binding)
            .await?;
        let prepared = self.prepare_on(account).await?;
        let workflow_run_id = self.opening.step.workflow_run_id;
        let message = Arc::new(
            if is_continue
                && self
                    .admission
                    .interrupt_trigger(self.session_id, self.run_id)
                    .await?
                    .as_deref()
                    == Some("spendLimit")
            {
                self.opening_after_raise().await?
            } else {
                self.message.clone()
            },
        );
        let turn = Arc::new(AgentStart {
            task_grant: None,
            admission: Arc::clone(&self.admission),
            driver: Arc::clone(&self.driver),
            session_id: self.session_id,
            run_id: self.run_id,
            agent: self.agent.clone(),
            input: AgentInput::Message(Arc::clone(&message)),
            prepared,
            working_folder: PathBuf::from(self.opening.working_folder.as_str()),
            parent: self.parent,
            workflow_run_id: Some(workflow_run_id),
            origin: OutboundTextOrigin::SystemNarration,
        });
        turn.start(is_continue).await?;
        if matches!(
            message.state,
            sidekicks_session::queue_store::RecordedQueueItemState::Queued
        ) {
            self.admission
                .record_admitted(&message, self.run_id)
                .await?;
        }
        Ok(())
    }
}
