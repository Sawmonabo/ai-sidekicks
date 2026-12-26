//! Confirm one saved ID with the service's current file and workflow facts.
//! A script skips the question but must select the same revision and source.

use std::io::Write;

use sidekicks_contracts::agent::definition::requests::AgentDefinitionDeleteRequest;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentDefinitionListEntry, AgentDefinitionOrigin, AgentDefinitionScope,
};
use sidekicks_contracts::agent::methods::{AgentDefinitionDelete, AgentDefinitionList};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::CommandClient;
use crate::commands::one_line;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::exit_codes::CommandFailure;

/// Delete once after confirmation. A declined question has no output.
/// Propagate a failed read, prompt, cancellation or service refusal.
pub(super) async fn delete(
    client: &CommandClient<'_>,
    definition_id: AgentDefinitionId,
    confirmation: &ConfirmationArgs,
    prompt: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    let library = client.call::<AgentDefinitionList>(&EmptyPayload {}).await?;
    let agent = library
        .definitions
        .into_iter()
        .find(|entry| entry.definition_id == definition_id)
        .ok_or(CommandFailure::AgentMissing(definition_id))?;
    let workflows = library
        .workflow_usage
        .as_ref()
        .and_then(|usage| usage.as_map().get(&definition_id))
        .map(|count| count.get());
    if !confirm(
        &question(&agent, workflows),
        confirmation,
        prompt,
        client.cancel,
    )
    .await?
    {
        return Ok(None);
    }
    let request = AgentDefinitionDeleteRequest {
        definition_id,
        expected_updated_at: agent.updated_at,
        expected_orphaned: agent.orphaned,
        expected_source_path: agent.source_path,
    };
    let deleted = client.call::<AgentDefinitionDelete>(&request).await?;
    client
        .render(&deleted, |_| {
            Ok(format!("Deleted saved agent {definition_id}"))
        })
        .map(Some)
}

fn question(agent: &AgentDefinitionListEntry, workflows: Option<u64>) -> String {
    let id = agent.definition_id;
    let name = one_line(agent.name.as_str());
    let mut sentences = vec![if agent.orphaned {
        format!("Discard the saved settings for {name} ({id})?")
    } else {
        format!("Delete {name} ({id})?")
    }];
    sentences.push("Running sessions keep their settings.".into());
    if let Some(count) = workflows
        && count > 0
    {
        let noun = if count == 1 { "workflow" } else { "workflows" };
        sentences.push(format!("{count} {noun} will fail to start next time."));
    }
    if !agent.orphaned && agent.origin == AgentDefinitionOrigin::Provider {
        let path = one_line(agent.source_path.as_str());
        let location = match &agent.place {
            Some(place) => format!("{} · {path}", one_line(place.distro.as_str())),
            None => path,
        };
        let provider = agent.origin_provider.as_ref().map_or_else(
            || "The provider".to_owned(),
            |provider| one_line(provider.as_str()),
        );
        sentences.push(format!(
            "This deletes {location}. {provider} will lose the agent too."
        ));
        if agent.scope == AgentDefinitionScope::Project {
            sentences.push("The change will appear in the repository.".into());
        }
    }
    if let Some(path) = &agent.memory_path {
        sentences.push(format!("Its memory stays in {}.", one_line(path.as_str())));
    }
    sentences.join(" ")
}
