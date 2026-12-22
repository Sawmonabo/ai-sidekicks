//! Codex learns the other providers' agents from the name field of the tool that calls them.

use std::fmt::Write as _;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::native_helpers::{AGENT_RUN, PackAgent};
use sidekicks_provider::driver::session_control::{SubagentDefinition, SubagentPolicy};

use crate::DESCRIPTOR;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexThreadSettings;

/// The tools to reopen when a conversation resumes or forks, including its own agent list.
#[derive(Clone, Default)]
pub(crate) struct CodexCallbackTools {
    /// Whether the conversation can use dynamic tools registered by the page itself.
    pub(crate) allows_page_tools: bool,
    /// Callback tools permitted in this conversation.
    pub(crate) tools: Vec<SessionCallbackTool>,
    /// The agent names and descriptions shown with the tool that starts them.
    pub(crate) agents: Option<Arc<str>>,
    /// Installed before sending the thread request, one binding for each new tool route.
    pub(crate) agent_hooks: crate::hooks::agents::AgentHookBinding,
    /// The server names and status reporter of this spawn only.
    pub(crate) proxy: Arc<crate::mcp::proxy::CodexProxy>,
}

impl CodexCallbackTools {
    /// Removes tools the caller cannot use before binding the conversation's dispatcher.
    pub(crate) fn new(
        tools: Option<&[SessionCallbackTool]>,
        agents: &[PackAgent],
        caller: Option<&AgentSettings>,
        status: Option<sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer>,
    ) -> Self {
        let tools: Vec<_> = tools
            .unwrap_or_default()
            .iter()
            .filter(|tool| caller.is_none_or(|agent| agent.allows_callback(&tool.name)))
            .cloned()
            .collect();
        let agents = tools
            .iter()
            .any(|tool| tool.name == AGENT_RUN)
            .then(|| list_agents(agents));
        Self {
            allows_page_tools: caller.is_none_or(|agent| agent.tool_allowlist.is_none()),
            tools,
            agents,
            agent_hooks: Arc::default(),
            proxy: Arc::new(crate::mcp::proxy::CodexProxy::new(status)),
        }
    }
}

fn list_agents(agents: &[PackAgent]) -> Arc<str> {
    if agents.is_empty() {
        return "No agent in this session runs on another provider.".into();
    }
    let mut listing = String::new();
    // The pack is in qualified name order, so every provider's roles sit together.
    for group in agents.chunk_by(|left, right| left.provider == right.provider) {
        let provider = &group[0].provider_display_name;
        if !listing.is_empty() {
            listing.push_str("\n\n");
        }
        write!(listing, "Agents that run on {provider}. Run one by its name with agent_run. \
                         It works in its own {provider} conversation and answers through agent_wait.\
                         \n\nAvailable agents:").expect("writing a string is infallible");
        for agent in group {
            write!(listing, "\n{}: {{\n{}\n}}", agent.name, agent.description)
                .expect("writing a string is infallible");
        }
    }
    listing.into()
}

/// Updates the list for the next connection. Codex caches its current listing until a fork.
pub(crate) async fn refresh_agents(record: &mut CodexSessionRecord) -> Result<bool, CodexError> {
    let has_changed = changed_definitions(record, &record.thread_settings)
        .await?
        .is_some();
    let Some(servers) = &mut record.daemon_tool_servers else {
        return Ok(has_changed);
    };
    let Some(current) = &mut servers.callback_tools.agents else {
        return Ok(has_changed);
    };
    let Some(source) = record.service.dependencies().session_packs.port() else {
        return Ok(has_changed);
    };
    let agents = source
        .agents(record.session_id, DESCRIPTOR.provider_id())
        .await
        .map_err(CodexError::Driver)?;
    let listing = list_agents(&agents);
    if *current == listing {
        return Ok(has_changed);
    }
    *current = listing;
    Ok(true)
}

async fn changed_definitions(
    record: &CodexSessionRecord,
    settings: &CodexThreadSettings,
) -> Result<Option<Vec<SubagentDefinition>>, CodexError> {
    let Some(SubagentPolicy::Enabled { definitions, .. }) = &settings.subagent_policy else {
        return Ok(None);
    };
    let Some(source) = record.service.dependencies().session_packs.port() else {
        return Ok(None);
    };
    let next = source
        .native_agents(
            record.session_id,
            DESCRIPTOR.provider_id(),
            settings.working_directory.clone(),
            sidekicks_provider::driver::agent_run::memory::agent_memory_enabled(
                settings.auto_memory,
                &settings.command_environment,
            ),
        )
        .await
        .map_err(CodexError::Driver)?;
    Ok((&next != definitions).then_some(next))
}

/// Keep the current thread's role files until the session can take its configuration fork.
pub(crate) async fn refresh_native_agents(
    record: &CodexSessionRecord,
    settings: &mut CodexThreadSettings,
) -> Result<(), CodexError> {
    if let Some(next) = changed_definitions(record, settings).await?
        && let Some(SubagentPolicy::Enabled { definitions, .. }) = &mut settings.subagent_policy
    {
        let folder = record
            .service
            .dependencies()
            .data_folder
            .join(crate::lifecycle::CODEX_HELPER_ROLES_FOLDER_NAME);
        *definitions = next;
        let service = record.service.dependencies();
        let guest = service
            .guest
            .as_deref()
            .map(|home| (home, service.data_folder.as_path()));
        settings
            .apply_agent_memory(record.session_id, &folder, guest, true)
            .await?;
    }
    Ok(())
}

/// Agent notes are writable in every profile, even where the project itself is read-only.
pub(crate) fn memory_folders(
    agent: Option<&AgentSettings>,
    helpers: &[SubagentDefinition],
) -> Vec<std::path::PathBuf> {
    agent
        .into_iter()
        .filter_map(|agent| agent.memory_folder().map(std::path::Path::to_path_buf))
        .chain(helpers.iter().filter_map(|helper| {
            helper
                .memory
                .as_ref()?
                .active_folder()
                .map(std::path::Path::to_path_buf)
        }))
        .collect()
}

impl CodexThreadSettings {
    /// The definition for the role reported on the thread, also after a restart.
    pub(crate) fn helper_definition(&self, role: Option<&str>) -> Option<&SubagentDefinition> {
        let name = role?;
        self.subagent_policy
            .as_ref()?
            .definitions()
            .iter()
            .find(|agent| agent.name == name)
    }
}
