// The words a diff row is drawn with beside its code, and the text the flow's rows copy as. A copy
// of the conversation reads drawn rows as their elements' text, each row a line; a block opened
// whole draws only the rows near the reader, so a copy across the rows it has not drawn reads them
// here, as the same text the rows would copy as drawn.

import { DIFF_VISIBLE_END_ATTRIBUTE } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { diffFileChangeCounts, diffLineText, type DiffFile, type DiffLineKind } from "../model.js";
import type { DiffFlowRows, DiffFlowRowsByFile } from "./flow.js";

/** The signs shared by both looks. A context line's cell is blank and keeps its width. */
export const DIFF_LINE_SIGNS: Readonly<Record<DiffLineKind, string>> = {
  context: "",
  insert: "+",
  delete: "−",
};

/** Announced text per line kind, so the sign is not the only carrier. */
export const DIFF_LINE_KIND_LABELS: Readonly<Record<DiffLineKind, string>> = {
  context: "unchanged",
  insert: "added",
  delete: "removed",
};

/**
 * A patch's missing-terminator notice below the line. On a newline-only change this is
 * the only thing that tells the two lines apart.
 */
export const DIFF_NO_NEWLINE_AT_END_LABEL = "No newline at end of file";

/**
 * Three middle dots, the skipped-lines mark: a midline ellipsis drawn in the app's own face, which
 * has no midline ellipsis of its own. Set in sans, three of them span what one midline ellipsis
 * does.
 */
export const DIFF_SKIPPED_LINES_MARK = "···";

/** What a screen reader hears for the flow's separator where a file's lines are skipped. */
export const DIFF_SKIPPED_LINES_LABEL = "Lines skipped";

/** Signed, formatted line counts beside a file's name. */
export interface DiffFileCountLabels {
  readonly insertions: string;
  readonly deletions: string;
}

/** Keep a real one-sided change intact, but omit the empty pair on a file without lines. */
export function diffFileCountLabels(file: DiffFile): DiffFileCountLabels | undefined {
  if (file.binary) return undefined;
  const counts = diffFileChangeCounts(file);
  if (!file.hunks.length && !counts.insertions && !counts.deletions) return undefined;
  return {
    insertions: `+${formatCount(counts.insertions)}`,
    deletions: `−${formatCount(counts.deletions)}`,
  };
}

/** The flow counts only lines of the supplied patch, both when drawn and when copied. */
export function flowFileCounts(file: DiffFile): DiffFileCountLabels | undefined {
  return file.hunks.length ? diffFileCountLabels(file) : undefined;
}

/** Copy the undrawn rows as preformatted lines, including empty lines and indentation. */
export function diffFlowRowsText(
  flowRows: DiffFlowRows,
  firstIndex: number,
  endIndex: number,
): string {
  return Array.from(flowLines(flowRows, firstIndex, endIndex)).join("\n");
}

/** The displayed prefix of a measured card. For files opened whole, read their original
 * rows lazily instead of mounting all their steps inside the measuring frame. */
export function* diffFlowCardText(
  card: HTMLElement,
  blocks: DiffFlowRowsByFile,
  count: number,
  opened: ReadonlySet<number>,
  signal: AbortSignal,
): Generator<string> {
  const boxes = card.querySelectorAll(":scope > .meridian-diff-block");
  let needsBreak = false;
  for (let index = 0; index < count; index += 1) {
    const box = boxes[index];
    if (!box) throw new Error("A copied file has no measurement.");
    const rows = blocks.rowsOf(index);
    const cut = opened.has(index) ? undefined : box;
    const measured = cut?.querySelectorAll(".meridian-diff__row");
    for (const line of flowLines(rows, 0, rows.rows.length, measured)) {
      if (isReadAbandoned(signal)) return;
      if (needsBreak) yield "\n";
      yield line;
      needsBreak = true;
    }
    if (rows.bodyNotes.length) {
      if (needsBreak) yield "\n";
      yield rows.bodyNotes;
      needsBreak = true;
    }
    const unavailable = rows.index.model.files[0]?.patchUnavailable;
    if (unavailable?.reason === "unreadable" && unavailable.rawPatch !== undefined) {
      const raw = cut?.querySelector(".meridian-diff-block__raw");
      if (cut && !raw) throw new Error("A copied patch has no measurement.");
      if (needsBreak) yield "\n";
      yield raw ? visiblePart(raw, raw.textContent) : unavailable.rawPatch;
      needsBreak = true;
    }
  }
}

function* flowLines(
  flowRows: DiffFlowRows,
  firstIndex: number,
  endIndex: number,
  measured?: NodeListOf<Element>,
): Generator<string> {
  for (let rowIndex = firstIndex; rowIndex < endIndex; rowIndex += 1) {
    const element = measured?.[rowIndex];
    if (measured && (!element || element.hasAttribute("data-copy-excluded"))) return;
    const row = flowRows.rows[rowIndex];
    if (!row) continue;
    if (row.kind === "file-header") {
      const file = flowRows.index.model.files[row.fileIndex];
      if (!file) throw new Error("A copied diff row has no file.");
      const counts = flowFileCounts(file);
      const path = visiblePart(element?.querySelector(".meridian-diff__flow-path"), file.path);
      const numbers = counts
        ? visiblePart(
            element?.querySelector(".meridian-repos-flow__counts"),
            ` ${counts.insertions} ${counts.deletions}`,
          )
        : "";
      yield path + numbers;
    } else if (row.kind === "line") {
      const line = flowRows.index.lineFor(row);
      yield DIFF_LINE_SIGNS[line.kind] +
        visiblePart(element?.querySelector("code"), diffLineText(line));
      if (line.noNewlineAtEnd) {
        const notice = visiblePart(
          element?.querySelector(".meridian-diff__no-newline"),
          DIFF_NO_NEWLINE_AT_END_LABEL,
        );
        if (notice) yield notice;
      }
    } else {
      yield DIFF_SKIPPED_LINES_MARK;
    }
  }
}

function visiblePart(element: Element | null | undefined, text: string): string {
  if (element?.hasAttribute("data-copy-excluded")) return "";
  const end = element?.getAttribute(DIFF_VISIBLE_END_ATTRIBUTE);
  return end === undefined || end === null ? text : text.slice(0, Number(end));
}
