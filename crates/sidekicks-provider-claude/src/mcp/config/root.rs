//! The read of one attached project root's own Claude Code MCP config: its entry in the person's
//! `.claude.json`, found by the root's key, its `.mcp.json` and its shared and local settings, and
//! whether the read took all of it.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;

use sidekicks_contracts::mcp::server::requests::McpRootReadFailureCause;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::id::ProviderId;

use super::project_key::resolve_claude_config_project_key;
use super::{
    ClaudeMcpRoot, ClaudeMcpRootConfig, ClaudeMcpServersFile, ClaudeProjectEntry, ClaudeRootRead,
    DISABLED_MCPJSON_SERVERS_KEY, SERVERS_FILE, Tolerated, read_json_file_reporting_refusal,
    read_names, read_servers, read_setting_names, read_settings,
};
use crate::session::rules::{CLAUDE_SHARED_SETTINGS_FILE, local_settings_path, settings_path};
use crate::session::settings_file::ClaudeSettingsReadError;

/// Reads `root`'s own config for `provider`: its entry in `projects`, the person's `.claude.json`
/// projects, its `.mcp.json` and its settings files, with `person_wide_kept_out` the `.mcp.json`
/// names the person's and the administrator's settings keep out everywhere. A key that cannot be
/// worked out leaves the entry unread, and a `.mcp.json` the system refused access to holds no
/// servers, which Claude Code names in its MCP config diagnostics; each marks the read partial. A
/// settings file the system refused access to sets nothing, as Claude Code reads it without a
/// word. Fails with the path and the system's error on any other read failure.
pub(super) async fn read_claude_mcp_root(
    root: &ClaudeMcpRoot,
    provider: &ProviderId,
    projects: Option<&BTreeMap<String, Tolerated<ClaudeProjectEntry>>>,
    person_wide_kept_out: &[McpServerName],
) -> Result<ClaudeMcpRootConfig, ClaudeSettingsReadError> {
    // A root whose key cannot be worked out has no entry the read can find; the other roots are
    // read all the same, and the list names this one.
    let project_key = resolve_claude_config_project_key(root.root.path.as_str())
        .await
        .map_err(|error| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a root's key in the Claude Code config could not be worked out, so its entry \
                 there is not read"
            );
            (error.failure.kind() == io::ErrorKind::PermissionDenied)
                .then_some(McpRootReadFailureCause::NoAccess)
        });
    let project_entry = project_key.as_deref().ok().and_then(|project_key| {
        projects
            .and_then(|projects| projects.get(project_key))
            .and_then(Tolerated::read)
    });
    let servers_file = root.folder.join(SERVERS_FILE);
    let file_read = read_json_file_reporting_refusal::<ClaudeMcpServersFile>(&servers_file).await;
    let (project_file, is_servers_file_refused) = match file_read {
        Ok(file) => (file.unwrap_or_default(), false),
        // Logged at `debug`: the list names the root, and the file is read again on each read.
        Err(failure) if failure.kind() == io::ErrorKind::PermissionDenied => {
            tracing::debug!(
                error = &failure as &(dyn Error + 'static),
                path = %servers_file.display(),
                "a project root's .mcp.json was refused access, so it holds no servers"
            );
            (ClaudeMcpServersFile::default(), true)
        }
        Err(failure) => {
            return Err(ClaudeSettingsReadError {
                path: servers_file,
                failure,
            });
        }
    };
    let project_settings =
        read_settings(&settings_path(&root.folder, CLAUDE_SHARED_SETTINGS_FILE)).await?;
    let local_settings = read_settings(&local_settings_path(&root.folder)).await?;
    let read = match (&project_key, is_servers_file_refused) {
        (Ok(_key), false) => ClaudeRootRead::Whole,
        (Err(cause), false) => ClaudeRootRead::Partial { cause: *cause },
        (_key, true) => ClaudeRootRead::Partial {
            cause: Some(McpRootReadFailureCause::NoAccess),
        },
    };

    // Claude Code's approval of a `.mcp.json` server rejects one the merged settings'
    // `disabledMcpjsonServers` name, and otherwise approves it by the settings or leaves it
    // pending. A pending one is approved `non_interactive` when the process is not interactive and
    // the project settings source is on. A session's processes run `-p` with every settings source
    // on, so a server loads unless it is rejected, whatever trust or approval the folder holds. A
    // side question's locked-down copy turns every source off and loads none of the person's MCP
    // files, so this list does not reach it.
    let mut kept_out_server_names = person_wide_kept_out.to_vec();
    for name in project_settings
        .iter()
        .chain(&local_settings)
        .flat_map(|settings| read_setting_names(settings, DISABLED_MCPJSON_SERVERS_KEY))
        .chain(
            project_entry
                .into_iter()
                .flat_map(|entry| read_names(&entry.disabled_mcpjson_servers)),
        )
    {
        if !kept_out_server_names.contains(&name) {
            kept_out_server_names.push(name);
        }
    }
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
    Ok(ClaudeMcpRootConfig {
        root: root.root.clone(),
        local_servers: project_entry
            .map_or_default(|entry| read_servers(&entry.mcp_servers, rooted(true))),
        project_servers: read_servers(&project_file.mcp_servers, rooted(false)),
        kept_out_server_names,
        switched_off_server_names: project_entry
            .map_or_default(|entry| read_names(&entry.disabled_mcp_servers)),
        project_key: project_key.ok(),
        read,
    })
}
