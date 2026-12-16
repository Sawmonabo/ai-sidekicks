// The queue's ordering rule: rows stand in their `position` order, lowest first, and a snapshot
// and the live tail that disagree about a row keep the newer reading. Kept apart from the
// subscription so it can be tested with no bridge, session or React.

import { TRANSCRIPT_READ_LIMIT_MAX } from "@ai-sidekicks/contracts/transcript/limits";
import type { QueueItemSummary } from "@ai-sidekicks/contracts/run/queue";

import { compareInstants, parseInstant } from "#renderer/lib/instant.js";

/** Where a moved waiting item lands: just before one item, or just after one. */
export type QueueMoveAnchor =
  | { readonly before: string; readonly after?: undefined }
  | { readonly after: string; readonly before?: undefined };

/** The ordered fold of queue rows; the order rule lives here and nowhere else. */
export class QueueOrder {
  #itemsById = new Map<string, QueueItemSummary>();

  /** What the stream had delivered before this snapshot was requested. */
  public beforeSnapshot(): ReadonlyMap<string, QueueItemSummary> {
    return new Map(this.#itemsById);
  }

  /**
   * Drop missing waiting items, except ones delivered after the snapshot was asked for.
   * A snapshot carries no terminal states, so a recent terminal delivery stays.
   */
  public replaceWithSnapshot(
    items: readonly QueueItemSummary[],
    before: ReadonlyMap<string, QueueItemSummary>,
  ): void {
    const rebuilt = new Map<string, QueueItemSummary>();
    for (const snapshotRow of items) {
      const held = this.#itemsById.get(snapshotRow.id);
      rebuilt.set(
        snapshotRow.id,
        held !== undefined && !isStrictlyNewer(snapshotRow, held) ? held : snapshotRow,
      );
    }
    for (const [itemId, heldRow] of this.#itemsById) {
      if (!rebuilt.has(itemId) && (isTerminal(heldRow) || before.get(itemId) !== heldRow)) {
        rebuilt.set(itemId, heldRow);
      }
    }
    this.#itemsById = rebuilt;
  }

  /**
   * Merge one live change: the row as it now stands, its state and its position. Last writer
   * wins because the stream is the daemon's own ordered sequence; only the snapshot arrives out
   * of order.
   */
  public merge(item: QueueItemSummary): void {
    this.#itemsById.delete(item.id);
    this.#itemsById.set(item.id, item);
  }

  /** The rows by `position`, lowest first; rows that share one keep the order they were folded. */
  public items(): readonly QueueItemSummary[] {
    // Only waiting items belong to the queue. Keep one page of recent settlements for the
    // transcript to match to sends while its own log catches up.
    const settled = [...this.#itemsById.values()].filter(isTerminal);
    for (const item of settled.slice(0, -TRANSCRIPT_READ_LIMIT_MAX)) {
      this.#itemsById.delete(item.id);
    }
    return [...this.#itemsById.values()].sort((first, second) => first.position - second.position);
  }
}

/**
 * The full order of the queue's waiting items once `movedItemId` moves beside `anchor`, as
 * `agent.queueItem.reorder` takes it: every item waiting, of any kind, named once.
 */
export function reorderedQueueItemIds(
  items: readonly QueueItemSummary[],
  movedItemId: string,
  anchor: QueueMoveAnchor,
): readonly string[] {
  const others = items
    .filter((item) => item.state === "queued" && item.id !== movedItemId)
    .sort((first, second) => first.position - second.position)
    .map((item) => item.id as string);
  const anchorIndex = others.indexOf(anchor.before ?? anchor.after);
  const at = anchor.before === undefined ? anchorIndex + 1 : anchorIndex;
  return [...others.slice(0, at), movedItemId, ...others.slice(at)];
}

/**
 * Whether `candidate` is strictly newer than `held`. An unparsable stamp answers `false`, which
 * keeps the held row rather than letting an unreadable stamp overwrite a real reading.
 */
function isStrictlyNewer(candidate: QueueItemSummary, held: QueueItemSummary): boolean {
  const candidateInstant = parseInstant(candidate.updatedAt);
  const heldInstant = parseInstant(held.updatedAt);
  if (candidateInstant.kind === "malformed" || heldInstant.kind === "malformed") {
    return false;
  }
  return compareInstants(candidateInstant, heldInstant, "newest-first") < 0;
}

function isTerminal(item: QueueItemSummary): boolean {
  return item.state !== "queued" && item.state !== "notDelivered";
}
