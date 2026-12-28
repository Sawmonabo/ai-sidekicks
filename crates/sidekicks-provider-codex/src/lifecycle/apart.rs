//! Agent conversations on Codex. A thread has its own tools, settings and frame handling even
//! on the same service as its lead.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::agent_run::{
    AgentConversationStart, AgentPayerChanged, AgentRunDriver, AgentWorkspace, OpenAgentRunParams,
    report_initial_goal, resumed_agent_handle, stored_agent_handle,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, ProviderSessionHandle, SelectedModel, SessionGoalAction,
    SessionGoalParams, SessionGoalTarget, UpdatePermissionLevelParams,
};

use super::{CodexDriver, CodexDriverLink, CodexDriverParts, CodexSessions, internal};
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::service::home::CodexConversationHome;
use crate::session::lifecycle_call::{
    CodexAgentOpening, CodexLifecycleCall, let_go_codex_session_record,
};

impl AgentRunDriver for CodexDriver {
    fn open_agent_run(
        &self,
        params: OpenAgentRunParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>> {
        self.open_agent_run(params).boxed()
    }

    fn settle_agent(&self, agent_id: AgentId) -> BoxFuture<'_, Result<(), DriverError>> {
        self.settle_agent(agent_id).boxed()
    }

    fn close_agent_run(&self, run_id: RunId) -> BoxFuture<'_, Result<(), DriverError>> {
        self.close_agent_run(run_id).boxed()
    }

    fn starts_agent_process(
        &self,
        agent_id: AgentId,
        provider_account_id: ProviderAccountId,
        opening: Option<&CreateSessionParams>,
        workspace: Option<&AgentWorkspace>,
    ) -> BoxFuture<'_, bool> {
        let loaded = self
            .agents
            .live(agent_id)
            .and_then(|(session, parts)| parts.views.service(session));
        let proposed = opening.map(|session| {
            (
                self.registry
                    .conversation_place(session.session_id, workspace),
                CodexConversationHome::for_pin(session.account_pin),
            )
        });
        async move {
            let service = if loaded.is_some() {
                loaded
            } else if let Some((location, home)) = proposed {
                let Ok(place) = location.await else {
                    return true;
                };
                self.registry
                    .registered_service(&provider_account_id, home, place.as_ref())
            } else {
                None
            };
            service.is_none_or(|service| {
                service.personal_home_changed() || service.connection().is_err()
            })
        }
        .boxed()
    }

    fn needs_helper_resume(&self, agent_id: AgentId) -> bool {
        self.agents.live(agent_id).is_none()
    }

    fn agent_process_id(&self, agent_id: AgentId) -> Option<u32> {
        self.agent_process_id(agent_id)
    }
}

impl CodexDriver {
    /// Opens an independent conversation on this account's service.
    pub(crate) async fn open_agent_run(
        &self,
        params: OpenAgentRunParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        // The service reports connection and process changes through the shared driver link.
        self.parts()?;
        let binding = params.binding_id.clone();
        let admission = Arc::clone(&params.admission);
        let session_id = params.session.session_id;
        let has_initial_goal = params.goal.is_some();
        let resolver = self.ports.spawn_contexts.require_port().map_err(internal)?;
        self.agents
            .open(params, resolver, |agent, start, existing| async move {
                if let Some(parts) = existing {
                    let unavailable = || session_process_unavailable(session_id);
                    let AgentConversationStart::Resume(resume) = start else {
                        return Err(unavailable().into());
                    };
                    let (mut params, handle) = *resume;
                    // Hook checks are bound to the definition this driver was composed with.
                    if params.agent_settings != agent.agent_settings {
                        return Err(unavailable().into());
                    }
                    let desired = params.execution_posture.clone().ok_or_else(unavailable)?;
                    // A failed redial can leave the bridge alive without a thread.
                    // A fork or move may have changed its stored leg in the meantime.
                    if parts.slots.describe_holder(session_id).is_none() {
                        parts.config_forks.join(session_id).await;
                        let claim = parts.slots.claim_establishing(session_id).await?;
                        if claim.live().is_none() {
                            let leg = parts
                                .engine
                                .read_session_leg(
                                    session_id,
                                    crate::DESCRIPTOR.provider_id(),
                                    Some(agent.agent_id),
                                )
                                .await
                                .map_err(DriverError::Internal)?
                                .ok_or_else(unavailable)?;
                            if leg.spawn_config.provider_account_id != params.provider_account_id {
                                return Err(AgentPayerChanged.into());
                            }
                            let handle = stored_agent_handle(leg).ok_or_else(unavailable)?;
                            params.resume_handle.clone_from(&handle.resume_handle);
                            params.runtime_metadata.clone_from(&handle.runtime_metadata);
                            let answer = self
                                .resume_claimed(&parts, claim, params, Some(&admission))
                                .await?;
                            return Ok((parts, resumed_agent_handle(handle, answer)?));
                        }
                    }
                    // A login may need this queue to record its payer before the
                    // new run can bind. Wait outside the actor and the session slot.
                    loop {
                        let prepared = parts
                            .change_before_turn(session_id, |admission, reply| {
                                CodexLifecycleCall::PrepareAgent {
                                    admission,
                                    account: params.provider_account_id.clone(),
                                    selected: SelectedModel {
                                        model: params.model.as_str().to_owned(),
                                        larger_window: params.larger_window,
                                        effort: params.effort.clone(),
                                    },
                                    params: UpdatePermissionLevelParams {
                                        session_id,
                                        execution_posture: desired.clone(),
                                        is_provider_reported: false,
                                        check: None,
                                    },
                                    handle: Box::new(handle.clone()),
                                    reply,
                                }
                            })
                            .await?;
                        match prepared {
                            CodexAgentOpening::Changing(landing) => landing.await,
                            CodexAgentOpening::Ready(handle, lease) => {
                                let _ = admission.set(Box::new(lease));
                                return Ok((parts, *handle));
                            }
                        }
                    }
                }
                let ports = self.ports.for_agent();
                if agent
                    .agent_settings
                    .as_ref()
                    .is_some_and(|settings| settings.tool_allowlist.is_some())
                {
                    ports.tool_server_route.require_port().map_err(internal)?;
                }
                let sessions = CodexSessions::new(
                    &ports,
                    &self.registry,
                    &self.shell_lines,
                    &self.background_work,
                    &self.shells,
                    &self.tasks,
                    Some(Arc::clone(&agent)),
                );
                let link = Arc::new(CodexDriverLink::default());
                let parts = Arc::new(self.compose(&sessions, &ports, &link, Some(agent))?);
                link.set(&parts);
                let handle = match start {
                    AgentConversationStart::Create(params) => {
                        let session_id = params.session_id;
                        let handle = self
                            .create_conversation(&parts, *params, Some((binding, &admission)))
                            .await?;
                        // A refused first attempt must leave no resumable binding. The actual
                        // goal still checks the settled thread at the moment of mutation.
                        if has_initial_goal
                            && let Err(error) = parts.goals.check_initial_goal(session_id).await
                        {
                            self.close_conversation(&parts, session_id).await;
                            return Err(error.into());
                        }
                        handle
                    }
                    AgentConversationStart::Resume(resume) => {
                        let (params, handle) = *resume;
                        let claim = parts.slots.claim_establishing(session_id).await?;
                        let answer = self
                            .resume_claimed(&parts, claim, params, Some(&admission))
                            .await?;
                        resumed_agent_handle(handle, answer)?
                    }
                };
                Ok((parts, handle))
            })
            .await
    }

