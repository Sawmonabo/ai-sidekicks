import type { ProviderInstallUpdateRequest } from "@ai-sidekicks/contracts/provider/install";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { PROVIDER_INSTALL_STREAM, PROVIDER_UPDATE_STREAM } from "#shared/daemon/streams.js";
import type { DaemonWirePayload, DaemonWireRequest, Unsubscribe } from "#shared/preload-api.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { callDaemon, type DaemonReply } from "./reply.js";

/** Every window and the notifications list follow the same job on a command. */
export interface CommandJob<Frame, Request = ProviderPlaceRequest> {
  readonly start: (bridge: PlatformBridge, request: Request) => Promise<DaemonReply<unknown>>;
  readonly watch: Watch<Frame, ProviderPlaceRequest>;
}

/** The service replays the last outcome on open. An interrupted job may have no reply. */
export interface Progress<Frame> {
  readonly frame?: Frame;
  readonly isInterrupted?: boolean;
  readonly isReplay?: boolean;
  readonly refusal?: Refusal | undefined;
}

type Stream = typeof PROVIDER_INSTALL_STREAM | typeof PROVIDER_UPDATE_STREAM;
type Watch<Frame, Request> = (
  bridge: PlatformBridge,
  request: Request,
  receive: (progress: Progress<Frame>) => void,
) => Unsubscribe;

/** Install jobs are independent of release checks. */
export const providerInstalls: CommandJob<DaemonWirePayload<typeof PROVIDER_INSTALL_STREAM>> = {
  start: (bridge, request) => callDaemon(bridge, "provider.install.start", request),
  watch: watchJobs(PROVIDER_INSTALL_STREAM),
};

/** A press in Settings checks the command. A notification also pins the offer. */
export const providerUpdates: CommandJob<
  DaemonWirePayload<typeof PROVIDER_UPDATE_STREAM>,
  ProviderInstallUpdateRequest
> = {
  start: (bridge, request) => callDaemon(bridge, "provider.installUpdate.start", request),
  watch: watchJobs(PROVIDER_UPDATE_STREAM),
};

function watchJobs<S extends Stream>(stream: S): Watch<DaemonWirePayload<S>, DaemonWireRequest<S>> {
  type Reading = Progress<DaemonWirePayload<S>>;
  const feeds = new BridgeFeeds(() => new Map<string, SharedFeed<Reading, Reading | undefined>>());
  return (bridge, request, receive) => {
    const key = JSON.stringify([request.provider, request.place]);
    const shared = feeds.feedFor(bridge);
    const feed = shared.get(key) ?? openProgress(bridge, stream, request);
    shared.set(key, feed);
    const replay = feed.state;
    const stop = feed.watch(() => {
      if (feed.state) receive(feed.state);
    });
    if (replay) receive({ ...replay, isReplay: true });
    return () => {
      stop();
      if (!feed.hasReaders && shared.get(key) === feed) shared.delete(key);
    };
  };
}

function openProgress<S extends Stream>(
  bridge: PlatformBridge,
  stream: S,
  request: DaemonWireRequest<S>,
): SharedFeed<Progress<DaemonWirePayload<S>>, Progress<DaemonWirePayload<S>> | undefined> {
  type Reading = Progress<DaemonWirePayload<S>>;
  return new SharedFeed<Reading, Reading | undefined>(
    (receive) => {
      let first = true;
      let current: Reading = {};
      function send(next: Reading): void {
        current = next;
        receive(next);
      }
      function interrupted(): Reading {
        return current.frame?.state === "running"
          ? { isInterrupted: true, refusal: current.refusal }
          : current;
      }
      return openReopeningSubscription<DaemonWirePayload<S>>({
        signal: bridge.transportReconnect,
        subject: stream,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, onEnded) => {
          first = true;
          return bridge.daemon.subscribe(stream, request, deliver, onEnded);
        },
        onFrame: (frame) => {
          if (
            first &&
            frame.state === "cleared" &&
            (current.isInterrupted || current.frame?.state === "running")
          ) {
            send({ isInterrupted: true });
          } else {
            send({ frame, isReplay: first });
          }
          first = false;
        },
        onReopened: () => {
          if (!first) return;
          const next = interrupted();
          send(stream === PROVIDER_UPDATE_STREAM && next.frame ? {} : next);
        },
        onReopenRefusal: (refusal) => send({ ...(refusal ? interrupted() : current), refusal }),
      });
    },
    { initial: undefined, open: () => (_previous, reading) => reading },
  );
}
