import { useSyncExternalStore } from "react";
import { visibleBadges } from "../badge.js";

/** Follow the badge drawn in this window without another read of the agent tree. */
export function useSidekicksBadgeVisible(owner: Document, sessionId: string | undefined): boolean {
  return useSyncExternalStore(
    visibleBadges.subscribe,
    () => sessionId !== undefined && visibleBadges.isVisible(owner, sessionId),
  );
}
