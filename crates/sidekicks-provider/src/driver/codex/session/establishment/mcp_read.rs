//! The read each Codex start, resume and fork that carries a tool-server table makes first: one
//! `config/read` of the conversation's folder on the session's own service, whose servers the
//! call's table switches by name, and the whole entry of each server the session switches on that
//! the read does not load, read from the person's own Codex folder once per folder those servers
//! are declared in. A call Codex refuses over a server that changed since the read is sent once
//! more on a fresh read that loads other servers.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerBindingRef;

use crate::driver::codex::config_read::read_codex_config;
use crate::driver::codex::mcp::sandbox_wrap::compose_codex_sandbox_wrap;
use crate::driver::codex::mcp::session_table::{
    CodexLoadedServers, CodexSessionTableInput, codex_unloaded_bindings,
    compose_codex_session_table,
};
use crate::driver::codex::mcp::{
    codex_binding_folder, observe_in_codex_layers, read_codex_config_layers,
};
use crate::driver::codex::permission_level::codex_repository_root;
use crate::driver::codex::service::registry::CodexServiceRegistry;
use crate::driver::codex::service::registry::personal_folder::read::PersonalFolderRead;
use crate::driver::codex::service::supervisor::CodexService;
use crate::driver::codex::session::errors::CodexError;
use crate::driver::codex::thread::settings::CodexThreadSettings;
use crate::driver::codex::transport::connection::CodexAppServerConnection;
use crate::driver::mcp_server::write::{McpServerEntry, McpServerObservedEntry};
use crate::port::tool_server_route::OpenedToolServerRoute;

/// How Codex's refusal of a call whose configuration it could not load begins.
const CODEX_CONFIGURATION_LOAD_FAILURE: &str = "failed to load configuration:";

/// Codex's refusal of a server entry holding a member its transport does not take, for each of
/// its two transports.
const CODEX_TRANSPORT_MEMBER_REFUSALS: [&str; 2] = [
    "is not supported for stdio",
    "is not supported for streamable_http",
];

/// The servers Codex loads for `worktree`, the conversation's folder, read on `connection`, the
/// session's own service. Fails as the read fails.
pub(crate) async fn read_codex_loaded_servers(
    connection: &CodexAppServerConnection,
    worktree: &Path,
) -> Result<CodexLoadedServers, CodexError> {
    let read = read_codex_config::<Value>(connection, Some(worktree), false).await?;
    Ok(CodexLoadedServers::of_config(read.config))
}

/// The `mcp_servers` table one start, resume or fork of `settings`' session carries over
/// `loaded`, the call's own read, with the daemon's entries the spawn opened on `route` and each
/// stdio server in the sandbox of `service`, the session's own, where the session runs sandboxed:
/// the whole entry of each server the session switches on that the read does not load is read
/// through `services` from the person's own Codex folder on one service, at most one started for
/// it, with one `config/read` per folder those servers are read at, and none when the read loads
/// them all.
/// Fails as the sandbox's wrap fails, as the folder's service cannot be started or a read fails.
pub(crate) async fn compose_codex_call_table(
    services: &CodexServiceRegistry,
    service: &CodexService,
    settings: &CodexThreadSettings,
    route: Option<&OpenedToolServerRoute>,
    loaded: &CodexLoadedServers,
) -> Result<Map<String, Value>, CodexError> {
    let sandbox_wrap = compose_codex_sandbox_wrap(
        settings,
        service.native_command(),
        service.home().codex_home.clone(),
    )?;
    let worktree = settings.working_directory.as_path();
    let repository_root = codex_repository_root(&settings.profile_folders);
    let mut unloaded_by_folder: BTreeMap<PathBuf, Vec<&McpServerBindingRef>> = BTreeMap::new();
    for binding in codex_unloaded_bindings(&settings.tool_servers, loaded, repository_root) {
        unloaded_by_folder
            .entry(codex_binding_folder(binding, worktree))
            .or_default()
            .push(binding);
    }
    let unloaded_entries = if unloaded_by_folder.is_empty() {
        Vec::new()
    } else {
        services
            .read_on_personal_folder(PersonalFolderRead::Config, |service| async move {
                let connection = service.connection()?;
                let mut entries = Vec::new();
                for (folder, bindings) in unloaded_by_folder {
                    let layers = read_codex_config_layers(&connection, &folder).await?;
                    for binding in bindings {
                        let observed = observe_in_codex_layers(&layers, binding).await?;
                        // A binding whose folder declares no transport for it has nothing to send.
                        if let McpServerObservedEntry::Present(entry) = observed.entry {
                            entries.push((binding.clone(), entry));
                        }
                    }
                }
                Ok::<Vec<(McpServerBindingRef, McpServerEntry)>, CodexError>(entries)
            })
            .await?
    };
    Ok(compose_codex_session_table(CodexSessionTableInput {
        tool_servers: &settings.tool_servers,
        loaded,
        unloaded_entries: &unloaded_entries,
        route,
        repository_root,
        is_copy_fork: false,
        sandbox_wrap: sandbox_wrap.as_ref(),
    }))
}

/// Reads what Codex loads for `worktree` on `connection`, then runs `compose_and_send`, which
/// composes the call's table and params over that read and sends the call. Where Codex refuses
/// the call, with no `data`, because it could not load the configuration or a server's entry
/// holds a member its transport does not take, the servers are read again, and the call is sent
/// once more over the new read when it loads other names, its answer final; an unchanged read
/// returns the refusal. Fails as either read fails, and as the call does.
pub(crate) async fn send_with_stale_name_resend<Reply, Sending>(
    connection: &CodexAppServerConnection,
    worktree: &Path,
    mut compose_and_send: impl FnMut(CodexLoadedServers) -> Sending,
) -> Result<Reply, CodexError>
where
    Sending: Future<Output = Result<Reply, CodexError>>,
{
    let loaded = read_codex_loaded_servers(connection, worktree).await?;
    let refusal = match compose_and_send(loaded.clone()).await {
        Err(refusal) if is_stale_configuration_refusal(&refusal) => refusal,
        sent => return sent,
    };
    let reread = read_codex_loaded_servers(connection, worktree).await?;
    if reread.has_same_names(&loaded) {
        return Err(refusal);
    }
    compose_and_send(reread).await
}

// Whether `error` is Codex's refusal of a configuration that no longer loads as read: no `data`,
// which a cloud bundle's failure always carries, and a load failure or a transport's refusal of a
// member.
fn is_stale_configuration_refusal(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::ProviderRequest { data: None, message, .. }
            if message.starts_with(CODEX_CONFIGURATION_LOAD_FAILURE)
                || CODEX_TRANSPORT_MEMBER_REFUSALS
                    .iter()
                    .any(|refusal| message.contains(refusal))
    )
}
