import { useEffect, useState } from "react";

import type {
  ACCOUNT_SIGN_IN_STREAM,
  WORKTREE_COPY_STREAM,
  WORKTREE_SETUP_STREAM,
} from "#shared/daemon/streams.js";
import type { DaemonWirePayload, DaemonWireRequest } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";
import type { DaemonReply } from "../reply.js";

/** Follow a stream whose newest frame replaces the whole reading, for one stable request. */
export function useLatestFrame<
  Stream extends
    | typeof ACCOUNT_SIGN_IN_STREAM
    | typeof WORKTREE_COPY_STREAM
    | typeof WORKTREE_SETUP_STREAM,
>(
  bridge: PlatformBridge,
  stream: Stream,
  request: DaemonWireRequest<Stream>,
  finished?: (frame: DaemonWirePayload<Stream>) => boolean,
): {
  readonly reply: DaemonReply<DaemonWirePayload<Stream>> | undefined;
  readonly retry: () => void;
} {
  const clock = useClock();
  const [attempt, setAttempt] = useState(0);
  const { value, publish } = useSubjectScopedState<
    DaemonReply<DaemonWirePayload<Stream>> | undefined
  >(bridge, JSON.stringify([stream, request]), () => undefined);
  const isFinished = value?.status === "served" && finished?.(value.value) === true;
  useEffect(() => {
    if (isFinished) return undefined;
    return openReopeningSubscription<DaemonWirePayload<Stream>>({
      signal: bridge.transportReconnect,
      subject: stream,
      firstOpenFailure: "refuseAndRetry",
      clock,
      retries: new ReadRetries(clock),
      open: (deliver, ended) => bridge.daemon.subscribe(stream, request, deliver, ended),
      onFrame: (frame) => publish({ status: "served", value: frame }),
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) publish({ status: "refused", refusal });
      },
    });
  }, [bridge, stream, request, clock, publish, attempt, isFinished]);
  return { reply: value, retry: () => setAttempt((current) => current + 1) };
}
