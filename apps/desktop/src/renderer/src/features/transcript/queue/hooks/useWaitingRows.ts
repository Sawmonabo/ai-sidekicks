// What the feed hands its waiting rows: the acts on them, the drag and keys that move one within
// the stack, and the edit the draft holds. A move sends the queue's whole new order and the rows
// move when the reading reports it; a refused move puts the rows back. A refused act stands under
// the row it was pressed on until the next press, and one whose item has already left the queue
// says nothing, since the row catches up. A message the service hands back after taking it goes
// back to the draft, its line said as it arrives.

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import {
  AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE,
  type AgentQueueItemChangeRefusedReason,
} from "@ai-sidekicks/contracts/run/queue";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";

import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useReorderDrag } from "#renderer/hooks/useReorderDrag.js";
import type { Clock } from "#renderer/lib/clock.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectTranscript } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { drawsWaitingRow, waitingRowNounOf } from "../item-words.js";
import { reorderedQueueItemIds, type QueueMoveAnchor } from "../order.js";
import { HANDED_BACK_LABEL, handedBackItemIdOf, type WaitingRow } from "../placement.js";
import type { QueueFeed } from "../reading.js";
import type { WaitingRowAct, WaitingRowRefusal, WaitingRows } from "../waiting-rows.js";
import { useAnnounceSendFailures } from "./useAnnounceSendFailures.js";

/** What `useWaitingRows` reads: the session, its queue reading and the rows the feed placed. */
export interface WaitingRowsInput {
  readonly sessionStore: SessionStore;
  readonly queue: QueueFeed;
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  readonly hasActiveTurn: boolean;
  readonly isServiceUnreachable: boolean;
  readonly clock: Clock;
}

/** The waiting rows' context value for one feed, with the drag that moves them. */
export function useWaitingRows(input: WaitingRowsInput): WaitingRows {
  const { sessionStore, queue, waitingRowByKey, hasActiveTurn, isServiceUnreachable, clock } =
    input;
  const { composerRequests } = sessionStore;
  const edit = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const [refusal, setRefusal] = useState<WaitingRowRefusal | undefined>(undefined);
  // Counts the presses, so a slow act's refusal landing after a newer press says nothing.
  const latestPress = useRef(0);
  const [lastMove, setLastMove] = useState<WaitingRows["lastMove"]>(undefined);
  // Only a row still waiting moves; a failed or unanswered one keeps its place.
  const movableKeys = useMemo(
    () =>
      [...waitingRowByKey]
        .filter(([, waitingRow]) => waitingRow.item?.state === "queued")
        .map(([rowKey]) => rowKey),
    [waitingRowByKey],
  );
  const { items, reorderItems } = queue;
  const move = useCallback(
    async (rowKey: string, anchorKey: string, side: keyof QueueMoveAnchor): Promise<boolean> => {
      const moved = waitingRowByKey.get(rowKey);
      const movedItem = moved?.item;
      const movedItemId = moved?.queueItemId;
      const anchorItemId = waitingRowByKey.get(anchorKey)?.queueItemId;
      if (
        movedItem === undefined ||
        !drawsWaitingRow(movedItem) ||
        movedItemId === undefined ||
        anchorItemId === undefined
      ) {
        return false;
      }
      latestPress.current += 1;
      const press = latestPress.current;
      setRefusal(undefined);
      const anchor: QueueMoveAnchor =
        side === "before" ? { before: anchorItemId } : { after: anchorItemId };
      const order = reorderedQueueItemIds(items, movedItemId, anchor);
      try {
        await reorderItems(order);
      } catch (rejection) {
        if (press === latestPress.current) {
          setRefusal(refusedAct(rowKey, "Move", QUEUE_REORDER_ORIGIN, rejection));
        }
        return false;
      }
      setLastMove({
        rowKey,
        sentence:
          `Moved ${waitingRowNounOf(movedItem)} to position ` +
          `${String(order.indexOf(movedItemId) + 1)} of ${String(order.length)}.`,
      });
      return true;
    },
    [waitingRowByKey, items, reorderItems],
  );
  const drag = useReorderDrag(
    "vertical",
    movableKeys,
    (rowKey, toIndex, drawnKeys) => {
      const others = drawnKeys.filter((drawnKey) => drawnKey !== rowKey);
      const before = others[toIndex];
      const after = others.at(-1);
      const moved =
        before !== undefined
          ? move(rowKey, before, "before")
          : after === undefined
            ? Promise.resolve(false)
            : move(rowKey, after, "after");
      // A refused move brings no new order to settle on, so the rows are put back here.
      void moved.then((isMoved) => {
        if (!isMoved) {
          drag.settle();
        }
      });
    },
    clock,
    { isHandleRequired: true },
  );
  const moveRow = useCallback(
    (rowKey: string, step: -1 | 1) => {
      const neighbor = movableKeys[movableKeys.indexOf(rowKey) + step];
      if (neighbor !== undefined) {
        void move(rowKey, neighbor, step < 0 ? "before" : "after");
      }
    },
    [movableKeys, move],
  );
  const runAct = useCallback(
    (rowKey: string, act: WaitingRowAct, origin: string, call: () => Promise<void>) => {
      latestPress.current += 1;
      const press = latestPress.current;
      setRefusal(undefined);
      call().catch((rejection: unknown) => {
        if (press === latestPress.current) {
          setRefusal(refusedAct(rowKey, act, origin, rejection));
        }
      });
    },
    [],
  );
  // Out of reach, a row reads `Queued` alone; a refusal from before is not said again after.
  useEffect(() => {
    if (isServiceUnreachable) {
      latestPress.current += 1;
      setRefusal(undefined);
    }
  }, [isServiceUnreachable]);
  useHandedBackSendsReturned(sessionStore);
  useAnnounceSendFailures(sessionStore, queue);

  return useMemo<WaitingRows>(
    () => ({
      waitingRowByKey,
      queue,
      composerRequests,
      editingRowKey: edit?.rowKey,
      hasActiveTurn,
      isServiceUnreachable,
      drag,
      moveRow,
      refusal,
      runAct,
      lastMove,
    }),
    [
      waitingRowByKey,
      queue,
      composerRequests,
      edit,
      hasActiveTurn,
      isServiceUnreachable,
      drag,
      moveRow,
      refusal,
      runAct,
      lastMove,
    ],
  );
}

