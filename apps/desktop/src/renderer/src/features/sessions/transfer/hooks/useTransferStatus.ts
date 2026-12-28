import { useEffect } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionTransferStatus } from "@ai-sidekicks/contracts/session/transfer";
import { SESSION_TRANSFER_STREAM } from "#shared/daemon/streams.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { latestFramesById, type FrameRefusal } from "#renderer/services/daemon/latest-frame.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

const transfers = latestFramesById(SESSION_TRANSFER_STREAM, (sessionId: SessionId) => ({
  sessionId,
}));

/** Keep the last step during a reconnect. Only the stream can advance or retire an operation. */
export function useTransferStatus(bridge: PlatformBridge, sessionId: SessionId | undefined) {
  const { value, publish } = useSubjectScopedState<Reading>(bridge, sessionId, () => ({}));
  useEffect(() => {
    if (!sessionId) return;
    return transfers.watch(bridge, sessionId, (reading) => {
      if (reading.status === "served") publish({ status: reading.value });
      else publish((previous) => ({ status: previous.status, failure: reading }));
    });
  }, [bridge, sessionId, publish]);
  const refresh = () => {
    if (sessionId) transfers.reread(bridge, sessionId);
  };
  return {
    ...value,
    retry: value.failure?.retryStanding === "spent" ? refresh : undefined,
  };
}

interface Reading {
  readonly status?: SessionTransferStatus | undefined;
  readonly failure?: FrameRefusal;
}
