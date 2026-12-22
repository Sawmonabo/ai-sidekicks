//! Declarations at one attached root, independent of which ones Claude Code loads.

use std::collections::BTreeMap;
use std::error::Error;

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::McpRootReadFailureCause;
use sidekicks_contracts::provider::id::ProviderId;

use super::project_key::resolve_claude_config_project_key;
use super::{
    ClaudeMcpRoot, ClaudeMcpRootConfig, ClaudeMcpServersFile, ClaudeProjectEntry, ClaudeRootRead,
    SERVERS_FILE, Tolerated, is_refused, read_json_file_naming_failure, read_servers,
};

/// Reads a project's declarations and private config entries without merging settings.
pub(super) async fn read_claude_mcp_root(
    root: &ClaudeMcpRoot,
    provider: &ProviderId,
    projects: Option<&BTreeMap<String, Tolerated<ClaudeProjectEntry>>>,
) -> ClaudeMcpRootConfig {
    // A missing file key cannot invalidate the provider's report at this root.
    let project_key = resolve_claude_config_project_key(&root.folder.to_string_lossy())
        .await
        .inspect_err(|error| {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "a root's key in the Claude Code config could not be worked out, so its entry \
                 there is not read"
            );
        });
    let project_entry = project_key
        .ok()
        .and_then(|key| projects?.get(&key))
        .and_then(Tolerated::read);
    let servers_file = root.folder.join(SERVERS_FILE);
    let file_read = read_json_file_naming_failure::<ClaudeMcpServersFile>(&servers_file).await;
    let (project_file, read) = match file_read {
        Ok(file) => (file.unwrap_or_default(), ClaudeRootRead::Whole),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a project's MCP declarations could not be read"
            );
            (
                ClaudeMcpServersFile::default(),
                ClaudeRootRead::Partial {
                    cause: is_refused(&error).then_some(McpRootReadFailureCause::NoAccess),
                },
            )
        }
    };

    let rooted = |scope_is_local: bool| {
        let provider = provider.clone();
        move |server_name| {
            let scope_ref = root.root.path.clone();
            let place = root.root.place.clone();
            if scope_is_local {
                McpServerBindingRef::Local {
                    provider: provider.clone(),
                    scope_ref,
                    place,
                    server_name,
                }
            } else {
                McpServerBindingRef::Project {
                    provider: provider.clone(),
                    scope_ref,
                    place,
                    server_name,
                }
            }
        }
    };
    ClaudeMcpRootConfig {
        root: root.root.clone(),
        local_servers: project_entry
            .map_or_default(|entry| read_servers(&entry.mcp_servers, rooted(true))),
        project_servers: read_servers(&project_file.mcp_servers, rooted(false)),
        read,
    }
}
