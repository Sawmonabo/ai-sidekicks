//! Codex's MCP servers as the driver reads them: the person's own config, as Codex layers it, and
//! the servers of the plugins in the terminal's Codex folder, bounded by the allow list of Codex's
//! requirements; when a read asks for one, the machine probe of the servers it names; the sign-in
//! to one server through Codex's own client; the names a person may give a server; and the table
//! of servers each start, resume and fork sends, against what that call's own read loads; the
//! resources one of a session's servers offers; and a session's own switch of its servers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::McpConfigFile;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{
    McpFailedRoot, McpServerDeclaration, McpServersReadRequest, ProviderMcpServersReading,
    binding_project,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;
use sidekicks_provider::wsl::GuestHome;

use crate::mcp::config::server_entry::{read_codex_server_entry, read_codex_server_transport};
use crate::mcp::config::{CodexMcpRoot, read_codex_mcp_config};
use crate::mcp::machine_probe::{
    codex_probe_targets, plan_codex_mcp_probe, probe_codex_mcp_servers,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::CodexError;

mod apps;
pub(super) mod config;
mod identity;
pub(super) mod inspection;
pub(super) mod live_switch;
pub(super) mod machine_probe;
mod policy;
pub(super) mod proxy;
mod resources;
pub(super) mod sandbox_wrap;
pub(super) mod server_name;
pub(super) mod session_table;
pub(super) mod sign_in;
pub(super) mod status_list;

pub(super) use config::compose::compose_codex_mcp_entry;
pub(super) use config::observe::{
    codex_binding_folder, observe_in_codex_layers, read_codex_config_layers,
};

impl CodexServiceRegistry {
    /// Project bindings stay on their own disk. A server without a project follows the
    /// provider's preferred installation. Fails if the selected home cannot be reached.
    pub(super) async fn mcp_guest(
        &self,
        binding: &McpServerBindingRef,
        account: Option<&ProviderAccountId>,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        match binding_project(binding) {
            Some((_, place)) => {
                self.account_guest(place.cloned().map(Place::Wsl).as_ref(), account)
                    .await
            }
            None => self.preferred_guest(account).await,
        }
    }
}

impl crate::lifecycle::CodexDriver {
    /// The binding's project folder, otherwise the selected installation's home.
    fn mcp_folder(&self, binding: &McpServerBindingRef, guest: Option<&Arc<GuestHome>>) -> PathBuf {
        let home = guest.map_or(&self.project_rules.home_folder, |guest| &guest.user_home);
        codex_binding_folder(binding, home)
    }
}

/// Reads the preferred installation's servers and each attached project's own configuration.
/// A failure of the only available installation fails the read, otherwise partial results
/// carry the unread files and roots.
pub(crate) async fn read_codex_mcp_servers(
    registry: &CodexServiceRegistry,
    home: &Path,
    request: &McpServersReadRequest,
) -> Result<ProviderMcpServersReading, CodexError> {
    let preferred = registry.preferred_guest(None).await;
    let place = preferred
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(|guest| &guest.place);
    let mut primary = request.clone();
    let groups = primary.take_distributions(place);
    let mut unavailable = Vec::new();
    // A Windows project path cannot be read by a Linux executable.
    if place.is_some() {
        primary.attached_roots.retain(|root| {
            if root.place.is_none() {
                unavailable.push(McpFailedRoot {
                    root: root.clone(),
                    cause: None,
                });
                return false;
            }
            true
        });
    }
    let result = match preferred {
        Ok(guest) => {
            let folder = guest
                .as_ref()
                .map_or(home, |guest| guest.user_home.as_path());
            read_at_home(registry, folder, &primary, guest.as_ref()).await
        }
        Err(error) => Err(CodexError::Driver(error)),
    };
    let mut reading = match result {
        Ok(rows) => rows,
        Err(error) if groups.is_empty() => return Err(error),
        Err(error) => {
            tracing::warn!(
                error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                "Codex could not read its preferred MCP configuration"
            );
            unavailable.extend(
                primary
                    .attached_roots
                    .into_iter()
                    .map(|root| McpFailedRoot { root, cause: None }),
            );
            ProviderMcpServersReading {
                refused_config_files: vec![McpConfigFile::PersonConfig, McpConfigFile::PluginList],
                ..Default::default()
            }
        }
    };
    reading.failed_roots.extend(unavailable);
    apps::read_accounts(registry, request, &mut reading).await;
    for (place, mut group) in groups {
        group
            .provider_account_ids
            .clone_from(&request.provider_account_ids);
        let result = async {
            let guest = registry.personal_guest(&place).await?;
            read_at_home(registry, &guest.user_home, &group, Some(&guest)).await
        }
        .await;
        match result {
            Ok(mut rows) => {
                // A user binding has no location on the wire. Only its owning home can expose
                // it for edits. Session configurations keep each project's full server set.
                rows.declarations.retain(|row| {
                    !matches!(row.binding, McpServerBindingRef::User { .. })
                        || reading
                            .declarations
                            .iter()
                            .any(|kept| kept.binding == row.binding)
                });
                reading.include_distribution(rows);
            }
            Err(error) => {
                tracing::warn!(
                    distribution = place.distro.as_str(),
                    error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS),
                    "Codex could not read MCP settings in the distribution"
                );
                reading.failed_roots.extend(
                    group
                        .attached_roots
                        .into_iter()
                        .map(|root| McpFailedRoot { root, cause: None }),
                );
            }
        }
    }
    Ok(reading)
}

