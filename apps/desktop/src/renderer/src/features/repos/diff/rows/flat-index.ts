// Which rows of a diff exist, at which offsets. Files hold hunks and hunks hold lines, and a
// virtualizer needs a flat count, so the flattening is done here; the window itself is
// `@tanstack/react-virtual`'s and is not computed here, since it would assume every row is
// one row tall, which is false once a long line wraps. Nothing here renders or imports React.
//
// The flattening is an index, not an array: it stores per-file and per-hunk offsets and
// answers `rowAt` by binary search, so memory follows the change set's shape rather than its
// row count, and an expansion re-derives one prefix sum instead of thousands of row objects.

import { diffFileUnshownReason, hasDiffLine, type DiffFile, type DiffModel } from "../model.js";
import { widestHunkLine, diffGutterDigitCount } from "./gutter.js";
import type { ContextStart, DiffLine, DiffViewMode } from "../line.js";
import type { DiffHunk } from "../hunk/bands.js";
import { DIFF_WINDOW_OVERSCAN_ROWS } from "../measures.js";
import {
  diffGapKey,
  type DiffGapExpansion,
  type DiffGapRow,
  type GapSize,
  type GapInterval,
  type DiffLineRow,
  type DiffRow,
} from "./model.js";
import {
  HunkLayouts,
  hunkBodyRowAt,
  hunkBodyRowCount,
  type ExtraSpan,
  type HunkBodyLayout,
} from "../hunk/row-layout.js";

/** Reuse a numeric address range for each immutable body in a measured window.
 * A row can change its absolute index without losing its measured height. */
export class DiffMeasurements {
  public readonly layouts: HunkLayouts = new HunkLayouts();
  /** Rows added by explicitly opened gaps inside an otherwise skippable band. */
  public readonly expansions: WeakMap<object, Map<string, number>> = new WeakMap();
  /** Each decoded block shares one projection until its visible readers release it. */
  public readonly windows: WeakMap<readonly DiffLine[], DiffRowIndex> = new WeakMap();
  readonly #widths = new WeakMap<DiffHunk, number>();
  readonly #ids = new WeakMap<object, number>();
  #next = 1;

  public widest(hunk: DiffHunk): number {
    if (hunk.pages || hunk.batch) return widestHunkLine(hunk);
    const held = this.#widths.get(hunk);
    if (held !== undefined) return held;
    const width = widestHunkLine(hunk);
    this.#widths.set(hunk, width);
    return width;
  }

  /** Reserve one address per file, its hunks and a possible tail, per view mode. */
  public address(file: DiffFile, mode: DiffViewMode): number {
    const subject = file.gap ?? file.hunks[0]?.batch ?? file.hunks[0]?.pages?.geometry ?? file;
    let id = this.#ids.get(subject);
    const count = hunkOrdinal(file, file.hunks.length) + 2;
    if (id === undefined) {
      id = this.#next;
      this.#next += count * 2;
      this.#ids.set(subject, id);
    }
    return mode === "split" ? id + count : id;
  }
}

function address(id: number, offset: number): number | string {
  const address = id * 0x1_0000_0000 + offset;
  return Number.isSafeInteger(address) && Math.abs(offset) < 0x1_0000_0000
    ? address
    : [id, offset].join("/");
}

/** File and hunk offsets for one comparison, including both edges of each expanded gap. */
export class DiffRowIndex {
  readonly #mode: DiffViewMode;
  readonly #measurements: DiffMeasurements;
  /** The immutable comparison from which the mounted model was projected. */
  public readonly source: DiffModel;
  readonly #model: DiffModel;
  readonly #fileSpans: readonly FileRowSpan[];
  readonly #rowCount: number;
  public readonly exact: boolean;
  #bodyLayoutBuildCount = 0;

