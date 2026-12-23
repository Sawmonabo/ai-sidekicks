import type { GitDiffSummaryResponse } from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { watchWorkingFolder } from "../workspace.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Hold checkout counts at the detail the mounted view needs, without loading the patch. */
export function useWorkingChanges(
  bridge: PlatformBridge,
  session: SessionStore | undefined,
  sessionId: SessionId | undefined,
  includePaths: boolean,
): WindowTriggeredReadHold<GitDiffSummaryResponse> {
  const clock = useClock();
  return useWindowTriggeredRead(bridge.transportReconnect, session ?? bridge, sessionId, () =>
    sessionId === undefined || session === undefined
      ? undefined
      : new PushDrivenRead<GitDiffSummaryResponse>({
          clock,
          origin: "review-summary",
          shouldRetryFailedReads: true,
          read: async (signal) =>
            unwrapDaemonReply(
              await callDaemon(bridge, "git.diff.summary", { sessionId, includePaths }, { signal }),
            ),
          subscribe: (refresh) => watchWorkingFolder(bridge, session, sessionId, clock, refresh),
        }),
  );
}
