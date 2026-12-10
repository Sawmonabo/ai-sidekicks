// The one line a worktree move that did not happen leaves on its row: a refused pick's, set from
// its reply, or a pending move's the service dropped because its tree was removed, set once for
// each drop the session's store reports, with the popover open or closed. The newer stands, and
// whatever clears a refused pick's line clears a dropped move's alike. The drop last said is held
// by the session's store, so a strip mounted again over it says that drop's line no more; a line
// standing at unmount goes with the strip, as a refused pick's does.

import { useCallback, useEffect, useState } from "react";

import type { SessionPendingWorkingFolderChangedPayload } from "@ai-sidekicks/contracts/session/directory";

import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectRemovedTreeMove } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** A pending move the service dropped because the tree it went to was removed. */
export type RemovedTreeMove = NonNullable<
  SessionPendingWorkingFolderChangedPayload["removedTreeMove"]
>;

/**
 * The move line of `sessionStore`'s session and the act that sets it or, given `undefined`, clears
 * it; `lineOfRemovedTreeMove` builds a dropped move's line from what the strip knows of its tree
 * when the drop arrives.
 */
export function useMoveRefusal<Line>(
  sessionStore: SessionStore,
  lineOfRemovedTreeMove: (removedTreeMove: RemovedTreeMove) => Line,
): readonly [Line | undefined, (line: Line | undefined) => void] {
  const removedTreeMove = useSessionStore(sessionStore, selectRemovedTreeMove);
  const lastSaid = sessionStore.heldValues.valueOf(LAST_SAID_REMOVED_TREE_MOVE, () => ({
    removedTreeMove: undefined,
  }));
  // A strip mounted again starts from the drop last said over this store, not from none.
  const [said, setSaid] = useState<SaidMoveRefusal<Line>>(() => ({
    line: undefined,
    saidRemovedTreeMove: lastSaid.removedTreeMove,
  }));
  const setLine = useCallback((line: Line | undefined) => {
    setSaid((current) => ({ ...current, line }));
  }, []);
  // A drop not yet said takes the line once; React draws again at once with it. The drop it took
  // is kept, so a cleared line is not said again while the store still reports it.
  if (removedTreeMove !== undefined && removedTreeMove !== said.saidRemovedTreeMove) {
    setSaid({ line: lineOfRemovedTreeMove(removedTreeMove), saidRemovedTreeMove: removedTreeMove });
  }
  useEffect(() => {
    lastSaid.removedTreeMove = said.saidRemovedTreeMove;
  }, [lastSaid, said.saidRemovedTreeMove]);
  return [said.line, setLine];
}

/** The line standing, and the dropped move whose line was last set. */
interface SaidMoveRefusal<Line> {
  readonly line: Line | undefined;
  readonly saidRemovedTreeMove: RemovedTreeMove | undefined;
}

/** The dropped move whose line a strip over the session last set, held while its store lives. */
const LAST_SAID_REMOVED_TREE_MOVE = new HeldValueKey<{
  removedTreeMove: RemovedTreeMove | undefined;
}>();
