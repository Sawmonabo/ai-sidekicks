//! The observe of MCP server bindings in Codex's own config: one `config/read` with its layers at
//! a binding's folder, which serves every binding observed there, each binding's entry read from
//! the layer that holds it, with the user layer's version a write expects and the files a write's
//! failure names.

use std::path::{Path, PathBuf};

use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::write::{
    ENTRY_SWITCH_MEMBER, McpServerEntry, McpServerObserved, McpServerObservedEntry,
};

use super::distribution::{ProjectObservation, ProjectRequest};
use crate::config_read::{
    CODEX_CONFIG_FILE_NAME, CodexConfigLayer, CodexConfigLayerSource, read_codex_config,
};
use crate::mcp::config::server_entry::{COMMAND_MEMBER, URL_MEMBER, has_transport, read_switch};
use crate::rules::CODEX_PROJECT_SETTINGS_FOLDER;
use crate::service::supervisor::CodexServiceDependencies;
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::transport::connection::CodexAppServerConnection;

/// The folder Codex's config is read at for `binding`: its root for a `project` or `local`
/// binding, whose layer Codex lists only there, and `elsewhere` for any other, whose layer is the
/// same at any folder.
pub(crate) fn codex_binding_folder(binding: &McpServerBindingRef, elsewhere: &Path) -> PathBuf {
    sidekicks_provider::driver::mcp_server::read::binding_project(binding)
        .map_or_else(|| elsewhere.to_path_buf(), |(root, _)| PathBuf::from(root))
}

/// Codex's config layers as `connection`'s service reads them at `cwd`, highest precedence first,
/// one read serving every binding whose folder `cwd` is. Fails as the read fails.
pub(crate) async fn read_codex_config_layers(
    connection: &CodexAppServerConnection,
    cwd: &Path,
) -> Result<Vec<CodexConfigLayer>, CodexError> {
    let read = read_codex_config::<Value>(connection, Some(cwd), true).await?;
    Ok(read.layers.unwrap_or_default())
}

/// Observe a mutation in its original scope, including on recovery. A project
/// layer must agree with the file read on the service's disk.
pub(super) async fn observe_codex_mcp_server(
    connection: &CodexAppServerConnection,
    binding: &McpServerBindingRef,
    cwd: &Path,
    services: Option<&CodexServiceDependencies>,
) -> Result<McpServerObserved, CodexError> {
    let layers = read_codex_config_layers(connection, cwd).await?;
    observe_layers(&layers, binding, services, true).await
}

/// The transport declared at a binding's scope. For session construction,
/// overrides alone never supply a transport. Resolve project aliases on their own disk.
pub(crate) async fn observe_in_codex_layers(
    layers: &[CodexConfigLayer],
    binding: &McpServerBindingRef,
    services: &CodexServiceDependencies,
) -> Result<McpServerObserved, CodexError> {
    observe_layers(layers, binding, Some(services), false).await
}

