// Resolve a visible row against its complete replacement group. Never retain a
// decoded window beyond the last mount or materialize unrelated hunk bodies.
import { DIFF_BAND_BLOCKS, type DiffBand, type DiffBlock } from "@ai-sidekicks/contracts/git/local";
import { MountedWindows } from "../windows.js";
import type { DiffLine, DiffLineKind, DiffViewMode } from "../line.js";
import type { Replacement } from "./replacement.js";
import type { PatchSource } from "./source.js";
import { decodeBlock, kindOf, type HunkRange } from "./lines.js";
import { HunkLayouts, hunkBodyRowAt, type HunkBodyRow } from "./row-layout.js";

/** Layout measurements are independent of the selected byte reader. */
export class HunkPages {
  public readonly geometry: Geometry;
  public readonly replacement: Replacement | undefined;
  public readonly source: PatchSource;
  readonly #bands: readonly DiffBand[];
  readonly #known: readonly DiffBlock[] | undefined;
  readonly #layouts = new HunkLayouts();
  readonly #text = new MountedWindows<readonly DiffLine[]>();
  readonly #pairs = new WeakMap<
    readonly DiffLine[],
    WeakMap<readonly DiffLine[], readonly DiffLine[]>
  >();

  public constructor(
    bands: readonly DiffBand[],
    source: PatchSource,
    known?: DiffBlock,
    replacement?: Replacement,
  ) {
    this.replacement = replacement;
    this.#bands = bands;
    this.source = source;
    this.#known = known ? [known] : undefined;
    this.geometry = new Geometry(bands);
  }

  public get length(): number {
    return this.geometry.length;
  }
  public get range(): HunkRange {
    return this.geometry.range;
  }

  public pieceCount(index: number): number {
    if (this.replacement) {
      const extra = this.replacement.unified.at(index, true);
      return extra?.logical === index ? extra.extra + 1 : 1;
    }
    const entry = this.geometry.at(index);
    return entry?.band.pieces[index - entry.first] ?? 1;
  }

