//! Claude Code processes for agents working alongside a session's lead.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::{
    AgentConversationStart, AgentRunDriver, OpenAgentRunParams, resumed_agent_handle,
};
use sidekicks_provider::driver::agent_tools::{AgentToolCaller, AgentToolRoute};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, CreateSessionParams, ProviderSessionHandle, SessionCloseCause,
};
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use tokio::time::timeout_at;

use super::{ClaudeDriver, ClaudeSessionParts, internal};
use crate::run::routes::ClaudeRunRoute;
use crate::run::start::claude_session_unavailable;
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::state::ClaudeToolCallThread;
use crate::session::tool_server_calls::CLAUDE_TOOL_USE_ID_META_KEY;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;

impl AgentRunDriver for ClaudeDriver {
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
        self.close_agent(run_id, SessionCloseCause::UnrecordedOpening)
            .boxed()
    }

    fn starts_agent_process(
        &self,
        agent_id: AgentId,
        provider_account_id: ProviderAccountId,
        opening: Option<&CreateSessionParams>,
    ) -> BoxFuture<'_, bool> {
        let current = opening
            .filter(|session| {
                session.agent_id == agent_id && session.provider_account_id == provider_account_id
            })
            .and_then(|session| self.agents.live_resume(session));
        async move {
            let Some((parts, resume)) = current else {
                return true;
            };
            let Some(live) = parts.slots().live_session(resume.session_id) else {
                return true;
            };
            live.provider_session_id != resume.resume_handle
                || !matches!(
                    parts.establishment.reuse_admission(&live, &resume).await,
                    Ok(Some(admission)) if admission.strong_count() > 0 && parts.run_start.is_live(&live)
                )
        }
        .boxed()
    }

    fn agent_process_id(&self, agent_id: AgentId) -> Option<u32> {
        self.agent_process_id(agent_id)
    }
}

impl ClaudeDriver {
    /// Opens this agent's process with its own slots, launch settings, hooks and routes.
    pub(crate) async fn open_agent_run(
        &self,
        params: OpenAgentRunParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        let session_id = params.session.session_id;
        let run_id = params.run_id;
        let initial_goal = params.goal.clone();
        let resolver = self
            .sources
            .ports
            .spawn_contexts
            .require_port()
            .map_err(internal)?;
        self.agents
            .open(params, resolver, |agent, start, existing| async move {
                let parts = if let Some(parts) = existing {
                    // An interrupt can settle the run before its turn releases the process.
                    let routes = &parts.run_start.routes;
                    let mark = routes.turn_mark(session_id);
                    if routes.is_turn_held(session_id)
                        && (!routes
                            .when_turn_changed_after(session_id, mark, CLAUDE_REQUEST_DEADLINE)
                            .await
                            || routes.is_turn_held(session_id))
                    {
                        return Err(claude_session_unavailable(
                            ClaudeSessionUnavailableReason::SessionTurnInFlight,
                            session_id,
                            Some(run_id),
                        )
                        .into());
                    }
                    parts
                } else {
                    let ports = &self.sources.ports;
                    Arc::new(self.compose(
                        ports.run_engine.require_port().map_err(internal)?,
                        ports.inbound_dispatch.require_port().map_err(internal)?,
                        Some(agent),
                    )?)
                };
                let handle = match start {
                    AgentConversationStart::Create(params) => {
                        if let Some(goal) = &initial_goal {
                            crate::goals::check_saved_goal(goal, None, &parts.run_controls)?;
                        }
                        let handle = parts.establishment.create(*params).await?;
                        // Check the actual handshake before the binding can be recorded.
                        // A refused opening must still be fresh on the next attempt.
                        if let Some(goal) = &initial_goal
                            && let Err(error) = parts
                                .run_start
                                .live_session(session_id)
                                .map_err(DriverError::from)
                                .and_then(|live| {
                                    crate::goals::check_saved_goal(
                                        goal,
                                        Some(&live),
                                        &parts.run_controls,
                                    )
                                })
                        {
                            self.close_conversation(
                                &parts,
                                CloseSessionParams {
                                    session_id,
                                    cause: SessionCloseCause::UnrecordedOpening,
                                },
                            )
                            .await;
                            return Err(error);
                        }
                        handle
                    }
                    AgentConversationStart::Resume(resume) => {
                        let (params, handle) = *resume;
                        let answer = parts
                            .establishment
                            .resume(params, ClaudeResumedConversation::Kept)
                            .await?;
                        resumed_agent_handle(handle, answer.result)?
                    }
                };
                Ok((parts, handle))
            })
            .await
    }

