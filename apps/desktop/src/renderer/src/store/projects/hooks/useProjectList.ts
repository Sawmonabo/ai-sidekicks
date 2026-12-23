// The service's projects for as long as the caller is mounted, read from the window's one feed,
// which every view reading the list shares.

import { useSharedFeedsState } from "../../hooks/useSharedFeedsState.js";
import { projectLists, type ProjectListFeed, type ProjectListState } from "../list.js";

/**
 * Follow the window's project list while the caller needs it. A hidden control can release
 * the subscription by passing false for `canRead`.
 */
export function useProjectList(feed: ProjectListFeed, canRead = true): ProjectListState {
  return useSharedFeedsState(projectLists, feed, canRead);
}
