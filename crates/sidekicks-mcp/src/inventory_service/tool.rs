//! Tool settings for the inventory and a live call share the declaration and its stored overrides.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use sidekicks_contracts::mcp::server::inventory::{
    McpServerIdempotencyClass, McpToolOverride, McpToolReading, McpToolSetting,
};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpToolName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::{McpAccountSignIn, McpServerToolDefaults};
use sidekicks_provider::driver::mcp_server::resources::McpToolTimeout;
use sidekicks_provider::driver::mcp_server::status::{McpBindingLifetime, McpListedTool};
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::tool_call::StepToolTarget;

use super::{AUTHORIZATION_ATTEMPTS, McpBindingKey, McpInventoryService, collect_plugin_checks};
use crate::binding::declared_root;
use crate::binding::resolver::{has_override, placed_root_path};

/// The authority a step must still have when its approved call is dispatched.
pub(crate) struct WorkflowToolApproval {
    /// The setting in force for this binding and tool.
    pub(crate) mode: McpApprovalMode,
    /// The declaration that authorized opening the connection.
    pub(crate) server: Arc<WorkflowServer>,
    stamp: u64,
    config_revision: u64,
    name: McpToolName,
}

/// A change here requires opening a fresh connection. This view has no credential values.
#[derive(PartialEq, Eq)]
pub(crate) struct WorkflowServer {
    /// The declaration the workflow selected before resolving the transport.
    pub(crate) launch_digest: blake3::Hash,
    /// The folder where the provider must resolve this binding again.
    pub(crate) root_folder: Option<PathBuf>,
    /// The version of the complete declaration that authorized this launch.
    pub(crate) entry_revision: Option<blake3::Hash>,
    /// Removal invalidates a pending approval even if the same name is added again.
    pub(crate) lifetime: McpBindingLifetime,
    /// A change of the active account requires checking the new account's policy.
    pub(crate) account: Option<ProviderAccountId>,
}

/// A connection's permission to continue a listing. Pages never trigger a provider
/// inventory read. The owner rechecks the complete selection after opening and at claim.
pub(crate) struct WorkflowGrant {
    /// The exact selection that opened this transport.
    pub(crate) server: Arc<WorkflowServer>,
    /// Refresh an unversioned declaration on the host that opened this transport.
    pub(crate) guest: Option<Arc<GuestHome>>,
    /// Private comparison of the effective launch when the driver has no entry revision.
    pub(crate) transport_revision: Option<blake3::Hash>,
    inventory: Weak<McpInventoryService>,
    config_revision: AtomicU64,
}

impl WorkflowGrant {
    /// Bind startup and subsequent pages to the approved server and current settings.
    pub(crate) fn new(
        inventory: &Arc<McpInventoryService>,
        approval: &WorkflowToolApproval,
        guest: Option<Arc<GuestHome>>,
        transport_revision: Option<blake3::Hash>,
    ) -> Self {
        Self {
            server: Arc::clone(&approval.server),
            guest: guest.filter(|_| approval.server.entry_revision.is_none()),
            transport_revision,
            inventory: Arc::downgrade(inventory),
            config_revision: AtomicU64::new(approval.config_revision),
        }
    }

    /// An edit can concern a different server. Keep this connection only on fresh proof
    /// of the same launch, never rolling back a newer concurrent check.
    pub(crate) fn renew(&self, approval: &WorkflowToolApproval) -> bool {
        if self.server != approval.server {
            return false;
        }
        self.config_revision
            .fetch_max(approval.config_revision, Ordering::Release);
        true
    }

    /// Require the same active account and no intervening governance edit.
    pub(crate) async fn permits_listing(&self, binding: &McpServerBindingRef) -> bool {
        let Some(inventory) = self.inventory.upgrade() else {
            return false;
        };
        if !matches!(binding, McpServerBindingRef::Connector { .. })
            && !inventory
                .current_account(binding.provider())
                .await
                .is_ok_and(|account| account == self.server.account)
        {
            return false;
        }
        self.server.lifetime.is_current()
            && inventory.sources.tracker.notice_board().config_revision()
                == self.config_revision.load(Ordering::Acquire)
    }
}

