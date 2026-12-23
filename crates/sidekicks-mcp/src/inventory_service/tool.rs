//! Tool settings for the inventory and a live call share the declaration and its stored overrides.

use sidekicks_contracts::mcp::server::inventory::{
    McpOverrideOrigin, McpServerIdempotencyClass, McpToolOverride, McpToolReading, McpToolSetting,
};
use sidekicks_contracts::mcp::server::{McpToolDescription, McpToolName};
use sidekicks_provider::driver::mcp_server::read::McpServerToolDefaults;
use sidekicks_provider::driver::mcp_server::status::McpListedTool;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::tool_call::{StepToolApproval, StepToolTarget};

use super::{McpBindingKey, McpInventoryService, McpProviderReadAsk};
use crate::binding::declared_root;

impl McpInventoryService {
    /// Provides the same driver registry used for this inventory's declarations.
    pub(crate) fn providers(&self) -> &ProviderRegistry {
        &self.sources.providers
    }

    /// Resolves a step's binding in its own project. Tool settings remain authoritative
    /// even when no live session has published this server's tool list since restart.
    pub(crate) async fn workflow_tool_approval(
        &self,
        target: StepToolTarget<'_>,
    ) -> Result<StepToolApproval, PortError> {
        let binding = &target.binding.binding;
        let provider = binding.provider();
        let driver = self.providers().lookup(provider)?;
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
                McpProviderReadAsk::page(),
            )
            .await?;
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
        crate::binding::check_policy(binding, &declaration.kept_out_by, root, None)?;
        if row.own_switch() != Some(true)
            || self.sources.attribution.is_disabled_at(binding, root)
            || target
                .project
                .is_some_and(|project| stored.switched_off_in.contains(&project))
            || root.is_some_and(|root| {
                declaration
                    .disabled_in
                    .contains(&McpOverrideOrigin::Placed(root.clone()))
            })
        {
            return Err("The MCP server is disabled.".into());
        }
        if declaration.plugin_verdict.is_some()
            || root.is_some_and(|root| {
                declaration
                    .superseded_in
                    .contains(&McpOverrideOrigin::Placed(root.clone()))
            })
            || self
                .sources
                .attribution
                .resolve(provider, root, binding.server_name())
                .is_some_and(|resolved| resolved != *binding)
        {
            return Err("This project does not load the selected MCP server.".into());
        }
        let name = McpToolName::new(target.binding.tool_name.as_str().to_owned())?;
        let tool = tool_reading(
            &name,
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
        let annotations = self
            .sources
            .tracker
            .reading(&key)
            .tools
            .iter()
            .find(|listed| listed.name == name)
            .map_or_default(|listed| listed.annotations);
        Ok(StepToolApproval {
            mode: effective(tool.approval_mode),
            annotations,
        })
    }
}

fn effective<T>(setting: McpToolSetting<T, T>) -> T {
    match setting {
        McpToolSetting::Server { value } | McpToolSetting::Override { value, .. } => value,
    }
}

/// Each tool of a server with its settings in force: the tools its newest reading lists, each with
/// the server's description where it gives one, then each tool an override names that the reading
/// does not, with none, so a person's setting on a tool the server stopped offering still shows. A
/// facet an override sets reads its value with the server's own beside it; every other facet
/// reads the server's own.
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
        .map(|tool_override| (&tool_override.tool_name, None::<&McpToolDescription>));
    tools
        .iter()
        .map(|tool| (&tool.name, tool.description.as_ref()))
        .chain(override_only)
        .map(|(tool_name, description)| tool_reading(tool_name, description, defaults, overrides))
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
    description: Option<&McpToolDescription>,
    defaults: &McpServerToolDefaults,
    overrides: &[McpToolOverride],
) -> McpToolReading {
    let tool_override = overrides
        .iter()
        .find(|tool_override| tool_override.tool_name == *tool_name);
    McpToolReading {
        tool_name: tool_name.clone(),
        description: description.cloned(),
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
