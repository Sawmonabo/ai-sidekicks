//! Claude Code's MCP servers as the driver reads them: the person's own config, each account's
//! connectors and organization servers, Claude Code's precedence over them, the machine probe of
//! the bindings no live session reads, the sign-in to one server through Claude Code's own client,
//! the names a person may give a server, how the daemon reaches a session's server to list what
//! it offers, and a session's own switch of its servers.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::mcp::server::requests::McpConfigFile;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpFailedAccount, McpFailedRoot, McpServersReadRequest,
    ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use tokio::sync::mpsc;

use self::config::{
    ClaudeMcpConfigSources, ClaudeMcpRoot, ClaudeProjectSwitches, ClaudeRootRead, is_refused,
    read_claude_mcp_config, read_installed_plugin_roots,
};
use self::organization::{ClaudeManagedMcpFile, read_managed_mcp_file};
use self::precedence::{ClaudeMcpAccountServers, rank_claude_mcp_servers};
use crate::lifecycle::ClaudeDriver;
use crate::session::account_servers::ClaudeAccountReadAsk;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::spawn::launch::control_only::{ClaudeShortProcess, ClaudeShortProcessMessage};

pub(crate) mod config;
pub(crate) mod connectors;
pub(crate) mod loads;
pub(crate) mod machine_probe;
pub(crate) mod organization;
pub(crate) mod precedence;
pub(crate) mod project_servers;
mod resources;
mod sent_entry;
pub(crate) mod server_name;
pub(crate) mod sign_in;
pub(crate) mod timeouts;
mod variables;

/// A sign-in or probe process after initialization, with its channel and ordered arrivals.
pub(crate) struct ClaudeMcpProcess {
    /// The process.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// What the process writes: its frames, the requests it waits on, and its end.
    pub(crate) arrivals: mpsc::Receiver<ClaudeShortProcessMessage>,
}

/// Reads declarations in their own home, then applies Claude Code's reports for each folder
/// and account. Explicit refreshes also read folders with no live session.
pub(crate) async fn read_claude_mcp_servers(
    driver: &ClaudeDriver,
    managed_settings_folder: Option<&Path>,
    mut request: McpServersReadRequest,
) -> Result<ProviderMcpServersReading, DriverError> {
    let groups = request.take_distributions(None);
    let accounts = request.provider_account_ids.clone();
    let mut switches = Vec::new();
    let mut reading = read_at_home(
        driver,
        managed_settings_folder,
        request,
        None,
        &mut [],
        &mut switches,
    )
    .await?;
    for (place, mut request) in groups {
        let roots = request.attached_roots.clone();
        request.provider_account_ids.clone_from(&accounts);
        let result = async {
            let guest = sidekicks_provider::wsl::prepare_home(
                &driver.sources.spawner,
                if request.is_refresh {
                    sidekicks_provider::wsl::GuestTarget::Current(&place)
                } else {
                    sidekicks_provider::wsl::GuestTarget::Running(&place)
                },
                &crate::DESCRIPTOR,
                None,
            )
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let managed = guest
                .managed_settings
                .as_ref()
                .map(|path| guest.host_path(path));
            read_at_home(
                driver,
                managed.as_deref(),
                request,
                Some(Arc::new(guest)),
                &mut reading.account_servers,
                &mut switches,
            )
            .await
        }
        .await;
        match result {
            Ok(rows) => reading.include_distribution(rows),
            Err(error) => {
                tracing::warn!(
                    distribution = place.distro.as_str(),
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Claude Code could not read MCP settings in the distribution"
                );
                reading.failed_roots.extend(
                    roots
                        .into_iter()
                        .map(|root| McpFailedRoot { root, cause: None }),
                );
            }
        }
    }
    // A distribution may switch off an account or personal server declared at home.
    precedence::apply_project_switches(&mut reading, &switches);
    Ok(reading)
}

