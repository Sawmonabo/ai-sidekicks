//! Each account reports its organization servers and claude.ai connectors on one hook-free
//! process. Only the provider's own rows can make a connector visible.
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::ReportedVersionReading;
use sidekicks_provider::driver::mcp_server::read::McpProbeReading;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusEmission;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::mcp::config::ClaudeMcpServer;
use crate::mcp::connectors::organization_mark::ClaudeConnectorMarks;
use crate::mcp::organization::{
    is_organization_row, read_claude_organization_servers, remote_server_view,
};
use crate::mcp::precedence::ClaudeMcpAccountServers;
use crate::session::errors::ClaudeSessionError;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeSettingsReply};
use crate::session::transport::mcp_status::{ClaudeMcpServerStatusRow, ClaudeMcpStatusReply};
use crate::tools::normalize_claude_mcp_status_reply;
use crate::version::read_reported_version;

pub(crate) mod organization_mark;

// The daemon waits for a subscription's first connector, then one unchanged count.
const CONNECTOR_WAIT: Duration = Duration::from_secs(27);
const CONNECTOR_STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// Where one account's read runs: the account's process environment, the account, and the empty
/// folder under its home the process starts in.
pub(crate) struct ClaudeAccountServersReadRequest {
    /// The environment of a process on the account's home.
    pub(crate) environment: Vec<(String, String)>,
    /// The account.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The empty folder the process runs in, made where absent.
    pub(crate) working_folder: PathBuf,
}

/// What one account's process answered on its last status read and its
/// `get_settings` reply as it came, which can carry headers and whole addresses, so it lives only
/// until the account's servers are read from it.
pub(crate) struct ClaudeAccountServerAnswers {
    /// The `mcp_status` reply, read.
    pub(crate) mcp_status: ClaudeMcpStatusReply,
    /// The `get_settings` reply.
    pub(crate) settings: Option<Box<RawValue>>,
}

/// The initialized account process and whether its reply names a subscription.
pub(crate) struct ClaudeAccountServerProcess {
    /// The channel to close after reading the servers.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// Whether it can still be fetching a connector list.
    pub(crate) has_subscription: bool,
}

/// Reads the first status while the connector marks are fetched. With a subscription, waits for
/// the list to fill, its nonzero count to settle, or the end of the bounded wait.
pub(crate) async fn read_claude_account_answers<ListRead>(
    process: &ClaudeAccountServerProcess,
    read_connector_list: impl FnOnce(Option<String>) -> ListRead,
) -> Result<(ClaudeAccountServerAnswers, Option<ClaudeConnectorMarks>), ClaudeSessionError>
where
    ListRead: Future<Output = Option<ClaudeConnectorMarks>>,
{
    let channel = &process.channel;
    let deadline = Instant::now() + CONNECTOR_WAIT;
    let version = channel
        .send_control_request(ClaudeControlRequest::GetBinaryVersion {})
        .await?;
    let build_version = read_build_version(version.response.as_deref());
    let settings = channel
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    let status = || channel.send_control_request(ClaudeControlRequest::McpStatus {});
    let (list, answer) = tokio::join!(read_connector_list(build_version), status());
    let mut reply = ClaudeMcpStatusReply::read(answer?.response.as_deref());
    if process.has_subscription {
        let mut last_count = None;
        loop {
            let count = count_connector_rows(&reply);
            let now = Instant::now();
            if now >= deadline
                || count > 0 && last_count == Some(count)
                || list
                    .as_ref()
                    .is_some_and(|marks| count >= marks.listed_row_count())
            {
                break;
            }
            last_count = Some(count);
            tokio::time::sleep_until((now + CONNECTOR_STATUS_INTERVAL).min(deadline)).await;
            if Instant::now() >= deadline {
                break;
            }
            let Ok(answer) = tokio::time::timeout_at(deadline, status()).await else {
                break;
            };
            reply = ClaudeMcpStatusReply::read(answer?.response.as_deref());
        }
    }
    Ok((
        ClaudeAccountServerAnswers {
            mcp_status: reply,
            settings: settings.response,
        },
        list,
    ))
}

