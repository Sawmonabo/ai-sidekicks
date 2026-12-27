//! Codex learns the other providers' agents from the name field of the tool that calls them.

use std::fmt::Write as _;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::agent_run::memory::agent_memory_enabled;
use sidekicks_provider::driver::native_helpers::{AGENT_RUN, PackAgent};
use sidekicks_provider::driver::session_control::{SubagentDefinition, SubagentPolicy};
use sidekicks_provider::driver::session_pack::NativeAgentRead;

use crate::DESCRIPTOR;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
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

/// Check the existing grants and the native definitions before preparing any new roles.
/// Fails if the current payer, policy or pack cannot be confirmed.
pub(crate) async fn native_agents_changed(
    record: &CodexSessionRecord,
    services: &CodexServiceRegistry,
) -> Result<bool, CodexError> {
    let settings = &record.thread_settings;
    let has_notes = settings
        .agent_settings
        .as_ref()
        .is_some_and(|agent| agent.memory.is_some())
        || settings.subagent_policy.as_ref().is_some_and(|policy| {
            policy
                .definitions()
                .iter()
                .any(|helper| helper.memory.is_some())
        });
    let agents =
        has_notes && agent_memory_enabled(settings.auto_memory, &settings.command_environment);
    if agents || settings.project.is_some() && settings.auto_memory != Some(false) {
        let connection = record.service.connection()?;
        let call = CodexCall::new(&record.service, &record.provider_account_id, &connection)?;
        let _payer = call.hold()?;
        if settings.project.is_some()
            && call.current_memory(settings, record.session_id).await? != settings.auto_memory
        {
            return Ok(true);
        }
        let (allowed, project) = call.note_access(services, settings).await?;
        let granted = settings
            .agent_settings
            .as_ref()
            .is_some_and(|agent| agent.memory_folder().is_some())
            || settings.subagent_policy.as_ref().is_some_and(|policy| {
                policy.definitions().iter().any(|helper| {
                    helper
                        .memory
                        .as_ref()
                        .is_some_and(|memory| memory.active_folder().is_some())
                })
            });
        let changed = project != settings.project_notes().is_some()
            || (agents && allowed != granted)
            || changed_definitions(record, settings, agents && allowed)
                .await?
                .is_some();
        call.check()?;
        Ok(changed)
    } else {
        // A newly declared memory folder is itself a definition change. Compare the
        // declaration alone and leave its first index read to the checked fork.
        Ok(changed_definitions(record, settings, false)
            .await?
            .is_some())
    }
}

/// Updates the callback list for the next connection. Codex caches its listing until a fork.
pub(crate) async fn refresh_callback_agents(
    record: &mut CodexSessionRecord,
) -> Result<bool, CodexError> {
    let Some(servers) = &mut record.daemon_tool_servers else {
        return Ok(false);
    };
    let Some(current) = &mut servers.callback_tools.agents else {
        return Ok(false);
    };
    let Some(source) = record.service.dependencies().session_packs.port() else {
        return Ok(false);
    };
    let agents = source
        .agents(record.session_id, DESCRIPTOR.provider_id())
        .await
        .map_err(CodexError::Driver)?;
    let listing = list_agents(&agents);
    if *current == listing {
        return Ok(false);
    }
    *current = listing;
    Ok(true)
}

async fn changed_definitions(
    record: &CodexSessionRecord,
    settings: &CodexThreadSettings,
    read_notes: bool,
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
            ProviderCommandBinding {
                provider_name: DESCRIPTOR.provider_id(),
                provider_account_id: record.provider_account_id.clone(),
            },
            settings.working_directory.clone(),
            NativeAgentRead::Launch {
                auto_memory: read_notes,
            },
        )
        .await
        .map_err(CodexError::Driver)?;
    Ok((&next != definitions).then_some(next))
}

/// Keep the current thread's role files until the session can take its configuration fork.
pub(crate) async fn refresh_native_agents(
    record: &CodexSessionRecord,
    service: &CodexService,
    settings: &mut CodexThreadSettings,
) -> Result<(), CodexError> {
    let read_notes = agent_memory_enabled(
        settings.effective_auto_memory(),
        &settings.command_environment,
    );
    if let Some(next) = changed_definitions(record, settings, read_notes).await?
        && let Some(SubagentPolicy::Enabled { definitions, .. }) = &mut settings.subagent_policy
    {
        let folder = service
            .dependencies()
            .data_folder
            .join(crate::lifecycle::CODEX_HELPER_ROLES_FOLDER_NAME);
        *definitions = next;
        let service = service.dependencies();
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