async fn read_at_home(
    driver: &ClaudeDriver,
    managed_settings_folder: Option<&Path>,
    request: McpServersReadRequest,
    guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
    native_accounts: &mut [McpAccountServers],
    switches: &mut Vec<(PlacedPath, ClaudeProjectSwitches)>,
) -> Result<ProviderMcpServersReading, DriverError> {
    let mut refused_config_files = Vec::new();
    let managed_mcp_servers = match read_managed_mcp_file(managed_settings_folder).await {
        ClaudeManagedMcpFile::Servers(servers) => Some(servers),
        ClaudeManagedMcpFile::Absent => None,
        ClaudeManagedMcpFile::Refused => {
            refused_config_files.push(McpConfigFile::AdministratorServers);
            None
        }
    };
    let has_managed_mcp_file = managed_mcp_servers.is_some();
    let profile = match driver.mcp_config_in(guest.as_deref()).await {
        Ok(profile) => Some(profile),
        Err(error) => {
            tracing::warn!(
                error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                "Claude Code's personal profile could not be read"
            );
            refused_config_files.push(McpConfigFile::PluginList);
            None
        }
    };
    let roots: Vec<ClaudeMcpRoot> = request
        .attached_roots
        .iter()
        .map(|root| ClaudeMcpRoot {
            root: root.clone(),
            folder: sidekicks_platforms::wsl::host_path(
                root.place.as_ref(),
                Path::new(root.path.as_str()),
            ),
        })
        .collect();
    let plugins = match &profile {
        Some((_, home)) => read_installed_plugin_roots(home).await,
        None => Ok(Vec::new()),
    };
    let installed_plugins = match plugins {
        Ok(plugins) => plugins,
        // Logged at `debug`: the list names the refused file, and it is read on each read.
        Err(error) if is_refused(&error) => {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "Claude Code's plugin list was refused access, so no plugin's server is read"
            );
            refused_config_files.push(McpConfigFile::PluginList);
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(
                error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                "Claude Code's installed plugins could not be read"
            );
            Vec::new()
        }
    };
    let config_sources = ClaudeMcpConfigSources {
        person: profile.as_ref().map(|(files, _)| files),
        installed_plugins: &installed_plugins,
        roots: &roots,
    };
    let plugin_verdicts = async {
        if let Some((_, plugin_home)) = &profile
            && guest.is_none()
            && request.asks_plugin_verdicts
            && !installed_plugins.is_empty()
        {
            driver
                .plugin_list
                .read_verdicts(plugin_home, &installed_plugins)
                .await
        } else {
            BTreeMap::new()
        }
    };
    let account_ids = if guest.is_none() {
        request.provider_account_ids.as_slice()
    } else {
        &[]
    };
    let account_reads = join_all(account_ids.iter().map(|account| {
        let ask = if request.is_refresh {
            ClaudeAccountReadAsk::Refresh
        } else {
            ClaudeAccountReadAsk::List
        };
        driver.account_servers.read(account, ask)
    }));
    let (mut reading, account_reads, plugin_verdicts) = tokio::join!(
        read_claude_mcp_config(&config_sources),
        account_reads,
        plugin_verdicts
    );
    if reading.is_person_config_refused {
        refused_config_files.push(McpConfigFile::PersonConfig);
    }
    let mut failed_accounts: Vec<McpFailedAccount> = Vec::new();
    let mut accounts: Vec<ClaudeMcpAccountServers> = Vec::new();
    for (provider_account_id, read) in account_ids.iter().zip(account_reads) {
        match read {
            Ok(servers) => {
                let mut servers = ClaudeMcpAccountServers::clone(&servers);
                if let Some(file) = managed_mcp_servers.as_ref() {
                    organization::add_file_declarations(&mut servers, file);
                }
                accounts.push(servers);
            }
            Err(error) => {
                tracing::warn!(
                    error = %sanitize_failure_chain(&*error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Claude Code could not report an account's servers"
                );
                let failed = McpFailedAccount {
                    provider_account_id: provider_account_id.clone(),
                };
                if !failed_accounts.contains(&failed) {
                    failed_accounts.push(failed);
                }
            }
        }
    }
    let mut probe_readings = if request.is_refresh
        && !reading.is_person_config_refused
        && let Some((person, _)) = &profile
    {
        loads::refresh_loads(
            driver,
            &mut reading,
            &request.probe,
            guest.as_ref(),
            &accounts,
            (!has_managed_mcp_file).then_some(person.person_config.as_path()),
            &mut failed_accounts,
        )
        .await
    } else {
        Vec::new()
    };
    let reports = driver.sources.mcp_loads.reports(
        guest.as_ref().map(|guest| &guest.place),
        &request.attached_roots,
        &request.provider_account_ids,
    );
    if guest.is_some() {
        precedence::verify_guest_roots(native_accounts, &reports, managed_mcp_servers.as_ref());
    }
    let ranking = rank_claude_mcp_servers(
        &reading,
        &accounts,
        managed_mcp_servers.as_ref(),
        &plugin_verdicts,
        &reports,
    );
    if request.is_refresh {
        for account in &accounts {
            for row in account
                .connector_readings
                .iter()
                .chain(&account.organization_readings)
            {
                if request.probe.contains(&row.binding)
                    && !probe_readings.iter().any(|other| other.same_source(row))
                {
                    probe_readings.push(row.clone());
                }
            }
        }
    }
    let mut failed_roots = Vec::new();
    for root in reading.roots {
        if let ClaudeRootRead::Partial { cause } = root.read {
            failed_roots.push(McpFailedRoot {
                root: root.root.clone(),
                cause,
            });
        }
        if let Some(lists) = root.switches
            && (!lists.disabled.is_empty() || !lists.rejected.is_empty())
        {
            switches.push((root.root, lists));
        }
    }
    Ok(ProviderMcpServersReading {
        declarations: ranking.declarations,
        roots: ranking.roots,
        session_configs: Vec::new(),
        is_machine_managed: has_managed_mcp_file,
        server_policy: ranking.server_policy,
        account_servers: ranking.account_servers,
        probe_readings,
        failed_roots,
        failed_accounts,
        refused_config_files,
    })
}

/// Asks each live session's process for its MCP servers' status again, each reply reported to its
/// leg; a session whose process does not answer reports nothing.
pub(crate) async fn reread_claude_live_mcp_statuses(driver: &ClaudeDriver) {
    let live_sessions = driver.project_servers.live_sessions();
    join_all(live_sessions.iter().map(|live| live.refresh_mcp_settings())).await;
}
impl From<ClaudeShortProcess> for ClaudeMcpProcess {
    /// The short process taken apart into its process and its one reader's arrivals.
    fn from(short: ClaudeShortProcess) -> Self {
        let ClaudeShortProcess { process, arrivals } = short;
        Self {
            channel: process,
            arrivals: arrivals.into_inner(),
        }
    }
}
