// Each machine's one subscription to main's `daemon.status` topic. Main is the supervisor, so its
// reading of the link is the authority on whether the background service can be reached: each
// delivery is handed on for the window to keep, and the link's state is reported into the
// transport-reconnect signal, whose returning edge re-opens the streams that ended while the
// service was gone. The topic opens with no service answering, so it never goes through
// `openObservedSubscription`, whose open is evidence about the daemon's wire.

import type { DaemonConnection, MainProcessState } from "#shared/daemon/status-topic.js";
import { DAEMON_STATUS_TOPIC } from "#shared/daemon/status-topic.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { LatestFeed } from "#renderer/store/shared-feed.js";
import { BridgeFeeds, machineSource, type MachineSource } from "./bridge-feeds.js";
import type { TransportReachability } from "../transport/reconnect.js";

/**
 * Hear each state main reports, the current one first, for as long as the window holds it. The
 * transport signal is told before `onReport` runs, so a reader of the report never sees a link
 * the signal has not.
 */
export function subscribeDaemonStatus(
  bridge: MachineSource,
  onReport: (state: MainProcessState) => void,
): Unsubscribe {
  return reports.feedFor(machineSource(bridge)).follow(onReport);
}

const reports = new BridgeFeeds(
  (source: MachineSource) =>
    new LatestFeed<MainProcessState>((publish) =>
      source.daemon.subscribe(DAEMON_STATUS_TOPIC, {}, (state) => {
        const reachability = reachabilityOf(state.connection);
        if (reachability !== undefined) source.transportReconnect.reportService(reachability);
        publish(state);
      }),
    ),
);

/**
 * Wait for a definite status. Connecting at boot must not count as a reconnect.
 */
function reachabilityOf(
  connection: DaemonConnection,
): Exclude<TransportReachability, "unknown"> | undefined {
  switch (connection.kind) {
    case "connected":
      return "reachable";
    case "unreported":
    case "connecting":
    case "starting":
    case "repairing":
      return undefined;
    case "waitingForWork":
    case "transient_disconnect":
    case "unknown":
    case "degraded":
    case "stopped":
      return "unreachable";
  }
}
