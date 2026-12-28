// How wide a diff's line-number gutter is: as many figures as the widest number it shows, and
// never fewer than the gutter's minimum. One rule for Review's two columns and the flow's one.

import { DIFF_GUTTER_MIN_DIGITS } from "../measures.js";
import type { DiffHunk } from "../hunk/bands.js";

/** The figures a gutter whose widest number is `widestLineNumber` is wide. */
export function diffGutterDigitCount(widestLineNumber: number): number {
  return Math.max(DIFF_GUTTER_MIN_DIGITS, String(widestLineNumber).length);
}

/** Both gutters include every line in a hunk, including unloaded groups. */
export function widestHunkLine(hunk: DiffHunk): number {
  if (hunk.batch) return Math.max(hunk.batch.band.oldEnd, hunk.batch.band.newEnd) - 1;
  if (hunk.pages) {
    const { oldStart, newStart, oldLines, newLines } = hunk.pages.range;
    return Math.max(oldStart + oldLines, newStart + newLines) - 1;
  }
  let widest = 0;
  for (const lines of [hunk.precedingContext, hunk.lines]) {
    for (const line of lines)
      widest = Math.max(widest, line.baseLineNumber ?? 0, line.headLineNumber ?? 0);
  }
  return widest;
}
