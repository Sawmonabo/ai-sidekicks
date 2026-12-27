import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type { DiffCommitAgent } from "@ai-sidekicks/contracts/git/local";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { isAvailableInPlace, isDisabledInProject } from "../catalog-origin.js";
import type { SessionStore } from "../session/store.js";
import { definitionLoadError, type AgentDefinitions } from "./definitions.js";
import type { SessionAgentListState } from "./list.js";

/** Find the saved name and mark for a child or a commit's verified maker. */
export type ChildMarkLookup = (link: ChildRunLink | DiffCommitAgent) => Mark | undefined;

/** Index the current library once across updates to the session's child tree. */
export function indexChildMarks(
  agents: SessionAgentListState,
  saved: AgentDefinitions,
  session: SessionListEntry | undefined,
): ChildMarkIndex {
  const byId = new Map<string, AgentDefinitionListEntry>();
  const byRole = new Map<string, AgentDefinitionListEntry | undefined>();
  const projectRoles = new Set<string>();
  const projectId = session?.shape === "project" ? session.projectId : undefined;
  if (saved.status === "served") {
    for (const entry of saved.definitions) {
      byId.set(entry.definitionId, entry);
      if (
        session === undefined ||
        entry.orphaned ||
        isDisabledInProject(entry, projectId) ||
        !isAvailableInPlace(entry, session.place) ||
        (entry.scope === "project" && entry.projectId !== projectId)
      )
        continue;
      for (const [provider, forms] of Object.entries(entry.callForms)) {
        const form = forms?.find((candidate) => candidate.targetProvider === provider);
        if (form === undefined || definitionLoadError(entry, provider) !== undefined) continue;
        const key = structuralKey([provider, form.identifier]);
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
      if (binding?.resolvedFromDefinitionId === undefined) continue;
      const definition = byId.get(binding.resolvedFromDefinitionId);
      byAgent.set(
        agent.agentId,
        definition ?? { name: agent.name, icon: null, accentHue: binding.accentHue },
      );
    }
  }
  return { byAgent, byRole, byId };
}

/** Keep the original provider role for lookup after a display name replaces it in the tree. */
export function matchChildMarks(
  { byId, byAgent, byRole }: ChildMarkIndex,
  links: readonly ChildRunLink[],
): ChildMarkLookup {
  const roleOf = (provider: string, role: string) => byRole.get(structuralKey([provider, role]));
  const byHandle = new Map<string, Mark>();
  for (const link of links) {
    if (link.kind !== "providerChild" || link.head.agentName === null) continue;
    const role = roleOf(link.head.providerName, link.head.agentName);
    if (role !== undefined) byHandle.set(link.childHandle, role);
  }
  return (link: ChildRunLink | DiffCommitAgent) => {
    if ("head" in link) {
      return link.kind === "run" ? byAgent.get(link.agentId) : byHandle.get(link.childHandle);
    }
    if (link.kind === "run") {
      return link.definitionId === undefined ? undefined : byId.get(link.definitionId);
    }
    if (link.name === undefined) return undefined;
    const local = link.childHandle === undefined ? undefined : byHandle.get(link.childHandle);
    return local ?? roleOf(link.providerName, link.name);
  };
}

/** Only the session's own admissions allocate hues. A sibling may carry a saved hue. */
export function hueTokenNameOf(
  store: SessionStore,
  link: ChildRunLink | DiffCommitAgent,
): string | undefined {
  const identity = link.kind === "run" ? link.agentId : link.childHandle;
  if (identity === undefined) return undefined;
  return (
    store.hueAllocator.assignmentFor(identity)?.tokenName ??
    ("accentHue" in link ? link.accentHue : undefined)
  );
}

type Mark = Pick<AgentDefinitionListEntry, "name" | "icon" | "accentHue">;

interface ChildMarkIndex {
  readonly byId: ReadonlyMap<string, Mark>;
  readonly byRole: ReadonlyMap<string, Mark | undefined>;
  readonly byAgent: ReadonlyMap<string, Mark>;
}
