//! What one of a session's servers offers to attach, as Codex lists it on the session's own
//! conversation: `mcpServerStatus/list` at its full detail, whose rows carry each server's
//! resources beside its resource templates, which are no resources and are not listed; and one
//! resource's content, as Codex reads it on that conversation with `mcpServer/resource/read`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::McpPluginLaunch;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, McpServerLaunch, McpServerReach, McpToolTimeout,
    not_a_session_server, read_listed_mcp_resource, read_mcp_resource_content,
};
use sidekicks_store::database::stored_column::StoredJsonFault;

use super::config::plugins::{CodexPluginServer, prepare_plugin_data};
use super::config::server_entry::{
    ARGS_MEMBER, AUTH_MEMBER, BEARER_TOKEN_ENV_VAR_MEMBER, BEARER_TOKEN_MEMBER,
    CODEX_DEFAULT_TOOL_TIMEOUT_SECONDS, COMMAND_MEMBER, CWD_MEMBER, ENV_HTTP_HEADERS_MEMBER,
    ENV_MEMBER, HTTP_HEADERS_HELPER_MEMBER, HTTP_HEADERS_MEMBER, STARTUP_TIMEOUT_MS_MEMBER,
    STARTUP_TIMEOUT_SEC_MEMBER, TOOL_TIMEOUT_SEC_MEMBER, URL_MEMBER, read_stdio_variable_names,
    startup_timeout_seconds,
};
use super::config::{CodexMcpRoot, read_codex_mcp_config};
use super::inspection::ListedServer;
use super::sandbox_wrap::server_variable_names;
use super::sign_in::CodexServerEntryReader;
use crate::app_server_protocol::{
    MCP_SERVER_RESOURCE_READ_METHOD, MCP_SERVER_STATUS_LIST_METHOD, McpResourceReadParams,
    McpServerStatusDetail,
};
use crate::lifecycle::CodexDriver;
use crate::mcp::status_list::list_codex_mcp_server_status_pages;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object, unreadable_reply};

// A thread-wide server has no environment. Keep a scoped server's exact registration for reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceRow {
    name: String,
    environment_id: Option<NonEmptyText>,
    #[serde(default)]
    resources: Vec<Value>,
}

// The read's reply: each content as MCP writes it; the rest is not read.
#[derive(Deserialize)]
struct ResourceReadReply {
    contents: Vec<Value>,
}

// Keep the provider's name and its original grant together until the final reply.
struct ResourceConversation {
    thread_id: String,
    connection: Arc<CodexAppServerConnection>,
    wire_name: String,
    proxy: Option<Arc<super::proxy::CodexProxy>>,
    _payer: Option<CodexTurnLease>,
}

impl ResourceConversation {
    fn check(&self, declared: &McpServerName) -> Result<(), DriverError> {
        if let Some(proxy) = &self.proxy {
            proxy.check_resource(declared)?;
        }
        Ok(())
    }
}