  public constructor(
    model: DiffModel,
    expansion: DiffGapExpansion = new Map(),
    /**
     * Which layout these rows are flattened for. It shapes the flattening itself, not only
     * the renderer: in split view a modified line is one row addressing two lines.
     */
    viewMode: DiffViewMode = "unified",
    /** Each failed file occupies one measured row in place of its whole diff. */
    failedFiles?: ReadonlySet<number>,
    folded?: ReadonlySet<string>,
    totals?: ReadonlyMap<NonNullable<DiffFile["gap"]>, GapSize>,
    measurements: DiffMeasurements = new DiffMeasurements(),
    source: DiffModel = model,
  ) {
    this.source = source;
    this.#model = model;
    this.#mode = viewMode;
    this.#measurements = measurements;

    const fileSpans: FileRowSpan[] = [];
    let rowCursor = 0;
    let exact = true;
    model.files.forEach((file, fileIndex) => {
      const startRowIndex = rowCursor;
      const id = measurements.address(source.files[fileIndex] ?? file, viewMode);
      const size = file.gap && totals?.get(file.gap);
      const total = size?.total;
      const pieces = size && [...size.pieces].sort(([left], [right]) => left - right);
      if (failedFiles?.has(fileIndex) === true || folded?.has(file.path)) {
        fileSpans.push({
          fileIndex,
          id,
          startRowIndex,
          rowCount: 1,
          gutter: 0,
          hasUnshownReason: false,
          probe: false,
          hunkSpans: [],
        });
        rowCursor += 1;
        return;
      }
      // The header, and under it the line saying why the contents are not drawn, where they are
      // not.
      const hasUnshownReason =
        Boolean(size?.unavailable) || diffFileUnshownReason(file) !== undefined;
      let fileRowCount = hasUnshownReason ? 2 : 1;
      const hunkSpans: HunkRowSpan[] = [];
      function append(hunk: DiffHunk | undefined, hunkIndex: number, tailCount = 0): void {
        const gap = size?.unavailable ? undefined : hunk ? hunk.gap : file.tail;
        const available = size?.unavailable
          ? 0
          : (hunk?.gap?.count ?? hunk?.precedingContext.length ?? tailCount);
        const key = available > 0 && expansion.size ? diffGapKey(file, hunkIndex) : "";
        const { spans, rows } = contextRanges(available, expansion.get(key), gap, pieces);
        const pending = hunk?.batch;
        const context = !!file.gap && !size?.unavailable;
        const parents = hunk?.parents ?? [];
        const source = pending?.source ?? parents[0]?.source;
        const changes = source && measurements.expansions.get(source);
        const hidden =
          context && pending ? (changes?.get(batchKey(pending, parents.length)) ?? 0) : 0;
        if (context && source && parents.length && (changes || rows > 1)) {
          const extras = changes ?? new Map<string, number>();
          for (const [depth, parent] of parents.entries()) {
            const key = batchKey(parent, depth);
            const first =
              parent.band.hunk === hunk?.ordinal &&
              (hunk?.fragment === undefined || parent.band.start === hunk.fragment);
            const extra = (first ? 0 : (extras.get(key) ?? 0) + Math.max(0, rows - 1)) + hidden;
            if (extra) extras.set(key, extra);
            else extras.delete(key);
          }
          if (!changes && extras.size) measurements.expansions.set(source, extras);
        }
        const bodyLayout: HunkBodyLayout = pending
          ? {
              kind: "identity",
              rowCount: pending.length(viewMode === "split", context) + hidden,
            }
          : measurements.layouts.for(hunk?.pages ?? hunk?.lines ?? [], viewMode);
        const bodyExtras = hunk?.pages
          ? measurements.layouts.extras(hunk.pages, viewMode)
          : undefined;
        const prior = bodyExtras?.total ?? 0;
        const separate = Boolean(
          hunk &&
          hunk.fragment === undefined &&
          (!file.gap || size?.unavailable) &&
          !available &&
          hunkIndex > 0,
        );
        const hunkRowCount = (separate ? 1 : 0) + rows + hunkBodyRowCount(bodyLayout) + prior;
        if (hunkRowCount === 0) return;
        hunkSpans.push({
          hunkIndex,
          id: id + 1 + hunkOrdinal(file, hunkIndex),
          context: spans,
          contextRows: rows,
          available,
          key,
          gap,
          separate,
          startRowIndex: fileRowCount,
          bodyLayout,
          bodyExtras,
          rowCount: hunkRowCount,
        });
        fileRowCount += hunkRowCount;
      }
      let widest =
        total !== undefined && file.tail ? total + Math.max(0, file.tail.base - file.tail.head) : 0;
      file.hunks.forEach((hunk, index) => {
        if (hunk.batch?.deferred) exact = false;
        widest = Math.max(widest, measurements.widest(hunk));
        this.#bodyLayoutBuildCount += 1;
        append(hunk, index);
      });
      const probe = file.tail !== undefined && totals !== undefined && total === undefined;
      if (probe) fileRowCount += 1;
      if (file.tail && total !== undefined && total >= file.tail.head) {
        append(undefined, file.hunks.length, total - file.tail.head + 1);
      }
      fileSpans.push({
        fileIndex,
        id,
        startRowIndex,
        rowCount: fileRowCount,
        gutter: diffGutterDigitCount(widest),
        hasUnshownReason,
        ...(size?.unavailable && { unavailable: size.unavailable }),
        probe,
        hunkSpans,
      });
      rowCursor += fileRowCount;
    });

    this.exact = exact;
    this.#fileSpans = fileSpans;
    this.#rowCount = rowCursor;
  }

