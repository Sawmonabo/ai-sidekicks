import type {
  AgentTurnSubscribeRequest,
  TurnTasksUpdate,
  TurnUsageUpdate,
} from "@ai-sidekicks/contracts/turn";
import { TURN_TASK_STREAM, TURN_USAGE_STREAM } from "#shared/daemon/streams.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

/** Follow only the latest turn for this run. Each stream resends its complete reading on reopen. */
export function followTurn(
  bridge: PlatformBridge,
  request: AgentTurnSubscribeRequest,
  onTasks: (value: TurnTasksUpdate) => void,
  onUsage: (value: TurnUsageUpdate) => void,
  onFailure: (stream: "usage" | "tasks", refusal: Refusal | undefined) => void,
): () => void {
  const stopTasks = openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: TURN_TASK_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, ended) => bridge.daemon.subscribe(TURN_TASK_STREAM, request, deliver, ended),
    onFrame: (frame: unknown) => onTasks(frame as TurnTasksUpdate),
    onReopenRefusal: (refusal) => onFailure("tasks", refusal),
  });
  const stopUsage = openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: TURN_USAGE_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, ended) => bridge.daemon.subscribe(TURN_USAGE_STREAM, request, deliver, ended),
    onFrame: (frame: unknown) => onUsage(frame as TurnUsageUpdate),
    onReopenRefusal: (refusal) => onFailure("usage", refusal),
  });
  return () => {
    stopTasks();
    stopUsage();
  };
}
