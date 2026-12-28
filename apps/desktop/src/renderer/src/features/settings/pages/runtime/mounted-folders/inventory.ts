import pLimit from "p-limit";

import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { RepoMountListEntry } from "@ai-sidekicks/contracts/repo/folders";
import type { WorktreeStatusReadResponse } from "@ai-sidekicks/contracts/worktree/lifecycle";
import type { Clock } from "#renderer/lib/clock.js";
import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";

/** Mounts are machine-wide. A failed Git probe never hides other projects or their worktrees. */
export interface FolderInventory {
  readonly mounts: readonly RepoMountListEntry[];
  readonly statuses: ReadonlyMap<ProjectId, Status>;
}

/** Read at most four repositories concurrently, once per project that has app-made worktrees. */
export function readFolderInventory(
  { bridge, retainedSessionStore }: SettingsPageContext,
  clock: Clock,
): PushDrivenRead<FolderInventory> {
  return new PushDrivenRead<FolderInventory>({
    clock,
    origin: "mounted-folders",
    shouldRetryFailedReads: true,
    isPartlyFailed: ({ statuses }) =>
      [...statuses.values()].some((reply) => reply.status === "refused"),
    subscribe: (refresh) =>
      retainedSessionStore === undefined
        ? () => undefined
        : subscribeToSessionEventKinds(
            retainedSessionStore,
            [
              "workspace.preparing",
              "workspace.prepared",
              "workspace.rootLost",
              "workspace.archived",
              "repoMount.health.changed",
              "worktree.created",
              "worktree.bound",
              "worktree.retired",
              "session.sweptToCheckout",
            ],
            refresh,
          ),
    read: async (signal) => {
      const { mounts } = unwrapDaemonReply(
        await callDaemon(bridge, "repoMount.list", {}, { signal }),
      );
      signal.throwIfAborted();
      const projects = new Set<ProjectId>();
      for (const { origin } of mounts) {
        if (origin.kind === "worktree") projects.add(origin.projectId);
      }
      const limit = pLimit({ concurrency: 4, rejectOnClear: true });
      signal.addEventListener("abort", limit.clearQueue, { once: true });
      try {
        const statuses = await limit.map(projects, async (projectId) => {
          const reply = await callDaemon(bridge, "worktree.status.read", { projectId }, { signal });
          return [projectId, reply] as const;
        });
        return { mounts, statuses: new Map(statuses) };
      } finally {
        signal.removeEventListener("abort", limit.clearQueue);
      }
    },
  });
}

type Status = DaemonReply<WorktreeStatusReadResponse>;
