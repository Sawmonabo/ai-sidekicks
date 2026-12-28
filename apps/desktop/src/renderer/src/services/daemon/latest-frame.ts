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

/** A synchronous snapshot for views and a replaying subscription for imperative callers. */
export interface SharedFrames<Subject, Frame> {
  watch(
    bridge: PlatformBridge,
    subject: Subject,
    receive: (reply: FrameReply<Frame>) => void,
    clock?: Clock,
  ): Unsubscribe;
  snapshot(bridge: PlatformBridge, subject: Subject): Reading<Frame> | undefined;
  reread(bridge: PlatformBridge, subject: Subject): void;
}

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

/** Share one replaying operation per bridge and subject, dropping it with its last reader. */
export function latestFrames<Stream extends DaemonWireTopic, Subject>(
  stream: Stream,
  request: (subject: Subject) => DaemonWireRequest<Stream>,
): SharedFrames<Subject, DaemonWirePayload<Stream>> {
  type Frame = DaemonWirePayload<Stream>;
  const feeds = new BridgeFeeds(() => new Map<string, LatestFeed<Reading<Frame>>>());
  return {
    watch(bridge, subject, receive, clock) {
      const shared = feeds.feedFor(bridge);
      const id = JSON.stringify(subject);
      const feed: LatestFeed<Reading<Frame>> =
        shared.get(id) ??
        new LatestFeed<Reading<Frame>>((publish) =>
          openLatestFrame(bridge, clock ?? new RealClock(), stream, request(subject), (reply) =>
            publish({ reply, frame: reply.status === "served" ? reply.value : feed.state?.frame }),
          ),
        );
      shared.set(id, feed);
      const release = feed.follow(({ reply }) => receive(reply));
      return () => {
        release();
        if (!feed.hasReaders && shared.get(id) === feed) shared.delete(id);
      };
    },
    snapshot(bridge, subject) {
      return feeds.feedFor(bridge).get(JSON.stringify(subject))?.state;
    },
    reread(bridge, subject) {
      feeds.feedFor(bridge).get(JSON.stringify(subject))?.reread();
    },
  };
}

/** A transport failure retains the last frame for display. Only a new frame clears it. */
interface Reading<Value> {
  readonly frame: Value | undefined;
  readonly reply: FrameReply<Value>;
}