    /// The process hosting this agent's conversation, absent once it ends.
    pub(crate) fn agent_process_id(&self, agent_id: AgentId) -> Option<u32> {
        let (session_id, parts) = self.agents.live(agent_id)?;
        Some(
            parts
                .slots()
                .live_session(session_id)?
                .process_identity
                .process_id,
        )
    }

    /// Waits for the agent's process to settle before a turn.
    pub(crate) async fn settle_agent(&self, agent_id: AgentId) -> Result<(), DriverError> {
        let (session_id, parts) = self
            .agents
            .live(agent_id)
            .ok_or_else(|| DriverError::Internal("The agent has no open conversation.".into()))?;
        parts.restarts.settle(session_id).await
    }

    /// The owner of this run, including a helper started by an agent.
    pub(crate) fn run_parts(&self, run_id: RunId) -> Result<Arc<ClaudeSessionParts>, DriverError> {
        match self.agents.running(run_id).or_else(|| {
            self.agents
                .find(|parts| parts.run_start.routes.route_of(run_id).is_some())
        }) {
            Some(parts) => Ok(parts),
            None => self.parts().cloned(),
        }
    }

    /// Ends just this agent's process on final release.
    pub(crate) async fn close_agent(
        &self,
        run_id: RunId,
        cause: SessionCloseCause,
    ) -> Result<(), DriverError> {
        self.agents
            .close(run_id, |session_id, parts| async move {
                if cause == SessionCloseCause::DaemonStop {
                    parts.restarts.stop();
                }
                self.close_conversation(&parts, CloseSessionParams { session_id, cause })
                    .await;
            })
            .await;
        Ok(())
    }

    /// Resolves an MCP tool call against the conversation that made it.
    pub(crate) async fn calling_run(
        &self,
        session_id: SessionId,
        route: AgentToolRoute,
        call_meta: Map<String, Value>,
    ) -> Option<AgentToolCaller> {
        let tool_use_id = call_meta.get(CLAUDE_TOOL_USE_ID_META_KEY)?.as_str()?;
        let opening = route.opening?;
        let sender = |parts: &Arc<ClaudeSessionParts>| {
            let live = parts.run_start.live_session(session_id).ok()?;
            (live.tool_conversation == route.conversation).then(|| (Arc::clone(parts), live))
        };
        let (parts, live) = if route.conversation == ToolServerConversation::of_session(session_id)
        {
            sender(self.parts().ok()?)?
        } else {
            self.agents.find_map(sender)?
        };
        let routes = &parts.run_start.routes;
        let (thread, registration) = live.mcp_tool_call_thread(tool_use_id, &opening)?;
        let run_id = match &thread {
            ClaudeToolCallThread::Session(Some(run_id)) => {
                (routes.lead_run_on(session_id)?.run_id == *run_id).then_some(*run_id)?
            }
            ClaudeToolCallThread::Helper(agent_id) => {
                let run_id = timeout_at(registration.deadline, async {
                    if let Some(mut held) = registration.held
                        && held.wait_for(|registered| *registered).await.is_err()
                    {
                        return None;
                    }
                    Some(routes.bound_child_run_for(session_id, agent_id).await)
                })
                .await
                .ok()??;
                if !routes.controls_child(run_id, session_id, agent_id)
                    || !matches!(routes.route_of(run_id), Some(ClaudeRunRoute::Child(child)) if !child.is_refused)
                {
                    return None;
                }
                run_id
            }
            ClaudeToolCallThread::Session(None) | ClaudeToolCallThread::UnresolvedParent(_) => {
                return None;
            }
        };
        if !parts.run_start.is_live(&live) || !opening.is_current() {
            return None;
        }
        Some(AgentToolCaller {
            run_id,
            tool_call_id: ToolCallId::new(tool_use_id.to_owned()).ok(),
        })
    }
}
