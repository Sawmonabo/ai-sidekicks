// A file's summaries stay small even when every edited line is a separate hunk.
// Hold the individual checkpoints only while a window or direct link uses them.
import { DIFF_BAND_BLOCKS, type DiffBand, type DiffBlock } from "@ai-sidekicks/contracts/git/local";
import type { ReviewComparison } from "#renderer/store/session/composer-requests.js";
import type { DiffHunk } from "../model.js";
import { HunkPages, MountedWindows } from "./pages.js";

/** All bands in this file address one immutable selection. */
export class PatchSource {
  readonly #blocks = new MountedWindows<readonly DiffBlock[]>();
  readonly #bands: readonly DiffBand[];
  readonly #digest: string | undefined;
  readonly #length: number | undefined;
  #selection: Selection;

  public constructor(comparison: ReviewComparison, file: number, bands: readonly DiffBand[]) {
    this.#bands = bands;
    this.#digest = comparison.files[file]?.patchDigest;
    this.#length = comparison.files[file]?.patchBytes;
    this.#selection = selection(comparison, file, 0);
  }

  public get lost(): AbortSignal {
    return this.#selection.lost;
  }

  /** Keep mounted windows while binding future reads to the replacement selection.
   * File and checkpoint ordinals can move when a neighboring patch changes. */
  public replacement(
    comparison: ReviewComparison,
    file: number,
    bands: readonly DiffBand[],
  ): (() => void) | undefined {
    const next = comparison.files[file];
    if (
      this.lost.aborted ||
      !this.#digest ||
      !next ||
      this.#digest !== next.patchDigest ||
      this.#length !== next.patchBytes ||
      bands.length !== this.#bands.length
    )
      return;
    const shift = (bands[0]?.start ?? 0) - (this.#bands[0]?.start ?? 0);
    if (
      !bands.every((band, i) => {
        const held = this.#bands[i];
        return (
          held &&
          band.start === held.start + shift &&
          band.count === held.count &&
          band.hunk === held.hunk &&
          band.hunks === held.hunks &&
          band.gaps === held.gaps &&
          band.oldStart === held.oldStart &&
          band.newStart === held.newStart &&
          band.oldEnd === held.oldEnd &&
          band.newEnd === held.newEnd &&
          band.unified === held.unified &&
          band.split === held.split &&
          band.generated === held.generated &&
          band.unterminated === held.unterminated &&
          band.pieces.length === held.pieces.length &&
          band.pieces.every((n, j) => n === held.pieces[j])
        );
      })
    )
      return;
    return () => {
      this.#selection = selection(comparison, file, shift);
    };
  }

  public read(offset: number, length: number, signal: AbortSignal): Promise<Uint8Array> {
    return this.#read(signal, ({ bytes, file }) => bytes(file, offset, length, signal));
  }

  public held(band: DiffBand): readonly DiffBlock[] | undefined {
    return this.#blocks.get(band.start);
  }

  public blocks(band: DiffBand, signal: AbortSignal, piece = 0): Promise<readonly DiffBlock[]> {
    const first = piece - (piece % DIFF_BAND_BLOCKS);
    const start = band.start + first;
    const count = Math.min(DIFF_BAND_BLOCKS, band.count - first);
    return this.#blocks.read(start, signal, (reader) => {
      return this.#read(reader, async ({ blocks: load, file, shift }) => {
        const blocks = await load(start + shift, count, reader);
        if (blocks.length !== count || blocks.some((block) => block.file !== file))
          throw new Error("The file layout is incomplete.");
        return blocks;
      });
    });
  }

  // Retiring the previous selection also cancels requests that were in flight.
  async #read<T>(signal: AbortSignal, read: (selection: Selection) => Promise<T>): Promise<T> {
    for (;;) {
      const selected = this.#selection;
      try {
        return await read(selected);
      } catch (error) {
        if (signal.aborted || selected === this.#selection) throw error;
      }
    }
  }
}

/** Adjacent complete hunks. Each has one block, with no cross-boundary pairing. */
export class HunkBatch {
  public readonly band: DiffBand;
  public readonly source: PatchSource;
  readonly #windows = new MountedWindows<readonly DiffHunk[]>();

  public constructor(band: DiffBand, source: PatchSource) {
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
      const blocks = await this.source.blocks(this.band, reader);
      let head = this.band.newStart,
        base = this.band.oldStart;
      return blocks.map((block, index) => {
        const first = block.newStart;
        const gap = first - head;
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
          batch: this,
          pages: new HunkPages([band], this.source, block),
          ...(gap > 0 && { gap: { head, base, count: gap } }),
        };
        head = band.newEnd;
        base = band.oldEnd;
        return hunk;
      });
    });
  }
}

/** Each mounted group substitutes its real hunk coordinates in the same file. */
export function expandBatch(
  original: DiffHunk,
  loaded: readonly DiffHunk[],
  hasContext: boolean,
): readonly DiffHunk[] {
  return loaded.map((part, index) => {
    const { gap, ...body } = part;
    const before = index === 0 ? original.gap : gap;
    return hasContext && before ? { ...body, gap: before } : body;
  });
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

interface Selection extends Pick<ReviewComparison, "bytes" | "blocks" | "lost"> {
  readonly file: number;
  readonly shift: number;
}

function selection(
  { bytes, blocks, lost }: ReviewComparison,
  file: number,
  shift: number,
): Selection {
  return { bytes, blocks, lost, file, shift };
}
