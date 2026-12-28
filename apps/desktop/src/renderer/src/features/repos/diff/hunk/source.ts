import {
  DIFF_BAND_BLOCKS,
  type DiffBand,
  type DiffBlock,
  type DiffCatalogFile,
} from "@ai-sidekicks/contracts/git/local";
import { HIGHLIGHT_SOURCE_MAX_BYTES } from "@ai-sidekicks/contracts/highlight";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import type { ReviewComparison } from "#renderer/store/review-comparison.js";
import { diffLineText, wholeLineSegments, type DiffLine } from "../line.js";
import { MountedWindows } from "../windows.js";
import { decodeBlock, type HunkRange } from "./lines.js";

/** A consecutive region of one selected patch. Pure insertions can advance the
 * signed head cursor without loading text when only the original file fits. */
export interface PatchRegion extends HunkRange {
  readonly lines?: readonly DiffLine[];
  readonly unterminated?: boolean;
}

/** All bands in this file address one immutable selection. */
export class PatchSource {
  readonly #blocks = new MountedWindows<readonly DiffBlock[]>();
  readonly #bands: readonly DiffBand[];
  readonly #count: number;
  readonly #digest: string | undefined;
  readonly #length: number | undefined;
  #selection: Selection;
  #lossHandlers: Set<() => void> | undefined;

  public constructor(
    comparison: ReviewComparison,
    file: number,
    entry: DiffCatalogFile,
    bands: readonly DiffBand[],
  ) {
    this.#bands = bands;
    this.#count = entry.bandCount;
    this.#digest = entry.file.patchDigest;
    this.#length = entry.file.patchBytes;
    this.#selection = selection(comparison, file, entry.firstBand, 0);
  }

  public get lost(): AbortSignal {
    return this.#selection.lost;
  }

