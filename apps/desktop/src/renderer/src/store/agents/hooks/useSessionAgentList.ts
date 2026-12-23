// One session's agents for as long as the caller is mounted, read from the list every view of
// that session shares.

import { useCallback, useSyncExternalStore } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import {
  sessionAgentLists,
  type SessionAgentListFeed,
  type SessionAgentListState,
} from "../list.js";

/**
 * Read `sessionId`'s agents off `feed`: `reading` until the list arrives, then the list as each
 * agent leaves it. The subscription waits for both the feed and the session.
 */
export function useSessionAgentList(
  feed: SessionAgentListFeed | undefined,
  sessionId: SessionId | undefined,
): SessionAgentListState {
  const watch = useCallback(
    (onChange: () => void) =>
      feed === undefined || sessionId === undefined
        ? () => undefined
        : sessionAgentLists.watch(feed, sessionId, onChange),
    [feed, sessionId],
  );
  const read = useCallback(
    () =>
      feed === undefined || sessionId === undefined
        ? NOT_OPENED
        : sessionAgentLists.stateOf(feed, sessionId),
    [feed, sessionId],
  );
  return useSyncExternalStore(watch, read, read);
}

/** What is read while no feed is open. */
const NOT_OPENED: SessionAgentListState = { status: "reading" };
