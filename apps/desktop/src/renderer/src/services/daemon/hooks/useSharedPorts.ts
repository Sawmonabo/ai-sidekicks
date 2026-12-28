import { useCallback, useSyncExternalStore } from "react";
import { subscribeDaemonStatus } from "../status.js";
import type {
  PreviewSharedPort,
  PreviewPortShareListFrame,
} from "@ai-sidekicks/contracts/preview/port";
import { PORT_SHARE_STREAM } from "#shared/daemon/streams.js";
import type { FrameRefusal } from "../latest-frame.js";
import { localServerPort } from "#renderer/lib/text/printed-address.js";
import { useSharedFeedsState } from "#renderer/store/hooks/useSharedFeedsState.js";
import { SharedFeeds } from "#renderer/store/shared-feed.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openPortTab } from "../../web/bridge/port.js";
import { BridgeFeeds, currentListFeed } from "../bridge-feeds.js";

type PortReading =
  | {
      readonly status: "served";
      readonly value: PreviewPortShareListFrame;
      readonly isCurrent: () => boolean;
    }
  | FrameRefusal;

const lists = new SharedFeeds<PortReading, PortReading | undefined>({
  initial: undefined,
  open: () => (_, reading) => reading,
});
const feeds = new BridgeFeeds((bridge: PlatformBridge) =>
  currentListFeed<PortReading>(
    bridge,
    PORT_SHARE_STREAM,
    lists,
    (payload, isCurrent) => ({
      status: "served",
      value: payload as PreviewPortShareListFrame,
      isCurrent,
    }),
    (refusal, retryStanding) => ({ status: "refused", refusal, retryStanding }),
  ),
);

/** Devices and Preview share one subscription per selected computer. A port number
 * can be shared again or rebound to another listener after the action is drawn. */
export function useSharedPorts(
  bridge: PlatformBridge,
  enabled = true,
): {
  readonly reply: PortReading | undefined;
  readonly retry: (() => void) | undefined;
  readonly opener: (
    entry: PreviewSharedPort,
    destination?: URL,
  ) => (() => Promise<void>) | undefined;
  readonly hasWebPortZone: boolean;
} {
  // A web relay can be replaced while its direct channel and list remain current.
  const watch = useCallback(
    (changed: () => void) =>
      bridge.web && enabled ? subscribeDaemonStatus(bridge, changed) : () => undefined,
    [bridge, enabled],
  );
  const portZone = useSyncExternalStore(watch, () => bridge.web?.machine.portZone);
  const feed = feeds.feedFor(bridge);
  const reply = useSharedFeedsState(lists, feed, enabled);
  function opener(entry: PreviewSharedPort, destination?: URL): (() => Promise<void>) | undefined {
    const { remote, web, desktop } = bridge;
    if (!remote || reply?.status !== "served" || !enabled) return undefined;
    const { port, localPort, addedAt } = entry;
    if (destination && localServerPort(destination) !== port) return undefined;
    const current = (): boolean => {
      const latest = lists.stateOf(feed);
      return (
        !remote.view.aborted &&
        reply.isCurrent() &&
        latest?.status === "served" &&
        latest.isCurrent() &&
        latest.value.ports.some(
          (row) => row.port === port && row.addedAt === addedAt && row.localPort === localPort,
        )
      );
    };
    if (remote.view.aborted || !reply.isCurrent()) return undefined;
    if (web) {
      if (!portZone) return undefined;
      return async () => {
        if (!current()) throw new Error("The shared port is no longer available.");
        // Closing a Preview menu may release the last visible reader before
        // the ticket is issued. Keep observing unshare until navigation.
        const release = lists.watch(feed, () => undefined);
        try {
          await openPortTab(web.machine, port, destination, remote.view, current);
        } finally {
          release();
        }
      };
    }
    if (!desktop || localPort === undefined) return undefined;
    return async () => {
      if (!current()) throw new Error("The shared port is no longer available.");
      const url = destination ? new URL(destination.href) : new URL("http://localhost");
      url.hostname = "localhost";
      url.port = String(localPort);
      await bridge.native.openExternal(url.href);
    };
  }
  const retry =
    reply?.status === "refused" && reply.retryStanding === "spent"
      ? () => lists.reread(feed)
      : undefined;
  return { reply, retry, opener, hasWebPortZone: !!portZone };
}
