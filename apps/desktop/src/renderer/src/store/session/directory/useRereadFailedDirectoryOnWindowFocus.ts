// The window's return reads a sessions list that could not load again, as a reconnect and a press
// do once the app's own retries are spent; a held list is already live, so it is left as it is.

import { useEffect } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { NO_TRIGGERING_EVENT_KINDS, requestReadOnWindowFocus } from "../../reads/triggers.js";
import { sessionDirectoryFeeds } from "./feeds.js";
import type { SessionDirectoryFeed } from "./state.js";

/**
 * While the caller is mounted, read `feed` again each time the window regains focus and its list
 * stands failed. `clock` times the coalescing of focus returns that come in a burst.
 */
export function useRereadFailedDirectoryOnWindowFocus(
  feed: SessionDirectoryFeed,
  clock: Clock,
): void {
  const ownerWindow = useOwnerWindow();
  useEffect(() => {
    const triggeredReads = new RefreshScheduler({
      clock,
      perform: () => {
        if (sessionDirectoryFeeds.stateOf(feed).status === "failed") {
          sessionDirectoryFeeds.reread(feed);
        }
        return Promise.resolve();
      },
    });
    const detach = requestReadOnWindowFocus(
      {
        triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS,
        requestRead: (reason) => {
          triggeredReads.request(reason);
        },
      },
      ownerWindow,
    );
    return () => {
      detach();
      triggeredReads.dispose();
    };
  }, [feed, clock, ownerWindow]);
}
