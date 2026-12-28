import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRelatedListUpdate } from "@ai-sidekicks/contracts/session/links";
import { RELATED_SESSION_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useSharedFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { latestFrames } from "#renderer/services/daemon/latest-frame.js";

const rankings = latestFrames(RELATED_SESSION_STREAM, (sessionId: SessionId) => ({ sessionId }));

/** The daemon publishes the complete ranking on every change and when the stream reopens. */
export function useRelatedSessions(sessionId: SessionId): {
  readonly related: SessionRelatedListUpdate["related"] | undefined;
  readonly refusal: Refusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const { frame, failure, retry } = useSharedFrame(usePlatformBridge(), rankings, sessionId);
  return {
    related: frame?.sessionId === sessionId ? frame.related : undefined,
    refusal: failure?.refusal,
    retry,
  };
}
