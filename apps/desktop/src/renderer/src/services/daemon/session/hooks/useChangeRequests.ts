import { useMemo } from "react";
import type {
  ChangeRequestDetail,
  ChangeRequestFrame,
  ChangeRequestIdentity,
  ChangeRequestReadDepth,
  GitChangeRequestSubscribeRequest,
} from "@ai-sidekicks/contracts/git/hosting";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { CHANGE_REQUEST_STREAM } from "#shared/daemon/streams.js";
import { useSharedFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { latestFrames } from "#renderer/services/daemon/latest-frame.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

// A different Git mount starts a fresh branch reading, even on the same session.
interface RequestSubject {
  readonly mount?: string;
  readonly subscription: GitChangeRequestSubscribeRequest;
}

const feeds = latestFrames(CHANGE_REQUEST_STREAM, (scope: RequestSubject) => scope.subscription);

/** The header and Review share a branch feed. An explicit request stays with its repository. */
export function useChangeRequests(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
  subject: string | ChangeRequestIdentity | undefined,
  depth: ChangeRequestReadDepth,
): {
  readonly hostKind: ChangeRequestFrame["hostKind"];
  readonly readAt: ChangeRequestFrame["readAt"];
  readonly requests: ChangeRequestFrame["requests"] | undefined;
  readonly received: boolean;
  readonly detail: ChangeRequestDetail | undefined;
  readonly failed: boolean;
  readonly retry: (() => void) | undefined;
} {
  const mount = typeof subject === "string" ? subject : undefined;
  const identity = typeof subject === "object" ? subject : undefined;
  const hostKind = identity?.hostKind;
  const url = identity?.url;
  const number = identity?.number;
  const scope = useMemo<RequestSubject | undefined>(() => {
    if (!sessionId) return;
    if (mount) return { mount, subscription: { sessionId, depth } };
    if (hostKind && url && number !== undefined)
      return { subscription: { sessionId, depth, request: { hostKind, url, number } } };
    return undefined;
  }, [sessionId, depth, mount, hostKind, url, number]);
  const { frame, failure, retry } = useSharedFrame(bridge, feeds, scope);
  return {
    hostKind: frame?.hostKind,
    readAt: frame?.readAt,
    requests: frame?.requests,
    received: frame !== undefined,
    detail:
      frame?.depth === "full"
        ? frame.requests.find((item) => item.url === url && item.number === number)
        : undefined,
    failed: !!failure || frame?.lastReadFailedAt !== undefined,
    retry,
  };
}
