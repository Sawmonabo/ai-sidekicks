// The values a render of the transcript frame is handed and hands back, plus two pure rules on
// them. Nothing here holds state, so views and the React binding import the row type from here
// without holding the controller, and the rules are tested directly.

import type { Range } from "@tanstack/virtual-core";

import { SCROLL_GEOMETRY_EPSILON_PX } from "#renderer/lib/scroll/geometry/sample.js";
import { type DrawnBandScreenHeights } from "#renderer/lib/scroll/window-side.js";
import { type ReadingAnchorState } from "./reading-anchor.js";
import { type RowKeyProjection } from "./row-measurement-table.js";
import { type WindowRow, type PruneOutcome } from "./window-cap.js";

/**
 * One row, as the viewport addresses it. An alias of the window's row type, so the window and the
 * list agree on what a row is.
 */
export type ViewportRow = WindowRow;

/**
 * The reading state a render draws. `anchorPoint` is omitted: it changes on every scrolled pixel
 * and would notify React sixty times a second.
 */
export type ReadingState = Omit<ReadingAnchorState, "anchorPoint">;

/** Everything a render of the viewport needs, in one stable value. */
export interface ViewportSnapshot {
  readonly rows: readonly ViewportRow[];
  readonly rowKeys: readonly string[];
  /** One distinct key per row, and the repeats projecting them cost. */
  readonly keyProjection: RowKeyProjection;
  readonly reading: ReadingState;
  /** The tail is below the reader or beyond the rows this window holds. */
  readonly hasLaterRows: boolean;
  readonly lastPrune: PruneOutcome | undefined;
  /** The height of the history line above the first row, which the list starts below, in px. */
  readonly headHeightPx: number;
  /**
   * The rows the reader holds, which are drawn wherever the window keeps them, so a render that
   * draws the rows re-runs when the held set changes. The anchor's own array, by identity.
   */
  readonly heldRowKeys: readonly string[];
  /**
   * The function the list's rows are drawn through, by identity: a new one each time the band
   * must be walked again, as when it widens or a row's work lands.
   */
  readonly rangeExtractor: (range: Range) => number[];
  /**
   * How far beyond each edge of the box a window nested in a row draws its items, in screen
   * heights, by identity.
   */
  readonly nestedBandScreenHeights: DrawnBandScreenHeights;
}

/** What the surrounding feed tells the frame each render. */
export interface ViewportConditions {
  readonly rows: readonly ViewportRow[];
  /**
   * Whether a row's state still moves, so the window keeps it. Memoized by the caller: the
   * reconcile keys on its identity.
   */
  readonly isChangingRow: (rowKey: string) => boolean;
}

/** The rows a page inserted above the former head, whose shift the frame undoes. */
export function countInsertedBefore(
  rows: readonly ViewportRow[],
  previousHeadKey: string | undefined,
): number {
  if (previousHeadKey === undefined) {
    return 0;
  }
  const previousHeadIndex = rows.findIndex((row) => row.key === previousHeadKey);
  return previousHeadIndex < 0 ? 0 : previousHeadIndex;
}

/** Whether two key lists differ in length or at either end, which lays the library out anew. */
export function haveDifferentEnds(
  previousKeys: readonly string[],
  nextKeys: readonly string[],
): boolean {
  return (
    previousKeys.length !== nextKeys.length ||
    previousKeys[0] !== nextKeys[0] ||
    previousKeys[previousKeys.length - 1] !== nextKeys[nextKeys.length - 1]
  );
}

/** Whether `nextKeys` holds a row `previousKeys` did not. */
export function haveRowsJoined(
  previousKeys: readonly string[],
  nextKeys: readonly string[],
): boolean {
  const previousKeySet = new Set(previousKeys);
  return nextKeys.some((key) => !previousKeySet.has(key));
}

/**
 * Whether the virtualizer may subtract a measurement's delta from the offset: only when the
 * reader is not following (the library's end anchor already holds a follower on the tail) and the
 * measured row sits entirely above the fold. A visible row grows below the reader's eyes, and
 * compensating for it would drag the viewport every frame of a stream and loop through the
 * anchor's change notification.
 */
export function shouldCompensateForInsertion(
  readingMode: ReadingState["mode"],
  rowEndOffsetPx: number,
  scrollOffsetPx: number,
): boolean {
  // A fractional row end can align with a scroll offset rounded to a device pixel.
  return (
    readingMode !== "following" && rowEndOffsetPx <= scrollOffsetPx + SCROLL_GEOMETRY_EPSILON_PX
  );
}

/**
 * Whether a window nested in a row holds the reader's place for an item of its own that resized
 * above the fold: only when the reader is not following and the row reaches below the fold, where
 * `shouldCompensateForInsertion` holds nothing for the row. Holding both would move a reader twice.
 */
export function shouldHoldPlaceInsideRow(
  readingMode: ReadingState["mode"],
  rowEndOffsetPx: number,
  scrollOffsetPx: number,
): boolean {
  return (
    readingMode !== "following" &&
    !shouldCompensateForInsertion(readingMode, rowEndOffsetPx, scrollOffsetPx)
  );
}
