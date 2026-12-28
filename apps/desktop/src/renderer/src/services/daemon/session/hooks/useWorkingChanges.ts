import { useCallback, useSyncExternalStore } from "react";
import type { GitDiffSummaryResponse } from "@ai-sidekicks/contracts/git/local";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowReadTriggers } from "#renderer/store/reads/hooks/useWindowReadTriggers.js";
import { workingChangesFor, watchWorkingChanges } from "../working-changes.js";
import { watchWorkingFolder } from "../workspace.js";

/** Hold checkout counts at the detail the mounted view needs, without loading the patch. */
export function useWorkingChanges(
  bridge: PlatformBridge,
  session: SessionStore | undefined,
  sessionId: SessionId | undefined,
  includePaths: boolean,
): {
  readonly state: PushDrivenReadState<GitDiffSummaryResponse>;
  readonly refresh: () => void;
  readonly retry: (() => void) | undefined;
} {
  const clock = useBridgeClock();
  const subscribe = useCallback(
    (notify: () => void) => {
      if (!session || !sessionId) return () => undefined;
      const release = watchWorkingChanges(bridge, sessionId, includePaths, clock, notify);
      const stop = watchWorkingFolder(bridge, session, sessionId, clock, () =>
        workingChangesFor(bridge, sessionId, includePaths)?.requestRead("terminal-event"),
      );
      return () => {
        stop();
        release();
      };
    },
    [bridge, clock, session, sessionId, includePaths],
  );
  const changes =
    session && sessionId ? workingChangesFor(bridge, sessionId, includePaths) : undefined;
  const state =
    useSyncExternalStore(subscribe, () =>
      session && sessionId
        ? workingChangesFor(bridge, sessionId, includePaths)?.read.state
        : undefined,
    ) ?? NOT_LOADED;
  useWindowReadTriggers(changes, bridge.transportReconnect);
  const refresh = useCallback(() => changes?.requestRead("user-request"), [changes]);
  return {
    state,
    refresh,
    retry: state.kind === "failed" && state.retryStanding === "spent" ? refresh : undefined,
  };
}

const NOT_LOADED = { kind: "not-loaded" } as const;