impl McpInventoryService {
    /// Resolves a step's binding in its own project. Refuses a missing or disabled server,
    /// an unavailable policy, a binding replaced by another scope or a disabled tool.
    pub(crate) async fn workflow_tool_approval(
        &self,
        target: StepToolTarget<'_>,
        name: &McpToolName,
    ) -> Result<WorkflowToolApproval, PortError> {
        let config_revision = self.sources.tracker.notice_board().config_revision();
        let binding = target.binding;
        let lifetime = self.sources.attribution.binding_lifetime(binding);
        let provider = binding.provider();
        let driver = self.sources.providers.lookup(provider)?;
        let account = if let McpServerBindingRef::Connector { scope_ref, .. } = binding {
            Some(scope_ref.clone())
        } else {
            self.current_account(provider).await?
        };
        let mut context = self.read_context().await?;
        let project = target
            .project
            .map(|project| {
                context
                    .attached_projects
                    .iter()
                    .find(|(id, _)| *id == project)
                    .map(|(_, root)| root.clone())
                    .ok_or("The workflow’s project is detached.")
            })
            .transpose()?;
        let root = project.as_ref();
        let is_plugin = matches!(binding, McpServerBindingRef::Plugin { .. });
        let execution = (!matches!(binding, McpServerBindingRef::Connector { .. })
            && (!is_plugin || driver.session_mcp_servers().is_some()))
        .then(|| placed_root_path(target.working_folder, target.place))
        .transpose()?;
        if let Some(working) = &execution {
            if root.is_some_and(|root| root.place != working.place) {
                return Err("The selected server belongs to another environment.".into());
            }
            context.include(working);
        }
        let mut checks = Vec::new();
        if let Some(working) = execution.as_ref().filter(|_| is_plugin) {
            collect_plugin_checks(
                &mut checks,
                binding,
                account.as_ref(),
                root,
                Some(working),
                true,
            );
        }
        let read = self
            .resolve_binding(binding, driver.as_ref(), context, is_plugin, &checks)
            .await?;
        if !matches!(binding, McpServerBindingRef::Connector { .. })
            && self.current_account(provider).await? != account
        {
            return Err("The provider account changed while checking this tool.".into());
        }
        if declared_root(binding).is_some_and(|declared| root != Some(&declared)) {
            return Err("This MCP server belongs to another project.".into());
        }
        let selected = self.selected_server(
            &read,
            driver.as_ref(),
            root,
            account.as_ref(),
            execution.as_ref(),
            true,
        )?;
        let row = read.row_for(account.as_ref())?;
        let stored = row
            .stored
            .as_ref()
            .ok_or("The binding store is unavailable.")?;
        let declaration = &row.declaration;
        let managed = declaration.managed_account().is_some();
        let working = if let Some((principal, path)) = selected.as_ref().zip(execution.as_ref())
            && root != Some(path)
        {
            self.checkout_selection(
                &read,
                driver.as_ref(),
                principal,
                path,
                account.as_ref(),
                true,
            )?
        } else {
            None
        };
        let active = working.as_ref().or(selected.as_ref());
        let plugin = selected.as_ref().and_then(|server| server.plugin.as_ref());
        let active_plugin = active.and_then(|server| server.plugin.as_ref());
        if plugin.map(|entry| entry.receipt) != active_plugin.map(|entry| entry.receipt) {
            return Err("The selected plugin is different in the working folder.".into());
        }
        if row.own_switch() != Some(true)
            || target
                .project
                .is_some_and(|project| stored.switched_off_in.contains(&project))
            || has_override(
                &declaration.disabled_in,
                account.as_ref(),
                &[root, execution.as_ref()],
            )
        {
            return Err("The MCP server is disabled.".into());
        }
        if declaration.plugin_verdict.is_some() {
            return Err("This project does not load the selected MCP server.".into());
        }
        let defaults = match plugin {
            Some(launch) => &launch.tool_defaults,
            None => stored
                .native_tool_baseline
                .as_ref()
                .map_or(&declaration.tool_defaults, |baseline| &baseline.defaults),
        };
        let tool = tool_reading(name, None, defaults, &stored.tool_overrides);
        if !effective(tool.enabled) {
            return Err("The MCP tool is disabled.".into());
        }
        let mode = effective(tool.approval_mode);
        for server in selected.iter().chain(&working) {
            let defaults = if let Some(entry) = &server.declared {
                &entry.tool_defaults
            } else if let Some(launch) = &server.plugin {
                &launch.tool_defaults
            } else {
                return Err("The server’s settings are unavailable.".into());
            };
            let current = tool_reading(name, None, defaults, &stored.tool_overrides);
            if !effective(current.enabled) || effective(current.approval_mode) != mode {
                return Err("The tool’s permissions differ in this working folder.".into());
            }
        }
        if !lifetime.is_current() {
            return Err("The MCP server was removed.".into());
        }
        // The launch can include private arguments. Compare changes without keeping the values.
        let mut digest = blake3::Hasher::new();
        serde_json::to_writer(
            &mut digest,
            &(
                &declaration.config,
                target.environment_rows,
                target.permission_level,
                target.place,
            ),
        )?;
        digest.update(target.working_folder.as_os_str().as_encoded_bytes());
        // Compare the complete entry and source even when the displayed host is unchanged.
        let entry_revision = if let Some(McpAccountSignIn::Managed {
            verified_guest_roots,
            ..
        }) = &declaration.account_sign_in
        {
            if root
                .into_iter()
                .chain(&execution)
                .any(|path| path.place.is_some() && !verified_guest_roots.contains(path))
            {
                return Err("The selected server belongs to another environment.".into());
            }
            Some(
                declaration
                    .managed_revision()
                    .ok_or("The server’s settings are unavailable.")?,
            )
        } else {
            active_plugin.map(|launch| launch.revision).or_else(|| {
                active.and_then(|server| server.declared.as_ref().map(|entry| entry.revision))
            })
        };
        let root_folder = if let Some(plugin) = plugin {
            digest.update(plugin.revision.as_bytes());
            Some(target.working_folder.to_owned())
        } else if managed {
            root.or(execution.as_ref())
                .map(|root| PathBuf::from(root.path.as_str()))
        } else {
            declared_root(binding).map(|root| PathBuf::from(root.path.as_str()))
        };
        Ok(WorkflowToolApproval {
            mode,
            stamp: read.stamp,
            config_revision,
            name: name.clone(),
            server: Arc::new(WorkflowServer {
                launch_digest: digest.finalize(),
                root_folder,
                entry_revision,
                lifetime,
                account,
            }),
        })
    }

