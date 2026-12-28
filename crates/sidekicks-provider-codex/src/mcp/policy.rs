//! The account and folder where Codex reports a restriction determine which sessions it
//! governs. The source stays in the provider's words, even for a cloud requirement.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::{
    McpManagedLayer, McpManagedLayerKind, McpOverrideOrigin,
};
use sidekicks_contracts::mcp::server::policy::{
    McpPolicyKeepOut, McpProviderPolicy, McpProviderPolicyKind,
};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::address::McpSignInEndpoint;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountSignIn, McpFailedAccount, McpFailedRoot, McpNativeSignInState, McpServersReadRequest,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use tokio::time::Instant;

use super::config::plugins::CodexPluginServer;
use super::config::server_entry::CodexServerTransport;
use super::config::{CodexMcpConfigReading, PolicyLocation, server_name_at};
use super::inspection::{
    ListedServer, Listing, ObservationSource, identity, supplemental, unreported_identity,
};
use super::resources::{PluginOwner, confirm_plugin};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::service::home::CodexConversationHome;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// The native decisions for the exact declarations observed at one location.
pub(super) struct Report {
    refusal: Option<String>,
    decisions: Vec<Decision>,
}

type Declaration = (McpServerBindingRef, CodexServerTransport);

struct Decision {
    binding: McpServerBindingRef,
    reason: Option<String>,
    is_switched_off: bool,
    sign_in: McpNativeSignInState,
    endpoint: Option<McpSignInEndpoint>,
}

#[derive(Clone, Copy)]
enum PolicyRead<'a> {
    Cached,
    Refresh(Instant),
    SignIn(Instant, &'a McpServerBindingRef),
}

// A project copy gets its own decision. A user or plugin declaration uses the home report,
// even when it also appears in a project's listing.
fn sign_in_location(binding: &McpServerBindingRef, root: Option<&PlacedPath>) -> bool {
    match binding {
        McpServerBindingRef::Local { .. } | McpServerBindingRef::Project { .. } => {
            server_name_at(binding, root).is_some()
        }
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => root.is_none(),
    }
}

async fn selected_account(service: &CodexService) -> Result<Option<ProviderAccountId>, CodexError> {
    let accounts = service
        .dependencies()
        .provider_accounts
        .require_port()
        .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
    Ok(
        match accounts
            .current_account(crate::DESCRIPTOR.provider_id())
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?
        {
            CurrentProviderAccount::Current(account) => Some(account),
            CurrentProviderAccount::NoneRegistered => None,
        },
    )
}

/// The live provider service must still own the account that authorized this native operation.
pub(super) async fn check_native_account(
    service: &CodexService,
    expected: &ProviderAccountId,
) -> Result<(), CodexError> {
    if selected_account(service).await?.as_ref() != Some(expected)
        || !service.serves_account(expected)
    {
        return Err(crate::service::command::changed_command_home());
    }
    Ok(())
}

