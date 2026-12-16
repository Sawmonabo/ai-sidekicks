import { distributionRefusal, placedPath } from "#renderer/lib/place.js";
import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";

import type { ExtendedRefusal, RefusalHolder } from "#renderer/lib/refusal/extensions.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { agentNameOf, sessionAgentLists } from "#renderer/store/agents/list.js";

import { knownRefusalCause } from "#renderer/lib/code-words.js";

/**
 * Re-attach the same mount. Its path is only needed to name the folder in a conflict.
 */
export async function reattachFolder(
  bridge: PlatformBridge,
  repoMountId: string,
): Promise<string | undefined> {
  const mount = { repoMountId: heldIdAsWireId<RepoMountId>(repoMountId) };
  const reply = await callDaemon(bridge, "repoMount.reattach", mount);
  if (reply.status === "served" || reply.refusal.code === "repoMount.reattachRefused") {
    return undefined;
  }
  if (reply.refusal.code === "repoMount.alreadyAttached") {
    const read = await callDaemon(bridge, "repoMount.read", mount);
    if (read.status === "served") {
      const conflict = await nameReattachRefusal(
        bridge,
        reply.refusal,
        placedPath(read.value.localPath, read.value.place),
      );
      if (conflict?.code === "repoMount.alreadyAttached") {
        return `Couldn't re-attach · ${conflict.folder} is already attached to ${conflict.projectName ?? "a chat"}`;
      }
    }
  }
  return folderRefusalLine(bridge, reply.refusal, "re-attach");
}

/** A remedy never displays a holder's id when its name is unavailable. */
export async function folderRefusalLine(
  bridge: PlatformBridge,
  refusal: ExtendedRefusal,
  action: "move" | "re-attach",
): Promise<string> {
  const distribution = distributionRefusal(refusal);
  if (distribution !== undefined) return distribution;
  const named = await nameReattachRefusal(bridge, refusal);
  const cause =
    named?.code === "repoMount.reattachConflict"
      ? `${named.runnerName} is running`
      : knownRefusalCause(refusal.code, refusal.reason);
  return cause === undefined ? `Couldn't ${action}` : `Couldn't ${action} · ${cause}`;
}

// A re-attach refusal that names what stands in the way: the folder and the project its repository
// is already attached to (`null` when a chat's own workspace holds it), or the agent or workflow
// whose run is live in the project.
type ReattachRefusal =
  | {
      readonly code: "repoMount.alreadyAttached";
      readonly folder: string;
      readonly projectName: string | null;
    }
  | { readonly code: "repoMount.reattachConflict"; readonly runnerName: string };

async function nameReattachRefusal(
  bridge: PlatformBridge,
  refusal: ExtendedRefusal,
  folder?: string,
): Promise<ReattachRefusal | undefined> {
  const holder: RefusalHolder = refusal.holder ?? {};
  switch (refusal.code) {
    case "repoMount.alreadyAttached": {
      if (holder.repoMountId === undefined || folder === undefined) {
        return undefined;
      }
      const holding = await callDaemon(bridge, "repoMount.read", {
        repoMountId: heldIdAsWireId<RepoMountId>(holder.repoMountId),
      });
      return holding.status === "served"
        ? {
            code: "repoMount.alreadyAttached",
            folder,
            projectName: holding.value.displayName ?? null,
          }
        : undefined;
    }
    case "repoMount.reattachConflict": {
      const runnerName =
        holder.workflowRunId !== undefined
          ? await readWorkflowName(bridge, holder.workflowRunId)
          : holder.sessionId !== undefined && holder.agentId !== undefined
            ? await readAgentName(bridge, holder.sessionId, holder.agentId)
            : undefined;
      return runnerName === undefined
        ? undefined
        : { code: "repoMount.reattachConflict", runnerName };
    }
    default:
      return undefined;
  }
}

// The name of the workflow a run belongs to, from the run's definition.
async function readWorkflowName(
  bridge: PlatformBridge,
  workflowRunId: string,
): Promise<string | undefined> {
  const run = await callDaemon(bridge, "workflow.run.read", {
    workflowRunId: heldIdAsWireId<WorkflowRunId>(workflowRunId),
  });
  if (run.status === "refused") {
    return undefined;
  }
  const definition = await callDaemon(bridge, "workflow.definition.read", {
    definitionId: run.value.definitionId,
  });
  return definition.status === "served" ? definition.value.name : undefined;
}

// The name of one agent of `sessionId`, read off the session's shared agent list once it has
// settled; the list's feed opens again when its stream ends, so a list or its loss always comes.
function readAgentName(
  bridge: PlatformBridge,
  sessionId: string,
  agentId: string,
): Promise<string | undefined> {
  const feed = agentListFeedFor(bridge);
  const session = heldIdAsWireId<SessionId>(sessionId);
  const agent = heldIdAsWireId<AgentId>(agentId);
  return new Promise((resolve) => {
    const settleIfRead = (): boolean => {
      const state = sessionAgentLists.stateOf(feed, session);
      if (state.status === "reading") {
        return false;
      }
      resolve(agentNameOf(state, agent));
      return true;
    };
    let release: (() => void) | undefined;
    release = sessionAgentLists.watch(feed, session, () => {
      if (settleIfRead()) {
        // The list may settle while the watch opens, before `release` is assigned.
        queueMicrotask(() => {
          release?.();
          release = undefined;
        });
      }
    });
    // A list another view of the session already holds is read at once.
    if (settleIfRead()) {
      release();
      release = undefined;
    }
  });
}
