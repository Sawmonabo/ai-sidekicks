//! Codex's `mcpServerStatus/list` on one conversation, read page by page into bounded readings
//! that carry each server's tools: the one read the machine probe and a live session's leg share,
//! and the paged read beneath it, at whichever detail a caller asks for.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusEmission;

use super::server_name::APPS_SERVER;

use crate::app_server_protocol::{
    ListMcpServerStatusParams, MCP_SERVER_STATUS_LIST_METHOD, McpServerStatusDetail,
};
use crate::session::errors::CodexError;
use crate::tools::normalize_codex_mcp_server_status_list;
use crate::transport::connection::{
    CodexAppServerConnection, CodexPageCursors, read_codex_object, unreadable_reply,
};

// The most pages one list reads, far above any server count a config holds, so a cursor that
// never ends cannot keep the read going.
const MAX_LIST_PAGES: usize = 64;

// One page of the list's reply: its rows and the cursor of the next page, where there is one.
#[derive(Deserialize)]
struct StatusListPage {
    #[serde(default)]
    data: Value,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

/// Reads the conversation's status and tools. Each selected app gets just its own tools
/// under its connector id. Fails as the list request fails.
pub(crate) async fn list_codex_mcp_server_statuses(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    apps: &[McpServerName],
) -> Result<Vec<McpServerStatusEmission>, CodexError> {
    let mut emissions = Vec::new();
    list_codex_mcp_server_status_pages(
        connection,
        Some(thread_id),
        None,
        McpServerStatusDetail::ToolsAndAuthOnly,
        |rows| {
            let listed = normalize_codex_mcp_server_status_list(rows);
            for rejection in &listed.rejections {
                tracing::warn!(reason = %rejection.reason, "a codex mcp server status was refused");
            }
            for emission in listed.emissions {
                if emission.server_name.as_str() != APPS_SERVER {
                    emissions.push(emission);
                } else if !apps.is_empty() {
                    let mut tools = HashMap::new();
                    if let Some(row) = rows
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_object)
                        .find(|row| row.get("name").and_then(Value::as_str) == Some(APPS_SERVER))
                    {
                        super::apps::collect_app_tools(row, &mut tools);
                    }
                    for name in apps {
                        emissions.push(McpServerStatusEmission {
                            server_name: name.clone(),
                            tools: emission
                                .tools
                                .as_ref()
                                .map(|_| tools.remove(name.as_str()).unwrap_or_default()),
                            reading: emission.reading,
                            failure_text: emission.failure_text.clone(),
                        });
                    }
                }
            }
        },
    )
    .await?;
    Ok(emissions)
}

/// Reads each page for a conversation or for the whole service with no conversation, or
/// `server_name` alone where given, handing `read_rows` each page's rows in order; answers
/// whether every page was read, `false` where the page cap stopped the read. Fails as a request
/// fails, and with `CodexError::Transport` for a page that cannot be read or names the cursor it
/// was sent again.
pub(crate) async fn list_codex_mcp_server_status_pages(
    connection: &CodexAppServerConnection,
    thread_id: Option<&str>,
    server_name: Option<&str>,
    detail: McpServerStatusDetail,
    mut read_rows: impl FnMut(&Value),
) -> Result<bool, CodexError> {
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    for _page in 0..MAX_LIST_PAGES {
        let reply = connection
            .request(
                MCP_SERVER_STATUS_LIST_METHOD,
                &ListMcpServerStatusParams {
                    cursor: cursor.clone(),
                    thread_id: thread_id.map(str::to_owned),
                    server_name: server_name.map(str::to_owned),
                    detail: Some(detail),
                    ..ListMcpServerStatusParams::default()
                },
            )
            .await?;
        let page = read_codex_object::<StatusListPage>(reply.get())
            .ok_or_else(|| unreadable_reply(MCP_SERVER_STATUS_LIST_METHOD))?;
        read_rows(&page.data);
        cursor = cursors.next(MCP_SERVER_STATUS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(true);
        }
    }
    tracing::warn!(
        pages = MAX_LIST_PAGES,
        "codex's mcp server status list did not end; the servers read so far are kept"
    );
    Ok(false)
}
