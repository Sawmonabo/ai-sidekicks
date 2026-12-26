import type {
  PreviewPageListFrame,
  PreviewDevServerListFrame,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { PREVIEW_PAGE_STREAM, PREVIEW_SERVER_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/** Undefined means waiting for the first reading, null means the subscription ended. */
export interface PreviewReading {
  readonly pages?: PreviewPageListFrame | null;
  readonly servers?: PreviewDevServerListFrame | null;
}

const WAITING: PreviewReading = {};
const feeds = new BridgeFeeds(
  () => new Map<SessionId, SharedFeed<PreviewReading, PreviewReading>>(),
);

/** Restore can precede the session store, so share by the same bridge and session address. */
export function currentPreview(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
): PreviewReading {
  return sessionId ? (feeds.feedFor(bridge).get(sessionId)?.state ?? WAITING) : WAITING;
}

/** Share the page and server catalogs until the last reader leaves this session. */
export function watchPreview(
  bridge: PlatformBridge,
  sessionId: SessionId,
  notify: () => void,
): Unsubscribe {
  const held = feeds.feedFor(bridge);
  let feed = held.get(sessionId);
  if (!feed) {
    feed = new SharedFeed<PreviewReading, PreviewReading>(
      (receive) => followPreview(bridge, sessionId, receive),
      { initial: WAITING, open: () => (previous, next) => ({ ...previous, ...next }) },
    );
    held.set(sessionId, feed);
  }
  const release = feed.watch(notify);
  return () => {
    release();
    if (!feed.hasReaders) held.delete(sessionId);
  };
}

function followPreview(
  bridge: PlatformBridge,
  sessionId: SessionId,
  update: (reading: PreviewReading) => void,
): Unsubscribe {
  const follow = (
    subject: typeof PREVIEW_PAGE_STREAM | typeof PREVIEW_SERVER_STREAM,
    read: (payload: unknown) => PreviewReading,
  ): Unsubscribe =>
    openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, ended) =>
        bridge.daemon.subscribe(subject, { sessionId }, deliver, (end) => {
          update(read(null));
          ended(end);
        }),
      onFrame: (payload) => {
        update(read(payload));
      },
      onReopenRefusal: (refusal) => {
        if (refusal) update(read(null));
      },
    });
  const pages = follow(PREVIEW_PAGE_STREAM, (payload) => ({
    pages: payload as PreviewPageListFrame | null,
  }));
  const servers = follow(PREVIEW_SERVER_STREAM, (payload) => ({
    servers: payload as PreviewDevServerListFrame | null,
  }));
  return () => {
    pages();
    servers();
  };
}
