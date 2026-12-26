import { useMemo } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { agentListFeedFor } from "../agent-list.js";
import { agentDefinitionFeedFor } from "../definitions.js";
import { sessionDirectoryFeedFor } from "../session/list-feed.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { agentDefinitions } from "#renderer/store/agents/definitions.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { useSharedFeedsState } from "#renderer/store/hooks/useSharedFeedsState.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import {
  indexChildMarks,
  matchChildMarks,
  type ChildMarkLookup,
} from "#renderer/store/agents/marks.js";

/** The current library supplies marks for the session's children and the repository's commits.
 * A commit carries its own binding even when the reviewed session never ran that agent. */
export function useChildMarks(
  bridge: PlatformBridge,
  sessionId: string,
  links: readonly ChildRunLink[],
  includeCommits = false,
): ChildMarkLookup {
  const saved = useSharedFeedsState(
    agentDefinitions,
    agentDefinitionFeedFor(bridge),
    includeCommits || links.length !== 0,
  );
  const hasSeparate = !includeCommits && links.some((link) => link.kind === "run");
  const hasNative =
    includeCommits ||
    links.some((link) => link.kind === "providerChild" && link.head.agentName !== null);
  const agents = useSessionAgentList(
    hasSeparate ? agentListFeedFor(bridge) : undefined,
    heldIdAsWireId<SessionId>(sessionId),
  );
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge), hasNative);
  const session = hasNative ? listedSessionOf(directory, sessionId) : undefined;
  const index = useMemo(() => indexChildMarks(agents, saved, session), [agents, saved, session]);
  return useMemo(() => matchChildMarks(index, links), [index, links]);
}
