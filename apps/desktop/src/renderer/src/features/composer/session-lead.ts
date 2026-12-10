// The session's lead as the session's agent list names it.

import type { AgentSubscribeEntry } from "@ai-sidekicks/contracts/agent/methods";

import type { SessionAgentListState } from "#renderer/store/agents/list.js";

/** The session's lead: the one agent with no ancestry, or `undefined` until the list is served. */
export function findSessionLead(agents: SessionAgentListState): AgentSubscribeEntry | undefined {
  return agents.status === "served"
    ? agents.agents.find((agent) => agent.ancestry.length === 0)
    : undefined;
}