impl CodexDriver {
    /// Reaches the selected server from the same effective entry used by a sign-in,
    /// with the provider's inherited variables and the entry's own values.
    pub(crate) async fn reach_tool_server(
        &self,
        launch: McpServerLaunch,
    ) -> Result<McpServerReach, DriverError> {
        let McpServerLaunch {
            sandboxed,
            guest,
            binding,
            root_folder,
            entry_revision,
            working_folder,
            environment,
            ..
        } = launch;
        let unavailable = || DriverError::from(not_a_session_server(binding.server_name()));
        let entry = if matches!(&binding, McpServerBindingRef::Plugin { .. }) {
            let revision = entry_revision.ok_or_else(unavailable)?;
            let home = guest
                .as_ref()
                .map_or(self.project_rules.home_folder.as_path(), |guest| {
                    guest.user_home.as_path()
                });
            let folder = root_folder.as_deref().unwrap_or(home);
            self.registry
                .read_on_personal_folder(guest.as_ref(), PersonalFolderRead::Config, |service| {
                    selected_plugin(service, folder, &binding, revision)
                })
                .await?
        } else {
            let revision = entry_revision.ok_or_else(unavailable)?;
            CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder)
                .for_session(guest.clone())
                .read(&binding, root_folder.as_deref())
                .await?
                .filter(|entry| {
                    super::config::entry_revision(Value::Object(entry.clone())) == revision
                })
        }
        .ok_or_else(unavailable)?;
        let mut reach = effective_reach(
            &entry,
            &binding,
            &working_folder,
            &environment,
            guest.as_deref(),
        )?;
        if sandboxed
            && let McpServerReach::Stdio {
                sandbox_profiles, ..
            } = &mut reach
        {
            *sandbox_profiles = self.registry.server_profiles(guest.as_ref()).await?;
        }
        Ok(reach)
    }

    /// The resources Codex lists for `server_name` on `session_id`'s live conversation, every
    /// page read, `complete` false where the page cap stopped the read or a page did not read; a
    /// resource that does not read is left out. Refused `mcp.server.notRunning` when Codex lists
    /// no such server for the conversation, and as the session holds no live conversation or a
    /// request fails.
    pub(crate) async fn list_mcp_resources(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> Result<McpResourceSource, DriverError> {
        let conversation = self.resource_conversation(session_id, &server_name).await?;
        let mut resources = Vec::new();
        let mut is_listed = false;
        let mut is_page_unread = false;
        let is_every_page_read = list_codex_mcp_server_status_pages(
            &conversation.connection,
            Some(&conversation.thread_id),
            Some(&conversation.wire_name),
            McpServerStatusDetail::Full,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => {
                    for row in rows
                        .into_iter()
                        .filter(|row| row.name == conversation.wire_name)
                    {
                        is_listed = true;
                        resources.extend(
                            row.resources
                                .into_iter()
                                .filter_map(read_listed_mcp_resource),
                        );
                    }
                }
                Err(error) => {
                    is_page_unread = true;
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a page of codex's mcp server list did not read; its resources are left out"
                    );
                }
            },
        )
        .await?;
        conversation.check(&server_name)?;
        if !is_listed {
            return Err(DriverError::from(not_a_session_server(&server_name)));
        }
        Ok(McpResourceSource::Listed {
            resources,
            complete: is_every_page_read && !is_page_unread,
        })
    }

    /// The content Codex reads for `uri`, a resource of `server_name`, on `session_id`'s live
    /// conversation, every content it answered in order. Refused `mcp.server.notRunning` when
    /// Codex lists no such server for the conversation, and as the session holds no live
    /// conversation, a request fails, or a list page or a content does not read.
    pub(crate) async fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        uri: String,
    ) -> Result<McpResourceReadSource, DriverError> {
        let conversation = self.resource_conversation(session_id, &server_name).await?;
        // The read's own refusal of an unknown server carries no code to read, so the list for the
        // name says whether the conversation runs it.
        let mut registration = None;
        let mut is_page_unread = false;
        let complete = list_codex_mcp_server_status_pages(
            &conversation.connection,
            Some(&conversation.thread_id),
            Some(&conversation.wire_name),
            McpServerStatusDetail::ToolsAndAuthOnly,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => {
                    for row in rows
                        .into_iter()
                        .filter(|row| row.name == conversation.wire_name)
                    {
                        if registration.replace(row).is_some() {
                            is_page_unread = true;
                        }
                    }
                }
                Err(_) => is_page_unread = true,
            },
        )
        .await?;
        conversation.check(&server_name)?;
        if is_page_unread || !complete {
            return Err(DriverError::from(unreadable_reply(
                MCP_SERVER_STATUS_LIST_METHOD,
            )));
        }
        let registration =
            registration.ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        let reply = conversation
            .connection
            .request(
                MCP_SERVER_RESOURCE_READ_METHOD,
                &McpResourceReadParams {
                    thread_id: Some(conversation.thread_id.clone()),
                    environment_id: registration.environment_id.map(NonEmptyText::into_string),
                    meta: None,
                    origin_call_id: None,
                    server: conversation.wire_name.clone(),
                    uri,
                    connector_id: None,
                    target: None,
                },
            )
            .await?;
        conversation.check(&server_name)?;
        let unreadable = || DriverError::from(unreadable_reply(MCP_SERVER_RESOURCE_READ_METHOD));
        let read = read_codex_object::<ResourceReadReply>(reply.get()).ok_or_else(unreadable)?;
        let contents = read
            .contents
            .into_iter()
            .map(|content| read_mcp_resource_content(content).ok_or_else(unreadable))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(McpResourceReadSource::Read(contents))
    }

    async fn resource_conversation(
        &self,
        session_id: SessionId,
        server_name: &McpServerName,
    ) -> Result<ResourceConversation, DriverError> {
        let inbound = self.sessions.slots.require_live(session_id)?;
        let conversation = call_codex_lifecycle(&inbound, |reply| {
            CodexLifecycleCall::ReadConversation { reply }
        })
        .await?;
        let connection = conversation.connection?;
        let (wire_name, payer) = match &conversation.proxy {
            Some(proxy) => {
                proxy.resource_name(server_name, &conversation.provider_account_id, &connection)?
            }
            None => (server_name.as_str().to_owned(), None),
        };
        Ok(ResourceConversation {
            thread_id: conversation.thread_id,
            connection,
            wire_name,
            proxy: conversation.proxy,
            _payer: payer,
        })
    }
}