/// Reads restrictions on the personal folder and each account in turn. A native sign-in
/// is always read on the selected account, including during a sign-in command.
pub(super) async fn read_reports(
    registry: &CodexServiceRegistry,
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    request: &McpServersReadRequest,
    plugins: &[CodexPluginServer],
) -> Result<(), CodexError> {
    if reading.declarations.is_empty() && !request.asks_plugin_verdicts {
        return Ok(());
    }
    // A different account's successful report cannot stand in for a missing
    // decision on this selection. Only apply can confirm shared or native custody.
    for declaration in &mut reading.declarations {
        if matches!(
            declaration.config,
            McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. }
        ) {
            declaration.account_sign_in = Some(McpAccountSignIn::Unread);
        }
    }
    let selected = selected_account(service).await?;
    let mut ids = request.provider_account_ids.clone();
    if let Some(account) = &selected
        && !ids.contains(account)
    {
        ids.push(account.clone());
    }
    let place = service
        .dependencies()
        .guest
        .as_ref()
        .map(|guest| Place::Wsl(guest.place.clone()));
    let policy = if request.is_refresh {
        PolicyRead::Refresh(Instant::now())
    } else if let Some(binding) = &request.sign_in_check {
        PolicyRead::SignIn(Instant::now(), binding)
    } else {
        PolicyRead::Cached
    };
    let locations = std::mem::take(&mut reading.config_versions);
    report_home(
        registry,
        service,
        reading,
        &locations,
        None,
        selected.is_none(),
        policy,
    )
    .await?;
    check_plugins(service, reading, request, plugins, &locations, None).await;
    for account in ids {
        let result = async {
            let guest = registry
                .account_guest(place.as_ref(), Some(&account))
                .await
                .map_err(CodexError::Driver)?;
            let account_service = registry
                .conversation_service(&account, CodexConversationHome::Account, guest.clone())
                .await
                .map_err(CodexError::Driver)?;
            report_home(
                registry,
                &account_service,
                reading,
                &locations,
                Some(&account),
                selected.as_ref() == Some(&account),
                policy,
            )
            .await?;
            if request
                .plugin_checks
                .iter()
                .any(|check| check.for_execution && check.account.as_ref() == Some(&account))
            {
                // A standalone workflow needs this account's own home. The registry
                // pins that home through the read and reuses its exact serving process.
                let account_id = &account;
                let locations = &locations;
                let config = &mut *reading;
                let home = account_service.home();
                registry
                    .read_on_account_home(account_id, guest.as_ref(), |current| async move {
                        let current_home =
                            || current.home() == home && current.serves_account(account_id);
                        let changed = || CodexError::Transport {
                            detail: "The plugin's account changed while reading its settings."
                                .to_owned(),
                            cause: None,
                        };
                        if !current_home() {
                            return Err(changed());
                        }
                        check_plugins(
                            &current,
                            config,
                            request,
                            plugins,
                            locations,
                            Some(account_id),
                        )
                        .await;
                        current_home().then_some(()).ok_or_else(changed)
                    })
                    .await?;
            }
            Ok::<_, CodexError>(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(
                error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                "Codex could not report this account's MCP requirements"
            );
            reading.failed_accounts.push(McpFailedAccount {
                provider_account_id: account,
            });
        }
    }
    Ok(())
}

// A policy listing can be cached, or describe a supplemental declaration at the same
// address. Only a fresh, exact selection may authorize a new launch or reconnect.
async fn check_plugins(
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    request: &McpServersReadRequest,
    plugins: &[CodexPluginServer],
    locations: &[PolicyLocation],
    account: Option<&ProviderAccountId>,
) {
    for check in request
        .plugin_checks
        .iter()
        .filter(|item| item.account.as_ref() == account)
    {
        let name = check.binding.server_name();
        let Some(launch) = reading
            .session_configs
            .iter_mut()
            .find(|config| config.root == check.root)
            .and_then(|config| {
                config
                    .servers
                    .iter_mut()
                    .find(|row| row.binding == check.binding)
            })
            .filter(|row| row.is_enabled)
            .and_then(|row| row.plugin.as_mut())
        else {
            continue;
        };
        let Some(location) = locations.iter().find(|place| place.root == check.root) else {
            continue;
        };
        let allowed = if account.is_some() {
            confirm_plugin(
                service,
                &location.folder,
                None,
                &check.binding,
                PluginOwner::Daemon,
            )
            .await
            .map(|selection| {
                selection.is_some_and(|active| {
                    active.launch.receipt == launch.receipt
                        && active
                            .launch
                            .tool_defaults
                            .permits_selection(&launch.tool_defaults)
                })
            })
        } else {
            let Some(server) = plugins
                .iter()
                .find(|row| row.declaration.binding == check.binding)
            else {
                continue;
            };
            let owner = if check.for_execution {
                PluginOwner::Daemon
            } else {
                PluginOwner::Codex
            };
            ListedServer::get(service, &location.folder, name)
                .await
                .map(|listed| {
                    owner.permits(&listed, server) && listed.matches_filters(&launch.tool_defaults)
                })
        };
        // Missing evidence is reported as unreadable to this caller. Do not withdraw
        // unrelated bindings on the same account or report this as a denied grant.
        if let Ok(allowed) = allowed {
            launch.checks.push((account.cloned(), allowed));
        } else {
            tracing::warn!("Codex could not verify the selected plugin server");
        }
    }
}

