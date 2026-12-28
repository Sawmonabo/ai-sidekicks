// A file's summaries stay small even when every edited line is a separate hunk.
// Hold the individual checkpoints only while a window or direct link uses them.
import type { DiffBand } from "@ai-sidekicks/contracts/git/local";
import type { ContextStart, DiffLine } from "../line.js";
import { MountedWindows } from "../windows.js";
import { HunkPages } from "./pages.js";
import type { PatchSource } from "./source.js";

/** One hunk plus its preceding context, either supplied inline or read from a pinned side. */
export interface DiffHunk {
  /** The patch's original range header, kept for identity and never drawn as code. */
  readonly header: string;
  readonly gap?: ContextStart & { readonly count: number };
  /** The hidden context lines above this hunk, nearest-last. */
  readonly precedingContext: readonly DiffLine[];
  readonly lines: readonly DiffLine[];
  /** Blocks of a comparison too large to hold as individual lines. */
  readonly pages?: HunkPages;
  /** Original hunk address, unchanged when adjacent summaries become readable. */
  readonly ordinal?: number;
  /** A continuation within one hunk has no separator or extra logical ordinal. */
  readonly fragment?: number;
  /** Mounted ancestors retain the readers supplying this interval. */
  readonly parents?: readonly HunkBatch[] | undefined;
  /** Consecutive layout summaries or complete hunks sharing one visible read. */
  readonly batch?: HunkBatch;
}

/** One visible read, either a layout interval or a band of complete hunks. */
export class HunkBatch {
  public readonly band: DiffBand;
  public readonly source: PatchSource;
  public readonly deferred: boolean;
  readonly #windows = new MountedWindows<readonly DiffHunk[]>();
  readonly #open: ((signal: AbortSignal) => Promise<readonly DiffHunk[]>) | undefined;

  public constructor(
    band: DiffBand,
    source: PatchSource,
    open?: (signal: AbortSignal) => Promise<readonly DiffHunk[]>,
    deferred = false,
  ) {
    this.#open = open;
    this.deferred = deferred;
    this.band = band;
    this.source = source;
  }

  public length(split: boolean, context: boolean): number {
    return (
      (split ? this.band.split : this.band.unified) +
      (context ? this.band.gaps : this.band.hunks - 1)
    );
  }

  public load(signal: AbortSignal): Promise<readonly DiffHunk[]> {
    return this.#windows.read(this.band.start, signal, async (reader) => {
      if (this.#open) return this.#open(reader);
      const blocks = await this.source.blocks(this.band, reader);
      return blocks.map((block, index) => {
        const first = block.newStart;
        const band: DiffBand = {
          file: block.file,
          start: this.band.start + index,
          count: 1,
          hunk: this.band.hunk + index,
          hunks: 1,
          gaps: 0,
          oldStart: block.oldStart,
          newStart: first,
          oldEnd: block.oldStart + block.oldLines,
          newEnd: first + block.newLines,
          unified: block.lines,
          split: block.split,
          pieces: [],
          generated: block.generated,
          unterminated: block.unterminated,
        };
        const hunk: DiffHunk = {
          header: "",
          lines: [],
          precedingContext: [],
          ordinal: band.hunk,
          pages: new HunkPages([band], this.source, block),
        };
        return hunk;
      });
    });
  }
}

/** Every checkpoint, including the first unexpanded group, shares this file reader. */
export function patchSource(hunks: readonly DiffHunk[]): PatchSource | undefined {
  const first = hunks[0];
  return (first?.pages ?? first?.batch)?.source;
}

/** Advance only the sides of each hunk that are present. Loading a group
 * inherits the original gap, so a continuation cannot add a separator. */
export function contextRanges(
  hunks: readonly DiffHunk[],
  hasContext: boolean,
  original?: DiffHunk,
): { readonly hunks: readonly DiffHunk[]; readonly tail: ContextStart } {
  let head = 1,
    base = 1;
  const parents = original?.batch ? [...(original.parents ?? []), original.batch] : undefined;
  const indexed = hunks.map((part, index) => {
    const range = part.pages?.range;
    const band = part.batch?.band;
    const first = part.lines[0];
    const start =
      range?.newStart ??
      band?.newStart ??
      first?.headLineNumber ??
      head + (first?.baseLineNumber ?? base) - base;
    const before =
      index === 0 && original
        ? original.gap
        : start > head
          ? { base, head, count: start - head }
          : undefined;
    if (range) {
      head = range.newStart + range.newLines;
      base = range.oldStart + range.oldLines;
    } else if (band) {
      head = band.newEnd;
      base = band.oldEnd;
    } else {
      base += start - head;
      head = start;
      for (const line of part.lines) {
        if (line.headLineNumber !== undefined) head++;
        if (line.baseLineNumber !== undefined) base++;
      }
    }
    if (!parents && (!hasContext || !before)) return part;
    return {
      ...part,
      ...(parents && { parents }),
      ...(index === 0 && original?.fragment !== undefined && { fragment: original.fragment }),
      ...(hasContext && before && { gap: before }),
    };
  });
  return { hunks: indexed, tail: { head, base } };
}

/** Only the outer summaries are needed to project folded files. */
export function indexPatch(bands: readonly DiffBand[], source: PatchSource): readonly DiffHunk[] {
  const hunks: DiffHunk[] = [];
  let first = 0;
  while (first < bands.length) {
    const band = bands[first];
    if (!band) throw new Error("The patch has no coordinates.");
    let end = first + 1;
    while (end < bands.length && bands[end]?.hunk === band.hunk) end++;
    const layout =
      band.hunks > 1
        ? { batch: new HunkBatch(band, source) }
        : { pages: new HunkPages(bands.slice(first, end), source) };
    hunks.push({ header: "", ordinal: band.hunk, precedingContext: [], lines: [], ...layout });
    first = end;
  }
  return hunks;
}
