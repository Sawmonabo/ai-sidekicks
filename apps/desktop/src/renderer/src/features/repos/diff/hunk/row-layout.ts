// Store maximal runs, so a whole-file replacement takes one span and a visible
// split row can be paired without rebuilding or retaining its neighbors.

import type { DiffLine, DiffLineKind, DiffSide, DiffViewMode } from "../model.js";

/** Which of a hunk body's lines one row addresses. The pairing, without the row. */
export interface HunkBodyRow {
  readonly lineIndex: number;
  readonly pairedLineIndex?: number;
  /** In split view the two file endings share one note beneath the final affected row. */
  readonly missingNewline?: DiffSide | "both";
}

/** Split rows have irregular offsets. Store only the breaks in the arithmetic sequence. */
export type HunkBodyLayout =
  | { readonly kind: "identity"; readonly rowCount: number }
  | {
      readonly kind: "paired";
      readonly rowCount: number;
      readonly runs: readonly RowRun[];
      readonly base: readonly NumberedRun[];
      readonly head: readonly NumberedRun[];
    };

/** Cache immutable run boundaries through a resize, a fold and a neighboring edit. */
export class HunkLayouts {
  readonly #held = new WeakMap<readonly DiffLine[], HunkBodyLayout>();

  public for(lines: readonly DiffLine[], mode: DiffViewMode): HunkBodyLayout {
    if (mode === "unified") return buildHunkBodyLayout(lines, mode);
    let paired = this.#held.get(lines);
    if (!paired) {
      paired = buildHunkBodyLayout(lines, mode);
      this.#held.set(lines, paired);
    }
    return paired;
  }

  /** A line maps to either its unified index or its paired row. */
  public offset(
    lines: readonly DiffLine[],
    mode: DiffViewMode,
    signedLine: number,
  ): number | undefined {
    const paired = this.for(lines, "split");
    if (paired.kind !== "paired") return;
    const runs = signedLine < 0 ? paired.base : paired.head;
    const number = Math.abs(signedLine);
    const run = preceding(runs, number, "number");
    if (!run || number >= run.number + run.length) return;
    return (mode === "split" ? run.row : run.lineIndex) + number - run.number;
  }
}

/** Flatten a hunk into maximal context, insertion and positional replacement runs. */
export function buildHunkBodyLayout(
  lines: readonly DiffLine[],
  viewMode: DiffViewMode,
): HunkBodyLayout {
  if (viewMode === "unified") return { kind: "identity", rowCount: lines.length };
  const runs: RowRun[] = [];
  const base: NumberedRun[] = [];
  const head: NumberedRun[] = [];
  let row = 0;
  function numbered(side: DiffSide, lineIndex: number, length: number): void {
    if (!length) return;
    const line = lines[lineIndex];
    const number = side === "base" ? line?.baseLineNumber : line?.headLineNumber;
    if (number !== undefined)
      (side === "base" ? base : head).push({ number, length, lineIndex, row });
  }
  walkHunkRuns(lines, {
    onLoneRun: (start, length) => {
      const end = start + length - 1;
      numbered("base", start, length);
      numbered("head", start, length);
      runs.push({
        row,
        start,
        ...(lines[end]?.noNewlineAtEnd && {
          ending: { row: row + length - 1, side: lines[end]?.kind === "context" ? "both" : "head" },
        }),
      });
      row += length;
    },
    onReplacedRun: (run) => {
      const { firstDeleteIndex, firstInsertIndex, deleteCount, insertCount } = run;
      numbered("base", firstDeleteIndex, deleteCount);
      numbered("head", firstInsertIndex, insertCount);
      const oldEnd = lines[firstDeleteIndex + deleteCount - 1]?.noNewlineAtEnd;
      const newEnd = insertCount > 0 && lines[firstInsertIndex + insertCount - 1]?.noNewlineAtEnd;
      runs.push({
        row,
        start: firstDeleteIndex,
        replaced: run,
        ...((oldEnd || newEnd) && {
          ending: {
            row: row + Math.max(oldEnd ? deleteCount : 0, newEnd ? insertCount : 0) - 1,
            side: oldEnd && newEnd ? "both" : oldEnd ? "base" : "head",
          },
        }),
      });
      row += Math.max(deleteCount, insertCount);
    },
  });
  return { kind: "paired", rowCount: row, runs, base, head };
}

