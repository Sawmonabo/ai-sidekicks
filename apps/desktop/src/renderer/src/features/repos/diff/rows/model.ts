// What a diff's rows are, and how much of a gap has been revealed: the vocabulary that
// `flat-index.ts` computes over. `DiffRowView.tsx` renders a row and the pane holds an
// expansion in state. Each gap contains the disjoint intervals that have been revealed.

import { wideHashOf } from "#renderer/lib/text/hash.js";
import type { ContextStart } from "../line.js";
import type { DiffFile } from "../model.js";
import type { HunkBodyRow } from "../hunk/row-layout.js";

// The row kinds are the `DiffRow` union's discriminant. `gap` is a row, not an affordance
// drawn between rows: it occupies height and takes focus, so the row count must know it.

/** A file's own header row. */
export interface DiffFileHeaderRow {
  readonly kind: "file-header";
  readonly fileIndex: number;
}

/** The line under a file's header saying why its contents are not drawn, in place of its lines. */
export interface DiffUnshownReasonRow {
  readonly kind: "unshown-reason";
  readonly words?: string;
  readonly fileIndex: number;
}

/** The collapsed context above a hunk, with what is still hidden. */
export interface DiffGapRow {
  readonly kind: "gap";
  readonly fileIndex: number;
  readonly hunkIndex: number;
  /** Offset from the start of the original range, before any reveals. */
  readonly start: number;
  /** Lines this gap still hides. Never zero: a gap with nothing left is not drawn. */
  readonly hiddenLineCount: number;
  readonly key: string;
  readonly edge: "top" | "middle" | "foot";
}

/** An exposed unchanged line. Its page is held only while a row in it is on screen. */
export interface DiffContextRow extends ContextStart {
  readonly kind: "context";
  readonly piece: number;
  readonly fileIndex: number;
  readonly hunkIndex: number;
  readonly first: number;
  readonly count: number;
}

/** A quiet separator between changes for which the source holds no hidden text. */
export interface DiffHunkHeaderRow {
  readonly kind: "hunk-header";
  readonly fileIndex: number;
  readonly hunkIndex: number;
}

/**
 * One line of content. `source` says which sequence `lineIndex` addresses: a revealed gap
 * line comes from the hunk's `precedingContext`, a body line from its `lines`.
 *
 * A split row may address two lines. A unified patch spells a modified line as a deletion
 * followed by an insertion, so `lineIndex` names the deletion (base side) and
 * `pairedLineIndex` the insertion (head side). Every other row names one line, and its side
 * follows from that line's kind: a deletion is base, an insertion head, context both.
 */
export interface DiffLineRow extends HunkBodyRow {
  readonly kind: "line";
  readonly fileIndex: number;
  readonly hunkIndex: number;
  readonly source: "preceding-context" | "hunk-body";
}

/** One addressable row of a rendered diff. Narrow on `kind`. */
export type DiffRow =
  | DiffFileHeaderRow
  | DiffUnshownReasonRow
  | DiffGapRow
  | DiffContextRow
  | { readonly kind: "probe"; readonly fileIndex: number }
  | DiffHunkHeaderRow
  | DiffLineRow;

/** Only locations outlive the text window. Most lines occupy exactly one row. */
export interface GapSize {
  readonly total: number;
  readonly unavailable?: string;
  readonly pieces: ReadonlyMap<number, number>;
}

/** Half-open interval in the original gap, independent of virtual row numbers. */
export interface GapInterval {
  readonly start: number;
  readonly end: number;
}

/** Distant jumps can leave unchanged lines hidden on both sides of the target. */
export type DiffGapExpansion = ReadonlyMap<string, readonly GapInterval[]>;

/** Consecutive presses grow a single interval. Touching edges meet exactly once. */
export function mergeIntervals(intervals: readonly GapInterval[]): readonly GapInterval[] {
  const merged: GapInterval[] = [];
  for (const interval of [...intervals].sort((left, right) => left.start - right.start)) {
    if (interval.end <= interval.start) continue;
    const last = merged.at(-1);
    if (!last || interval.start > last.end) merged.push(interval);
    else if (interval.end > last.end)
      merged[merged.length - 1] = { start: last.start, end: interval.end };
  }
  return merged;
}

/** Identify a gap by the file and range that supplied its coordinates, independent of ordering. */
export function diffGapKey(file: DiffFile, hunkIndex: number): string {
  const hunk = file.hunks[hunkIndex];
  return wideHashOf([
    file.path,
    file.oldBlobId ?? "",
    file.gap?.blobId ?? file.newBlobId ?? "",
    hunk?.header ?? "foot",
    String(hunk?.gap?.count ?? hunk?.precedingContext.length ?? 0),
    String(hunk?.gap?.head ?? file.tail?.head ?? hunkIndex),
  ]);
}

/** Reveal a screen at the requested edge, or around a specific line.
 * A direct jump never materializes the rows between here and its destination. */
export function expandGap(
  expansion: DiffGapExpansion,
  gap: Pick<DiffGapRow, "key" | "start" | "hiddenLineCount">,
  direction: "up" | "down" | number,
  step: number,
): DiffGapExpansion {
  const length = Math.min(gap.hiddenLineCount, step);
  if (length <= 0) return expansion;
  const latest = gap.start + gap.hiddenLineCount - length;
  const start =
    direction === "up"
      ? latest
      : direction === "down"
        ? gap.start
        : Math.max(gap.start, Math.min(latest, direction - Math.floor(length / 2)));
  const visible = expansion.get(gap.key) ?? [];
  return new Map(expansion).set(
    gap.key,
    mergeIntervals([...visible, { start, end: start + length }]),
  );
}
