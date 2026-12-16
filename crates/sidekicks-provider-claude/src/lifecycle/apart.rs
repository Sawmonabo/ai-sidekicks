//! Claude Code processes for agents working alongside a session's lead.

use futures::FutureExt as _;
use futures::future::BoxFuture;
use futures::future::ready;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::agent_run::AgentRunDriver;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::{
    AgentConversationStart, OpenAgentRunParams, resumed_agent_handle,
};
use sidekicks_provider::driver::agent_tools::AgentToolCaller;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, ProviderSessionHandle, SessionCloseCause,
};

use super::{ClaudeDriver, ClaudeSessionParts, internal};
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::state::ClaudeToolCallThread;

/// The member of a tool call's `_meta` naming the tool use Claude Code's stream made it as.
const CLAUDE_TOOL_USE_ID_META_KEY: &str = "claudecode/toolUseId";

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
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, bool> {
        ready(self.agent_process_id(agent_id).is_none()).boxed()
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
        self.agents
            .open(params, |agent, start| async move {
                let ports = &self.sources.ports;
                let parts = Arc::new(self.compose(
                    ports.run_engine.require_port().map_err(internal)?,
                    ports.inbound_dispatch.require_port().map_err(internal)?,
                    Some(agent),
                )?);
                let handle = match start {
                    AgentConversationStart::Create(params) => {
                        parts.establishment.create(*params).await?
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

    /// Resolves a daemon tool call against the conversation that made it.
    pub(crate) async fn calling_run(
        &self,
        session_id: SessionId,
        call_meta: Map<String, Value>,
    ) -> Option<AgentToolCaller> {
        let tool_use_id = call_meta.get(CLAUDE_TOOL_USE_ID_META_KEY)?.as_str()?;
        let parts = match self.agents.find(|parts| {
            parts
                .interventions
                .daemon_tool_call_thread(session_id, tool_use_id)
                .is_some()
        }) {
            Some(parts) => parts,
            None => Arc::clone(self.parts().ok()?),
        };
        let routes = &parts.run_start.routes;
        let run_id = match parts
            .interventions
            .daemon_tool_call_thread(session_id, tool_use_id)?
        {
            ClaudeToolCallThread::Session => routes.lead_run_on(session_id)?.run_id,
            ClaudeToolCallThread::Helper(agent_id) => {
                routes.bound_child_run_for(session_id, &agent_id).await
            }
        };
        Some(AgentToolCaller {
            run_id,
            tool_call_id: ToolCallId::new(tool_use_id.to_owned()).ok(),
        })
    }
}
