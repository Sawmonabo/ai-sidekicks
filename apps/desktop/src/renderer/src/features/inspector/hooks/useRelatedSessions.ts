import { useEffect, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRelatedListUpdate } from "@ai-sidekicks/contracts/session/links";
import { RELATED_SESSION_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** The daemon publishes the complete ranking on every change and when the stream reopens. */
export function useRelatedSessions(sessionId: SessionId): {
  readonly related: SessionRelatedListUpdate["related"] | undefined;
  readonly refusal: Refusal | undefined;
  readonly retry: () => void;
} {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [reading, setReading] = useState<SessionRelatedListUpdate>();
  const [refusal, setRefusal] = useState<Refusal>();
  const [attempt, setAttempt] = useState(0);
  useEffect(
    () =>
      openReopeningSubscription<SessionRelatedListUpdate>({
        signal: bridge.transportReconnect,
        subject: RELATED_SESSION_STREAM,
        clock,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, ended) =>
          bridge.daemon.subscribe(RELATED_SESSION_STREAM, { sessionId }, deliver, ended),
        onFrame: (frame) => {
          setReading(frame);
          setRefusal(undefined);
        },
        onReopenRefusal: setRefusal,
      }),
    [bridge, sessionId, clock, attempt],
  );
  return {
    related: reading?.sessionId === sessionId ? reading.related : undefined,
    refusal,
    retry: () => setAttempt((count) => count + 1),
  };
}
