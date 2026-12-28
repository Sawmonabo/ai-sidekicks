import { useLayoutEffect, useMemo, useState } from "react";
import type { DaemonParams, DaemonResult } from "#shared/daemon/method-bindings.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { callDaemon, type DaemonReply } from "../../reply.js";
import { readSearch } from "../search.js";
import { watchSessionWorkspace } from "../workspace.js";

/**
 * Keep the last rows in the same index while a new query settles. Pass one stable
 * request per edit or page turn, and undefined when the picker closes.
 */
export function useSearchResults<
  Method extends "session.search" | "session.file.search" | "git.changeRequest.sessions",
>(
  bridge: PlatformBridge,
  method: Method,
  request: DaemonParams<Method> | undefined,
  workspace?: SessionStore,
  draftFolderKey?: string,
): SearchResults<DaemonResult<Method>> {
  const clock = useBridgeClock();
  const [attempt, retry] = useState(0);
  const subject = useMemo(() => ({ bridge, workspace }), [bridge, workspace]);
  const index = request && (workspace?.sessionId ?? draftFolderKey ?? method);
  const { value, publish } = useSubjectScopedState<
    | {
        readonly request: DaemonParams<Method>;
        readonly attempt: number;
        readonly reply: DaemonReply<DaemonResult<Method>>;
      }
    | undefined
  >(subject, index, () => undefined);
  useLayoutEffect(() => {
    if (!request) return;
    const schedule = (reason: "user-request" | "terminal-event"): RefreshScheduler => {
      const reads = new RefreshScheduler({
        clock,
        perform: async (_reasons, round) => {
          const reply = await readSearch(clock, round.signal, () =>
            callDaemon(bridge, method, request, { signal: round.signal }),
          );
          round.settle(() => publish({ request, attempt, reply }));
        },
      });
      reads.request(reason);
      return reads;
    };
    let reads = schedule("user-request");
    // A move can change every path without changing the session id or search text.
    const stop =
      workspace &&
      watchSessionWorkspace(workspace, () => {
        reads.dispose();
        reads = schedule("terminal-event");
        publish(undefined);
      });
    return () => {
      stop?.();
      reads.dispose();
    };
  }, [bridge, clock, method, request, attempt, publish, workspace]);
  const searching =
    request !== undefined && (!value || value.request !== request || value.attempt !== attempt);
  const reply = value?.reply;
  return {
    searching,
    results: reply?.status === "served" ? reply.value : undefined,
    refusal: !searching && reply?.status === "refused" ? reply.refusal : undefined,
    retry: () => retry((current) => current + 1),
  };
}

interface SearchResults<Value> {
  readonly searching: boolean;
  readonly results: Value | undefined;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: () => void;
}
