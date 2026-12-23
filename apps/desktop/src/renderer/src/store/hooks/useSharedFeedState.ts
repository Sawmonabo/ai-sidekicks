// A shared feed's state for as long as the caller is mounted and hands one.

import { useCallback, useSyncExternalStore } from "react";

import type { SharedFeed } from "../shared-feed.js";

/**
 * What `feed` holds while the caller is mounted, or `notOpened` while it hands none, which opens
 * no stream.
 */
export function useSharedFeedState<Frame, State>(
  feed: SharedFeed<Frame, State> | undefined,
  notOpened: State,
): State;
/** Read just the selected value. Its reference must stay stable until the value changes. */
export function useSharedFeedState<Frame, State, Selected>(
  feed: SharedFeed<Frame, State> | undefined,
  notOpened: State,
  select: (state: State) => Selected,
): Selected;
export function useSharedFeedState<Frame, State, Selected>(
  feed: SharedFeed<Frame, State> | undefined,
  notOpened: State,
  select?: (state: State) => Selected,
): State | Selected {
  const watch = useCallback(
    (onChange: () => void) => (feed === undefined ? () => undefined : feed.watch(onChange)),
    [feed],
  );
  const read = useCallback(() => {
    const state = feed?.state ?? notOpened;
    return select ? select(state) : state;
  }, [feed, notOpened, select]);
  return useSyncExternalStore(watch, read, read);
}
