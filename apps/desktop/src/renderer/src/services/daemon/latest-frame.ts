import type {
  DaemonWirePayload,
  DaemonWireRequest,
  DaemonWireTopic,
  Unsubscribe,
} from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import type { DaemonReply } from "./reply.js";

/** Only a failed stream has a retry budget. The reader owns it across all its views. */
export type FrameRefusal = Extract<DaemonReply<never>, { status: "refused" }> & {
  readonly retryStanding: RetryStanding;
};

/** A complete frame or the refusal from observing it. */
export type FrameReply<Value> = Extract<DaemonReply<Value>, { status: "served" }> | FrameRefusal;

/** Single reader and shared feeds use the same reconnect and first-read budget. A complete
 * one-shot reply ends the read, even if completion immediately follows the delivery. */
export function openLatestFrame<Stream extends DaemonWireTopic>(
  bridge: PlatformBridge,
  clock: Clock,
  stream: Stream,
  request: DaemonWireRequest<Stream>,
  publish: (reply: FrameReply<DaemonWirePayload<Stream>>) => void,
  finished?: (frame: DaemonWirePayload<Stream>) => boolean,
): Unsubscribe {
  const retries = new ReadRetries(clock);
  return openReopeningSubscription<DaemonWirePayload<Stream>>({
    signal: bridge.transportReconnect,
    subject: stream,
    firstOpenFailure: "refuseAndRetry",
    clock,
    retries,
    open: (deliver, ended) => {
      let last: DaemonWirePayload<Stream> | undefined;
      return bridge.daemon.subscribe(
        stream,
        request,
        (frame) => {
          if (finished) last = frame;
          deliver(frame);
        },
        (end) => {
          if (last === undefined || !finished?.(last)) ended(end);
        },
      );
    },
    onFrame: (frame) => publish({ status: "served", value: frame }),
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined)
        publish({ status: "refused", refusal, retryStanding: retries.standing! });
    },
  });
}
