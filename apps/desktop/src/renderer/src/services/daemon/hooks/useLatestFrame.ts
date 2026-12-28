import { useCallback, useEffect, useState, useSyncExternalStore } from "react";

import type { WORKTREE_COPY_STREAM, WORKTREE_SETUP_STREAM } from "#shared/daemon/streams.js";
import type { DaemonWirePayload, DaemonWireRequest } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";

import type { PlatformBridge } from "../../platform/bridge.js";
import { useBridgeClock, useClock } from "../../platform/hooks/useClock.js";
import {
  openLatestFrame,
  type FrameReply,
  type FrameRefusal,
  type SharedFrames,
} from "../latest-frame.js";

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

/** Join the same current reading and retry budget as the other views of a stable subject. */
export function useSharedFrame<Subject, Frame>(
  bridge: PlatformBridge | undefined,
  feeds: SharedFrames<Subject, Frame>,
  subject: Subject | undefined,
): {
  readonly frame: Frame | undefined;
  readonly failure: FrameRefusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const clock = useBridgeClock();
  const watch = useCallback(
    (notify: () => void) =>
      !bridge || subject === undefined
        ? () => undefined
        : feeds.watch(bridge, subject, notify, clock),
    [bridge, clock, feeds, subject],
  );
  const reading = useSyncExternalStore(watch, () =>
    !bridge || subject === undefined ? undefined : feeds.snapshot(bridge, subject),
  );
  const failure = reading?.reply.status === "refused" ? reading.reply : undefined;
  return {
    frame: reading?.frame,
    failure,
    retry:
      bridge && subject !== undefined && failure?.retryStanding === "spent"
        ? () => {
            if (feeds.snapshot(bridge, subject) === reading) feeds.reread(bridge, subject);
          }
        : undefined,
  };
}