    async fn selection_is_current(
        &self,
        target: StepToolTarget<'_>,
        approval: &WorkflowToolApproval,
    ) -> Result<bool, PortError> {
        let provider = target.binding.provider();
        if !matches!(target.binding, McpServerBindingRef::Connector { .. })
            && self.current_account(provider).await? != approval.server.account
        {
            return Err("The provider account changed while checking this tool.".into());
        }
        if !approval.server.lifetime.is_current() {
            return Err("The MCP server was removed.".into());
        }
        Ok(
            self.sources.tracker.notice_board().config_revision() == approval.config_revision
                && self
                    .sources
                    .attribution
                    .is_current_read(provider, approval.stamp),
        )
    }

    /// A newer inventory might cover an unrelated binding. Check that this specific
    /// launch and its approval still match before using even a standing connection.
    pub(crate) async fn check_workflow_selection(
        &self,
        target: StepToolTarget<'_>,
        approval: &mut WorkflowToolApproval,
    ) -> Result<(), PortError> {
        if self.selection_is_current(target, approval).await? {
            return Ok(());
        }
        for _ in 0..AUTHORIZATION_ATTEMPTS {
            let current = self.workflow_tool_approval(target, &approval.name).await?;
            if self.selection_is_current(target, &current).await? {
                if current.server == approval.server && current.mode == approval.mode {
                    *approval = current;
                    return Ok(());
                }
                break;
            }
        }
        Err("The tool’s configuration changed. Check the current settings.".into())
    }

