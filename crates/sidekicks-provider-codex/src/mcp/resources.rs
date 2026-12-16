//! What one of a session's servers offers to attach, as Codex lists it on the session's own
//! conversation: `mcpServerStatus/list` at its full detail, whose rows carry each server's
//! resources beside its resource templates, which are no resources and are not listed; and one
//! resource's content, as Codex reads it on that conversation with `mcpServer/resource/read`.

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, not_a_session_server, read_listed_mcp_resource,
    read_mcp_resource_content,
};

use crate::app_server_protocol::{
    MCP_SERVER_RESOURCE_READ_METHOD, MCP_SERVER_STATUS_LIST_METHOD, McpResourceReadParams,
    McpServerStatusDetail,
};
use crate::lifecycle::CodexDriver;
use crate::mcp::status_list::list_codex_mcp_server_status_pages;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::transport::connection::{read_codex_object, unreadable_reply};

// One server's row of the full list: its name and its resources; the rest is not read.
#[derive(Deserialize)]
struct ResourceRow {
    name: String,
    #[serde(default)]
    resources: Vec<Value>,
}

// The read's reply: each content as MCP writes it; the rest is not read.
#[derive(Deserialize)]
struct ResourceReadReply {
    contents: Vec<Value>,
}

impl CodexDriver {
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
        let connection = conversation.connection?;
        let mut resources = Vec::new();
        let mut is_listed = false;
        let mut is_page_unread = false;
        let is_every_page_read = list_codex_mcp_server_status_pages(
            &connection,
            Some(&conversation.thread_id),
            Some(server_name.as_str()),
            McpServerStatusDetail::Full,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => {
                    for row in rows
                        .into_iter()
                        .filter(|row| row.name == server_name.as_str())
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
        let connection = conversation.connection?;
        // The read's own refusal of an unknown server carries no code to read, so the list for the
        // name says whether the conversation runs it.
        let mut is_listed = false;
        let mut is_page_unread = false;
        list_codex_mcp_server_status_pages(
            &connection,
            Some(&conversation.thread_id),
            Some(server_name.as_str()),
            McpServerStatusDetail::ToolsAndAuthOnly,
            |rows| match Vec::<ResourceRow>::deserialize(rows) {
                Ok(rows) => is_listed |= rows.iter().any(|row| row.name == server_name.as_str()),
                Err(_) => is_page_unread = true,
            },
        )
        .await?;
        if is_page_unread {
            return Err(DriverError::from(unreadable_reply(
                MCP_SERVER_STATUS_LIST_METHOD,
            )));
        }
        if !is_listed {
            return Err(DriverError::from(not_a_session_server(&server_name)));
        }
        let reply = connection
            .request(
                MCP_SERVER_RESOURCE_READ_METHOD,
                &McpResourceReadParams {
                    thread_id: Some(conversation.thread_id),
                    origin_call_id: None,
                    server: server_name.as_str().to_owned(),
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
