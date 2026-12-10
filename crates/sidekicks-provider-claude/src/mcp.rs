//! Claude Code's MCP servers as the driver reads them: the person's own config, each account's
//! connectors and organization servers, Claude Code's precedence over them, the machine probe of
//! the bindings no live session reads, the sign-in to one server through Claude Code's own client,
//! the names a person may give a server, how the daemon reaches a session's server to list what
//! it offers, and a session's own switch of its servers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::mcp::server::requests::{McpAccountReadFailureCause, McpConfigFile};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::AccountFoldersError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{
    McpFailedAccount, McpFailedRoot, McpProbeReading, McpProbeTarget, McpServersReadRequest,
    ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::{
    FAILURE_TEXT_MAX_CODE_POINTS, McpServerReading,
};
use sidekicks_store::data_folder::plugin_home;
use tokio::sync::mpsc;

use self::config::{
    ClaudeMcpConfigReading, ClaudeMcpConfigSources, ClaudeMcpRoot, ClaudePersonConfigFiles,
    ClaudeRootRead, add_claude_switch_offs, is_refused, read_claude_mcp_config,
    read_installed_plugin_roots,
};
use self::machine_probe::{
    ClaudeMcpProbeSources, ClaudeProbePlan, plan_claude_probe, probe_claude_mcp_servers,
};
use self::organization::{ClaudeManagedMcpFile, read_managed_mcp_file, take_managed_entries};
use self::precedence::{ClaudeMcpAccountServers, rank_claude_mcp_servers};
use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::session::account_servers::ClaudeAccountReadAsk;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::spawn::launch::control_only::{ClaudeShortProcess, ClaudeShortProcessArrival};

pub(crate) mod config;
pub(crate) mod connectors;
mod live_switch;
pub(crate) mod machine_probe;
pub(crate) mod organization;
pub(crate) mod precedence;
mod resources;
pub(crate) mod server_name;
pub(crate) mod sign_in;

/// A process of a sign-in once its `initialize` is answered: the process to send
/// requests on and close, and what it writes, in order, which its one reader takes.
pub(crate) struct ClaudeMcpProcess {
    /// The process.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// What the process writes: its frames, the requests it waits on, and its end.
    pub(crate) arrivals: mpsc::UnboundedReceiver<ClaudeShortProcessArrival>,
}