// Re-read the selected folder alone. The plugin must still own the name with the
// approved declaration, and Codex must confirm that exact transport before any launch.
async fn selected_plugin(
    service: Arc<CodexService>,
    folder: &Path,
    binding: &McpServerBindingRef,
    revision: blake3::Hash,
) -> Result<Option<Map<String, Value>>, CodexError> {
    let Some(selected) =
        confirm_plugin(&service, folder, None, binding, PluginOwner::Daemon).await?
    else {
        return Ok(None);
    };
    if selected.launch.revision != revision {
        return Ok(None);
    }
    prepare_plugin_data(selected.data_folder.as_deref()).await?;
    Ok(Some(selected.entry))
}

/// A verified package and its unwrapped transport, kept private to this provider.
pub(super) struct Selection {
    /// The selected installation and effective permissions.
    pub(super) launch: McpPluginLaunch,
    entry: Map<String, Value>,
    data_folder: Option<PathBuf>,
}

impl Selection {
    /// Only a local program can be moved to a daemon route. A change to a provider
    /// transport needs a native fork even if the server keeps its name.
    pub(super) fn can_front(&self) -> bool {
        self.entry.contains_key(COMMAND_MEMBER) && !needs_provider(&self.entry)
    }
}

/// Credential helpers and account-authenticated transports can stay native. They
/// must not transfer to a daemon connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PluginOwner {
    /// Opened by the current Codex process.
    Codex,
    /// Opened on a front or by a workflow.
    Daemon,
}

impl PluginOwner {
    /// Only the provider may use an entry with its own credentials or redacted helper.
    pub(super) fn permits(self, listed: &ListedServer, server: &CodexPluginServer) -> bool {
        let name = server.declaration.binding.server_name().as_str();
        let entry = server.compose_codex_entry();
        if self == Self::Daemon || entry.contains_key(COMMAND_MEMBER) {
            !needs_provider(&entry) && listed.permits(name, &entry)
        } else {
            listed.name == name
                && listed.enabled
                && server
                    .read_transport()
                    .is_some_and(|transport| listed.at(&transport))
        }
    }
}

/// Recheck a launch on its own service, without opening a service or starting an MCP
/// server. An independent worktree must satisfy both its own and its project's policy.
pub(super) async fn confirm_plugin(
    service: &CodexService,
    folder: &Path,
    project: Option<PlacedPath>,
    binding: &McpServerBindingRef,
    owner: PluginOwner,
) -> Result<Option<Selection>, CodexError> {
    let connection = service.connection()?;
    let project = project
        .filter(|path| Path::new(path.path.as_str()) != folder)
        .map(|root| CodexMcpRoot {
            folder: PathBuf::from(root.path.as_str()),
            root,
        });
    let (reading, servers) = read_codex_mcp_config(
        &connection,
        folder,
        &service.home().codex_home,
        project.as_slice(),
    )
    .await?;
    let name = binding.server_name();
    if !reading.failed_roots.is_empty() {
        return Err(CodexError::Transport {
            detail: "The plugin's project configuration could not be read.".to_owned(),
            cause: None,
        });
    }
    let Some(server) = servers
        .iter()
        .find(|server| &server.declaration.binding == binding)
    else {
        return Ok(None);
    };
    if service.dependencies().guest.is_some() && server.declaration.names_windows_program() {
        return Ok(None);
    }
    let mut selected: Option<McpPluginLaunch> = None;
    for (root, path) in std::iter::once((None, folder)).chain(
        project
            .iter()
            .map(|root| (Some(&root.root), root.folder.as_path())),
    ) {
        let Some(plugin) = reading
            .session_configs
            .iter()
            .find(|config| config.root.as_ref() == root)
            .and_then(|config| {
                config
                    .servers
                    .iter()
                    .find(|row| row.binding.server_name() == name)
            })
            .filter(|row| row.is_enabled && &row.binding == binding)
            .and_then(|row| row.plugin.as_ref())
        else {
            return Ok(None);
        };
        let listed = ListedServer::get(service, path, name).await?;
        if !owner.permits(&listed, server)
            || !listed.matches_filters(&plugin.tool_defaults)
            || selected.as_ref().is_some_and(|working| {
                plugin.receipt != working.receipt
                    || !plugin
                        .tool_defaults
                        .permits_selection(&working.tool_defaults)
            })
        {
            return Ok(None);
        }
        selected.get_or_insert_with(|| plugin.clone());
    }
    Ok(selected.map(|launch| Selection {
        launch,
        entry: server.compose_codex_entry(),
        data_folder: server.data_folder.clone(),
    }))
}

