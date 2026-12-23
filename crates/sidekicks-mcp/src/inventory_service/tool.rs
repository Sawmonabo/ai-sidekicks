//! Tool settings for the inventory and a live call share the declaration and its stored overrides.

use std::sync::Arc;

use sidekicks_contracts::mcp::server::inventory::{
    McpOverrideOrigin, McpServerIdempotencyClass, McpToolOverride, McpToolReading, McpToolSetting,
};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpToolName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::McpServerToolDefaults;
use sidekicks_provider::driver::mcp_server::status::{McpBindingLifetime, McpListedTool};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::tool_call::StepToolTarget;

use super::{McpBindingKey, McpInventoryService, McpProviderReadAsk};
use crate::binding::declared_root;

/// The authority a step must still have when its approved call is dispatched.
#[derive(PartialEq, Eq)]
pub(crate) struct WorkflowToolApproval {
    /// The setting in force for this binding and tool.
    pub(crate) mode: McpApprovalMode,
    /// The declaration that authorized opening the connection.
    pub(crate) server: Arc<WorkflowServer>,
}

/// A change here requires opening a fresh connection. This view has no credential values.
#[derive(PartialEq, Eq)]
pub(crate) struct WorkflowServer {
    launch_digest: blake3::Hash,
    /// Removal invalidates a pending approval even if the same name is added again.
    pub(crate) lifetime: McpBindingLifetime,
    /// A change of the active account requires checking the new account's policy.
    account: Option<ProviderAccountId>,
}

impl McpInventoryService {
    /// Resolves a step's binding in its own project. Refuses a missing or disabled server,
    /// an unavailable policy, a binding replaced by another scope or a disabled tool.
    pub(crate) async fn workflow_tool_approval(
        &self,
        target: StepToolTarget<'_>,
        name: &McpToolName,
    ) -> Result<WorkflowToolApproval, PortError> {
        let binding = target.binding;
        let lifetime = self.sources.attribution.binding_lifetime(binding);
        let provider = binding.provider();
        let driver = self.sources.providers.lookup(provider)?;
        let context = self.read_context().await?;
        let root = target
            .project
            .map(|project| {
                context
                    .attached_projects
                    .iter()
                    .find(|(id, _)| *id == project)
                    .map(|(_, root)| root)
                    .ok_or("The workflow’s project is detached.")
            })
            .transpose()?;
        if declared_root(binding).is_some_and(|declared| root != Some(&declared)) {
            return Err("This MCP server belongs to another project.".into());
        }
        let (rows, unread, _) = self
            .read_resolved_rows(
                provider,
                driver.as_ref(),
                &context,
                if matches!(binding, McpServerBindingRef::Plugin { .. }) {
                    McpProviderReadAsk::page()
                } else {
                    McpProviderReadAsk::declarations()
                },
            )
            .await?;
        let account = if let McpServerBindingRef::Connector { scope_ref, .. } = binding {
            Some(scope_ref.clone())
        } else {
            self.current_account(provider).await?
        };
        unread.check_binding(binding, account.as_ref())?;
        if unread.roots.iter().any(|failed| Some(&failed.root) == root) {
            return Err("The project’s MCP configuration could not be read.".into());
        }
        let key = McpBindingKey::of(binding);
        let (_, row) = rows
            .into_iter()
            .find(|(candidate, _)| *candidate == key)
            .ok_or_else(|| unread.refuse_unlisted(binding))?;
        let stored = row
            .stored
            .as_ref()
            .ok_or("The binding store is unavailable.")?;
        let declaration = &row.declaration;
        crate::binding::check_policy(binding, &declaration.kept_out_by, root, account.as_ref())?;
        let applies = |origin: &McpOverrideOrigin| match origin {
            McpOverrideOrigin::Placed(path) => Some(path) == root,
            McpOverrideOrigin::ManagedLayer(layer) => layer
                .provider_account_id
                .as_ref()
                .is_none_or(|id| Some(id) == account.as_ref()),
        };
        if row.own_switch() != Some(true)
            || self.sources.attribution.is_disabled_at(binding, root)
            || target
                .project
                .is_some_and(|project| stored.switched_off_in.contains(&project))
            || declaration.disabled_in.iter().any(applies)
        {
            return Err("The MCP server is disabled.".into());
        }
        if declaration.plugin_verdict.is_some()
            || declaration.superseded_in.iter().any(applies)
            || self
                .sources
                .attribution
                .resolve(provider, root, binding.server_name())
                .is_some_and(|resolved| resolved != *binding)
        {
            return Err("This project does not load the selected MCP server.".into());
        }
        let tool = tool_reading(
            name,
            None,
            stored
                .native_tool_baseline
                .as_ref()
                .map_or(&declaration.tool_defaults, |baseline| &baseline.defaults),
            &stored.tool_overrides,
        );
        if !effective(tool.enabled) {
            return Err("The MCP tool is disabled.".into());
        }
        if !lifetime.is_current() {
            return Err("The MCP server was removed.".into());
        }
        // The launch can include private arguments. Compare changes without keeping the values.
        let mut digest = blake3::Hasher::new();
        serde_json::to_writer(&mut digest, &(&declaration.config, target.environment_rows))?;
        Ok(WorkflowToolApproval {
            mode: effective(tool.approval_mode),
            server: Arc::new(WorkflowServer {
                launch_digest: digest.finalize(),
                lifetime,
                account,
            }),
        })
    }

    /// Checks the approval again and orders its receipt against edits. Returns `None` when
    /// the step needs fresh approval, and fails when the binding no longer allows this call.
    pub(crate) async fn hold_workflow_tool(
        &self,
        target: StepToolTarget<'_>,
        name: &McpToolName,
        approval: &WorkflowToolApproval,
    ) -> Result<Option<KeyHold<'_, McpBindingKey>>, PortError> {
        let board = self.sources.tracker.notice_board();
        loop {
            let revision = board.config_revision();
            let current = self.workflow_tool_approval(target, name).await?;
            // Never block edits on a driver read. If an edit landed during it, read again.
            let hold = self
                .binding_locks
                .acquire(McpBindingKey::of(target.binding))
                .await;
            if revision == board.config_revision() {
                return Ok((current == *approval).then_some(hold));
            }
        }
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
