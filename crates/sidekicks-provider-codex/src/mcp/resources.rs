//! What one of a session's servers offers to attach, as Codex lists it on the session's own
//! conversation: `mcpServerStatus/list` at its full detail, whose rows carry each server's
//! resources beside its resource templates, which are no resources and are not listed; and one
//! resource's content, as Codex reads it on that conversation with `mcpServer/resource/read`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, McpServerLaunch, McpServerReach,
    not_a_session_server, read_listed_mcp_resource, read_mcp_resource_content,
};

use super::config::server_entry::{
    ARGS_MEMBER, BEARER_TOKEN_ENV_VAR_MEMBER, BEARER_TOKEN_MEMBER, COMMAND_MEMBER, CWD_MEMBER,
    ENV_HTTP_HEADERS_MEMBER, ENV_MEMBER, HTTP_HEADERS_HELPER_MEMBER, HTTP_HEADERS_MEMBER,
    STARTUP_TIMEOUT_MS_MEMBER, STARTUP_TIMEOUT_SEC_MEMBER, URL_MEMBER, read_stdio_variable_names,
    startup_timeout_seconds,
};
use super::sandbox_wrap::server_variable_names;
use super::sign_in::CodexServerEntryReader;
use crate::app_server_protocol::{
    MCP_SERVER_RESOURCE_READ_METHOD, MCP_SERVER_STATUS_LIST_METHOD, McpResourceReadParams,
    McpServerStatusDetail,
};
use crate::lifecycle::CodexDriver;
use crate::mcp::status_list::list_codex_mcp_server_status_pages;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::transport::connection::{read_codex_object, unreadable_reply};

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
            working_folder,
            environment,
        } = launch;
        let unavailable = || DriverError::from(not_a_session_server(binding.server_name()));
        let entry = CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder)
            .for_session(guest.clone())
            .read(&binding, root_folder.as_deref())
            .await?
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
        let inbound = self.sessions.slots.require_live(session_id)?;
        let conversation = call_codex_lifecycle(&inbound, |reply| {
            CodexLifecycleCall::ReadConversation { reply }
        })
        .await?;
        let wire_name = conversation.proxy.as_ref().map_or_else(
            || server_name.as_str().to_owned(),
            |proxy| proxy.wire_name(&server_name),
        );
        let connection = conversation.connection?;
        let mut resources = Vec::new();
        let mut is_listed = false;
        let mut is_page_unread = false;
        let is_every_page_read = list_codex_mcp_server_status_pages(
            &connection,
            Some(&conversation.thread_id),
            Some(&wire_name),
            McpServerStatusDetail::Full,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => {
                    for row in rows.into_iter().filter(|row| row.name == wire_name) {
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
        let inbound = self.sessions.slots.require_live(session_id)?;
        let conversation = call_codex_lifecycle(&inbound, |reply| {
            CodexLifecycleCall::ReadConversation { reply }
        })
        .await?;
        let wire_name = conversation.proxy.as_ref().map_or_else(
            || server_name.as_str().to_owned(),
            |proxy| proxy.wire_name(&server_name),
        );
        let connection = conversation.connection?;
        // The read's own refusal of an unknown server carries no code to read, so the list for the
        // name says whether the conversation runs it.
        let mut registration = None;
        let mut is_page_unread = false;
        let complete = list_codex_mcp_server_status_pages(
            &connection,
            Some(&conversation.thread_id),
            Some(&wire_name),
            McpServerStatusDetail::ToolsAndAuthOnly,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => {
                    for row in rows.into_iter().filter(|row| row.name == wire_name) {
                        if registration.replace(row).is_some() {
                            is_page_unread = true;
                        }
                    }
                }
                Err(_) => is_page_unread = true,
            },
        )
        .await?;
        if is_page_unread || !complete {
            return Err(DriverError::from(unreadable_reply(
                MCP_SERVER_STATUS_LIST_METHOD,
            )));
        }
        let registration =
            registration.ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        let reply = connection
            .request(
                MCP_SERVER_RESOURCE_READ_METHOD,
                &McpResourceReadParams {
                    thread_id: Some(conversation.thread_id),
                    environment_id: registration.environment_id.map(NonEmptyText::into_string),
                    meta: None,
                    origin_call_id: None,
                    server: wire_name,
                    uri,
                    connector_id: None,
                    target: None,
                },
            )
            .await?;
        let unreadable = || DriverError::from(unreadable_reply(MCP_SERVER_RESOURCE_READ_METHOD));
        let read = read_codex_object::<ResourceReadReply>(reply.get()).ok_or_else(unreadable)?;
        let contents = read
            .contents
            .into_iter()
            .map(|content| read_mcp_resource_content(content).ok_or_else(unreadable))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(McpResourceReadSource::Read(contents))
    }
}

/// Resolves the final entry, including a sandbox wrapper, using only this conversation's
/// environment. A malformed entry or an unavailable credential leaves no usable route.
pub(super) fn effective_reach(
    entry: &Map<String, Value>,
    binding: &sidekicks_contracts::mcp::server::McpServerBindingRef,
    working_folder: &std::path::Path,
    environment: &[(String, String)],
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
) -> Result<McpServerReach, DriverError> {
    let unavailable = || DriverError::from(not_a_session_server(binding.server_name()));
    let values = |key: &str| -> Result<BTreeMap<String, String>, DriverError> {
        Ok(entry
            .get(key)
            .filter(|value| !value.is_null())
            .map(BTreeMap::deserialize)
            .transpose()
            .map_err(|_| unavailable())?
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
            .map_err(|_| unavailable())?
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
            sandbox_profiles: Vec::new(),
            distribution,
            program: program.to_owned(),
            arguments,
            working_folder: Some(folder),
            process_environment: inherited,
            server_environment: values(ENV_MEMBER)?.into_iter().collect(),
        });
    }
    if entry
        .get(HTTP_HEADERS_HELPER_MEMBER)
        .is_some_and(|helper| !helper.is_null())
    {
        return Err(unavailable());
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
        startup_timeout,
        distribution,
        address,
        headers: headers.into_iter().collect(),
    })
}
