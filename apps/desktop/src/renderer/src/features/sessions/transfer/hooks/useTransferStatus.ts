import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionTransferStatus } from "@ai-sidekicks/contracts/session/transfer";
import { SESSION_TRANSFER_STREAM } from "#shared/daemon/streams.js";
import { useSharedFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { latestFrames, type FrameRefusal } from "#renderer/services/daemon/latest-frame.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

const transfers = latestFrames(SESSION_TRANSFER_STREAM, (sessionId: SessionId) => ({
  sessionId,
}));

/** Only the stream can advance or retire an operation. */
export function useTransferStatus(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
  destinations: readonly MachineEntry[],
): {
  readonly status: SessionTransferStatus | undefined;
  readonly operation: SessionTransferStatus["operation"];
  readonly machine: MachineEntry | undefined;
  readonly failure: FrameRefusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const { frame, failure, retry } = useSharedFrame(bridge, transfers, sessionId);
  const operation = frame?.operation;
  const machine = destinations.find((entry) => entry.machineId === operation?.machineId);
  return { status: frame, operation, machine, failure, retry };
}
