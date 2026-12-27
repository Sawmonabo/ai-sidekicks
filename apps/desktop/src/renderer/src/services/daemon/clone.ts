import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProjectCloneStatus } from "@ai-sidekicks/contracts/repo/clone";
import { PROJECT_CLONE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock } from "#renderer/lib/clock.js";
import { LatestFeed } from "#renderer/store/shared-feed.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openLatestFrame, type FrameReply } from "./latest-frame.js";
import { BridgeFeeds } from "./bridge-feeds.js";

/** The current clone result or the state of its failed observation. */
export type CloneReading = FrameReply<ProjectCloneStatus>;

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
  const release = feed.follow(receive);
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

const cloneFeeds = new BridgeFeeds(() => new Map<ProjectId, LatestFeed<CloneReading>>());

function openFeed(bridge: PlatformBridge, projectId: ProjectId): LatestFeed<CloneReading> {
  const clock = new RealClock();
  return new LatestFeed<CloneReading>((receive) =>
    openLatestFrame(bridge, clock, PROJECT_CLONE_STREAM, { projectId }, receive),
  );
}