    /// The process shared by the threads on this account's service, where it is pinned.
    pub(crate) fn agent_process_id(&self, agent_id: AgentId) -> Option<u32> {
        let (session_id, parts) = self.agents.live(agent_id)?;
        Some(
            parts
                .views
                .service(session_id)?
                .process_identity()?
                .process_id,
        )
    }

    /// Fails if this conversation is no longer attached to a running service.
    pub(crate) async fn settle_agent(&self, agent_id: AgentId) -> Result<(), DriverError> {
        let (session_id, parts) = self
            .agents
            .live(agent_id)
            .ok_or_else(|| DriverError::Internal("The agent has no open conversation.".into()))?;
        while let Some(service) = parts.views.service(session_id) {
            service.when_back().await;
            parts.slots.settle(session_id).await;
            if service.is_coming_back() {
                continue;
            }
            if service.is_serving()
                && let Ok(queue) = parts.slots.require_live(session_id)
                && service
                    .attached_agents()
                    .iter()
                    .any(|agent| agent.same_receiver(&queue))
            {
                return Ok(());
            }
            break;
        }
        Err(session_process_unavailable(session_id).into())
    }

    /// The conversation running this turn, or the parent of a native helper.
    pub(crate) fn run_parts(&self, run_id: RunId) -> Result<Arc<CodexDriverParts>, DriverError> {
        match self.agents.running(run_id).or_else(|| {
            self.agents.find(|parts| {
                parts.run_routes.session_id_for(run_id).is_some()
                    || parts.run_routes.has_helper_route(run_id)
            })
        }) {
            Some(parts) => Ok(parts),
            None => self.parts().cloned(),
        }
    }

    /// Starts the bound run before setting a fresh goal so Codex steers this same turn.
    pub(crate) async fn start_run(&self, params: StartRunParams) -> Result<(), DriverError> {
        let target = SessionGoalTarget {
            session_id: params.opening.session_id,
            independent_agent: Some(params.opening.agent_id),
        };
        let run_id = params.run_id;
        let parts = self.run_parts(run_id)?;
        let dispatch = parts
            .ports
            .inbound_dispatch
            .require_port()
            .map_err(internal)?;
        let agent_opening = if parts.independent_agent == Some(params.opening.agent_id) {
            Some(
                self.agents
                    .opened_handle(run_id, &params.opening.binding_id)
                    .ok_or_else(|| session_process_unavailable(params.opening.session_id))?,
            )
        } else {
            None
        };
        parts
            .run_start
            .start_run(params, agent_opening, None)
            .await?;
        if let Some(goal) = self.agents.take_goal(run_id) {
            let result = parts
                .goals
                .run(SessionGoalParams {
                    target,
                    action: SessionGoalAction::Set {
                        text: goal,
                        is_saved: true,
                    },
                })
                .await
                .map_err(DriverError::from);
            report_initial_goal(dispatch.as_ref(), target.session_id, result).await;
        }
        Ok(())
    }

    /// Lets go of this agent's thread and any native helpers it started after the last run.
    pub(crate) async fn close_agent_run(&self, run_id: RunId) -> Result<(), DriverError> {
        self.agents
            .close(run_id, |session_id, parts| async move {
                self.close_conversation(&parts, session_id).await;
            })
            .await;
        Ok(())
    }

    /// At shutdown the service has already closed. Leave a resumable conversation intact.
    pub(super) async fn release_agent_on_stop(&self, run_id: RunId) {
        self.agents
            .close(run_id, |session_id, parts| async move {
                let claim = parts.slots.claim_closing(session_id).await;
                if let Some(inbound) = claim.live() {
                    let_go_codex_session_record(&inbound, CodexRecordExit::SessionContinues).await;
                    claim.vacate();
                }
            })
            .await;
    }
}
