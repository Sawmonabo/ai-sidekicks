import { useEffect } from "react";
import { attentionTarget } from "#shared/attention.js";
import { routeSessionId, workflowsRunId } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AttentionReading } from "#renderer/store/attention/summary.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** One mark covers all entries of the foreground subject, including any that arrived in place. */
export function useMarkAttentionSeen(
  bridge: PlatformBridge,
  frameStore: WindowStore,
  route: AppRoute,
  reading: AttentionReading,
  isVisible: boolean,
): void {
  const session = routeSessionId(route);
  const run = workflowsRunId(route);
  const newest =
    isVisible && reading.phase === "read" && (session !== undefined || run !== undefined)
      ? reading.summary.liveItems.findLast((entry) => {
          if (entry.trigger === "providerBuild" || entry.seen) return false;
          const target = attentionTarget(entry);
          return target.kind === "session"
            ? session === target.sessionId
            : run === target.workflowRunId;
        })
      : undefined;
  const sessionId = newest?.trigger === "providerBuild" ? undefined : newest?.sessionId;
  const target = newest && newest.trigger !== "providerBuild" ? attentionTarget(newest) : undefined;
  const runId = target?.kind === "workflowRun" ? target.workflowRunId : undefined;
  const source = newest?.id;
  useEffect(() => {
    if (sessionId === undefined || source === undefined) return;
    const subject = runId === undefined ? { sessionId } : { sessionId, runId };
    void callDaemon(bridge, "attention.seen.update", { subject }).then((reply) => {
      if (reply.status === "refused") {
        frameStore.showToast({
          title: "Couldn’t mark notifications as seen",
          ink: "refused",
          leaving: { kind: "fade" },
        });
      }
    });
  }, [bridge, frameStore, sessionId, runId, source]);
}