/** Names the reorder in a refusal, so a failure says which call failed. */
const QUEUE_REORDER_ORIGIN = "queue-reorder";

/** The reason a change is refused for an item that has already left the queue. */
const ALREADY_TAKEN = "alreadyTaken" satisfies AgentQueueItemChangeRefusedReason;

/**
 * The refusal `rejection` is, under the row it was pressed on and the call's `origin` (with
 * `-failed` added, the code of a refusal that names none), or `undefined` for an item that has
 * already left the queue (taken, replaced by another retry, or canceled), whose row catches up.
 */
function refusedAct(
  rowKey: string,
  act: WaitingRowAct,
  origin: string,
  rejection: unknown,
): WaitingRowRefusal | undefined {
  const refusal = coerceToRefusal(rejection, origin, `${origin}-failed`);
  return refusal.code === AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE && refusal.reason === ALREADY_TAKEN
    ? undefined
    : { rowKey, act, refusal };
}

/**
 * A message the service hands back after taking it, a turn too long for the context window: its
 * words go back to the draft once, when the failure arrives, and its line is said. Failures the log
 * already held when the feed mounted were handed back then, so they hand nothing back again.
 */
function useHandedBackSendsReturned(sessionStore: SessionStore): void {
  const announce = useAnnounce();
  const transcript = useSessionStore(sessionStore, selectTranscript);
  const seen = useRef<Set<string> | undefined>(undefined);
  useEffect(() => {
    const isFirstRead = seen.current === undefined;
    const held = (seen.current ??= new Set<string>());
    for (const event of transcript) {
      const queueItemId = handedBackItemIdOf(event);
      if (queueItemId === undefined || held.has(event.id)) {
        continue;
      }
      held.add(event.id);
      if (!isFirstRead) {
        announce(HANDED_BACK_LABEL, "assertive");
      }
      const message = isFirstRead
        ? undefined
        : transcript.find(
            (candidate) =>
              candidate.kind === USER_MESSAGE_EVENT_TYPE &&
              candidate.payload?.["queueItemId"] === queueItemId,
          );
      const words = message?.payload?.["message"];
      if (typeof words === "string") {
        void sessionStore.composerRequests.returnToDraft({ words });
      }
    }
  }, [transcript, sessionStore, announce]);
}
