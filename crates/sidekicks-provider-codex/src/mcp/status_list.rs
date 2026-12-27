//! Codex's `mcpServerStatus/list` on one conversation, read page by page into bounded readings
//! that carry each server's tools: the one read the machine probe and a live session's leg share,
//! and the paged read beneath it, at whichever detail a caller asks for.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusEmission, McpToolAnnotations,
};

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

/// Codex registers servers either on the whole thread or in a named environment.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) enum ServerScope {
    /// The provider supplied no environment.
    Thread,
    /// The environment named on a status row or call.
    Environment(NonEmptyText),
    /// Malformed or conflicting evidence cannot identify a registration.
    Unknown,
}

impl ServerScope {
    /// Read the same scope on a server listing and on its tool call.
    pub(crate) fn read(row: &Value) -> Self {
        match row.get("environmentId") {
            None | Some(Value::Null) => Self::Thread,
            Some(Value::String(id)) => {
                NonEmptyText::new(id.clone()).map_or(Self::Unknown, Self::Environment)
            }
            _ => Self::Unknown,
        }
    }
}

/// Preserve distinct registrations through alias restoration and across page boundaries.
#[derive(Default)]
pub(crate) struct ServerStatuses {
    /// Status rows in provider order.
    pub(crate) rows: Vec<(ServerScope, McpServerStatusEmission)>,
    /// An unread page could contain another registration with the same name.
    pub(crate) complete: bool,
}

/// Read each accepted row together with its own raw registration. Rejections do
/// not shift later rows onto an earlier environment.
pub(super) fn status_page(
    rows: &Value,
) -> (
    bool,
    impl Iterator<Item = (ServerScope, Option<&Value>, McpServerStatusEmission)>,
) {
    let listed = normalize_codex_mcp_server_status_list(rows);
    for rejection in &listed.rejections {
        tracing::warn!(reason = %rejection.reason, "a codex mcp server status was refused");
    }
    let mut raw = rows.as_array().into_iter().flatten();
    let entries = listed.emissions.into_iter().map(move |emission| {
        let row = raw.find(|row| {
            row.get("name").and_then(Value::as_str) == Some(emission.server_name.as_str())
        });
        (
            row.map_or(ServerScope::Unknown, ServerScope::read),
            row,
            emission,
        )
    });
    (listed.rejections.is_empty(), entries)
}

/// The status leg and machine inventory show one row per name. Keep the most severe
/// registration's own error, preferring the latest report on ties. A disabled sibling
/// contributes no status while another registration is active.
pub(crate) fn combine_registrations(
    mut held: McpServerStatusEmission,
    next: McpServerStatusEmission,
) -> McpServerStatusEmission {
    let rank = |reading| match reading {
        McpServerReading::Observed(status) => status.severity_rank(),
        McpServerReading::SwitchedOff => usize::MAX,
    };
    if rank(next.reading) <= rank(held.reading) {
        held.reading = next.reading;
        held.failure_text = next.failure_text;
    }
    if let Some(tools) = next.tools {
        let Some(listed) = held.tools.as_mut() else {
            held.tools = Some(tools);
            return held;
        };
        // This list is for display only. Approval hints stay with the exact registration.
        listed.extend(tools);
        listed.sort_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
        listed.dedup_by(|next, first| {
            if first.name != next.name {
                return false;
            }
            if first.title != next.title {
                first.title = None;
            }
            if first.description != next.description {
                first.description = None;
            }
            if first.annotations != next.annotations {
                first.annotations = McpToolAnnotations::default();
            }
            true
        });
    }
    held
}

/// Startup notices by name and registration, oldest first.
pub(crate) type StartupReadings =
    HashMap<McpServerName, Vec<(ServerScope, McpServerStatusEmission)>>;

/// Pair tools with the exact registration before reducing the list to one row per
/// name. Retain notices for failed siblings omitted from the tools list.
pub(crate) fn statuses_by_name(
    rows: impl IntoIterator<Item = (ServerScope, McpServerStatusEmission)>,
    startups: &StartupReadings,
) -> HashMap<McpServerName, McpServerStatusEmission> {
    let mut grouped = StartupReadings::new();
    for (scope, row) in rows {
        let server = grouped
            .entry(row.server_name.clone())
            .or_insert_with(|| startups.get(&row.server_name).cloned().unwrap_or_default());
        if let Some((_, notice)) = server.iter_mut().find(|(held, _)| *held == scope) {
            notice.tools = row.tools;
        } else {
            server.push((scope, row));
        }
    }
    grouped
        .into_iter()
        .filter_map(|(name, rows)| {
            let summary = rows
                .into_iter()
                .map(|(_, row)| row)
                .reduce(combine_registrations)?;
            Some((name, summary))
        })
        .collect()
}

/// Reads the conversation's status and tools. Each selected app gets just its own tools
/// under its connector id. Fails as the list request fails.
pub(crate) async fn list_codex_mcp_server_statuses(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    apps: &[McpServerName],
) -> Result<ServerStatuses, CodexError> {
    let mut statuses = Vec::new();
    let mut readable = true;
    let complete = list_codex_mcp_server_status_pages(
        connection,
        Some(thread_id),
        None,
        McpServerStatusDetail::ToolsAndAuthOnly,
        |rows| {
            let (valid, entries) = status_page(rows);
            readable &= valid;
            for (scope, row, emission) in entries {
                readable &= scope != ServerScope::Unknown;
                if emission.server_name.as_str() != APPS_SERVER {
                    statuses.push((scope, emission));
                } else if !apps.is_empty() {
                    let mut tools = HashMap::new();
                    if let Some(row) = row.and_then(Value::as_object) {
                        super::apps::collect_app_tools(row, &mut tools);
                    }
                    for name in apps {
                        statuses.push((
                            scope.clone(),
                            McpServerStatusEmission {
                                server_name: name.clone(),
                                tools: emission
                                    .tools
                                    .as_ref()
                                    .map(|_| tools.remove(name.as_str()).unwrap_or_default()),
                                reading: emission.reading,
                                failure_text: emission.failure_text.clone(),
                            },
                        ));
                    }
                }
            }
        },
    )
    .await?;
    Ok(ServerStatuses {
        rows: statuses,
        complete: complete && readable,
    })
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
