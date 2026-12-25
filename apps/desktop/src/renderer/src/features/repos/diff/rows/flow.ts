// One file's rows as the conversation's flow draws them: its lines, a quiet separator wherever the
// file's lines are skipped between hunks, and a file header when a call changed several files
// or a file has no lines. A patch this version cannot read is drawn under it as sent. The flow's
// gutter numbers each line once, by the new file, so its width is read off the same walk.

import { DIFF_FLOW_FILE_BLOCK_SCREENS, DIFF_FLOW_SHARE_DIVISOR } from "../measures.js";
import {
  diffFileChangeNotes,
  diffFileCopiedPatch,
  diffFileUnshownReason,
  type DiffFile,
  type DiffLine,
  type DiffModel,
} from "../model.js";
import { DiffRowIndex } from "./flat-index.js";
import { diffGutterDigitCount } from "./gutter.js";
import type { DiffRow } from "./model.js";

/** One file's rows in the flow, and what its block's cut, footer and gutter are read from. */
export interface DiffFlowRows {
  /** Position in the original comparison, including repeated paths. */
  readonly fileIndex: number;
  /** The index the rows address, over a model holding this one file. */
  readonly index: DiffRowIndex;
  /** The rows drawn, in order: a file header where needed, then lines and separators. */
  readonly rows: readonly DiffRow[];
  /** How many of the rows are lines of the file. */
  readonly lineCount: number;
  /** Characters the gutter's widest number takes, never under the gutter's minimum. */
  readonly gutterDigitCount: number;
  /**
   * What changed about a file with no lines to draw, in Review's words, written where its lines
   * would be; empty for a file with lines.
   */
  readonly bodyNotes: readonly string[];
  /**
   * How many lines a patch this version cannot read draws under the notes, as sent; zero for any
   * other file.
   */
  readonly rawLineCount: number;
  /** Whether the block has a count of its lines, a patch to copy or a link to Review. */
  readonly hasFooter: boolean;
}

/** Measured folded heights by file position and the gap between blocks, in CSS pixels. */
export interface DiffBlockOverhead {
  readonly collapsedPx: readonly number[];
  readonly gapPx: number;
}

/**
 * The flow's rows of each file of one diff, each built the first time its block is reckoned or
 * drawn. Files beyond the prefix that could fit in two screens build no rows.
 */
export class DiffFlowRowsByFile {
  readonly #diff: DiffModel;
  readonly #canReview: boolean;
  readonly #rowsByFile: (DiffFlowRows | undefined)[] = [];

  public constructor(diff: DiffModel, canReview = false) {
    this.#diff = diff;
    this.#canReview = canReview;
  }

  /** How many files the diff holds. */
  public get fileCount(): number {
    return this.#diff.files.length;
  }