/// Only Codex can choose its account's credentials, run a header helper or dispatch to
/// a remote environment. The daemon must never substitute one of its own connections.
pub(super) fn needs_provider(entry: &Map<String, Value>) -> bool {
    entry
        .get("environment_id")
        .is_some_and(|id| !id.is_null() && id != "local")
        || [HTTP_HEADERS_HELPER_MEMBER, AUTH_MEMBER]
            .iter()
            .any(|key| entry.get(*key).is_some_and(|value| !value.is_null()))
}

/// Resolves the final entry, including a sandbox wrapper, using only this conversation's
/// environment. A malformed entry or an unavailable credential leaves no usable route.
pub(super) fn effective_reach(
    entry: &Map<String, Value>,
    binding: &McpServerBindingRef,
    working_folder: &Path,
    environment: &[(String, String)],
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
) -> Result<McpServerReach, DriverError> {
    let unavailable = || not_a_session_server(binding.server_name());
    if needs_provider(entry) {
        return Err(unavailable().into());
    }
    // The parser's message can quote an argument, environment value or header.
    let malformed = |error| unavailable().with_source(StoredJsonFault::from(error));
    let values = |key: &str| -> Result<BTreeMap<String, String>, DriverError> {
        Ok(entry
            .get(key)
            .filter(|value| !value.is_null())
            .map(BTreeMap::deserialize)
            .transpose()
            .map_err(malformed)?
            .unwrap_or_default())
    };
    let distribution = guest.map(|guest| guest.place.clone());
    let startup_timeout = startup_timeout_seconds(
        entry
            .get(STARTUP_TIMEOUT_SEC_MEMBER)
            .and_then(Value::as_f64),
        entry.get(STARTUP_TIMEOUT_MS_MEMBER).and_then(Value::as_f64),
    )
    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    let tool_timeout = McpToolTimeout::Active(match entry.get(TOOL_TIMEOUT_SEC_MEMBER) {
        None | Some(Value::Null) => Duration::from_secs(CODEX_DEFAULT_TOOL_TIMEOUT_SECONDS),
        Some(seconds) => Duration::try_from_secs_f64(seconds.as_f64().ok_or_else(unavailable)?)
            .map_err(|error| unavailable().with_source(error))?,
    });
    let rules = if distribution.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let variable = |name: &str| rules.environment_value(environment, name);
    if let Some(program) = entry.get(COMMAND_MEMBER).and_then(Value::as_str) {
        let declared = read_stdio_variable_names(entry).ok_or_else(unavailable)?;
        let inherited = server_variable_names(&declared, rules)
            .into_iter()
            .filter_map(|name| variable(name).map(|value| (name.to_owned(), value.to_owned())))
            .collect();
        let arguments = entry
            .get(ARGS_MEMBER)
            .filter(|value| !value.is_null())
            .map(Vec::deserialize)
            .transpose()
            .map_err(malformed)?
            .unwrap_or_default();
        let folder = entry.get(CWD_MEMBER).and_then(Value::as_str).map_or_else(
            || working_folder.to_owned(),
            |path| {
                if rules.is_absolute(path) {
                    return std::path::PathBuf::from(path);
                }
                let place = distribution
                    .clone()
                    .map(sidekicks_contracts::place::Place::Wsl);
                sidekicks_workspace::wsl::join(place.as_ref(), working_folder, path)
            },
        );
        return Ok(McpServerReach::Stdio {
            startup_timeout,
            tool_timeout,
            sandbox_profiles: Vec::new(),
            distribution,
            program: program.to_owned(),
            arguments,
            working_folder: Some(folder),
            process_environment: inherited,
            server_environment: values(ENV_MEMBER)?.into_iter().collect(),
        });
    }
    let address = entry
        .get(URL_MEMBER)
        .and_then(Value::as_str)
        .and_then(McpServerAddress::new)
        .ok_or_else(unavailable)?;
    let mut headers = values(HTTP_HEADERS_MEMBER)?;
    for (header, name) in values(ENV_HTTP_HEADERS_MEMBER)? {
        if let Some(value) = variable(&name) {
            headers.insert(header, value.to_owned());
        }
    }
    let token = match entry
        .get(BEARER_TOKEN_ENV_VAR_MEMBER)
        .and_then(Value::as_str)
    {
        Some(name) => Some(variable(name).ok_or_else(unavailable)?),
        None => entry.get(BEARER_TOKEN_MEMBER).and_then(Value::as_str),
    };
    if let Some(token) = token {
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    }
    Ok(McpServerReach::Address {
        requires_sign_in: false,
        startup_timeout,
        tool_timeout,
        distribution,
        address,
        headers: headers.into_iter().collect(),
    })
}
