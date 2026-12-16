import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProjectCloneStatus } from "@ai-sidekicks/contracts/repo/clone";
import { PROJECT_CLONE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import type { DaemonReply } from "./reply.js";

/**
 * Watch one clone through completion or failure. Joining an open stream delivers its latest
 * reading immediately, so a send that starts after attachment never waits for another update.
 */
export function watchProjectClone(
  bridge: PlatformBridge,
  projectId: ProjectId,
  receive: (status: CloneReading) => void,
): Unsubscribe {
  const feeds = cloneFeeds.feedFor(bridge);
  const feed = feeds.get(projectId) ?? openFeed(bridge, projectId);
  feeds.set(projectId, feed);
  const current = feed.state;
  const release = feed.watch(() => {
    receive(feed.state!);
  });
  if (current !== undefined) {
    receive(current);
  }
  return () => {
    release();
    if (!feed.hasReaders && feeds.get(projectId) === feed) {
      feeds.delete(projectId);
    }
  };
}
/** Reopen a refused stream for every reader waiting on this project. */
export function rereadProjectClone(bridge: PlatformBridge, projectId: ProjectId): void {
  cloneFeeds.feedFor(bridge).get(projectId)?.reread();
}

type CloneReading = DaemonReply<ProjectCloneStatus>;

type CloneFeed = SharedFeed<CloneReading, CloneReading | undefined>;

const cloneFeeds = new BridgeFeeds(() => new Map<ProjectId, CloneFeed>());

function openFeed(bridge: PlatformBridge, projectId: ProjectId): CloneFeed {
  const clock = new RealClock();
  return new SharedFeed<CloneReading, CloneReading | undefined>(
    (receive) =>
      openReopeningSubscription<ProjectCloneStatus>({
        signal: bridge.transportReconnect,
        subject: PROJECT_CLONE_STREAM,
        firstOpenFailure: "refuseAndRetry",
        clock,
        retries: new ReadRetries(clock),
        open: (deliver, onEnded) =>
          bridge.daemon.subscribe(PROJECT_CLONE_STREAM, { projectId }, deliver, onEnded),
        onFrame: (value) => {
          receive({ status: "served", value });
        },
        onReopenRefusal: (refusal) => {
          if (refusal !== undefined) {
            receive({ status: "refused", refusal });
          }
        },
      }),
    { initial: undefined, open: () => (_previous, reading) => reading },
  );
}
