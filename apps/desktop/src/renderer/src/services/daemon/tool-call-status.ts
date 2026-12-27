import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ToolCallStatusUpdate } from "@ai-sidekicks/contracts/tool-call-status";
import { TOOL_CALL_STATUS_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";

/** Each open replays only held lines. Discard all prior lines as soon as the stream ends. */
export function followToolCallStatuses(
  bridge: PlatformBridge,
  sessionId: SessionId,
  clock: Clock,
  publish: (update: ToolCallStatusUpdate | undefined) => void,
): Unsubscribe {
  return openReopeningSubscription<ToolCallStatusUpdate | undefined>({
    signal: bridge.transportReconnect,
    subject: TOOL_CALL_STATUS_STREAM,
    clock,
    retries: new ReadRetries(clock),
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, end, isCurrent) =>
      bridge.daemon.subscribe(
        TOOL_CALL_STATUS_STREAM,
        { sessionId },
        deliver,
        (cause) => {
          if (isCurrent()) publish(undefined);
          end(cause);
        },
        // An idle session acknowledges the open without sending any progress.
        () => deliver(undefined),
      ),
    onFrame: (frame) => {
      if (frame !== undefined) publish(frame);
    },
  });
}
