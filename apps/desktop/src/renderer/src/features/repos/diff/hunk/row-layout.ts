// Store maximal runs, so a whole-file replacement takes one span and a visible
// split row can be paired without rebuilding or retaining its neighbors.

import type { HunkRange } from "./lines.js";
import type { DiffLine, DiffLineKind, DiffSide, DiffViewMode } from "../line.js";

/** Which of a hunk body's lines one row addresses. The pairing, without the row. */
export interface HunkBodyRow {
  readonly lineIndex: number;
  readonly piece?: number;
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

/** A line with extra pieces is the only break in a visible interval's row arithmetic. */
export interface ExtraSpan {
  readonly startRowIndex: number;
  readonly logical: number;
  readonly prior: number;
  readonly extra: number;
}

/** Cache immutable run boundaries through a resize, a fold and a neighboring edit. */
export class HunkLayouts {
  readonly #held = new WeakMap<Body, HunkBodyLayout>();
  readonly #split = new WeakMap<object, Continuations>();
  readonly #unified = new WeakMap<object, Continuations>();

  public for(lines: Body, mode: DiffViewMode): HunkBodyLayout {
    if (mode === "unified") return buildHunkBodyLayout(lines, mode);
    let paired = this.#held.get(lines);
    if (!paired) {
      paired = buildHunkBodyLayout(lines, mode);
      this.#held.set(lines, paired);
    }
    return paired;
  }

  /** Numeric offsets stay proportional to oversized source lines. */
  public extras(pages: PagedBody, mode: DiffViewMode): Continuations | undefined {
    if (pages.replacement) return pages.replacement[mode];
    if (!pages.geometry.continuations) return;
    const cache = mode === "split" ? this.#split : this.#unified;
    let held = cache.get(pages.geometry);
    if (!held) {
      held = continuedRows(pages, this, mode);
      cache.set(pages.geometry, held);
    }
    return held;
  }

  /** A line maps to either its unified index or its paired row. */
  public offset(lines: Body, mode: DiffViewMode, signedLine: number): number | undefined {
    const paired = this.for(lines, "split");
    if (paired.kind !== "paired") return;
    const runs = signedLine < 0 ? paired.base : paired.head;
    const number = Math.abs(signedLine);
    const run = preceding(runs, number, "number");
    if (!run || number >= run.number + run.length) return;
    const local =
      run.mixed && "mixed" in lines
        ? lines.offset(run.lineIndex, mode, signedLine)
        : number - run.number;
    return (mode === "split" ? run.row : run.lineIndex) + local;
  }
}

/** Ordered exceptions to one row per logical line, built as layout pages arrive. */
export class Continuations {
  readonly #rows: number[] = [];
  readonly #prior = [0];

  public get total(): number {
    return this.#prior.at(-1) ?? 0;
  }

  public append(row: number, parts: number): void {
    if (parts < 2) return;
    if (this.#rows.at(-1) === row) {
      // A split pair adds only the longer side's continuations.
      this.#prior[this.#rows.length] = Math.max(this.total, (this.#prior.at(-2) ?? 0) + parts - 1);
    } else {
      this.#rows.push(row);
      this.#prior.push(this.total + parts - 1);
    }
  }

