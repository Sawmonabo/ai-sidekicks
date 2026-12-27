//! The original local listener of a conversation that survived a restart.
//! Its public address and native tool spellings do not replace a client secret.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::ResumeSessionParams;
use sidekicks_provider::port::tool_server_route::{ToolServerConversation, ToolServerOpening};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use super::CodexDaemonToolServers;
use crate::service::home::CodexConversationHome;
use crate::service::supervisor::CodexService;
use crate::session::state::CodexSessionRecord;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Listener {
    session: SessionId,
    agent: AgentId,
    thread: String,
    account: ProviderAccountId,
    switching: bool,
    directory: PathBuf,
    port: u16,
    conversation: String,
    daemon_only: Option<DaemonTable>,
    collaboration: Option<crate::hooks::collaboration::CollaborationTools>,
}

/// Only the daemon's own standard entries can be compared without keeping private
/// declarations. Custom callback tools or a native grant require a checked fork.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DaemonTable {
    names: Vec<String>,
    page_tools: bool,
    browser: bool,
}

impl DaemonTable {
    fn installed(servers: &CodexDaemonToolServers) -> Option<Self> {
        let callbacks = &servers.callback_tools;
        let route = servers.route();
        if !callbacks.tools.is_empty()
            || callbacks.agents.is_some()
            || !lock(&callbacks.proxy.bindings).is_empty()
            || !lock(&servers.external.0)
                .as_ref()
                .is_some_and(|servers| servers.is_empty())
            || route
                .browser
                .as_ref()
                .is_some_and(|switch| switch.needs_reopen())
        {
            return None;
        }
        let entries = lock(&servers.admitted);
        if !entries.daemon_only || !entries.names.contains(&DAEMON_HOOKS_TOOL_SERVER_NAME) {
            return None;
        }
        Some(Self {
            names: entries
                .names
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            page_tools: callbacks.allows_page_tools,
            browser: route
                .browser
                .as_ref()
                .is_some_and(|switch| switch.is_enabled()),
        })
    }

    /// Compare the listener's earlier table against the freshly admitted grants.
    pub(crate) fn matches(&self, servers: &CodexDaemonToolServers) -> bool {
        Self::installed(servers).as_ref() == Some(self)
    }
}

/// A loaded client can return only to the same local listener and conversation.
/// A guest's original forwarding process did not survive the daemon.
pub(crate) fn opening(
    params: &ResumeSessionParams,
    service: &CodexService,
    directory: &Path,
    port: Option<u16>,
    proxy: &crate::mcp::proxy::CodexProxy,
) -> (ToolServerOpening<'static>, Option<DaemonTable>) {
    let switching =
        CodexConversationHome::of_service(service.home()) == CodexConversationHome::Switching;
    if service.dependencies().guest.is_none()
        && let Some(saved) = LiveRoutePatch::read(&params.runtime_metadata)
        && let Ok(listener) = Listener::deserialize(saved)
        && listener.session == params.session_id
        && listener.agent == params.agent_id
        && listener.thread == params.resume_handle
        && listener.account == params.provider_account_id
        && listener.switching == switching
        && listener.directory == directory
        && Some(listener.port) == port
        && let Ok(prior) = listener.conversation.parse::<ToolServerConversation>()
    {
        *lock(&proxy.collaboration) = listener.collaboration;
        return (ToolServerOpening::Adopt(prior), listener.daemon_only);
    }
    (ToolServerOpening::New, None)
}

/// Record the exact grant with its owner. Never substitute the temporary address a
/// later daemon offered for the one a still-loaded conversation kept using.
pub(crate) fn live_route(
    record: &CodexSessionRecord,
    thread: &str,
    servers: Option<&CodexDaemonToolServers>,
) -> LiveRoutePatch {
    let Some(servers) = servers else {
        return LiveRoutePatch::default();
    };
    let Some(service) = servers.service.upgrade() else {
        return LiveRoutePatch::default();
    };
    let proxy = &servers.callback_tools.proxy;
    if service.dependencies().guest.is_some() || !proxy.is_live() {
        return LiveRoutePatch::default();
    }
    let Some((account, directory)) = proxy.origin() else {
        return LiveRoutePatch::default();
    };
    let route = servers.route();
    let listener = Listener {
        session: record.session_id,
        agent: record.lead_agent_id,
        thread: thread.to_owned(),
        account: account.clone(),
        switching: CodexConversationHome::of_service(service.home())
            == CodexConversationHome::Switching,
        directory: directory.to_owned(),
        port: servers.port,
        conversation: route.adopted.unwrap_or(route.conversation).to_string(),
        daemon_only: DaemonTable::installed(servers),
        collaboration: lock(&proxy.collaboration).clone(),
    };
    serde_json::to_value(listener)
        .map(LiveRoutePatch::set)
        .unwrap_or_default()
}