/** How many rows one hunk body occupies. */
export function hunkBodyRowCount(layout: HunkBodyLayout): number {
  return layout.rowCount;
}

/** Materialize only the one row a caller needs. */
export function hunkBodyRowAt(layout: HunkBodyLayout, offset: number): HunkBodyRow | undefined {
  if (offset < 0 || offset >= layout.rowCount) return;
  if (layout.kind === "identity") return { lineIndex: offset };
  const run = preceding(layout.runs, offset, "row");
  if (!run) return;
  const at = offset - run.row;
  const pair = run.replaced;
  return {
    lineIndex: pair && at >= pair.deleteCount ? pair.firstInsertIndex + at : run.start + at,
    ...(pair &&
      at < Math.min(pair.deleteCount, pair.insertCount) && {
        pairedLineIndex: pair.firstInsertIndex + at,
      }),
    ...(run.ending?.row === offset && { missingNewline: run.ending.side }),
  };
}

/**
 * Each line's partner in one hunk body, by index: the line it is paired with, or `-1` where it
 * has none. One walk over the hunk, by the positional rule the split flattening applies. The
 * pairing belongs to the hunk body, not the view mode: unified view draws the two rows
 * separately without making them a different pair.
 */
export function hunkLinePartners(lines: readonly DiffLine[]): Int32Array {
  const partners = new Int32Array(lines.length).fill(-1);
  walkHunkRuns(lines, {
    onLoneRun: () => undefined,
    onReplacedRun: (run) => {
      for (let offset = 0; offset < Math.min(run.deleteCount, run.insertCount); offset += 1) {
        partners[run.firstDeleteIndex + offset] = run.firstInsertIndex + offset;
        partners[run.firstInsertIndex + offset] = run.firstDeleteIndex + offset;
      }
    },
  });
  return partners;
}

interface NumberedRun {
  readonly number: number;
  readonly length: number;
  readonly row: number;
  readonly lineIndex: number;
}

interface RowRun {
  readonly row: number;
  readonly start: number;
  readonly replaced?: ReplacedRun;
  readonly ending?: { readonly row: number; readonly side: DiffSide | "both" };
}

function preceding<K extends string, T extends Record<K, number>>(
  runs: readonly T[],
  at: number,
  by: K,
): T | undefined {
  let low = 0;
  let high = runs.length;
  while (low < high) {
    const middle = Math.floor((low + high) / 2);
    const run = runs[middle];
    if (run && run[by] <= at) low = middle + 1;
    else high = middle;
  }
  return runs[low - 1];
}

/** A run of deletions and the run of insertions right after it, which may be empty. */
interface ReplacedRun {
  readonly firstDeleteIndex: number;
  readonly deleteCount: number;
  readonly firstInsertIndex: number;
  readonly insertCount: number;
}

/**
 * Walk a hunk body once, in order: each deletion run with the insertion run that follows it, and
 * every other line on its own. The one home of the pairing rule.
 */
function walkHunkRuns(
  lines: readonly DiffLine[],
  visit: {
    readonly onLoneRun: (lineIndex: number, length: number) => void;
    readonly onReplacedRun: (run: ReplacedRun) => void;
  },
): void {
  let cursor = 0;
  while (cursor < lines.length) {
    const kind = lines[cursor]?.kind;
    if (!kind) break;
    if (kind !== "delete") {
      const end = runEndFrom(lines, cursor, kind);
      visit.onLoneRun(cursor, end - cursor);
      cursor = end;
      continue;
    }
    const firstDeleteIndex = cursor;
    cursor = runEndFrom(lines, cursor, "delete");
    const firstInsertIndex = cursor;
    cursor = runEndFrom(lines, cursor, "insert");
    visit.onReplacedRun({
      firstDeleteIndex,
      deleteCount: firstInsertIndex - firstDeleteIndex,
      firstInsertIndex,
      insertCount: cursor - firstInsertIndex,
    });
  }
}

/** The index one past the last line of the run of `kind` starting at `start`. */
function runEndFrom(lines: readonly DiffLine[], start: number, kind: DiffLineKind): number {
  let cursor = start;
  while (lines[cursor]?.kind === kind) {
    cursor += 1;
  }
  return cursor;
}
