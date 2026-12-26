// The session's agents as its log names them, for the composer's target: which agent is the lead
// and which provider each agent is bound to. `session.created` carries the lead,
// `agent.run.queued` an agent started from a saved definition, and `agent.providerBinding.changed`
// an agent's switch to another binding. The store keeps all three among its standing events,
// whatever rows its window holds. Each payload is read as its event type's contract states it.

import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  type AgentProviderBindingChangedPayload,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { AgentProviderBinding } from "@ai-sidekicks/contracts/agent/definition";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import { RUN_QUEUED_EVENT_KIND } from "#renderer/store/session/events/run/state-kinds.js";
import { SESSION_CREATED_EVENT_KIND } from "#renderer/store/session/standing-events.js";

/**
 * Each agent's current provider, from the rows among `events` that bring agents into the session
 * and switch their bindings. Only a switch made in this session can replace the binding an
 * agent came in with. A payload naming another session is ignored.
 */
export function readAgentDriverNames(
  events: readonly ProjectedSessionEvent[],
): ReadonlyMap<string, ProviderId> {
  const broughtInProviderByAgentId = new Map<string, ProviderId>();
  const switchedProviderByAgentId = new Map<string, ProviderId>();
  for (const entry of events) {
    const agent = agentBroughtInBy(entry);
    if (agent !== undefined) {
      broughtInProviderByAgentId.set(agent.agentId, agent.binding.providerName);
    }
    const switched = bindingSwitchIn(entry);
    if (switched !== undefined && !switched.inheritedFromParent) {
      switchedProviderByAgentId.set(switched.agentId, switched.to.providerName);
    }
  }
  return new Map([...broughtInProviderByAgentId, ...switchedProviderByAgentId]);
}

/**
 * The session's lead: the agent the `session.created` row among `events` brought in, or
 * `undefined` where they hold no readable one naming its own session.
 */
export function readLeadAgentId(events: readonly ProjectedSessionEvent[]): string | undefined {
  for (const entry of events) {
    const lead = entry.kind === SESSION_CREATED_EVENT_KIND ? agentBroughtInBy(entry) : undefined;
    if (lead !== undefined) {
      return lead.agentId;
    }
  }
  return undefined;
}

/** The lead's current provider as the session's standing events say, `undefined` until they do. */
export function readLeadProviderId(
  standingEvents: readonly ProjectedSessionEvent[],
): ProviderId | undefined {
  const leadAgentId = readLeadAgentId(standingEvents);
  return leadAgentId === undefined
    ? undefined
    : readAgentDriverNames(standingEvents).get(leadAgentId);
}

/** A gap can hide a switch. In a fork, activation separates the copied history from the
 * lead selected at birth. A copied switch only identifies the provider in that history. */
export function leadProviderAt(
  standing: readonly ProjectedSessionEvent[],
  events: readonly ProjectedSessionEvent[],
  index: number,
): ProviderId | undefined {
  const lead = readLeadAgentId(standing);
  const event = events[index];
  if (!event || lead === undefined) return undefined;
  const latest = standing.findLast((entry) => bindingSwitchIn(entry)?.agentId === lead);
  if (!latest) return readLeadProviderId(standing);
  if (latest.sequence <= event.sequence) {
    const change = bindingSwitchIn(latest);
    const current = readLeadProviderId(standing);
    if (!change?.inheritedFromParent || change.to.providerName === current) return current;
  }
  const created = standing.find((entry) => entry.kind === SESSION_CREATED_EVENT_KIND);
  const birth = created && payloadOf(created, SESSION_CREATED_EVENT_KIND);
  for (const direction of [-1, 1]) {
    for (let step = direction; ; step += direction) {
      const entry = events[index + step];
      if (
        !entry ||
        entry.sessionId !== event.sessionId ||
        entry.sequence !== event.sequence + step
      ) {
        break;
      }
      const switched = bindingSwitchIn(entry);
      if (switched?.agentId === lead) {
        return direction < 0 ? switched.to.providerName : switched.from.providerName;
      }
      if (birth?.parent && payloadOf(entry, "session.activated")?.sessionId === event.sessionId) {
        if (direction < 0) return birth.mainAgent?.binding.providerName;
        break;
      }
      if (!birth?.parent && direction < 0 && entry.kind === SESSION_CREATED_EVENT_KIND) {
        return agentBroughtInBy(entry)?.binding.providerName;
      }
    }
  }
  return undefined;
}

/** An agent a row brings in: its id and the binding it comes in with. */
interface BroughtInAgent {
  readonly agentId: string;
  readonly binding: AgentProviderBinding;
}

/** The agent this row brings into its own session, or `undefined` where it brings none. */
function agentBroughtInBy(entry: ProjectedSessionEvent): BroughtInAgent | undefined {
  const created = payloadOf(entry, SESSION_CREATED_EVENT_KIND);
  if (created !== undefined) {
    return created.sessionId === entry.sessionId ? created.mainAgent : undefined;
  }
  // Only a run started from a saved definition brings an agent in; any other names one already in
  // the session.
  const queued = payloadOf(entry, RUN_QUEUED_EVENT_KIND);
  return queued !== undefined && queued.sessionId === entry.sessionId
    ? queued.resolvedAgent
    : undefined;
}

/** The agent this row switched in its own session and the provider it moved to, or `undefined`. */
function bindingSwitchIn(
  entry: ProjectedSessionEvent,
): AgentProviderBindingChangedPayload | undefined {
  const switched = payloadOf(entry, AGENT_PROVIDER_BINDING_CHANGED_EVENT);
  return switched !== undefined && switched.sessionId === entry.sessionId ? switched : undefined;
}