/// Reads the account's own connector and organization rows. A connector's id joins its
/// description and organization mark only after Claude Code reported the row.
pub(crate) fn read_claude_account_servers(
    provider_account_id: &ProviderAccountId,
    answers: &ClaudeAccountServerAnswers,
    marks: Option<&ClaudeConnectorMarks>,
) -> ClaudeMcpAccountServers {
    let reply = &answers.mcp_status;
    let emissions = normalize_claude_mcp_status_reply(reply).map_or_default(|read| read.emissions);
    let rows = reply
        .servers
        .as_ref()
        .map_or_default(|rows| rows.0.as_slice());
    let settings = ClaudeSettingsReply::read(answers.settings.as_deref());
    let organization = read_claude_organization_servers(rows, settings.effective.as_ref());
    let (connectors, connector_readings) = rows
        .iter()
        .filter(|row| is_connector_row(row))
        .filter_map(|row| {
            let connector = read_connector(provider_account_id, row, marks)?;
            let reading = read_row_reading(&connector.binding, row, &emissions)?;
            Some((connector, reading))
        })
        .unzip();
    let organization_readings = organization
        .servers
        .iter()
        .filter_map(|server| {
            let name = server.binding.server_name().as_str();
            let row = rows
                .iter()
                .find(|row| is_organization_row(row) && row.name.as_deref() == Some(name))?;
            read_row_reading(&server.binding, row, &emissions)
        })
        .collect();
    ClaudeMcpAccountServers {
        restrictions: crate::mcp::loads::ClaudeMcpRestrictions::read(&settings),
        loaded_organization_servers: rows
            .iter()
            .filter(|row| is_organization_row(row))
            .filter_map(|row| McpServerName::new(row.name.clone()?).ok())
            .collect(),
        provider_account_id: provider_account_id.clone(),
        organization_servers: organization.servers,
        connectors,
        connector_readings,
        organization_readings,
        organization_entries: organization.entries,
    }
}

// How many connectors an `mcp_status` reply reports.
fn count_connector_rows(reply: &ClaudeMcpStatusReply) -> usize {
    reply.servers.as_ref().map_or(0, |rows| {
        rows.0.iter().filter(|row| is_connector_row(row)).count()
    })
}

/// Whether `row` is one of the account's claude.ai connectors.
pub(crate) fn is_connector_row(row: &ClaudeMcpServerStatusRow) -> bool {
    row.origin() == Some("claudeai")
}

// The canonical version a `get_binary_version` `reply` reports; `None` where it reports none.
fn read_build_version(reply: Option<&RawValue>) -> Option<String> {
    let reply: serde_json::Value = serde_json::from_str(reply?.get()).ok()?;
    match read_reported_version(&reply) {
        ReportedVersionReading::Version(version) => Some(version),
        ReportedVersionReading::UnreadableReply(_) => None,
    }
}

// What the account's process reported of `binding` through `row`: the row's reading and error
// text through the one status mapping, and its tools; `None` for a row the mapping refused.
fn read_row_reading(
    binding: &McpServerBindingRef,
    row: &ClaudeMcpServerStatusRow,
    emissions: &[McpServerStatusEmission],
) -> Option<McpProbeReading> {
    let emission = emissions
        .iter()
        .find(|emission| Some(emission.server_name.as_str()) == row.name.as_deref())?;
    Some(McpProbeReading {
        binding: binding.clone(),
        reading: emission.reading,
        failure_text: emission.failure_text.clone(),
        tools: emission.tools.clone().unwrap_or_default(),
    })
}

// Only a row in this account's provider report may surface its id's description and mark.
fn read_connector(
    provider_account_id: &ProviderAccountId,
    row: &ClaudeMcpServerStatusRow,
    marks: Option<&ClaudeConnectorMarks>,
) -> Option<ClaudeMcpServer> {
    let server_name = McpServerName::new(row.name.clone()?).ok()?;
    let marked = marks.zip(
        row.config
            .as_ref()
            .and_then(|config| config.connector_id.as_deref()),
    );
    let config = row
        .config
        .as_ref()
        .and_then(|config| {
            let address = config.address.as_ref()?;
            remote_server_view(
                "http",
                address.stripped_url.clone(),
                (!address.query_param_names.is_empty()).then(|| address.query_param_names.clone()),
                None,
            )
        })
        .unwrap_or(McpServerConfigView::Unknown { enabled: None });
    Some(ClaudeMcpServer {
        binding: McpServerBindingRef::Connector {
            provider: DESCRIPTOR.provider_id(),
            scope_ref: provider_account_id.clone(),
            server_name,
        },
        config,
        organization_managed: marked.and_then(|(marks, id)| marks.mark(id)),
        description: marked.and_then(|(marks, id)| marks.description(id)),
        sign_in_settings: None,
        plugin_id: None,
    })
}
