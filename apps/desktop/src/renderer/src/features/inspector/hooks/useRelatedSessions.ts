import { useEffect, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRelatedListUpdate } from "@ai-sidekicks/contracts/session/links";
import { RELATED_SESSION_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { openLatestFrame, type FrameRefusal } from "#renderer/services/daemon/latest-frame.js";

/** The daemon publishes the complete ranking on every change and when the stream reopens. */
export function useRelatedSessions(sessionId: SessionId): {
  readonly related: SessionRelatedListUpdate["related"] | undefined;
  readonly refusal: Refusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { value, publish } = useSubjectScopedState<{
    readonly reading?: SessionRelatedListUpdate;
    readonly failed?: FrameRefusal;
  }>(bridge, sessionId, () => ({}));
  const [attempt, setAttempt] = useState(0);
  useEffect(
    () =>
      openLatestFrame(bridge, clock, RELATED_SESSION_STREAM, { sessionId }, (reply) => {
        // Keep the last ranking for the open link picker while showing the refused read.
        if (reply.status === "refused") publish((previous) => ({ ...previous, failed: reply }));
        else publish({ reading: reply.value });
      }),
    [bridge, sessionId, clock, attempt, publish],
  );
  return {
    related: value.reading?.sessionId === sessionId ? value.reading.related : undefined,
    refusal: value.failed?.refusal,
    retry:
      value.failed?.retryStanding === "spent" ? () => setAttempt((count) => count + 1) : undefined,
  };
}