    /// Check the approval and its effective transport before ordering the receipt against edits.
    /// Return the transport's current limits, or `None` to reapprove. Fail on a denied binding.
    pub(crate) async fn hold_workflow_tool<F>(
        &self,
        target: StepToolTarget<'_>,
        approval: &mut WorkflowToolApproval,
        check_transport: impl Fn() -> F,
    ) -> Result<Option<(KeyHold<'_, McpBindingKey>, McpToolTimeout)>, PortError>
    where
        F: Future<Output = Result<Option<McpToolTimeout>, PortError>>,
    {
        for _ in 0..AUTHORIZATION_ATTEMPTS {
            let current = self.workflow_tool_approval(target, &approval.name).await?;
            let timeout = if current.server == approval.server && current.mode == approval.mode {
                check_transport().await
            } else {
                Ok(None)
            };
            // Never block edits on a driver read. If an edit landed during it, read again.
            let hold = self
                .binding_locks
                .acquire(McpBindingKey::of(target.binding))
                .await;
            if self.selection_is_current(target, &current).await? {
                let Some(timeout) = timeout? else {
                    return Ok(None);
                };
                *approval = current;
                return Ok(Some((hold, timeout)));
            }
        }
        Err("The tool’s configuration changed. Check the current settings.".into())
    }
}

fn effective<T>(setting: McpToolSetting<T, T>) -> T {
    match setting {
        McpToolSetting::Server { value } | McpToolSetting::Override { value, .. } => value,
    }
}

/// The server's latest list with settings applied. Keep unlisted tools with saved overrides
/// visible in Settings so the person can clear them.
pub(super) fn tool_readings(
    tools: &[McpListedTool],
    defaults: &McpServerToolDefaults,
    overrides: &[McpToolOverride],
) -> Vec<McpToolReading> {
    let override_only = overrides
        .iter()
        .filter(|tool_override| {
            !tools
                .iter()
                .any(|tool| tool.name == tool_override.tool_name)
        })
        .map(|tool_override| (&tool_override.tool_name, None));
    tools
        .iter()
        .map(|tool| (&tool.name, Some(tool)))
        .chain(override_only)
        .map(|(tool_name, listing)| tool_reading(tool_name, listing, defaults, overrides))
        .collect()
}

/// A facet's setting in force: the override's value with `server_value` beside it, else
/// `server_value`.
fn setting<OverrideValue, ServerValue>(
    override_value: Option<OverrideValue>,
    server_value: ServerValue,
) -> McpToolSetting<OverrideValue, ServerValue> {
    match override_value {
        Some(value) => McpToolSetting::Override {
            value,
            server_value,
        },
        None => McpToolSetting::Server {
            value: server_value,
        },
    }
}

fn tool_reading(
    tool_name: &McpToolName,
    listing: Option<&McpListedTool>,
    defaults: &McpServerToolDefaults,
    overrides: &[McpToolOverride],
) -> McpToolReading {
    let tool_override = overrides
        .iter()
        .find(|tool_override| tool_override.tool_name == *tool_name);
    McpToolReading {
        tool_name: tool_name.clone(),
        tool_word: tool_word(tool_name.as_str()),
        title: listing.and_then(|tool| tool.title.clone()),
        is_listed: listing.is_some(),
        description: listing.and_then(|tool| tool.description.clone()),
        enabled: setting(
            tool_override.and_then(|tool_override| tool_override.enabled),
            defaults.is_tool_enabled(tool_name),
        ),
        approval_mode: setting(
            tool_override.and_then(|tool_override| tool_override.approval_mode),
            defaults.tool_approval_mode(tool_name),
        ),
        idempotency_class: setting(
            tool_override.and_then(|tool_override| tool_override.idempotency_class),
            McpServerIdempotencyClass::Value,
        ),
    }
}