  /** The rows of the file at `fileIndex`. Throws for a file the diff does not hold. */
  public rowsOf(fileIndex: number): DiffFlowRows {
    const built = this.#rowsByFile[fileIndex];
    if (built !== undefined) {
      return built;
    }
    const file = this.#diff.files[fileIndex];
    if (file === undefined) {
      throw new Error(`No file ${String(fileIndex)} in the diff.`);
    }
    const rows = diffFlowRowsOf(this.#diff, file, fileIndex, this.#canReview);
    this.#rowsByFile[fileIndex] = rows;
    return rows;
  }
}

/** The number the flow's one gutter shows: the new file's, and a removed line's old one. */
export function diffFlowLineNumber(line: DiffLine): number | undefined {
  return line.kind === "delete" ? line.baseLineNumber : line.headLineNumber;
}

/**
 * How many rows a block draws before its cut: as many rows of `rowHeightPx` as a third of the
 * visible flow holds, and never none. Rows are at least a row tall, so no row past this count
 * starts above the cut.
 */
export function diffFlowCutRowCount(flowHeightPx: number, rowHeightPx: number): number {
  return Math.max(1, Math.floor(flowHeightPx / DIFF_FLOW_SHARE_DIVISOR / rowHeightPx));
}

/**
 * How many of a call's files draw a block: as many as two screens of the flow hold, each block
 * reckoned at its rows of `rowHeightPx` up to the cut, a row for its notes where it has no lines,
 * the lines of a patch shown as sent up to the cut, its footer where it has one and the space
 * between blocks, and always the first. A count of files, so it never changes how any one block is
 * drawn; it builds the rows of the files it reckons only.
 */
export function diffFlowDrawnFileCount(
  rowsByFile: DiffFlowRowsByFile,
  flowHeightPx: number,
  overhead: DiffBlockOverhead,
  rowHeightPx: number,
): number {
  const cutRowCount = diffFlowCutRowCount(flowHeightPx, rowHeightPx);
  const heldPx = flowHeightPx * DIFF_FLOW_FILE_BLOCK_SCREENS;
  let usedPx = 0;
  let drawnFileCount = 0;
  for (let fileIndex = 0; fileIndex < rowsByFile.fileCount; fileIndex += 1) {
    const flowRows = rowsByFile.rowsOf(fileIndex);
    const blockRowCount =
      Math.min(flowRows.rows.length, cutRowCount) +
      (flowRows.bodyNotes.length > 0 ? 1 : 0) +
      Math.min(flowRows.rawLineCount, cutRowCount);
    const blockPx =
      (overhead.collapsedPx[fileIndex] || blockRowCount * rowHeightPx) +
      (drawnFileCount > 0 ? overhead.gapPx : 0);
    if (drawnFileCount > 0 && usedPx + blockPx > heldPx) {
      break;
    }
    usedPx += blockPx;
    drawnFileCount += 1;
  }
  return drawnFileCount;
}

/**
 * The flow's rows of one file of `diff`. A hunk after the first opens with the separator that
 * stands for the lines skipped above it. A single file with lines takes its name from the tool
 * row. In a change to several files each block names its own file.
 */
function diffFlowRowsOf(
  diff: DiffModel,
  file: DiffFile,
  fileIndex: number,
  canReview: boolean,
): DiffFlowRows {
  const index = new DiffRowIndex({ baseRef: diff.baseRef, headRef: diff.headRef, files: [file] });
  const noLines = file.hunks.length === 0;
  const rows: DiffRow[] = [];
  let lineCount = 0;
  let widestNumber = 0;
  for (let rowIndex = 0; rowIndex < index.rowCount; rowIndex += 1) {
    const row = index.rowAt(rowIndex);
    if (row === undefined) {
      continue;
    }
    if (row.kind === "file-header") {
      if (noLines || diff.files.length > 1) {
        rows.push(row);
      }
    } else if (row.kind === "unshown-reason") {
      // The flow writes the reason with the file's other notes, where its lines would be.
      continue;
    } else if (row.kind === "hunk-header") {
      // A gap row above the header already stands for the skipped lines.
      if (row.hunkIndex > 0 && rows.at(-1)?.kind !== "gap") {
        rows.push(row);
      }
    } else {
      rows.push(row);
      if (row.kind === "line") {
        lineCount += 1;
        widestNumber = Math.max(widestNumber, diffFlowLineNumber(index.lineFor(row)) ?? 0);
      }
    }
  }
  const unshownReason = diffFileUnshownReason(file);
  return {
    fileIndex,
    index,
    rows,
    lineCount,
    gutterDigitCount: diffGutterDigitCount(widestNumber),
    bodyNotes: noLines
      ? [
          ...diffFileChangeNotes(file, "header"),
          ...(unshownReason === undefined ? [] : [unshownReason]),
        ]
      : [],
    rawLineCount:
      file.patchUnavailable?.reason === "unreadable"
        ? textLineCount(file.patchUnavailable.rawPatch)
        : 0,
    hasFooter: canReview || lineCount > 0 || diffFileCopiedPatch(file) !== undefined,
  };
}

/** How many lines a text draws: one per line break, and one more for a last line with none. */
function textLineCount(text: string): number {
  let breakCount = 0;
  for (let index = text.indexOf("\n"); index !== -1; index = text.indexOf("\n", index + 1)) {
    breakCount += 1;
  }
  return text.endsWith("\n") ? breakCount : breakCount + 1;
}
