import { useMemo } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { agentDefinitionFeedFor } from "#renderer/services/daemon/definitions.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { isAvailableInPlace, isDisabledInProject } from "#renderer/store/catalog-origin.js";
import { agentDefinitions } from "#renderer/store/agents/definitions.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { useSharedFeedsState } from "#renderer/store/hooks/useSharedFeedsState.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";

/** The current library supplies display names and marks without changing a running binding. */
export function useChildMarks(
  bridge: PlatformBridge,
  sessionId: string,
  links: readonly ChildRunLink[],
): (link: ChildRunLink) => Mark | undefined {
  const saved = useSharedFeedsState(
    agentDefinitions,
    agentDefinitionFeedFor(bridge),
    links.length !== 0,
  );
  const hasSeparate = links.some((link) => link.kind === "run");
  const hasNative = links.some(
    (link) => link.kind === "providerChild" && link.head.agentName !== null,
  );
  const agents = useSessionAgentList(
    hasSeparate ? agentListFeedFor(bridge) : undefined,
    heldIdAsWireId<SessionId>(sessionId),
  );
  const session = listedSessionOf(
    useSessionDirectory(sessionDirectoryFeedFor(bridge), hasNative),
    sessionId,
  );
  return useMemo(() => {
    const byId = new Map<string, AgentDefinitionListEntry>();
    const byRole = new Map<string, AgentDefinitionListEntry | undefined>();
    const projectRoles = new Set<string>();
    const projectId = session?.shape === "project" ? session.projectId : undefined;
    if (saved.status === "served") {
      for (const entry of saved.definitions) {
        byId.set(entry.definitionId, entry);
        if (
          !hasNative ||
          session === undefined ||
          entry.orphaned ||
          isDisabledInProject(entry, projectId) ||
          entry.loadErrors.length > 0 ||
          !isAvailableInPlace(entry, session.place) ||
          (entry.scope === "project" && entry.projectId !== projectId)
        )
          continue;
        for (const [provider, form] of Object.entries(entry.callForms)) {
          if (form === undefined) continue;
          const key = JSON.stringify([provider, form.identifier]);
          if (entry.scope === "project" && !projectRoles.has(key)) {
            projectRoles.add(key);
            byRole.set(key, entry);
          } else if (entry.scope === "project" || !projectRoles.has(key)) {
            byRole.set(key, byRole.has(key) ? undefined : entry);
          }
        }
      }
    }
    const byAgent = new Map<string, Mark>();
    if (agents.status === "served") {
      for (const agent of agents.agents) {
        const binding = agent.resolvedConfiguration;
        if (binding === undefined) continue;
        const definition = byId.get(binding.resolvedFromDefinitionId);
        byAgent.set(
          agent.agentId,
          definition ?? { name: agent.name, icon: null, accentHue: binding.accentHue },
        );
      }
    }
    const byHandle = new Map<string, Mark>();
    for (const link of links) {
      if (link.kind !== "providerChild") continue;
      const role = byRole.get(JSON.stringify([link.head.providerName, link.head.agentName]));
      if (role !== undefined) byHandle.set(link.childHandle, role);
    }
    return (link: ChildRunLink) =>
      link.kind === "run" ? byAgent.get(link.agentId) : byHandle.get(link.childHandle);
  }, [agents, saved, session, hasNative, links]);
}

type Mark = Pick<AgentDefinitionListEntry, "name" | "icon" | "accentHue">;
