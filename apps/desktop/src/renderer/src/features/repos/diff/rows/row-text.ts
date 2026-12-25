// The words a diff row is drawn with beside its code, and the text the flow's rows copy as. A copy
// of the conversation reads drawn rows as their elements' text, each row a line; a block opened
// whole draws only the rows near the reader, so a copy across the rows it has not drawn reads them
// here, as the same text the rows would copy as drawn.

import { formatCount } from "#renderer/lib/wire/figures.js";
import { diffFileChangeCounts, diffLineText, type DiffFile, type DiffLineKind } from "../model.js";
import type { DiffFlowRows } from "./flow.js";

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

/** Counts beside the name of each file in a multi-file patch, drawn and copied alike. */
export function flowFileCounts(
  file: DiffFile,
): { readonly insertions: string; readonly deletions: string } | undefined {
  if (!file.hunks.length) return undefined;
  const counts = diffFileChangeCounts(file);
  return {
    insertions: `+${formatCount(counts.insertions)}`,
    deletions: `−${formatCount(counts.deletions)}`,
  };
}

/** Copy the undrawn rows as preformatted lines, including empty lines and indentation. */
export function diffFlowRowsText(
  flowRows: DiffFlowRows,
  firstIndex: number,
  endIndex: number,
): string {
  const rows: string[] = [];
  for (let rowIndex = firstIndex; rowIndex < endIndex; rowIndex += 1) {
    const row = flowRows.rows[rowIndex];
    if (!row) continue;
    if (row.kind === "file-header") {
      const file = flowRows.index.model.files[row.fileIndex];
      if (!file) throw new Error("A copied diff row has no file.");
      const counts = flowFileCounts(file);
      rows.push(counts ? `${file.path} ${counts.insertions} ${counts.deletions}` : file.path);
    } else if (row.kind === "line") {
      const line = flowRows.index.lineFor(row);
      rows.push(DIFF_LINE_SIGNS[line.kind] + diffLineText(line));
      if (line.noNewlineAtEnd) rows.push(DIFF_NO_NEWLINE_AT_END_LABEL);
    } else {
      rows.push(DIFF_SKIPPED_LINES_MARK);
    }
  }
  return rows.join("\n");
}