async fn read_at_home(
    registry: &CodexServiceRegistry,
    home: &Path,
    request: &McpServersReadRequest,
    guest: Option<&Arc<GuestHome>>,
) -> Result<ProviderMcpServersReading, CodexError> {
    let roots: Vec<CodexMcpRoot> = request
        .attached_roots
        .iter()
        .map(|root| CodexMcpRoot {
            root: root.clone(),
            folder: PathBuf::from(root.path.as_str()),
        })
        .collect();
    let roots = roots.as_slice();
    let (reading, probe_readings) = registry
        .read_on_personal_folder(guest, PersonalFolderRead::Config, |service| async move {
            let plugin_home = service.home().codex_home.as_path();
            let connection = service.connection()?;
            let (mut reading, plugin_servers) =
                read_codex_mcp_config(&connection, home, plugin_home, roots).await?;
            let mut private = Vec::new();
            for binding in &request.emulated_local_bindings {
                let Some(entry) = registry
                    .private_mcp_entry(binding)
                    .await
                    .map_err(CodexError::Driver)?
                else {
                    continue;
                };
                let value = serde_json::Value::Object(entry.members().clone());
                let Some(declared) = read_codex_server_entry(&value, binding) else {
                    return Err(CodexError::Transport {
                        detail: format!(
                            "Codex could not read the private server {}.",
                            binding.server_name().as_str()
                        ),
                        cause: None,
                    });
                };
                if let Some(transport) = read_codex_server_transport(&value) {
                    reading.transports.push((binding.clone(), transport));
                }
                for config in &mut reading.session_configs {
                    if config::server_name_at(binding, config.root.as_ref()).is_some() {
                        let index = if reading.legacy_managed.contains(binding.server_name()) {
                            config.servers.iter().position(|server|
                                server.binding.server_name() == binding.server_name()
                                && matches!(server.binding, sidekicks_contracts::mcp::server::McpServerBindingRef::Managed { .. })
                            ).map_or(0, |index| index + 1)
                        } else { 0 };
                        config.servers.insert(
                            index,
                            sidekicks_provider::driver::mcp_server::read::McpConfiguredServer {
                                binding: binding.clone(),
                                is_enabled: !config::server_entry::is_switched_off(&value),
                                declared: config::declared_launch(binding, &entry, None),
                                plugin: None,
                            },
                        );
                    }
                }
                reading.declarations.push(McpServerDeclaration {
                    binding: binding.clone(),
                    config: declared.config,
                    superseded_in: Vec::new(),
                    disabled_in: Vec::new(),
                    kept_out_by: Vec::new(),
                    native_signed_in: None,
                    display_name: None,
                    plugin_label: None,
                    unreported_text: None,
                    description: None,
                    is_read_only: false,
                    sign_in_settings: declared.sign_in_settings,
                    is_switch_kept_by_daemon: false,
                    tool_defaults: declared.tool_defaults,
                    organization_managed: None,
                    plugin_verdict: None,
                });
                private.push((binding.clone(), entry));
            }
            Box::pin(policy::read_reports(
                registry,
                &service,
                &mut reading,
                request,
                &plugin_servers,
            ))
            .await?;
            let mut probe_targets = codex_probe_targets(&reading.declarations, request);
            if guest.is_some() {
                probe_targets.retain(|target| {
                    !reading
                        .declarations
                        .iter()
                        .any(|row| row.binding == target.binding && row.names_windows_program())
                });
            }
            if probe_targets.is_empty() {
                return Ok((reading, Vec::new()));
            }
            let available: Vec<_> = roots
                .iter()
                .filter(|root| {
                    !reading
                        .failed_roots
                        .iter()
                        .any(|failed| failed.root == root.root)
                })
                .cloned()
                .collect();
            let sites = plan_codex_mcp_probe(
                &probe_targets,
                &reading,
                &available,
                home,
                &plugin_servers,
                &private,
            );
            // A target no place loads and no plugin declares starts nothing.
            if sites.is_empty() {
                return Ok((reading, Vec::new()));
            }
            if guest.is_some() {
                let reports = probe_codex_mcp_servers(&service, sites).await?;
                return Ok((reading, reports));
            }
            let probe_readings = registry
                .probe_on_personal_folder(service, |probe_service| async move {
                    probe_codex_mcp_servers(&probe_service, sites).await
                })
                .await?;
            Ok((reading, probe_readings))
        })
        .await?;
    Ok(ProviderMcpServersReading {
        declarations: reading.declarations,
        roots: reading.roots,
        session_configs: reading.session_configs,
        is_machine_managed: reading.is_machine_managed,
        server_policy: reading.server_policy,
        account_servers: Vec::new(),
        probe_readings,
        failed_roots: reading.failed_roots,
        failed_accounts: reading.failed_accounts,
        refused_config_files: Vec::new(),
    })
}
