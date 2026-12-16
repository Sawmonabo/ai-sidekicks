// The service's projects, read off `project.subscribe`: the whole list when the stream opens and
// again on each change. A re-open the daemon refuses is handed on as the list being lost, with
// whether the feed still opens it again by itself. A stream that ends is opened again and restates
// the list.

import type { ProjectList } from "@ai-sidekicks/contracts/project";

import { PROJECT_LIST_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { ProjectListFeed } from "#renderer/store/projects/list.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";

/** The project list shared by readers of this bridge. */
export const projectListFeedFor: (bridge: PlatformBridge) => ProjectListFeed = new BridgeFeeds(
  projectListFeedOver,
).feedFor;

function projectListFeedOver(bridge: PlatformBridge): ProjectListFeed {
  const clock = new RealClock();
  // One count for the feed across its opens, so a reader's read-again after the retries are spent
  // does not start them over; only a delivery does.
  const retries = new ReadRetries(clock);
  return (onFrame) =>
    openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: PROJECT_LIST_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock,
      retries,
      open: (deliver, onEnded) =>
        bridge.daemon.subscribe(PROJECT_LIST_STREAM, {}, deliver, onEnded),
      onFrame: (payload) => {
        onFrame({ kind: "list", projects: (payload as ProjectList).projects });
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) {
          // The retries note each refusal before it arrives here, so a refusal has a standing.
          onFrame({ kind: "lost", retryStanding: retries.standing! });
        }
      },
    });
}