  /** Show one loading notice while locating individual blocks. */
  public notice(index: number, piece: number): number | undefined {
    const entry = this.geometry.at(index);
    return (
      entry &&
      (this.#bands[entry.ordinal]?.start ?? 0) +
        Math.floor(piece / DIFF_BAND_BLOCKS) * DIFF_BAND_BLOCKS
    );
  }

  public end(index: number, kind: DiffLineKind): number {
    const entry = this.geometry.at(index);
    return entry?.kind === kind ? entry.end : index;
  }

  public mixed(index: number): Entry | undefined {
    const entry = this.geometry.at(index);
    return entry && !entry.kind ? entry : undefined;
  }

  /** While a deep link is pending, first navigate to the right band, then its
   * block, then the actual paired row. All three addresses are bounded seeks. */
  public offset(first: number, mode: DiffViewMode, signedLine: number): number {
    const entry = this.geometry.at(first);
    if (!entry) return 0;
    let offset = 0;
    for (const block of this.#held(entry) ?? []) {
      const start = signedLine < 0 ? block.oldStart : block.newStart;
      const count = signedLine < 0 ? block.oldLines : block.newLines;
      if (Math.abs(signedLine) >= start && Math.abs(signedLine) < start + count) {
        const lines = this.#text.get(block.offset);
        return offset + ((lines && this.#layouts.offset(lines, mode, signedLine)) ?? 0);
      }
      offset += mode === "split" ? block.split : block.lines;
    }
    return 0;
  }

  /** Persist the side actually present on a continuation of an asymmetric pair. */
  public signed(row: HunkBodyRow, mode: DiffViewMode): number | undefined {
    const entry = this.geometry.at(row.lineIndex);
    if (!entry) return;
    if (!entry.kind) {
      const location = windowAt(this.#held(entry) ?? [], row.lineIndex - entry.first, mode);
      const lines = location && this.#text.get(location.block.offset);
      if (!location || !lines) return location?.block.newStart ?? entry.band.newStart;
      const local = hunkBodyRowAt(this.#layouts.for(lines, mode), location.index);
      const line = local && lines[local.pairedLineIndex ?? local.lineIndex];
      return line?.headLineNumber ?? (line?.baseLineNumber && -line.baseLineNumber);
    }
    const pair = row.pairedLineIndex;
    const index =
      pair !== undefined && (row.piece ?? 0) < this.pieceCount(pair) ? pair : row.lineIndex;
    const line = this.position(index);
    return line?.headLineNumber ?? (line?.baseLineNumber && -line.baseLineNumber);
  }

  public position(index: number): DiffLine | undefined {
    const entry = this.geometry.at(index);
    if (!entry?.kind) return;
    const { kind, band, first } = entry;
    const delta = index - first;
    return {
      kind,
      ...(kind !== "insert" && { baseLineNumber: band.oldStart + delta }),
      ...(kind !== "delete" && { headLineNumber: band.newStart + delta }),
      ...(band.unterminated && delta === band.unified - 1 && { noNewlineAtEnd: true }),
      segments: [],
    };
  }

  public async window(
    row: HunkBodyRow,
    mode: DiffViewMode,
    partner: number | undefined,
    signal: AbortSignal,
  ): Promise<WindowLines> {
    const piece = row.piece ?? 0;
    const entry = this.geometry.at(row.lineIndex);
    if (!entry) throw new Error("The patch row has no block.");
    if (!entry.kind) {
      const blocks = await this.#blocks(entry, signal, 0);
      const location = windowAt(blocks, row.lineIndex - entry.first, mode);
      if (!location) throw new Error("The patch window is incomplete.");
      const lines = await this.#load(location.block, signal);
      const local = hunkBodyRowAt(this.#layouts.for(lines, mode), location.index);
      if (!local) throw new Error("The patch block has no such row.");
      return { lines, row: local };
    }
    const paired =
      partner !== undefined &&
      (mode === "split" || (this.pieceCount(row.lineIndex) === 1 && this.pieceCount(partner) === 1))
        ? partner
        : undefined;
    const [line, other] = await Promise.all([
      this.#side(row.lineIndex, piece, signal),
      paired === undefined ? undefined : this.#side(paired, piece, signal),
    ]);
    if (!line || !other) {
      const only = line ?? other;
      if (!only) throw new Error("The patch has no side.");
      return {
        lines: only.lines,
        row: {
          lineIndex: only.index,
          ...(row.missingNewline && { missingNewline: row.missingNewline }),
        },
      };
    }
    const [left, right] = line.first < other.first ? [line, other] : [other, line];
    // Two reads can start and finish at different positions within a
    // replacement. Pair only their intersection, preserving the shared lines.
    const before = Math.min(left.index, right.index);
    const after = Math.min(left.lines.length - left.index, right.lines.length - right.index);
    const count = before + after;
    let pairs = this.#pairs.get(left.lines);
    if (!pairs) {
      pairs = new WeakMap();
      this.#pairs.set(left.lines, pairs);
    }
    let lines = pairs.get(right.lines);
    if (!lines) {
      lines = [
        ...left.lines.slice(left.index - before, left.index + after),
        ...right.lines.slice(right.index - before, right.index + after),
      ];
      pairs.set(right.lines, lines);
    }
    return {
      lines,
      row: {
        lineIndex: before + (line === right && mode === "unified" ? count : 0),
        ...(mode === "split" && { pairedLineIndex: before + count }),
        ...(row.missingNewline && { missingNewline: row.missingNewline }),
      },
    };
  }

  #held(entry: Entry): readonly DiffBlock[] | undefined {
    const band = this.#bands[entry.ordinal];
    return this.#known ?? (band && this.source.held(band));
  }

  async #blocks(entry: Entry, signal: AbortSignal, piece: number): Promise<readonly DiffBlock[]> {
    const band = this.#bands[entry.ordinal];
    if (!band) throw new Error("The band no longer exists.");
    return this.#known ?? this.source.blocks(band, signal, piece);
  }

  async #side(index: number, piece: number, signal: AbortSignal): Promise<Side | undefined> {
    const entry = this.geometry.at(index);
    if (!entry || piece >= this.pieceCount(index)) return;
    const { band, first } = this.replacement
      ? await this.replacement.locate(this.source, index, signal)
      : entry;
    const blocks = this.#known ?? (await this.source.blocks(band, signal, piece));
    let local = index - first;
    if (band.pieces.length) {
      let part = piece % DIFF_BAND_BLOCKS;
      for (let n = 0; n < local; n++) part += band.pieces[n] ?? 0;
      const block = blocks[part];
      if (!block) throw new Error("No such continuation in this window.");
      return { lines: await this.#load(block, signal), index: 0, first: index };
    }
    for (const block of blocks) {
      if (local < block.lines)
        return { lines: await this.#load(block, signal), index: local, first: index - local };
      local -= block.lines;
    }
    throw new Error("The patch has no such line.");
  }

  #load(block: DiffBlock, signal: AbortSignal): Promise<readonly DiffLine[]> {
    return this.#text.read(block.offset, signal, async (reader) => {
      const bytes = await this.source.read(block.offset, block.length, reader);
      return decodeBlock(block, bytes);
    });
  }
}

interface WindowLines {
  readonly lines: readonly DiffLine[];
  readonly row: HunkBodyRow;
}

interface Side {
  readonly lines: readonly DiffLine[];
  readonly first: number;
  readonly index: number;
}

interface Entry extends HunkRange {
  readonly first: number;
  readonly lines: number;
  readonly split: number;
  readonly ordinal: number;
  readonly kind: DiffLineKind | undefined;
  readonly band: DiffBand;
  end: number;
}

class Geometry {
  public readonly range: HunkRange;
  public readonly generated: boolean;
  public readonly length: number;
  public readonly continuations: number;
  readonly #entries: Entry[] = [];

  public constructor(bands: readonly DiffBand[]) {
    const head = bands[0],
      last = bands.at(-1);
    if (!head || !last) throw new Error("A patch hunk has no bands.");
    this.generated = bands.some((band) => band.generated);
    let length = 0,
      continuations = 0;
    for (const [ordinal, band] of bands.entries()) {
      const oldLines = band.oldEnd - band.oldStart,
        newLines = band.newEnd - band.newStart;
      this.#entries.push({
        first: length,
        ordinal,
        band,
        oldStart: band.oldStart,
        newStart: band.newStart,
        oldLines,
        newLines,
        lines: band.unified,
        split: band.split,
        kind: !band.pieces.length && oldLines && newLines ? undefined : kindOf(oldLines, newLines),
        end: length + band.unified,
      });
      length += band.unified;
      continuations += band.pieces.length;
    }
    let next: Entry | undefined;
    for (let index = this.#entries.length - 1; index >= 0; index--) {
      const entry = this.#entries[index];
      if (!entry) continue;
      if (next && entry.kind && next.kind === entry.kind) entry.end = next.end;
      next = entry;
    }
    this.length = length;
    this.continuations = continuations;
    this.range = {
      oldStart: head.oldStart,
      newStart: head.newStart,
      oldLines: last.oldEnd - head.oldStart,
      newLines: last.newEnd - head.newStart,
    };
  }

  public pieces(apply: (index: number, count: number) => void): void {
    for (const entry of this.#entries)
      entry.band.pieces.forEach((count, index) => apply(entry.first + index, count));
  }

  public at(index: number): Entry | undefined {
    let low = 0,
      high = this.#entries.length;
    while (low < high) {
      const middle = Math.floor((high + low) / 2);
      const entry = this.#entries[middle];
      if (entry && entry.first <= index) low = middle + 1;
      else high = middle;
    }
    const entry = this.#entries[low - 1];
    return entry && index < entry.first + entry.lines ? entry : undefined;
  }
}

function windowAt(
  blocks: readonly DiffBlock[],
  index: number,
  mode: DiffViewMode,
): { block: DiffBlock; index: number } | undefined {
  for (const block of blocks) {
    const count = mode === "split" ? block.split : block.lines;
    if (index < count) return { block, index };
    index -= count;
  }
  return;
}
