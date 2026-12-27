//! Claude Code registers native roles and lists eligible cross-provider targets on the tool.

use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{AGENT_RUN, BridgeListing, PackAgent};
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

/// The tools admitted to the in-process server of this spawn.
pub(crate) fn bridge_listing(
    legs: &ClaudeSpawnBoundLegs,
    agents: Option<&[PackAgent]>,
) -> BridgeListing {
    let scope = crate::tools::ClaudeAgentTools::of(legs);
    BridgeListing::for_spawn(
        legs.callback_tools.as_deref().unwrap_or_default(),
        |name| {
            SubagentPolicy::allows_callback(legs.subagent_policy.as_ref(), name)
                && scope.as_ref().is_none_or(|tools| {
                    tools.allows(&compose_tool_server_tool_name(
                        DAEMON_TOOL_SERVER_NAME,
                        name,
                    ))
                })
        },
        legs.agent_settings
            .as_ref()
            .is_none_or(|agent| agent.tool_allowlist.is_none()),
        || agents.map(PackAgent::listing),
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
    let agents = if bridge_listing(legs, None)
        .callbacks
        .iter()
        .any(|name| name == AGENT_RUN)
    {
        source.agents(session_id, DESCRIPTOR.provider_id()).await?
    } else {
        Vec::new()
    };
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
