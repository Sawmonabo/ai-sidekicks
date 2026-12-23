import { useEffect, useState } from "react";
import type {
  ChangeRequestFrame,
  GitHostKind,
  ChangeRequestReadDepth,
  ChangeRequestDetail,
  ChangeRequestSummary,
} from "@ai-sidekicks/contracts/git/hosting";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { CHANGE_REQUEST_STREAM } from "#shared/daemon/streams.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** The host owns the refresh cadence. Only request details when reading or posting a review. */
export function useChangeRequests(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
  branch: string | undefined,
  depth: ChangeRequestReadDepth,
): {
  readonly hostKind: GitHostKind | undefined;
  readonly requests: readonly ChangeRequestSummary[] | undefined;
  readonly details: readonly ChangeRequestDetail[] | undefined;
  readonly failed: boolean;
  readonly retry: () => void;
} {
  const clock = useClock();
  const [revision, retry] = useState(0);
  const { value, publish } = useSubjectScopedState<{
    readonly failed: boolean;
    readonly frame?: ChangeRequestFrame;
  }>(bridge, JSON.stringify([sessionId, branch]), () => ({ failed: false }));
  useEffect(() => {
    if (branch === undefined || sessionId === undefined) return;
    return openReopeningSubscription<ChangeRequestFrame>({
      signal: bridge.transportReconnect,
      subject: CHANGE_REQUEST_STREAM,
      clock,
      firstOpenFailure: "refuseAndRetry",
      retries: new ReadRetries(clock),
      open: (deliver, ended) =>
        bridge.daemon.subscribe(CHANGE_REQUEST_STREAM, { sessionId, depth }, deliver, ended),
      onFrame: (frame) => {
        publish((previous) =>
          frame.lastReadFailedAt !== undefined
            ? { ...previous, failed: true, ...(frame.readAt === undefined ? {} : { frame }) }
            : { frame, failed: false },
        );
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) publish((previous) => ({ ...previous, failed: true }));
      },
    });
  }, [bridge, sessionId, clock, depth, branch, publish, revision]);
  return {
    hostKind: value.frame?.hostKind,
    requests: value.frame?.requests,
    details: value.frame?.depth === "full" ? value.frame.requests : undefined,
    failed: value.failed,
    retry: () => retry((current) => current + 1),
  };
}
