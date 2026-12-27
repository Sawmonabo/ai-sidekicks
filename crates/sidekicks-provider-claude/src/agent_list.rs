//! A Claude Code lead reaches agents on other providers through one native helper per agent.
//! The tool exclusion belongs to the lead's entry so the forwarding helpers still have the tools.

use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{BRIDGE_TOOLS, BridgeListing, PackAgent};
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::session::transport::control::ClaudeAgentDefinition;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

/// The tools admitted to the in-process server of this spawn.
pub(crate) fn bridge_listing(legs: &ClaudeSpawnBoundLegs) -> BridgeListing {
    let scope = crate::tools::ClaudeAgentTools::of(legs);
    BridgeListing::for_spawn(
        legs.callback_tools.as_deref().unwrap_or_default(),
        |name| {
            scope.as_ref().is_none_or(|tools| {
                tools.allows(&compose_tool_server_tool_name(
                    DAEMON_TOOL_SERVER_NAME,
                    name,
                ))
            })
        },
        legs.agent_settings
            .as_ref()
            .is_none_or(|agent| agent.tool_allowlist.is_none()),
        None,
    )
}

/// Selects a main-thread entry that inherits the session's prompt and tools except the bridge.
pub(crate) fn restrict_lead(arguments: &mut Vec<String>, legs: &ClaudeSpawnBoundLegs) {
    if bridge_listing(legs).offered.is_empty() {
        return;
    }
    let name = "sidekicks-session-lead";
    let mut disallowed = bridge_tools();
    disallowed.push(format!("Agent({name})"));
    let entries = serde_json::json!({
        (name): {
            "description": "The session's lead.",
            "prompt": "",
            "disallowedTools": disallowed
        }
    });
    arguments.extend([
        "--agents".to_owned(),
        entries.to_string(),
        "--agent".to_owned(),
        name.to_owned(),
    ]);
}

fn bridge_tools() -> Vec<String> {
    BRIDGE_TOOLS
        .into_iter()
        .map(|verb| compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, verb))
        .collect()
}

/// The only agent that can use the bridge for this name. The lead supplies the entire task.
pub(crate) fn stand_in(agent: &PackAgent) -> (String, ClaudeAgentDefinition) {
    let identifier = &agent.name;
    let name = &agent.display_name;
    let provider = &agent.provider_display_name;
    let prompt = format!(
        r#"You stand in for {name}, an agent that runs on {provider}. You do none of the work yourself. You hand it the task, wait for it, and return its answer.

1. Call agent_run with {{"agent": "{identifier}", "message": <the task you were given, word for word>}}. It answers at once with a handle.
2. Call agent_wait with that handle, again and again, until it says the agent finished, failed, was interrupted or was closed. Keep a call in flight the whole time. 15 seconds with none closes the run.
3. If your lead sends you a message while you wait, pass it on at once with agent_message, word for word, then go back to waiting.
4. Answer with the agent's answer, word for word and whole, with nothing before or after it. If it ended without finishing, answer with the line agent_wait gave, then its output so far.
5. If your lead writes to you again after you have answered, send the message to the same handle with agent_message, wait as in step 2, and answer as in step 4. Do not call agent_run again.

Never answer from your own knowledge."#
    );
    (
        identifier.clone(),
        ClaudeAgentDefinition {
            behavior: Default::default(),
            disallowed_tools: None,
            max_turns: None,
            mcp_servers: None,
            description: if agent.description.is_empty() {
                format!("Run {name} on {provider}.")
            } else {
                agent.description.clone()
            },
            prompt,
            model: None,
            tools: Some(bridge_tools()),
            hooks: None,
            memory: None,
            effort: None,
        },
    )
}

/// A changed helper list takes effect when the session next has no turn or background work.
pub(crate) async fn refresh_agents(
    driver: &ClaudeDriver,
    session_id: SessionId,
) -> Result<bool, DriverError> {
    let Some(source) = driver.sources.ports.session_packs.port() else {
        return Ok(false);
    };
    let parts = driver.parts()?;
    let Some(live) = parts.slots().live_after_transitions(session_id).await else {
        return Ok(false);
    };
    let legs = &live.spawn_bound_legs;
    let mut policy = legs.subagent_policy.clone();
    if let Some(SubagentPolicy::Enabled { definitions, .. }) = &mut policy {
        *definitions = source
            .native_agents(
                session_id,
                ProviderCommandBinding {
                    provider_name: DESCRIPTOR.provider_id(),
                    provider_account_id: live.admitted_provider_account_id(),
                },
                legs.working_directory.clone(),
                // A new memory request first goes through the next process's dialog.
                NativeAgentRead::Launch {
                    auto_memory: legs.has_active_agent_memory()
                        && live.inspector_reads.memory_grant(&live).is_some(),
                },
            )
            .await?;
    }
    let agents = source.agents(session_id, DESCRIPTOR.provider_id()).await?;
    if !live.launch_held.update_agents(
        &live.requested_spawn.agent_pack,
        agents,
        legs.subagent_policy.as_ref(),
        policy,
    ) {
        return Ok(false);
    }
    parts.restarts.relaunch_owed_before_turn(session_id).await?;
    Ok(true)
}