  /** Share syntax windows and word marks across all mounted rows of these bytes. */
  public project(file: DiffFile, lines: readonly DiffLine[]): DiffRowIndex {
    const { windows } = this.#measurements;
    let index = windows.get(lines);
    if (!index) {
      const { baseRef, headRef, checkout } = this.#model;
      index = new DiffRowIndex({
        baseRef,
        headRef,
        checkout,
        files: [{ ...file, hunks: [{ header: "", precedingContext: [], lines }] }],
      });
      windows.set(lines, index);
    }
    return index;
  }

  /** How many rows the whole diff renders under this expansion. */
  public get rowCount(): number {
    return this.#rowCount;
  }

  /** The diff these rows address. */
  public get model(): DiffModel {
    return this.#model;
  }

  /**
   * How many hunk body layouts this index has built. A correct index builds exactly one per
   * hunk it shows, in its constructor, and never another however many rows are read; a
   * `rowAt` that flattened as it walked would grow this on every scroll.
   */
  public get bodyLayoutBuildCount(): number {
    return this.#bodyLayoutBuildCount;
  }

  /**
   * The row at one absolute index, or `undefined` past the end. Two binary searches (file,
   * then hunk) and subtraction; it builds nothing and allocates only the returned row, so a
   * scroll costs the viewport rather than the change set.
   */
  public rowAt(rowIndex: number): DiffRow | undefined {
    if (rowIndex < 0 || rowIndex >= this.#rowCount) {
      return undefined;
    }
    const span = spanAt(this.#fileSpans, rowIndex);
    if (span === undefined) {
      return undefined;
    }
    const fileIndex = span.fileIndex;
    const withinFile = rowIndex - span.startRowIndex;
    if (withinFile === 0) {
      return { kind: "file-header", fileIndex };
    }
    if (withinFile === 1 && span.hasUnshownReason) {
      return {
        kind: "unshown-reason",
        fileIndex,
        ...(span.unavailable && { words: span.unavailable }),
      };
    }
    if (span.probe && withinFile === span.rowCount - 1) return { kind: "probe", fileIndex };
    const hunkSpan = spanAt(span.hunkSpans, withinFile);
    if (hunkSpan === undefined) {
      return undefined;
    }
    const hunkIndex = hunkSpan.hunkIndex;
    let withinHunk = withinFile - hunkSpan.startRowIndex;

    const { gap, contextRows } = hunkSpan;
    if (withinHunk < contextRows) {
      const context = spanAt(hunkSpan.context, withinHunk);
      if (!context) return;
      if (!context.shown) {
        const file = this.#model.files[fileIndex];
        if (!file) return;
        const foot = hunkIndex === file.hunks.length && context.end === hunkSpan.available;
        const top = hunkIndex === 0 && context.offset === 0;
        return {
          kind: "gap",
          fileIndex,
          hunkIndex,
          key: hunkSpan.key || diffGapKey(file, hunkIndex),
          start: context.offset,
          edge: foot ? "foot" : top ? "top" : "middle",
          hiddenLineCount: context.end - context.offset,
        };
      }
      const offset = withinHunk - context.startRowIndex;
      const extra = spanAt(context.extras, offset);
      const piece = pieceIndex(extra, offset);
      const lineIndex = logicalIndex(context.offset, extra, offset);
      if (gap) {
        // Anchor pages to source coordinates. Growing an edge preserves the
        // addresses of every already complete page, including distant jumps.
        const pageSize = DIFF_WINDOW_OVERSCAN_ROWS * 2;
        const pageStart = lineIndex - (lineIndex % pageSize);
        const first = Math.max(context.offset, pageStart);
        const end = Math.min(context.end, pageStart + pageSize);
        return {
          kind: "context",
          fileIndex,
          hunkIndex,
          piece,
          base: gap.base + lineIndex,
          head: gap.head + lineIndex,
          first: gap.head + (piece ? lineIndex : first),
          count: piece ? 1 : end - first,
        };
      }
      return { kind: "line", fileIndex, hunkIndex, source: "preceding-context", lineIndex };
    }
    withinHunk -= contextRows;
    if (hunkSpan.separate) {
      if (withinHunk === 0) return { kind: "hunk-header", fileIndex, hunkIndex };
      withinHunk -= 1;
    }
    const extra = hunkSpan.bodyExtras?.at(withinHunk);
    const piece = pieceIndex(extra, withinHunk);
    const logical = logicalIndex(0, extra, withinHunk);
    const bodyRow = hunkBodyRowAt(hunkSpan.bodyLayout, logical);
    if (bodyRow && extra?.logical === logical) {
      const { missingNewline, ...body } = bodyRow;
      return {
        kind: "line",
        fileIndex,
        hunkIndex,
        source: "hunk-body",
        ...body,
        piece,
        ...(piece === extra.extra && missingNewline && { missingNewline }),
      };
    }
    return bodyRow === undefined
      ? undefined
      : { kind: "line", fileIndex, hunkIndex, source: "hunk-body", ...bodyRow };
  }

  /**
   * The line a `line` row addresses, or `undefined` for a row of another kind. A line row
   * always resolves: rows come from this index over this model.
   */
  public lineFor(row: DiffLineRow): DiffLine;
  public lineFor(row: DiffRow): DiffLine | undefined;
  public lineFor(row: DiffRow): DiffLine | undefined {
    return row.kind === "line" ? diffLineAt(this.#model, row, row.lineIndex) : undefined;
  }

  /**
   * The head line a paired split row addresses beside `lineFor`'s base line. The pairing is
   * carried on the row, so both sides resolve through the same addressing.
   */
  public pairedLineFor(row: DiffRow): DiffLine | undefined {
    if (row.kind !== "line" || row.pairedLineIndex === undefined) {
      return undefined;
    }
    return diffLineAt(this.#model, row, row.pairedLineIndex);
  }

  /** An opaque window resolves to the visible side once its shared read completes. */
  public signed(row: DiffLineRow): number | undefined {
    const hunk = diffHunkAt(this.#model, row);
    if (row.source === "hunk-body") {
      if (hunk.pages) return hunk.pages.signed(row, this.#mode);
      if (hunk.batch) return;
    }
    const line = this.pairedLineFor(row) ?? this.lineFor(row);
    return line.headLineNumber ?? -(line.baseLineNumber ?? 0);
  }

  /** Use the same replacement runs for visible word marks in either mode. */
  public partnerFor(row: DiffLineRow): number | undefined {
    const pages = diffHunkAt(this.#model, row).pages;
    const line = pages?.position(row.lineIndex);
    if (!pages || !line || line.kind === "context") return;
    const signed = line.headLineNumber ?? -(line.baseLineNumber ?? 0);
    const offset = this.#measurements.layouts.offset(pages, "split", signed);
    if (offset === undefined) return;
    const pair = hunkBodyRowAt(this.#measurements.layouts.for(pages, "split"), offset);
    if (pair?.pairedLineIndex === undefined) return;
    return pair.lineIndex === row.lineIndex ? pair.pairedLineIndex : pair.lineIndex;
  }

  /** Stable measured keys are arithmetic, including when TanStack enumerates offscreen rows. */
  public measurementKey(position: number): number | string {
    const file = spanAt(this.#fileSpans, position);
    if (!file) return position;
    const local = position - file.startRowIndex;
    if (
      !local ||
      (file.hasUnshownReason && local === 1) ||
      (file.probe && local === file.rowCount - 1)
    ) {
      return address(file.id, !local ? 0 : file.probe && local === file.rowCount - 1 ? 2 : 1);
    }
    const span = spanAt(file.hunkSpans, local);
    if (!span) return position;
    const offset = local - span.startRowIndex;
    if (offset >= span.contextRows) {
      const fragment = this.#model.files[file.fileIndex]?.hunks[span.hunkIndex]?.fragment;
      return fragment === undefined
        ? address(span.id, offset - span.contextRows + 1)
        : [span.id, "fragment", fragment, offset].join("/");
    }
    const context = spanAt(span.context, offset);
    if (!context || !context.shown) return [span.id, context?.offset].join(":");
    const localRow = offset - context.startRowIndex;
    const extra = spanAt(context.extras, localRow);
    const relative = logicalIndex(context.offset, extra, localRow);
    const piece = pieceIndex(extra, localRow);
    if (piece) return [span.id, relative, piece].join("/");
    return address(-span.id, -relative - 1);
  }

  /** Map a signed line to a rendered row. Only hunk runs and sparse oversized lines are searched. */
  public locate(
    fileIndex: number,
    line?: number,
    hunk?: number,
    piece = 0,
    gapStart?: number,
  ): number | undefined {
    const file = this.#fileSpans[fileIndex];
    const source = this.#model.files[fileIndex];
    if (!file || !source) return;
    if (!line && hunk === undefined) return file.startRowIndex;
    for (const span of file.hunkSpans) {
      const start = file.startRowIndex + span.startRowIndex;
      const body = source.hunks[span.hunkIndex];
      const ordinal = hunkOrdinal(source, span.hunkIndex);
      if (
        hunk !== undefined &&
        body?.batch &&
        !body.pages &&
        hunk > ordinal &&
        hunk < ordinal + body.batch.band.hunks
      )
        return start + span.contextRows + Number(span.separate);
      if (hunk === ordinal)
        return (
          start +
          (gapStart === undefined
            ? 0
            : (spanAt(span.context, gapStart, "offset")?.startRowIndex ?? 0))
        );
      if (!line) continue;
      const first = body?.precedingContext[0];
      const initial =
        line < 0
          ? (span.gap?.base ?? first?.baseLineNumber)
          : (span.gap?.head ?? first?.headLineNumber);
      const relative = Math.abs(line) - (initial ?? Infinity);
      if (relative >= 0 && relative < span.available) {
        const context = spanAt(span.context, relative, "offset");
        if (!context) return;
        const firstRow = start + context.startRowIndex;
        if (!context.shown) return firstRow;
        const logical = relative - context.offset;
        const extra = spanAt(context.extras, logical, "logical");
        const prior = extra
          ? extra.prior + (extra.logical === logical ? Math.min(extra.extra, piece) : extra.extra)
          : 0;
        return firstRow + logical + prior;
      }
      if (!body) continue;
      if (
        body.batch &&
        !body.pages &&
        hasDiffLine(body, line < 0 ? "base" : "head", Math.abs(line))
      )
        return start + span.contextRows + Number(span.separate);
      const offset = this.#measurements.layouts.offset(body.pages ?? body.lines, this.#mode, line);
      if (offset !== undefined) {
        const extra = span.bodyExtras?.at(offset, true);
        const prior = extra
          ? extra.prior + (extra.logical === offset ? Math.min(extra.extra, piece) : extra.extra)
          : 0;
        return start + span.contextRows + Number(span.separate) + offset + prior;
      }
    }
    if (
      line &&
      file.probe &&
      source.tail &&
      (line >= source.tail.head || -line >= source.tail.base)
    )
      return file.startRowIndex + file.rowCount - 1;
    return undefined;
  }

  /** Address a line in the original hidden range without exposing intervening rows. */
  public reveal(row: DiffGapRow, line: number): number | undefined {
    const file = this.#model.files[row.fileIndex];
    const hunk = file?.hunks[row.hunkIndex];
    const gap = hunk ? hunk.gap : file?.tail;
    const local = hunk?.precedingContext[0];
    const first =
      line < 0 ? (gap?.base ?? local?.baseLineNumber) : (gap?.head ?? local?.headLineNumber);
    if (first === undefined) return;
    const offset = Math.abs(line) - first;
    if (offset >= row.start && offset < row.start + row.hiddenLineCount) return offset;
    return;
  }

  /** One width for both sides, independent of which checkpoints are mounted. */
  public gutter(file: number): number {
    return this.#fileSpans[file]?.gutter ?? 0;
  }

  /** A folded, failed or expanded file always occupies one span. */
  public rowIndexOfFile(fileIndex: number): number | undefined {
    return this.#fileSpans[fileIndex]?.startRowIndex;
  }
}

/**
 * The hunk a row addresses, in the model the row was flattened from. Throws on an address the
 * model does not hold: every row is built from that model, so a miss means the index and the
 * model disagree, which no rendering can make right.
 */
export function diffHunkAt(model: DiffModel, row: DiffLineRow): DiffHunk {
  const hunk = model.files[row.fileIndex]?.hunks[row.hunkIndex];
  if (hunk === undefined) {
    throw new Error(`No hunk ${String(row.hunkIndex)} in file ${String(row.fileIndex)}.`);
  }
  return hunk;
}

/** One line of the sequence a row's `source` names. Throws where `diffHunkAt` would. */
export function diffLineAt(model: DiffModel, row: DiffLineRow, lineIndex: number): DiffLine {
  const hunk = diffHunkAt(model, row);
  const line =
    row.source === "preceding-context"
      ? hunk.precedingContext[lineIndex]
      : (hunk.pages?.position(lineIndex) ?? hunk.lines[lineIndex]);
  if (line === undefined) {
    throw new Error(`No line ${String(lineIndex)} in hunk ${String(row.hunkIndex)}.`);
  }
  return line;
}

/** Keep real hunk numbers stable through materialization and eviction. */
export function hunkOrdinal(file: DiffFile, index: number): number {
  const hunk = file.hunks[index];
  if (hunk) return hunk.ordinal ?? index;
  const last = file.hunks.at(-1);
  if (!last?.batch && last?.ordinal === undefined) return index;
  return (last?.ordinal ?? 0) + (last?.batch && !last.pages ? last.batch.band.hunks : 1);
}

function batchKey(batch: NonNullable<DiffHunk["batch"]>, depth: number): string {
  return [batch.band.start, depth].join("/");
}

/** A file span retains its original file index regardless of the row count before it. */
interface FileRowSpan {
  readonly gutter: number;
  readonly id: number;
  readonly fileIndex: number;
  readonly startRowIndex: number;
  readonly rowCount: number;
  /** Whether the file's contents are not drawn, so a row under its header says why. */
  readonly hasUnshownReason: boolean;
  readonly unavailable?: string;
  readonly probe: boolean;
  /** This file's hunks, each with the rows it occupies. Built once, in the constructor. */
  readonly hunkSpans: readonly HunkRowSpan[];
}

interface ContextSpan {
  readonly startRowIndex: number;
  readonly offset: number;
  readonly end: number;
  readonly shown: boolean;
  readonly extras: readonly ExtraSpan[];
}

interface HunkRowSpan {
  readonly id: number;
  readonly context: readonly ContextSpan[];
  readonly contextRows: number;
  readonly available: number;
  readonly hunkIndex: number;
  /** Rows before this hunk's first, counted from the file's own header at zero. */
  readonly startRowIndex: number;
  readonly key: string;
  readonly separate: boolean;
  readonly gap: ContextStart | undefined;
  readonly bodyLayout: HunkBodyLayout;
  readonly bodyExtras: ReturnType<HunkLayouts["extras"]>;
  readonly rowCount: number;
}

/**
 * Binary search for the span, of either level, that contains a row index. Files and hunks
 * are both ordered, contiguous run lengths, so one search serves both.
 */
function spanAt<TSpan extends { readonly startRowIndex: number }>(
  spans: readonly TSpan[],
  rowIndex: number,
  by: keyof TSpan = "startRowIndex",
): TSpan | undefined {
  let low = 0;
  let high = spans.length - 1;
  while (low < high) {
    const middle = Math.floor((low + high + 1) / 2);
    const span = spans[middle];
    if (span !== undefined && Number(span[by]) <= rowIndex) {
      low = middle;
    } else {
      high = middle - 1;
    }
  }
  const found = spans[low];
  return found && Number(found[by]) <= rowIndex ? found : undefined;
}

/** Build one span per revealed interval or intervening hidden range.
 * The number of hidden lines affects neither allocation nor traversal. */
function contextRanges(
  available: number,
  visible: readonly GapInterval[] | undefined,
  gap: ContextStart | undefined,
  pieces: readonly [number, number][] | undefined,
): { spans: readonly ContextSpan[]; rows: number } {
  const spans: ContextSpan[] = [];
  let offset = 0;
  let rows = 0;
  function append(end: number, shown: boolean): void {
    if (end <= offset) return;
    const extras: ExtraSpan[] = [];
    let extra = 0;
    if (shown && gap && pieces?.length) {
      for (let i = lowerBound(pieces, gap.head + offset); i < pieces.length; i++) {
        const entry = pieces[i];
        if (!entry) break;
        const [line, count] = entry;
        const relative = line - gap.head;
        if (relative >= end) break;
        const logical = relative - offset;
        extras.push({ logical, startRowIndex: logical + extra, prior: extra, extra: count - 1 });
        extra += count - 1;
      }
    }
    spans.push({ offset, end, shown, extras, startRowIndex: rows });
    rows += shown ? end - offset + extra : 1;
    offset = end;
  }
  for (const range of visible ?? []) {
    if (range.start >= available) break;
    append(range.start, false);
    append(Math.min(available, range.end), true);
  }
  append(available, false);
  return { spans, rows };
}

function pieceIndex(extra: ExtraSpan | undefined, offset: number): number {
  if (!extra) return 0;
  const distance = offset - extra.startRowIndex;
  return distance <= extra.extra ? distance : 0;
}

function logicalIndex(first: number, extra: ExtraSpan | undefined, offset: number): number {
  return (
    first + offset - (extra ? extra.prior + Math.min(offset - extra.startRowIndex, extra.extra) : 0)
  );
}

function lowerBound(entries: readonly [number, number][], number: number): number {
  let low = 0,
    high = entries.length;
  while (low < high) {
    const middle = Math.floor((low + high) / 2);
    if ((entries[middle]?.[0] ?? Infinity) < number) low = middle + 1;
    else high = middle;
  }
  return low;
}