  /** A mounted read can outlive an individual comparison of the same bytes. */
  public onLoss(until: AbortSignal, cancel: () => void): void {
    if (until.aborted) return;
    if (this.lost.aborted) return cancel();
    this.#lossHandlers ??= new Set();
    this.#lossHandlers.add(cancel);
    this.lost.addEventListener("abort", cancel, { once: true });
    until.addEventListener(
      "abort",
      () => {
        this.lost.removeEventListener("abort", cancel);
        this.#lossHandlers?.delete(cancel);
        if (!this.#lossHandlers?.size) this.#lossHandlers = undefined;
      },
      { once: true },
    );
  }

  /** Keep mounted windows while binding future reads to the replacement selection.
   * File and checkpoint ordinals can move when a neighboring patch changes. */
  public replacement(
    comparison: ReviewComparison,
    file: number,
    entry: DiffCatalogFile,
    bands: readonly DiffBand[],
  ): (() => void) | undefined {
    const next = entry.file;
    if (
      this.#count !== entry.bandCount ||
      this.lost.aborted ||
      !this.#digest ||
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
      const previous = this.lost;
      this.#selection = selection(comparison, file, entry.firstBand, shift);
      if (this.#lossHandlers) {
        for (const cancel of this.#lossHandlers) {
          previous.removeEventListener("abort", cancel);
          this.lost.addEventListener("abort", cancel, { once: true });
        }
      }
    };
  }

  /** Layout starts are file-relative. A rebind moves both the band and block origins. */
  public async *bands(first: number, count: number, signal: AbortSignal): AsyncGenerator<DiffBand> {
    const end = first + count;
    if (end > this.#count) throw new Error("The layout is incomplete.");
    while (first < end) {
      signal.throwIfAborted();
      const page =
        this.#count === this.#bands.length
          ? this.#bands.slice(first)
          : await this.#read(signal, async ({ layout, file, shift, origin }) => {
              const page = await layout(origin + first, signal);
              const entries = page.slice(0, end - first);
              if (entries.some((band) => band.file !== file))
                throw new Error("The layout has changed.");
              return shift
                ? entries.map((band) => ({ ...band, start: band.start - shift }))
                : entries;
            });
      if (!page.length) throw new Error("The layout is incomplete.");
      for (const band of page) {
        signal.throwIfAborted();
        yield band;
        if (++first === end) return;
      }
    }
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

  /** Reuse mounted checkpoints one band at a time. The optional color pass never
   * holds a reader for the entire file or seeks through an oversized insertion. */
  public async *regions(skipInsertions: boolean, signal: AbortSignal): AsyncGenerator<PatchRegion> {
    for await (const band of this.bands(0, this.#count, signal)) {
      signal.throwIfAborted();
      if ((skipInsertions && band.oldEnd === band.oldStart) || band.count > DIFF_BAND_BLOCKS) {
        // Only one oversized logical line can span more than a page of checkpoints.
        yield {
          oldStart: band.oldStart,
          newStart: band.newStart,
          oldLines: band.oldEnd - band.oldStart,
          newLines: band.newEnd - band.newStart,
          unterminated: band.unterminated,
        };
        continue;
      }
      const scope = new ReadScope();
      try {
        const blocks = await this.blocks(band, AbortSignal.any([signal, scope.openRound().signal]));
        let first = 0;
        let bytes: Uint8Array | undefined;
        let offset = 0;
        let old = band.oldStart;
        let head = band.newStart;
        for (let line = 0; first < blocks.length; line++) {
          signal.throwIfAborted();
          const block = blocks[first];
          const count = band.pieces[line] ?? 1;
          const last = blocks[first + count - 1];
          if (
            !block ||
            !last ||
            (first === 0 && (block.oldStart !== old || block.newStart !== head))
          )
            throw new Error("The patch band is incomplete.");
          const { oldStart, newStart, oldLines, newLines } = block;
          old = oldStart + oldLines;
          head = newStart + newLines;
          first += count;
          const end = last.offset + last.length;
          if ((skipInsertions && !oldLines) || end - block.offset > HIGHLIGHT_SOURCE_MAX_BYTES) {
            yield { oldStart, newStart, oldLines, newLines, unterminated: last.unterminated };
            continue;
          }
          // Coalesce small adjacent hunks into one bounded byte request. Never
          // read across a skipped insertion just to reach another old line.
          if (!bytes || end > offset + bytes.length) {
            offset = block.offset;
            let until = end;
            for (let i = first; i < blocks.length; i++) {
              const next = blocks[i];
              if (
                !next ||
                (skipInsertions && !next.oldLines) ||
                next.offset + next.length - offset > HIGHLIGHT_SOURCE_MAX_BYTES
              )
                break;
              until = next.offset + next.length;
            }
            bytes = await this.read(offset, until - offset, signal);
            signal.throwIfAborted();
          }
          const lines = regionLines(blocks.slice(first - count, first), bytes, offset);
          if ((lines.at(-1)?.noNewlineAtEnd === true) !== last.unterminated)
            throw new Error("The patch ending changed.");
          yield { oldStart, newStart, oldLines, newLines, lines };
        }
        if (old !== band.oldEnd || head !== band.newEnd)
          throw new Error("The patch band ends on the wrong line.");
      } finally {
        scope.abandon();
      }
    }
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

interface Selection extends Pick<ReviewComparison, "bytes" | "blocks" | "layout" | "lost"> {
  readonly origin: number;
  readonly file: number;
  readonly shift: number;
}

function selection(
  { bytes, blocks, layout, lost }: ReviewComparison,
  file: number,
  origin: number,
  shift: number,
): Selection {
  return { bytes, blocks, layout, lost, file, origin, shift };
}

function regionLines(
  blocks: readonly DiffBlock[],
  bytes: Uint8Array,
  offset: number,
): readonly DiffLine[] {
  const first = blocks[0];
  if (!first) throw new Error("The patch region has no lines.");
  const decode = (block: DiffBlock) =>
    decodeBlock(block, bytes.subarray(block.offset - offset, block.offset + block.length - offset));
  if (first.column === undefined && blocks.length === 1) return decode(first);
  let text = "";
  let start = first.offset;
  let initial: DiffLine | undefined;
  for (const block of blocks) {
    if (
      block.offset !== start ||
      block.column !== text.length ||
      block.oldStart !== first.oldStart ||
      block.newStart !== first.newStart ||
      block.oldLines !== first.oldLines ||
      block.newLines !== first.newLines ||
      (block.unterminated && block !== blocks.at(-1))
    )
      throw new Error("A patch continuation has changed.");
    const line = decode(block)[0];
    if (!line) throw new Error("A patch continuation is missing.");
    initial ??= line;
    text += diffLineText(line);
    start += block.length;
  }
  if (!initial) throw new Error("The patch region is empty.");
  return [
    {
      ...initial,
      segments: wholeLineSegments(text),
      ...(blocks.at(-1)?.unterminated && { noNewlineAtEnd: true }),
    },
  ];
}
