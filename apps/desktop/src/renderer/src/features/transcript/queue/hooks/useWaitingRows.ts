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

import { useReorderDrag } from "#renderer/hooks/useReorderDrag.js";
import type { Clock } from "#renderer/lib/clock.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { drawsWaitingRow, isHandOffSeed, waitingRowNounOf } from "../item-words.js";
import { reorderedQueueItemIds, type QueueMoveAnchor } from "../order.js";
import type { WaitingRow } from "../placement.js";
import type { QueueFeed } from "../reading.js";
import type { WaitingRowAct, WaitingRowRefusal, WaitingRows } from "../waiting-rows.js";
import { useAnnounceSendFailures } from "./useAnnounceSendFailures.js";

/** What `useWaitingRows` reads: the session, its queue reading and the rows the feed placed. */
export interface WaitingRowsInput {
  readonly sessionStore: SessionStore;
  readonly queue: QueueFeed;
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  readonly hasActiveTurn: boolean;
  readonly handBackLabels: ReadonlyMap<string, string>;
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
        .filter(([, { item }]) => item?.state === "queued" && !isHandOffSeed(item))
        .map(([rowKey]) => rowKey),
    [waitingRowByKey],
  );
  const { items, actOnItem, reorderItems } = queue;
  const move = useCallback(
    async (rowKey: string, anchorKey: string, side: keyof QueueMoveAnchor): Promise<boolean> => {
      const moved = waitingRowByKey.get(rowKey);
      const movedItem = moved?.item;
      const movedItemId = moved?.queueItemId;
      const anchorItemId = waitingRowByKey.get(anchorKey)?.queueItemId;
      if (
        isServiceUnreachable ||
        movedItem === undefined ||
        !drawsWaitingRow(movedItem) ||
        movedItemId === undefined ||
        anchorItemId === undefined
      ) {
        return false;
      }
      // A drag can already hold the pointer when another view starts acting on this item.
      // A skipped move must settle the drag just like a refused reorder.
      let reordered = false;
      await actOnItem(movedItemId, async () => {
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
          return;
        }
        setLastMove({
          rowKey,
          sentence:
            `Moved ${waitingRowNounOf(movedItem)} to position ` +
            `${String(order.indexOf(movedItemId) + 1)} of ${String(order.length)}.`,
        });
        reordered = true;
      });
      return reordered;
    },
    [waitingRowByKey, items, actOnItem, reorderItems, isServiceUnreachable],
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
  // Going offline retires a refused press, leaving any stored delivery reason on its row.
  useEffect(() => {
    if (isServiceUnreachable) {
      latestPress.current += 1;
      setRefusal(undefined);
    }
  }, [isServiceUnreachable]);
  useAnnounceSendFailures(sessionStore, queue, input.handBackLabels);

  return useMemo<WaitingRows>(
    () => ({
      sessionStore,
      waitingRowByKey,
      queue,
      composerRequests,
      editingRowKey: edit?.rowKey,
      hasActiveTurn,
      isServiceUnreachable,
      drag,
      movableKeys,
      moveRow,
      refusal,
      runAct,
      lastMove,
    }),
    [
      sessionStore,
      waitingRowByKey,
      queue,
      composerRequests,
      edit,
      hasActiveTurn,
      isServiceUnreachable,
      drag,
      movableKeys,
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
