//! Codex's MCP servers as the driver reads them: the person's own config, as Codex layers it, and
//! the servers of the plugins in the terminal's Codex folder, bounded by the allow list of Codex's
//! requirements; when a read asks for one, the machine probe of the servers it names; the sign-in
//! to one server through Codex's own client; the names a person may give a server; and the table
//! of servers each start, resume and fork sends, against what that call's own read loads; the
//! resources one of a session's servers offers; and a session's own switch of its servers.

use std::path::{Path, PathBuf};

use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_provider::driver::mcp_server::read::{
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::FAILURE_TEXT_MAX_CODE_POINTS;

use crate::mcp::config::{CodexMcpRoot, read_codex_mcp_config};
use crate::mcp::machine_probe::{
    codex_probe_targets, plan_codex_mcp_probe, probe_codex_mcp_servers,
};
use crate::mcp::requirements::{CodexRequirementsSources, read_codex_mcp_requirements};
use crate::service::registry::CodexServiceRegistry;
use crate::session::errors::CodexError;
use sidekicks_provider::driver::mcp_server::read::McpFailedRoot;
use sidekicks_provider::wsl::GuestHome;
use std::sync::Arc;

pub(super) mod config;
pub(super) mod live_switch;
pub(super) mod machine_probe;
pub(super) mod requirements;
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

/// What Codex's MCP servers are on this computer for `request`: the declarations, roots and allow
/// list the config read finds on `registry`'s service on the person's own Codex folder, `home`
/// being the person's home folder, bounded by the requirements read from `requirements`, and what
/// the machine probe read of each binding the request's probe scope names, its emulated `local`
/// bindings among them, which runs only when it names one. The config read runs on any service
/// that serves the folder, and the probe takes a service of its own only once it has a place to
/// read a binding at and the config read's service cannot hold its conversation. Codex brings no
/// account's servers and keeps nothing between reads, so a refresh reads as any read does. Fails
/// as the requirements or the config read fail, or as a service cannot be started or a probe
/// request fails.
pub(crate) async fn read_codex_mcp_servers(
    registry: &CodexServiceRegistry,
    home: &Path,
    requirements: CodexRequirementsSources<'_>,
    request: &McpServersReadRequest,
) -> Result<ProviderMcpServersReading, CodexError> {
    let mut native = request.clone();
    let groups = native.take_distributions();
    let mut reading = read_at_home(registry, home, requirements, &native, None).await?;
    for (place, request) in groups {
        let result = async {
            let guest = registry.mcp_home(&place).await?;
            let managed = guest
                .managed_settings
                .as_ref()
                .map(|path| guest.host_path(path));
            let requirements = CodexRequirementsSources {
                managed_settings_folder: managed.as_deref(),
                is_managed_preference_read: false,
            };
            read_at_home(
                registry,
                &guest.user_home,
                requirements,
                &request,
                Some(&guest),
            )
            .await
        }
        .await;
        match result {
            Ok(rows) => reading.include_distribution(rows),
            Err(error) => {
                tracing::warn!(distribution = place.distro.as_str(), error = %sanitize_failure_chain(&error, FAILURE_TEXT_MAX_CODE_POINTS), "Codex could not read MCP settings in the distribution");
                reading.failed_roots.extend(
                    request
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
    requirements: CodexRequirementsSources<'_>,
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
    let requirements = read_codex_mcp_requirements(requirements).await?;
    let roots = roots.as_slice();
    let requirements = requirements.as_ref();
    let (reading, probe_readings) = registry
        .read_personal_config(guest, |service| async move {
            let plugin_home = service.home().codex_home.as_path();
            let connection = service.connection()?;
            let (mut reading, plugin_servers) =
                read_codex_mcp_config(&connection, home, plugin_home, roots).await?;
            if let Some(requirements) = requirements {
                requirements.apply(&mut reading);
            }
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
            let sites =
                plan_codex_mcp_probe(&probe_targets, &reading, roots, home, &plugin_servers);
            // A target no place loads and no plugin declares starts nothing.
            if sites.is_empty() {
                return Ok((reading, Vec::new()));
            }
            if guest.is_some() {
                let reports = probe_codex_mcp_servers(&service, &sites).await?;
                return Ok((reading, reports));
            }
            let probe_readings = registry
                .probe_on_personal_folder(service, |probe_service| async move {
                    probe_codex_mcp_servers(&probe_service, &sites).await
                })
                .await?;
            Ok((reading, probe_readings))
        })
        .await?;
    Ok(ProviderMcpServersReading {
        declarations: reading.declarations,
        roots: reading.roots,
        is_machine_managed: reading.is_machine_managed,
        server_policy: reading.server_policy,
        account_servers: Vec::new(),
        probe_readings,
        failed_roots: Vec::new(),
        failed_accounts: Vec::new(),
        refused_config_files: Vec::new(),
    })
}