async fn report_home(
    registry: &CodexServiceRegistry,
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    locations: &[PolicyLocation],
    account: Option<&ProviderAccountId>,
    selected: bool,
    policy: PolicyRead<'_>,
) -> Result<(), CodexError> {
    // The account home can have settings of its own, separate from the personal config/read.
    let account_config = if account.is_some() {
        account_config_version(&service.home().codex_home).await?
    } else {
        None
    };
    for location in locations {
        let root = location.root.as_ref();
        let refreshed_since = match policy {
            PolicyRead::Cached => None,
            PolicyRead::Refresh(since) => Some(since),
            PolicyRead::SignIn(since, binding) => sign_in_location(binding, root).then_some(since),
        };
        let declarations: Vec<_> = reading
            .transports
            .iter()
            .filter(|(binding, _)| server_name_at(binding, root).is_some())
            .collect();
        let mut version = blake3::Hasher::new();
        version.update(location.version.as_bytes());
        version.update(location.folder.as_os_str().as_encoded_bytes());
        serde_json::to_writer(&mut version, &account_config).map_err(|error| {
            CodexError::Transport {
                detail: "Codex's account configuration version could not be read.".to_owned(),
                cause: Some(Box::new(error)),
            }
        })?;
        for (binding, transport) in &declarations {
            serde_json::to_writer(&mut version, &(binding, identity(transport)))
                .expect("a binding and transport contain only JSON values");
        }
        let result = registry
            .mcp_observations
            .policy
            .read(
                service.home(),
                ObservationSource::Policy(root),
                version.finalize(),
                refreshed_since,
                || Report::read(service, &location.folder, &declarations),
            )
            .await;
        match result {
            Ok(report) => apply(reading, &report, root, account, selected),
            Err(error) => {
                // A failed account read cannot withdraw every other account's project.
                let (Some(root), None) = (root, account) else {
                    return Err(error);
                };
                tracing::warn!(
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Codex could not report this project's MCP requirements"
                );
                if !reading
                    .failed_roots
                    .iter()
                    .any(|failed| failed.root == *root)
                {
                    reading.failed_roots.push(McpFailedRoot {
                        root: root.clone(),
                        cause: None,
                    });
                }
            }
        }
    }
    Ok(())
}

