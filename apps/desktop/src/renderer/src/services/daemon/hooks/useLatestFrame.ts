import { useEffect, useState } from "react";

import type { WORKTREE_COPY_STREAM, WORKTREE_SETUP_STREAM } from "#shared/daemon/streams.js";
import type { DaemonWirePayload, DaemonWireRequest } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";

import type { PlatformBridge } from "../../platform/bridge.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { openLatestFrame, type FrameReply } from "../latest-frame.js";

/** Follow a stream whose newest frame replaces the whole reading, for one stable request. */
export function useLatestFrame<
  Stream extends typeof WORKTREE_COPY_STREAM | typeof WORKTREE_SETUP_STREAM,
>(
  bridge: PlatformBridge,
  stream: Stream,
  request: DaemonWireRequest<Stream>,
  finished?: (frame: DaemonWirePayload<Stream>) => boolean,
): {
  readonly reply: FrameReply<DaemonWirePayload<Stream>> | undefined;
  readonly retry: (() => void) | undefined;
} {
  const clock = useClock();
  const [attempt, setAttempt] = useState(0);
  const { value, publish } = useSubjectScopedState<
    FrameReply<DaemonWirePayload<Stream>> | undefined
  >(bridge, JSON.stringify([stream, request, attempt]), () => undefined);
  const isFinished = value?.status === "served" && finished?.(value.value) === true;
  useEffect(() => {
    if (isFinished) return undefined;
    return openLatestFrame(bridge, clock, stream, request, publish, finished);
  }, [bridge, stream, request, clock, publish, finished, isFinished]);
  return {
    reply: value,
    retry:
      value?.status === "refused" && value.retryStanding === "spent"
        ? () => setAttempt((current) => current + 1)
        : undefined,
  };
}
