import { useMemo } from "react";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { type SubjectScopedDisposal } from "#renderer/lib/subject-scoped/disposal.js";
import { BridgeFeeds } from "#renderer/services/daemon/bridge-feeds.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { type TranscriptBodyRead } from "#renderer/services/daemon/transcript/body.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { FullBodyReads } from "../../rows/full-body-reads.js";
import { ToolBodyBudget } from "../../rows/tool-body-budget.js";

/**
 * Hold one session's large-body reads through `readBody`, or `undefined` in a composition with no
 * body read. Held per read client and session, so another of either starts with none opened, and
 * ended with the pane, which abandons every read still out.
 */
export function useFullBodyReads(
  sessionStore: SessionStore,
  readBody: TranscriptBodyRead | undefined,
): FullBodyReads | undefined {
  const bridge = usePlatformBridge();
  // A reconnect can replace the store under the same session id.
  const owner = useMemo(
    () => ({ sessionStore, readBody, bridge }),
    [sessionStore, readBody, bridge],
  );
  return useSubjectScopedResource(
    owner,
    sessionStore.sessionId,
    () =>
      readBody === undefined
        ? undefined
        : new FullBodyReads(sessionStore, readBody, budgets.feedFor(bridge)),
    FULL_BODY_READS_DISPOSAL,
  ).value;
}

const budgets = new BridgeFeeds((bridge) => new ToolBodyBudget(bridge.app.physicalMemoryBytes));

/** How one session's reads end with its pane, and how ended ones are recognized. */
const FULL_BODY_READS_DISPOSAL: SubjectScopedDisposal<FullBodyReads | undefined> = {
  dispose: (reads) => {
    reads?.dispose();
  },
  isClosed: (reads) => reads?.isDisposed ?? false,
};