  public at(offset: number, logical = false): ExtraSpan | undefined {
    let low = 0,
      high = this.#rows.length;
    while (low < high) {
      const index = Math.floor((low + high) / 2);
      if ((this.#rows[index] ?? 0) + (logical ? 0 : (this.#prior[index] ?? 0)) <= offset)
        low = index + 1;
      else high = index;
    }
    if (!low) return;
    return this.entry(low - 1);
  }

  public entry(index: number): ExtraSpan | undefined {
    const first = this.#rows[index];
    if (first === undefined) return;
    const prior = this.#prior[index] ?? 0;
    return {
      logical: first,
      startRowIndex: first + prior,
      prior,
      extra: (this.#prior[index + 1] ?? 0) - prior,
    };
  }
}

/** Flatten a hunk into maximal context, insertion and positional replacement runs. */
export function buildHunkBodyLayout(lines: Body, viewMode: DiffViewMode): HunkBodyLayout {
  if (viewMode === "unified") return { kind: "identity", rowCount: lines.length };
  const runs: RowRun[] = [];
  const base: NumberedRun[] = [];
  const head: NumberedRun[] = [];
  let row = 0;
  function numbered(side: DiffSide, lineIndex: number, length: number): void {
    if (!length) return;
    const line = lineAt(lines, lineIndex);
    const number = side === "base" ? line?.baseLineNumber : line?.headLineNumber;
    if (number !== undefined)
      (side === "base" ? base : head).push({ number, length, lineIndex, row });
  }
  walkHunkRuns(lines, {
    onLoneRun: (start, length) => {
      const mixed = "mixed" in lines && lines.mixed(start);
      if (mixed) {
        base.push({
          number: mixed.oldStart,
          length: mixed.oldLines,
          lineIndex: start,
          row,
          mixed: true,
        });
        head.push({
          number: mixed.newStart,
          length: mixed.newLines,
          lineIndex: start,
          row,
          mixed: true,
        });
        runs.push({ row, start });
        row += mixed.split;
        return;
      }
      const end = start + length - 1;
      numbered("base", start, length);
      numbered("head", start, length);
      runs.push({
        row,
        start,
        ...(lineAt(lines, end)?.noNewlineAtEnd && {
          ending: {
            row: row + length - 1,
            side: lineAt(lines, end)?.kind === "context" ? "both" : "head",
          },
        }),
      });
      row += length;
    },
    onReplacedRun: (run) => {
      const { firstDeleteIndex, firstInsertIndex, deleteCount, insertCount } = run;
      numbered("base", firstDeleteIndex, deleteCount);
      numbered("head", firstInsertIndex, insertCount);
      const oldEnd = lineAt(lines, firstDeleteIndex + deleteCount - 1)?.noNewlineAtEnd;
      const newEnd =
        insertCount > 0 && lineAt(lines, firstInsertIndex + insertCount - 1)?.noNewlineAtEnd;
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

// Row layout needs coordinates only. A page reader resolves text separately.
interface PagedBody {
  readonly length: number;
  readonly geometry: {
    readonly continuations: number;
    pieces(apply: (index: number, count: number) => void): void;
  };
  readonly replacement: Readonly<Record<DiffViewMode, Continuations>> | undefined;
  position(index: number): DiffLine | undefined;
  mixed(
    index: number,
  ): (HunkRange & { readonly lines: number; readonly split: number }) | undefined;
  end(index: number, kind: DiffLineKind): number;
  offset(first: number, mode: DiffViewMode, signedLine: number): number;
}

type Body = readonly DiffLine[] | PagedBody;

function continuedRows(pages: PagedBody, layouts: HunkLayouts, mode: DiffViewMode): Continuations {
  const result = new Continuations();
  const rows: { row: number; parts: number }[] = [];
  pages.geometry.pieces((index, parts) => {
    const line = pages.position(index);
    const signed = line?.headLineNumber ?? -(line?.baseLineNumber ?? 0);
    const row = layouts.offset(pages, mode, signed);
    if (row !== undefined && parts > 1) rows.push({ row, parts });
  });
  rows.sort((left, right) => left.row - right.row);
  for (const { row, parts } of rows) result.append(row, parts);
  return result;
}

interface NumberedRun {
  readonly mixed?: boolean;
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

function lineAt(lines: Body, index: number): DiffLine | undefined {
  return "position" in lines ? lines.position(index) : lines[index];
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
  lines: Body,
  visit: {
    readonly onLoneRun: (lineIndex: number, length: number) => void;
    readonly onReplacedRun: (run: ReplacedRun) => void;
  },
): void {
  let cursor = 0;
  while (cursor < lines.length) {
    const mixed = "mixed" in lines && lines.mixed(cursor);
    if (mixed) {
      visit.onLoneRun(cursor, mixed.lines);
      cursor += mixed.lines;
      continue;
    }
    const kind = lineAt(lines, cursor)?.kind;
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
function runEndFrom(lines: Body, start: number, kind: DiffLineKind): number {
  if ("position" in lines) return lines.end(start, kind);
  let cursor = start;
  while (lineAt(lines, cursor)?.kind === kind) {
    cursor += 1;
  }
  return cursor;
}