async fn account_config_version(home: &Path) -> Result<Option<(SystemTime, u64)>, CodexError> {
    let failure = |error| CodexError::Transport {
        detail: "The Codex account's configuration could not be inspected.".to_owned(),
        cause: Some(Box::new(error)),
    };
    match tokio::fs::metadata(home.join(CODEX_CONFIG_FILE_NAME)).await {
        Ok(metadata) => Ok(Some((
            metadata.modified().map_err(failure)?,
            metadata.len(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failure(error)),
    }
}

impl Report {
    async fn read(
        service: &CodexService,
        folder: &Path,
        declarations: &[&Declaration],
    ) -> Result<Self, CodexError> {
        let list = Listing::read(service, Some(folder), Map::new()).await?;
        let mut decisions = Vec::with_capacity(declarations.len());
        let mut batches: Vec<BTreeMap<&str, &Declaration>> = Vec::new();
        for &declaration in declarations {
            let (binding, transport) = declaration;
            let name = binding.server_name().as_str();
            if let Some(server) = list.server(name, transport) {
                decisions.push(Decision::new(binding, transport, server)?);
                continue;
            }
            // Different declarations of one name must never overwrite each other.
            if let Some(batch) = batches.iter_mut().find(|batch| !batch.contains_key(name)) {
                batch.insert(name, declaration);
            } else {
                batches.push(BTreeMap::from([(name, declaration)]));
            }
        }
        for batch in batches {
            let entries = batch
                .iter()
                .map(|(&name, (_, transport))| {
                    let mut entry = identity(transport);
                    if list.servers.iter().any(|server| server.name == name) {
                        // Codex merges settings by name. Disable authentication so inherited
                        // headers cannot be sent to the other entry's destination.
                        entry[ENTRY_SWITCH_MEMBER] = Value::Bool(false);
                    }
                    (name.to_owned(), entry)
                })
                .collect();
            let additional = supplemental(service, entries, None).await?;
            for (name, (binding, transport)) in batch {
                let server = additional
                    .iter()
                    .find(|server| server.name == name && server.at(transport))
                    .ok_or_else(unreported_identity)?;
                // The scratch layer answers policy and never sets a user's switch.
                decisions.push(Decision {
                    is_switched_off: false,
                    ..Decision::new(binding, transport, server)?
                });
            }
        }
        Ok(Self {
            refusal: list.refusal,
            decisions,
        })
    }
}

impl Decision {
    fn new(
        binding: &McpServerBindingRef,
        transport: &CodexServerTransport,
        server: &ListedServer,
    ) -> Result<Self, CodexError> {
        Ok(Self {
            binding: binding.clone(),
            reason: server.requirement().map(str::to_owned),
            is_switched_off: !server.enabled && server.requirement().is_none(),
            sign_in: server.sign_in_state(),
            endpoint: match transport {
                CodexServerTransport::Url(address) => {
                    Some(McpSignInEndpoint::of(address).map_err(CodexError::Driver)?)
                }
                CodexServerTransport::Command { .. } => None,
            },
        })
    }
}

fn apply(
    reading: &mut CodexMcpConfigReading,
    report: &Report,
    root: Option<&PlacedPath>,
    account: Option<&ProviderAccountId>,
    selected: bool,
) {
    if account.is_none()
        && root.is_none()
        && let Some(reason) = &report.refusal
    {
        reading
            .server_policy
            .provider_policies
            .push(McpProviderPolicy {
                provider: crate::DESCRIPTOR.provider_id(),
                policy: McpProviderPolicyKind::ServiceToolsRefused,
                origin: Some(origin(reason, None)),
            });
    }
    for decision in &report.decisions {
        let binding = &decision.binding;
        let name = binding.server_name();
        let Some(row) = reading
            .declarations
            .iter_mut()
            .find(|row| row.binding == *binding)
        else {
            continue;
        };
        if account.is_none()
            && matches!(binding, McpServerBindingRef::Plugin { .. })
            && decision.is_switched_off
        {
            if let Some(candidate) = reading
                .session_configs
                .iter_mut()
                .find(|config| config.root.as_ref() == root)
                .and_then(|config| {
                    config
                        .servers
                        .iter_mut()
                        .find(|server| &server.binding == binding)
                })
            {
                candidate.is_enabled = false;
            }
            if let Some(source) = reading
                .plugin_switch_origins
                .iter()
                .find(|source| source.binding == *binding && source.root.as_ref() == root)
                && !row.disabled_in.contains(&source.origin)
            {
                row.disabled_in.push(source.origin.clone());
            }
        }
        if selected
            && let Some(endpoint) = decision.endpoint
            && sign_in_location(binding, root)
        {
            let native =
                matches!(binding, McpServerBindingRef::Plugin { .. }) || report.refusal.is_some();
            row.account_sign_in = Some(McpAccountSignIn::Reported {
                endpoint,
                selected: account.cloned(),
                native: native.then_some(if account.is_some() {
                    decision.sign_in
                } else {
                    McpNativeSignInState::SignedOut
                }),
            });
        }
        let Some(reason) = decision.reason.as_deref() else {
            continue;
        };
        if account.is_none() {
            let sent = matches!(
                binding,
                McpServerBindingRef::Local { .. } | McpServerBindingRef::Plugin { .. }
            ) || reading
                .isolated
                .iter()
                .any(|(place, candidate, _)| place.as_ref() == root && candidate == binding);
            if sent && !reading.refused_when_sent.contains(binding) {
                reading.refused_when_sent.push(binding.clone());
            }
            if let Some(root) = root {
                if let Some(place) = reading.roots.iter_mut().find(|place| place.root == *root) {
                    place.provider_loaded.retain(|loaded| loaded != binding);
                    if reading.loaded_servers.iter().any(|server| {
                        server.root.as_ref() == Some(root) && server.binding == *binding
                    }) && !place.kept_out_server_names.contains(name)
                    {
                        place.kept_out_server_names.push(name.clone());
                    }
                }
            } else if reading
                .loaded_servers
                .iter()
                .any(|server| server.root.is_none() && server.binding == *binding)
            {
                reading.home_kept_out_server_names.push(name.clone());
            }
        }
        if !row.kept_out_by.iter().any(|cause| {
            cause
                .provider_account_id
                .as_ref()
                .is_none_or(|id| Some(id) == account)
                && cause
                    .project_root
                    .as_ref()
                    .is_none_or(|place| Some(place) == root)
        }) {
            row.kept_out_by.push(McpPolicyKeepOut {
                policy: None,
                origin: Some(origin(reason, account)),
                project_root: root.cloned(),
                provider_account_id: account.cloned(),
            });
        }
    }
}

fn origin(reason: &str, account: Option<&ProviderAccountId>) -> McpOverrideOrigin {
    McpOverrideOrigin::ManagedLayer(McpManagedLayer {
        managed_layer: if account.is_some() {
            McpManagedLayerKind::OrganizationCloud
        } else {
            McpManagedLayerKind::AdministratorFile
        },
        provider_account_id: account.cloned(),
        disabled_reason: Some(reason.to_owned()),
    })
}
