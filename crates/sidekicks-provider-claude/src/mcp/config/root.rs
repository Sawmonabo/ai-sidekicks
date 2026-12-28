//! Declarations at one attached root, independent of which ones Claude Code loads.

use std::error::Error;
use std::io;

use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::McpRootReadFailureCause;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::redaction::RedactedError;

use super::project_key::resolve_claude_config_project_key;
use super::session_tool_servers::read_names;
use super::{
    ClaudeMcpRoot, ClaudeMcpRootConfig, ClaudeMcpServersFile, ClaudeProjectSwitches,
    ClaudeRootRead, DISABLED_MCP_SERVERS_MEMBER, DISABLED_MCPJSON_SERVERS_KEY, PROJECTS_MEMBER,
    SERVERS_FILE, is_refused, personal_servers, read_json_file_naming_failure, read_servers,
    value_at,
};

/// Read the project file independently and resolve the key for the personal profile.
pub(super) async fn read_claude_mcp_root(
    root: &ClaudeMcpRoot,
    provider: &ProviderId,
) -> (ClaudeMcpRootConfig, Option<String>) {
    let project_key = resolve_claude_config_project_key(&root.folder.to_string_lossy())
        .await
        .inspect_err(|error| {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "a root's key in the Claude Code config could not be worked out, so its entry \
                 there is not read"
            );
        });
    let servers_file = root.folder.join(SERVERS_FILE);
    let file_read = read_json_file_naming_failure::<ClaudeMcpServersFile>(&servers_file)
        .await
        .inspect_err(|error| {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "a project's MCP declarations could not be read"
            );
        });
    let read = if project_key.is_err() || file_read.is_err() {
        let refused = project_key.as_ref().is_err_and(is_refused)
            || file_read.as_ref().is_err_and(is_refused);
        ClaudeRootRead::Partial {
            cause: refused.then_some(McpRootReadFailureCause::NoAccess),
        }
    } else {
        ClaudeRootRead::Whole
    };

    let project_file = file_read.ok().flatten().unwrap_or_default();
    let project_servers = read_servers(&project_file.mcp_servers, |server_name| {
        McpServerBindingRef::Project {
            provider: provider.clone(),
            scope_ref: root.root.path.clone(),
            place: root.root.place.clone(),
            server_name,
        }
    });
    let config = ClaudeMcpRootConfig {
        root: root.root.clone(),
        local_servers: Vec::new(),
        project_servers,
        switches: None,
        read,
    };
    (config, project_key.ok())
}

impl ClaudeMcpRootConfig {
    /// Keep local declarations visible even if this project's switches cannot be checked.
    pub(super) fn read_personal(
        &mut self,
        provider: &ProviderId,
        key: &str,
        config: Option<&Value>,
    ) {
        let project = config.and_then(|value| value_at(value, &[PROJECTS_MEMBER, key]));
        self.local_servers = personal_servers(project, |server_name| McpServerBindingRef::Local {
            provider: provider.clone(),
            scope_ref: self.root.path.clone(),
            place: self.root.place.clone(),
            server_name,
        });
        self.switches = ClaudeProjectSwitches::read(config, key)
            .inspect_err(|error| {
                tracing::warn!(
                    error = &RedactedError::new(error) as &(dyn Error + 'static),
                    "Claude Code's project server switches could not be read"
                );
            })
            .ok();
    }
}

impl ClaudeProjectSwitches {
    fn read(config: Option<&Value>, key: &str) -> io::Result<Self> {
        Ok(Self {
            disabled: read_names(config, key, DISABLED_MCP_SERVERS_MEMBER)?,
            rejected: read_names(config, key, DISABLED_MCPJSON_SERVERS_KEY)?,
        })
    }
}
