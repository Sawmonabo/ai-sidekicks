//! The registry returns every saved agent, including orphaned and unsupported entries.

use sidekicks_contracts::agent::definition::binding::AgentListedProviderBinding;
use sidekicks_contracts::agent::definition::{AgentDefinitionListEntry, AgentDefinitionOrigin};
use sidekicks_contracts::agent::methods::AgentDefinitionList;
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::CommandClient;
use crate::commands::one_line;

/// List every agent with its stable ID, or return the whole registry as JSON.
/// Propagate a refused or unreadable reply.
pub(super) async fn list(client: &CommandClient<'_>) -> anyhow::Result<String> {
    let result = client.call::<AgentDefinitionList>(&EmptyPayload {}).await?;
    client.render(&result, |library| {
        if library.definitions.is_empty() {
            return Ok("No saved agents".to_owned());
        }
        Ok(library
            .definitions
            .iter()
            .map(describe)
            .collect::<Vec<_>>()
            .join("\n"))
    })
}

fn describe(agent: &AgentDefinitionListEntry) -> String {
    let (provider, model) = match &agent.bindings.default {
        AgentListedProviderBinding::Supported(binding) => (
            one_line(binding.provider_name.as_str()),
            binding.model_id.as_str(),
        ),
        AgentListedProviderBinding::Unsupported(binding) => (
            format!(
                "{} (unsupported)",
                one_line(binding.unsupported_provider_name.as_str())
            ),
            binding.model_id.as_str(),
        ),
    };
    let scope = match agent.project_id {
        Some(id) => format!("Project {id}"),
        None => "Global".to_owned(),
    };
    let origin = match agent.origin {
        AgentDefinitionOrigin::Ours => "Sidekicks".to_owned(),
        AgentDefinitionOrigin::Provider => agent.origin_provider.as_ref().map_or_else(
            || "Provider".to_owned(),
            |provider| format!("Provider {}", one_line(provider.as_str())),
        ),
        AgentDefinitionOrigin::Plugin => agent.plugin_name.as_ref().map_or_else(
            || "Plugin (read-only)".to_owned(),
            |name| format!("Plugin {} (read-only)", one_line(name.as_str())),
        ),
    };
    let mut parts = vec![
        agent.definition_id.to_string(),
        one_line(agent.name.as_str()),
        scope,
        origin,
        provider,
        one_line(model),
    ];
    if let Some(place) = &agent.place {
        parts.push(format!("WSL {}", one_line(place.distro.as_str())));
    }
    if agent.orphaned {
        parts.push("Orphaned".into());
    }
    if agent.disabled_in_provider {
        parts.push("Disabled in provider".into());
    }
    for failure in agent.load_errors.as_slice() {
        parts.push(format!(
            "Failed to load in {}",
            one_line(failure.provider.as_str())
        ));
    }
    parts.join(" · ")
}
