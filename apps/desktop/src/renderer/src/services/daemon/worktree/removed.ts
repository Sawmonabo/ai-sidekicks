import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import { RealClock } from "#renderer/lib/clock.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

type KeptCopies = PushDrivenReadState<readonly RemovedWorktree[]>;

/** Swept transcript rows and Runtime share one list. A retained pane keeps the last rows. */
export const removedWorktreesFor: typeof openList = new BridgeFeeds(openList).feedFor;

function openList(bridge: PlatformBridge): {
  readonly feed: SharedFeed<KeptCopies, KeptCopies>;
  readonly refresh: () => void;
  readonly show: () => () => void;
} {
  let reader: PushDrivenRead<readonly RemovedWorktree[]> | undefined;
  let visible = 0;
  const feed = new SharedFeed<KeptCopies, KeptCopies>(
    (receive) => {
      const read = new PushDrivenRead<readonly RemovedWorktree[]>({
        origin: "removed-worktrees",
        clock: new RealClock(),
        read: async (signal) =>
          unwrapDaemonReply(await callDaemon(bridge, "worktree.removed.list", {}, { signal }))
            .removedWorktrees,
        subscribe: (refresh) => bridge.transportReconnect.subscribe(refresh),
        // A discard answers before its one background size read has necessarily finished.
        isPartlyFailed: (trees) => trees.some((tree) => tree.sizeBytes === null),
        shouldRetryFailedReads: true,
      });
      reader = read;
      const release = read.onChange(() => receive(read.state));
      if (visible > 0) read.start();
      else read.setPaused(true);
      return () => {
        release();
        read.dispose();
        reader = undefined;
      };
    },
    { initial: { kind: "not-loaded" }, open: () => (_previous, state) => state },
  );
  function show(): () => void {
    // A hidden Runtime page must not suspend the transcript's copy of the same reading.
    visible += 1;
    if (visible === 1) {
      reader?.setPaused(false);
      reader?.start();
    }
    return () => {
      visible -= 1;
      if (visible === 0) reader?.setPaused(true);
    };
  }
  return { feed, show, refresh: () => reader?.refresh("user-request") };
}
