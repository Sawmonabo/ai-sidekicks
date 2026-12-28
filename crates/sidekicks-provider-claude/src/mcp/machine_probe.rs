//! Reads only servers Claude Code reports loading. Sending declarations back would give
//! omitted servers a second route around the provider's policy.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::ReadFolderSelection;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::mcp_server::read::McpProbeReading;
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use sidekicks_provider::wsl::GuestHome;
use tokio::time::Instant;

use crate::account::ClaudeProbeFolders;
use crate::account::credentials::SECURE_STORAGE_FOLDER_VARIABLE;
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::errors::ClaudeSessionError;
use crate::session::process::ClaudeLaunchToken;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::tools::normalize_claude_mcp_status_reply;

/// The message for a declaration missing from the provider's response.
pub(super) const SERVER_NOT_REPORTED_TEXT: &str = "Claude Code did not report the server.";

// The daemon's own bound on waiting for a process's pending servers.
const PROBE_CEILING: Duration = Duration::from_secs(35);
const PROBE_STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// Which credentials the probe can use.
pub(crate) enum ClaudeMcpProbeHome {
    /// The account whose load is being compared.
    Account(ProviderAccountId, Box<ProviderAccountFolders>),
    /// The person's settings with a private, empty credential store.
    Personal(ReadFolderSelection),
}

impl ClaudeMcpProbeHome {
    /// The payer, absent for a personal read.
    pub(crate) fn account(&self) -> Option<ProviderAccountId> {
        match self {
            Self::Account(id, _) => Some(id.clone()),
            Self::Personal(_) => None,
        }
    }

    /// Bind the resolved command to the account or the original empty store.
    pub(crate) async fn checked_token(
        self,
        environment: &[(String, String)],
        guest: Option<&GuestHome>,
    ) -> io::Result<ClaudeLaunchToken> {
        match self {
            Self::Account(_, folders) => {
                folders.verify().await.map_err(io::Error::from)?;
                Ok(ClaudeLaunchToken::for_account(*folders))
            }
            Self::Personal(folder) => {
                let rules = guest.map_or(PathRules::NATIVE, |_| PathRules::Posix);
                let store = rules
                    .environment_value(environment, SECURE_STORAGE_FOLDER_VARIABLE)
                    .ok_or(io::ErrorKind::InvalidInput)?;
                if folder.path().as_os_str() != store {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                folder.verify().await?;
                Ok(ClaudeLaunchToken::for_probe(
                    ClaudeProbeFolders::without_account(folder),
                    None,
                ))
            }
        }
    }
}

/// The environment, command line and folders selected for a hook-free probe.
pub(crate) struct ClaudeMcpProbeProcessRequest {
    /// The distribution whose configuration this probe is verifying.
    pub(crate) guest: Option<Arc<GuestHome>>,
    /// The environment with the probe's credential store.
    pub(crate) environment: Vec<(String, String)>,
    /// The command line.
    pub(crate) arguments: Vec<String>,
    /// The project root, account read folder or private empty folder.
    pub(crate) working_folder: PathBuf,
    /// The original account or temporary store.
    pub(crate) home: ClaudeMcpProbeHome,
}

/// Waits for the requested servers on the same process that reported them. Rows still
/// pending at the deadline remain starting, and an omitted row is never sent to the provider.
pub(super) async fn loaded_statuses(
    probe: &dyn ClaudeProcessChannel,
    reply: &ClaudeMcpStatusReply,
    bindings: &[&McpServerBindingRef],
) -> Result<Vec<McpProbeReading>, ClaudeSessionError> {
    let deadline = Instant::now() + PROBE_CEILING;
    let names: HashMap<_, _> = bindings
        .iter()
        .map(|binding| (claude_reported_server_name(binding), *binding))
        .collect();
    let mut readings = HashMap::new();
    let mut record = |reply: &ClaudeMcpStatusReply| {
        let Some(read) = normalize_claude_mcp_status_reply(reply) else {
            return false;
        };
        for rejection in &read.rejections {
            tracing::warn!(reason = %rejection.reason, "a Claude Code MCP probe row was refused");
        }
        let mut pending = false;
        for row in read.emissions {
            let Some(&binding) = names.get(row.server_name.as_str()) else {
                continue;
            };
            pending |= row.reading == McpServerReading::Observed(McpServerStatus::Starting);
            readings.insert(
                row.server_name,
                McpProbeReading {
                    binding: binding.clone(),
                    managed_account: None,
                    reading: row.reading,
                    failure_text: row.failure_text,
                    tools: row.tools.unwrap_or_default(),
                },
            );
        }
        pending
    };
    let mut pending = record(reply);
    while pending && Instant::now() + PROBE_STATUS_INTERVAL < deadline {
        tokio::time::sleep(PROBE_STATUS_INTERVAL).await;
        let Ok(answer) = tokio::time::timeout_at(
            deadline,
            probe.send_control_request(ClaudeControlRequest::McpStatus {}),
        )
        .await
        else {
            break;
        };
        pending = record(&ClaudeMcpStatusReply::read(answer?.response.as_deref()));
    }
    Ok(readings.into_values().collect())
}

#[cfg(test)]
mod tests;