async fn observe_layers(
    layers: &[CodexConfigLayer],
    binding: &McpServerBindingRef,
    services: Option<&CodexServiceDependencies>,
    mutation: bool,
) -> Result<McpServerObserved, CodexError> {
    let disk = if matches!(binding, McpServerBindingRef::Project { .. }) {
        Some(ProjectRequest::observe(services.ok_or_else(invalid_layer)?, binding).await?)
    } else {
        None
    };
    let mut user_layers = layers
        .iter()
        .filter(|layer| layer.name.kind == CodexConfigLayerSource::USER_KIND);
    let user_layer = user_layers.next().ok_or_else(invalid_layer)?;
    if user_layers.next().is_some() || user_layer.version.is_empty() {
        return Err(invalid_layer());
    }
    let server_name = binding.server_name().as_str();
    let (entry, config_files) = match binding {
        McpServerBindingRef::User { .. } => (
            read_entry(&user_layer.config, server_name, None, mutation)?,
            non_project_files(layers),
        ),
        McpServerBindingRef::Project {
            scope_ref, place, ..
        } => {
            let folder =
                sidekicks_platforms::wsl::host_path(place.as_ref(), Path::new(scope_ref.as_str()))
                    .join(CODEX_PROJECT_SETTINGS_FOLDER);
            let layer = {
                let disk = disk.as_ref().ok_or_else(invalid_layer)?;
                let rules = if place.is_some() {
                    PathRules::Posix
                } else {
                    PathRules::NATIVE
                };
                let original = rules.join(scope_ref.as_str(), CODEX_PROJECT_SETTINGS_FOLDER);
                let mut matching = layers.iter().filter(|layer| {
                    layer.name.kind == CodexConfigLayerSource::PROJECT_KIND
                        && layer.name.dot_codex_folder.as_deref().is_some_and(|path| {
                            path == original || Some(path) == disk.folder.to_str()
                        })
                });
                let layer = matching.next();
                if matching.next().is_some() || (layer.is_none() && disk.has_file) {
                    return Err(invalid_layer());
                }
                layer
            };
            let entry = match layer {
                Some(layer) => read_entry(&layer.config, server_name, disk.as_ref(), mutation)?,
                None => McpServerObservedEntry::Absent,
            };
            // The matched layer's folder is this one, so the path is built from the binding.
            let file = folder.join(CODEX_CONFIG_FILE_NAME);
            (entry, vec![file.to_string_lossy().into_owned()])
        }
        McpServerBindingRef::Local { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => {
            (McpServerObservedEntry::Absent, non_project_files(layers))
        }
    };
    Ok(McpServerObserved {
        entry,
        unconfirmed_reload: (mutation
            && matches!(
                binding,
                McpServerBindingRef::User { .. } | McpServerBindingRef::Project { .. }
            ))
        .then_some(super::write::RELOAD_UNANSWERED_WORDS),
        selection: disk.as_ref().map(|disk| disk.selection.clone()),
        config_version: Some(disk.map_or_else(|| user_layer.version.clone(), |disk| disk.version)),
        config_files,
    })
}

// A mutation must preserve transportless overrides exactly. Only an explicit
// switch with no other keys can be reconstructed from a boolean.
fn read_entry(
    layer_config: &Value,
    server_name: &str,
    disk: Option<&ProjectObservation>,
    mutation: bool,
) -> Result<McpServerObservedEntry, CodexError> {
    let config = layer_config.as_object().ok_or_else(invalid_layer)?;
    let entry = match config.get(MCP_SERVERS_KEY) {
        Some(servers) => servers
            .as_object()
            .ok_or_else(invalid_layer)?
            .get(server_name),
        None => None,
    };
    if disk.is_some_and(|disk| !disk.matches(entry)) {
        return Err(invalid_layer());
    }
    let Some(entry) = entry else {
        return Ok(McpServerObservedEntry::Absent);
    };
    let members = entry.as_object().ok_or_else(invalid_layer)?;
    if (members.contains_key(ENTRY_SWITCH_MEMBER) && read_switch(entry).is_none())
        || [COMMAND_MEMBER, URL_MEMBER]
            .iter()
            .any(|key| members.get(*key).is_some_and(|value| !value.is_string()))
        || (members.contains_key(COMMAND_MEMBER) && members.contains_key(URL_MEMBER))
    {
        return Err(invalid_layer());
    }
    Ok(
        if has_transport(entry)
            || (mutation && (members.len() != 1 || read_switch(entry).is_none()))
        {
            McpServerObservedEntry::Present(McpServerEntry::from_members(members.clone()))
        } else {
            McpServerObservedEntry::Switch(read_switch(entry).unwrap_or(true))
        },
    )
}

fn invalid_layer() -> CodexError {
    CodexError::Transport {
        detail: "The Codex MCP configuration layer could not be verified.".to_owned(),
        cause: None,
    }
}

// Each layer's file but a project's, or its kind where it has no file, in the reply's order.
fn non_project_files(layers: &[CodexConfigLayer]) -> Vec<String> {
    layers
        .iter()
        .filter(|layer| layer.name.kind != CodexConfigLayerSource::PROJECT_KIND)
        .map(|layer| {
            layer
                .name
                .file
                .clone()
                .unwrap_or_else(|| layer.name.kind.clone())
        })
        .collect()
}
