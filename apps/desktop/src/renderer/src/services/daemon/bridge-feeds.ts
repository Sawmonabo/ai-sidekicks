import type {
  ATTENTION_STREAM,
  PORT_SHARE_STREAM,
  PROJECT_LIST_STREAM,
  SESSION_LIST_STREAM,
} from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { Feed as ListFeed } from "#renderer/store/shared-feed.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import type { PlatformBridge } from "../platform/bridge.js";

/** A machine can have a background reader without an open window. */
export type MachineSource = Pick<
  PlatformBridge,
  "daemon" | "transportReconnect" | "web" | "desktop" | "remote"
>;

/** Every view of a bridge shares the same feed identity, including across a manual retry. */
export class BridgeFeeds<Feed, Bridge extends object = PlatformBridge> {
  readonly #create: (bridge: Bridge) => Feed;
  readonly #feeds = new WeakMap<Bridge, Feed>();

  /** The feed for this bridge, made on first use. Making a feed opens no subscription. */
  public readonly feedFor = (bridge: Bridge): Feed => {
    const held = this.#feeds.get(bridge);
    if (held !== undefined) {
      return held;
    }
    const feed = this.#create(bridge);
    this.#feeds.set(bridge, feed);
    return feed;
  };

  public constructor(create: (bridge: Bridge) => Feed) {
    this.#create = create;
  }
}

/** Resolve the window to its existing connection. A replacement grant can reuse a machine id. */
export function machineSource(source: MachineSource): MachineSource {
  if (source.web) return source.web.machine;
  const desktop = source.desktop;
  const target = source.remote
    ? desktop?.directory.forMachine(source.remote.machineId)
    : desktop?.local;
  return target?.daemon === source.daemon ? target : source;
}

/** A list can stay visible during reconnect. Only its current stream can authorize an action. */
export function currentListFeed<Frame>(
  bridge: Pick<PlatformBridge, "daemon" | "transportReconnect">,
  subject:
    | typeof PROJECT_LIST_STREAM
    | typeof SESSION_LIST_STREAM
    | typeof ATTENTION_STREAM
    | typeof PORT_SHARE_STREAM,
  readers: { reread(feed: ListFeed<Frame>): void },
  received: (payload: unknown, isCurrent: () => boolean) => Frame,
  lost: (refusal: Refusal, retryStanding: RetryStanding) => Frame,
): ListFeed<Frame> {
  const clock = new RealClock();
  // A manual retry doesn't start another retry budget. Only a delivery resets it.
  const retries = new ReadRetries(clock);
  const signal = bridge.transportReconnect;
  const feed: ListFeed<Frame> = (onFrame) => {
    let connection = signal.connection;
    let current: (() => boolean) | undefined;
    const stop = signal.subscribe(() => {
      if (connection !== signal.connection) readers.reread(feed);
    });
    const close = openReopeningSubscription({
      signal,
      subject,
      firstOpenFailure: "refuseAndRetry",
      clock,
      retries,
      open: (deliver, onEnded) => {
        const opening = signal.connection;
        connection = opening;
        // An ended stream can reopen before the transport reports a disconnect.
        const isCurrent = (): boolean =>
          current === isCurrent &&
          opening === signal.connection &&
          signal.reachability !== "unreachable";
        current = isCurrent;
        return bridge.daemon.subscribe(
          subject,
          {},
          (payload) => {
            if (current === isCurrent && opening === signal.connection) deliver(payload);
          },
          (end) => {
            if (current !== isCurrent) return;
            current = undefined;
            onEnded(end);
          },
        );
      },
      onFrame: (payload) => {
        if (current) onFrame(received(payload, current));
      },
      onReopenRefusal: (refusal) => {
        if (refusal) onFrame(lost(refusal, retries.standing!));
      },
    });
    return () => {
      current = undefined;
      stop();
      close();
    };
  };
  return feed;
}
