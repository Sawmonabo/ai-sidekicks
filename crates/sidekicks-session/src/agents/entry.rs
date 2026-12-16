//! The public record of a session agent, combining its durable row with the live provider's report.

use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;

use super::projection::AgentRow;

/// Builds one subscription entry, leaving the pending switch's actor and dispatch in the store.
pub fn compose_agent_entry(row: AgentRow, observed: ObservedBinding) -> AgentSubscribeEntry {
    AgentSubscribeEntry {
        agent_id: row.agent_id,
        name: row.name,
        binding: row.binding,
        observed_effort: observed.effort,
        observed_output_speed: observed.output_speed,
        observed_options: observed.options,
        pending_switch: row.pending_switch.map(|pending| pending.switch),
        resolved_configuration: row.resolved_configuration,
        ancestry: row.ancestry,
        created_at: row.created_at,
    }
}
