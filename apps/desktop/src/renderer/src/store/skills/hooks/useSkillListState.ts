// The skills read from a feed for as long as the caller is mounted and hands one.

import { useCallback } from "react";

import { useSharedFeedsState } from "../../hooks/useSharedFeedsState.js";
import { skillLists, type SkillListFeed, type SkillListState } from "../list.js";

/** The skills as read, and a way to read them again after a failure. */
export interface SkillListReading {
  readonly state: SkillListState;
  /** Open the feed afresh; the state stays until the fresh list replaces it. */
  readonly readAgain: () => void;
}

/** Keep the shared inventory open while the library or a command list can show it. */
export function useSkillListState(feed: SkillListFeed, canRead = true): SkillListReading {
  const state = useSharedFeedsState(skillLists, feed, canRead);
  const readAgain = useCallback(() => skillLists.reread(feed), [feed]);
  return { state, readAgain };
}
