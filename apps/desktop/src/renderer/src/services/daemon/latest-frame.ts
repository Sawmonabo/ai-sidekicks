import type {
  DaemonWirePayload,
  DaemonWireRequest,
  DaemonWireTopic,
  Unsubscribe,
} from "#shared/preload-api.js";
import { RealClock, type Clock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { LatestFeed } from "#renderer/store/shared-feed.js";
import { BridgeFeeds } from "./bridge-feeds.js";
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

/** Share one replaying operation per bridge and key, dropping it with its last reader. */
export function latestFramesById<Stream extends DaemonWireTopic, Id extends string>(
  stream: Stream,
  request: (id: Id) => DaemonWireRequest<Stream>,
) {
  type Reading = FrameReply<DaemonWirePayload<Stream>>;
  const feeds = new BridgeFeeds(() => new Map<Id, LatestFeed<Reading>>());
  return {
    watch(bridge: PlatformBridge, id: Id, receive: (reading: Reading) => void): Unsubscribe {
      const shared = feeds.feedFor(bridge);
      const feed =
        shared.get(id) ??
        new LatestFeed<Reading>((publish) =>
          openLatestFrame(bridge, new RealClock(), stream, request(id), publish),
        );
      shared.set(id, feed);
      const release = feed.follow(receive);
      return () => {
        release();
        if (!feed.hasReaders && shared.get(id) === feed) shared.delete(id);
      };
    },
    reread(bridge: PlatformBridge, id: Id): void {
      feeds.feedFor(bridge).get(id)?.reread();
    },
  };
}