/// Answers which MCP servers Claude Code declares and loads on this computer for `request`: the
/// person's config ranked under each requested account's connectors and organization servers, a
/// refresh also re-reading each account and answering what each account's process reported of its
/// connectors as their probe readings, and the probe's readings of each declared binding the
/// request's probe scope names, the managed settings read from `managed_settings_folder`. An
/// account whose read failed brings no servers, its failure recorded where the read ran, and is
/// named among the reading's failed accounts, as is one whose own config file the system refused
/// access to, which switches off nothing. A `.claude.json`, plugin list or administrator's MCP file
/// the system refused access to declares nothing and is named among the reading's refused config
/// files. A connector is never probed, since its account's process already reports it, nor is an
/// organization's server that process reports past `pending`, which reads as reported; any other
/// organization server is probed under the first account that brings it, and every other binding
/// under the first account that answered; with no such account no Claude Code process can run, so
/// each target reads `unknown`, carrying the first account's failure as its failure text where
/// accounts were asked. A root's switched-off servers are those the person's own config and the
/// config of each account the request names for its config file, the one its sessions' processes
/// read, switch off there, whether or not that account's servers were asked for or read. An
/// organization server the administrator's MCP file declares is listed and probed as the file's
/// entry, as Claude Code loads it. Where the request asks for plugin verdicts and the plugin home
/// lists a plugin, Claude Code's own plugin list runs beside the config and account reads, this
/// read answered only by a run that began after it asked, one at a time, and each server of a
/// plugin it did not report loaded carries its verdict for this read and is not probed; a plugin
/// the list leaves out, or a list that could not be read, gives `Unread` and fails nothing. Fails
/// as the config read, an account's environment or the probe does.
pub(crate) async fn read_claude_mcp_servers(
    driver: &ClaudeDriver,
    managed_settings_folder: Option<&Path>,
    request: McpServersReadRequest,
) -> Result<ProviderMcpServersReading, DriverError> {
    let sources = &driver.sources;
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
    let plugin_home = plugin_home(&sources.home_folder, &DESCRIPTOR.provider_id());
    let roots: Vec<ClaudeMcpRoot> = request
        .attached_roots
        .iter()
        .map(|root| ClaudeMcpRoot {
            root: root.clone(),
            folder: PathBuf::from(root.path.as_str()),
        })
        .collect();
    let person =
        ClaudePersonConfigFiles::resolve(&sources.base_environment, &sources.home_folder).await;
    let installed_plugins = match read_installed_plugin_roots(&plugin_home).await {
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
        Err(error) => return Err(DriverError::Internal(Box::new(error))),
    };
    let config_sources = ClaudeMcpConfigSources {
        person: &person,
        managed_settings_folder,
        installed_plugins: &installed_plugins,
        roots: &roots,
    };
    let plugin_verdicts = async {
        if request.asks_plugin_verdicts && !installed_plugins.is_empty() {
            driver
                .plugin_list
                .read_verdicts(&plugin_home, &installed_plugins)
                .await
        } else {
            BTreeMap::new()
        }
    };
    let account_reads = join_all(request.provider_account_ids.iter().map(|account| {
        let ask = if request.is_refresh {
            ClaudeAccountReadAsk::Refresh
        } else {
            ClaudeAccountReadAsk::List
        };
        driver.account_servers.read(account, ask)
    }));
    let (reading, account_reads, plugin_verdicts) = tokio::join!(
        read_claude_mcp_config(&config_sources),
        account_reads,
        plugin_verdicts
    );
    let mut reading = reading.map_err(|error| DriverError::Internal(Box::new(error)))?;
    if reading.is_person_config_refused {
        refused_config_files.push(McpConfigFile::PersonConfig);
    }
    let mut failed_accounts: Vec<McpFailedAccount> = Vec::new();
    let config_environments = add_account_switch_offs(
        driver,
        &mut reading,
        &person,
        &request.config_file_account_ids,
        &mut failed_accounts,
    )
    .await?;
    let mut account_failure = None;
    let mut accounts: Vec<ClaudeMcpAccountServers> = Vec::new();
    for (provider_account_id, read) in request.provider_account_ids.iter().zip(account_reads) {
        match read {
            Ok(servers) => {
                let mut servers = ClaudeMcpAccountServers::clone(&servers);
                take_managed_entries(
                    &mut servers.organization_servers,
                    managed_mcp_servers.as_ref(),
                    &servers.organization_entries,
                    &sources.base_environment,
                )
                .await;
                accounts.push(servers);
            }
            Err(error) => {
                account_failure.get_or_insert_with(|| {
                    sanitize_failure_chain(&*error, FAILURE_TEXT_MAX_CODE_POINTS)
                });
                let failed = McpFailedAccount {
                    provider_account_id: provider_account_id.clone(),
                    cause: McpAccountReadFailureCause::ServersUnread,
                };
                if !failed_accounts.contains(&failed) {
                    failed_accounts.push(failed);
                }
            }
        }
    }
    let mut environments = Vec::with_capacity(accounts.len());
    for account in &accounts {
        let composed = config_environments
            .iter()
            .find(|(provider_account_id, _environment)| {
                *provider_account_id == account.provider_account_id
            })
            .map(|(_provider_account_id, environment)| environment.clone());
        environments.push(match composed {
            Some(environment) => environment,
            None => {
                sources
                    .account_environment(&account.provider_account_id)
                    .await?
            }
        });
    }
    let ranking =
        rank_claude_mcp_servers(&reading, &accounts, has_managed_mcp_file, &plugin_verdicts);
    let mut probe_readings: Vec<McpProbeReading> = if request.is_refresh {
        accounts
            .iter()
            .flat_map(|account| account.connector_readings.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };
    // Each account's targets: its organization's servers, and under the first account every other
    // binding too, each binding once.
    let mut targets_by_account: Vec<Vec<McpProbeTarget>> = vec![Vec::new(); accounts.len().max(1)];
    let mut planned: Vec<&McpServerBindingRef> = Vec::new();
    let declared = ranking
        .declarations
        .iter()
        .map(|declaration| (0, declaration))
        .chain(
            ranking
                .account_servers
                .iter()
                .enumerate()
                .flat_map(|(index, account)| {
                    account
                        .declarations
                        .iter()
                        .map(move |declaration| (index, declaration))
                }),
        );
    for (index, declaration) in declared {
        // A server Claude Code's own plugin list gave a verdict on reads it, never a probe's.
        if !request.probe.contains(&declaration.binding)
            || planned.contains(&&declaration.binding)
            || declaration.plugin_verdict.is_some()
        {
            continue;
        }
        planned.push(&declaration.binding);
        match plan_claude_probe(&declaration.binding, &reading.roots) {
            Some(ClaudeProbePlan::Probe(target)) => {
                let reported = accounts.get(index).and_then(|account| {
                    account
                        .organization_readings
                        .iter()
                        .find(|reading| reading.binding == target.binding)
                });
                match reported {
                    Some(reading) => probe_readings.push(reading.clone()),
                    None => targets_by_account[index].push(target),
                }
            }
            Some(ClaudeProbePlan::Withheld(reading)) => probe_readings.push(reading),
            None => {}
        }
    }
    if accounts.is_empty() {
        let targets = targets_by_account.into_iter().flatten();
        probe_readings.extend(targets.map(|target| McpProbeReading {
            binding: target.binding,
            reading: McpServerReading::Observed(McpServerStatus::Unknown),
            failure_text: account_failure.clone(),
            tool_names: Vec::new(),
        }));
    } else {
        for ((account, targets), environment) in
            accounts.iter().zip(&targets_by_account).zip(environments)
        {
            if targets.is_empty() {
                continue;
            }
            let probe_sources = ClaudeMcpProbeSources {
                starts: &*driver.starts,
                environment,
                provider_account_id: account.provider_account_id.clone(),
                has_managed_mcp_file,
                person: &person,
                plugin_home: &plugin_home,
                plugin_roots: &reading.plugin_roots,
                attached_roots: &request.attached_roots,
                managed_mcp_servers: managed_mcp_servers.as_ref(),
                organization_entries: &account.organization_entries,
            };
            probe_readings.extend(probe_claude_mcp_servers(&probe_sources, targets).await?);
        }
    }
    Ok(ProviderMcpServersReading {
        declarations: ranking.declarations,
        roots: ranking.roots,
        is_machine_managed: has_managed_mcp_file,
        server_policy: reading.server_policy,
        account_servers: ranking.account_servers,
        probe_readings,
        failed_roots: reading
            .roots
            .into_iter()
            .filter_map(|root| match root.read {
                ClaudeRootRead::Whole => None,
                ClaudeRootRead::Partial { cause } => Some(McpFailedRoot {
                    root: root.root,
                    cause,
                }),
            })
            .collect(),
        failed_accounts,
        refused_config_files,
    })
}

/// Asks each live session's process for its MCP servers' status again, each reply reported to its
/// leg; a session whose process does not answer reports nothing.
pub(crate) async fn reread_claude_live_mcp_statuses(driver: &ClaudeDriver) {
    let live_sessions = driver
        .composed_parts()
        .map_or_default(|parts| parts.slots().live_sessions());
    join_all(live_sessions.iter().map(|live| live.read_mcp_status())).await;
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

/// Adds to each root of `reading` the servers the config file of each of `accounts`, the one a
/// process on its home reads, switches off there, and answers each account's process environment.
/// An account that is gone, or whose home is, has no such file and adds none; an account whose
/// file the system refused access to adds none and goes into `failed_accounts`, unless the file is
/// the person's own, `person`'s, which the reading already names. Fails as an account's folders
/// cannot be read, its environment composed or its file read for any other cause.
async fn add_account_switch_offs(
    driver: &ClaudeDriver,
    reading: &mut ClaudeMcpConfigReading,
    person: &ClaudePersonConfigFiles,
    accounts: &[ProviderAccountId],
    failed_accounts: &mut Vec<McpFailedAccount>,
) -> Result<Vec<(ProviderAccountId, Vec<(String, String)>)>, DriverError> {
    let mut environments = Vec::with_capacity(accounts.len());
    for provider_account_id in accounts {
        let Some((files, environment)) =
            resolve_account_config_files(&driver.sources, provider_account_id).await?
        else {
            continue;
        };
        match add_claude_switch_offs(reading, &files.person_config).await {
            Ok(()) => {}
            // Logged at `debug`: the list names the account, and the file is read on each read.
            Err(error) if is_refused(&error) => {
                tracing::debug!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an account's Claude Code config was refused access, so it switches off none"
                );
                if files.person_config != person.person_config {
                    failed_accounts.push(McpFailedAccount {
                        provider_account_id: provider_account_id.clone(),
                        cause: McpAccountReadFailureCause::ConfigNoAccess,
                    });
                }
            }
            Err(error) => return Err(DriverError::Internal(Box::new(error))),
        }
        environments.push((provider_account_id.clone(), environment));
    }
    Ok(environments)
}

// The config files a process on `provider_account_id`'s home reads, with the environment it starts
// in; `None` for an account that is gone, or whose home is. Fails as the account's folders cannot
// be read or its environment composed.
async fn resolve_account_config_files(
    sources: &ClaudeSpawnSources,
    provider_account_id: &ProviderAccountId,
) -> Result<Option<(ClaudePersonConfigFiles, Vec<(String, String)>)>, DriverError> {
    let folders = match sources.account_folders(provider_account_id).await {
        Ok(folders) => folders,
        Err(AccountFoldersError::NotFound | AccountFoldersError::CredentialHomeUnavailable) => {
            return Ok(None);
        }
        Err(error @ AccountFoldersError::Read(_)) => return Err(error.into()),
    };
    let environment = sources.account_process_environment(&folders, &[], &[])?;
    let files = ClaudePersonConfigFiles::resolve(&environment, &sources.home_folder).await;
    Ok(Some((files, environment)))
}
