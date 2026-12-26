import { useLayoutEffect } from "react";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { attentionTarget } from "#shared/attention.js";
import { routeSessionId, workflowsRunId } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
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
  const clock = useClock();
  const session = routeSessionId(route);
  const run = workflowsRunId(route);
  const isCurrent = reading.phase === "read" ? reading.isCurrent : undefined;
  const newest =
    isVisible && reading.phase === "read" && (session !== undefined || run !== undefined)
      ? reading.summary.liveItems.find((entry) => {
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
  useLayoutEffect(() => {
    if (sessionId === undefined || source === undefined || !isCurrent) return;
    const subject = runId === undefined ? { sessionId } : { sessionId, runId };
    const retries = new ReadRetries(clock);
    let active = true;
    let writing = false;
    let withdraw: (() => void) | undefined;
    // The mark advances to the newest event at write time. A queued retry belongs only to
    // this visible subject and must not mark later events after the person moves away.
    const markSeen = (): void => {
      if (!active || writing || !isCurrent()) return;
      writing = true;
      withdraw?.();
      void callDaemon(bridge, "attention.seen.update", { subject }).then((reply) => {
        writing = false;
        if (!active || !isCurrent() || reply.status === "served") return;
        if (retries.noteFailed(markSeen) === "retrying") return;
        withdraw = frameStore.showToast({
          title: "Couldn't mark notifications as seen",
          ink: "refused",
          leaving: { kind: "close" },
          act: { kind: "retry", onAct: markSeen },
        });
      });
    };
    queueMicrotask(markSeen);
    return () => {
      active = false;
      retries.cancel();
      withdraw?.();
    };
  }, [bridge, frameStore, sessionId, runId, source, clock, isCurrent]);
}
