import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import { RealClock } from "#renderer/lib/clock.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

type KeptCopies = PushDrivenReadState<readonly RemovedWorktree[]>;

/** Swept transcript rows and Runtime share one list, released with its last visible reader. */
export const removedWorktreesFor: typeof openList = new BridgeFeeds(openList).feedFor;

function openList(bridge: PlatformBridge): {
  readonly feed: SharedFeed<KeptCopies, KeptCopies>;
  readonly refresh: () => void;
} {
  let reader: PushDrivenRead<readonly RemovedWorktree[]> | undefined;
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
      read.start();
      return () => {
        release();
        read.dispose();
        reader = undefined;
      };
    },
    { initial: { kind: "not-loaded" }, open: () => (_previous, state) => state },
  );
  return { feed, refresh: () => reader?.refresh("user-request") };
}
