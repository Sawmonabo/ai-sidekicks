// A deletion followed by an insertion may cross any number of layout pages.
// Keep the two totals and one seek point per page, even for one giant hunk.
import { DIFF_BAND_BLOCKS, type DiffBand } from "@ai-sidekicks/contracts/git/local";
import { MountedWindows } from "../windows.js";
import type { PatchSource } from "./source.js";
import { Continuations } from "./row-layout.js";

/** The uninterrupted change whose two sides must be paired across page boundaries. */
export class Replacement {
  public readonly unified: Continuations = new Continuations();
  readonly #split = new Continuations();
  readonly #windows = new MountedWindows<readonly DiffBand[]>();
  readonly #seeks: Seek[] = [];
  readonly #sides: DiffBand[] = [];
  #lines = 0;
  #removed = 0;
  #cursor = 0;

  public get split(): Continuations {
    return this.#sides.length < 2 ? this.unified : this.#split;
  }

  public get sides(): readonly DiffBand[] {
    return this.#sides;
  }

  public append(band: DiffBand, ordinal: number): void {
    const previous = this.#sides.at(-1);
    const removed = band.newEnd === band.newStart;
    const seek = this.#seeks.at(-1);
    if (!seek || seek.count === DIFF_BAND_BLOCKS)
      this.#seeks.push({ line: this.#lines, first: ordinal, count: 1 });
    else seek.count++;
    if (previous && (previous.newEnd === previous.newStart) === removed) {
      this.#sides[this.#sides.length - 1] = {
        ...previous,
        count: previous.count + band.count,
        unified: previous.unified + band.unified,
        split: previous.split + band.split,
        oldEnd: band.oldEnd,
        newEnd: band.newEnd,
        generated: previous.generated || band.generated,
        unterminated: band.unterminated,
      };
    } else this.#sides.push({ ...band, pieces: [] });
    for (const [offset, parts] of band.pieces.entries()) {
      const index = this.#lines + offset;
      this.unified.append(index, parts);
      if (!removed && this.#removed) {
        this.#merge(index - this.#removed);
        this.#split.append(index - this.#removed, parts);
      }
    }
    this.#lines += band.unified;
    if (removed) this.#removed = this.#lines;
  }

  public finish(): void {
    if (this.#sides.length === 2) this.#merge(this.#removed);
  }

  public async locate(
    source: PatchSource,
    index: number,
    signal: AbortSignal,
  ): Promise<{ readonly band: DiffBand; readonly first: number }> {
    let low = 0,
      high = this.#seeks.length;
    while (low < high) {
      const middle = Math.floor((low + high) / 2);
      if ((this.#seeks[middle]?.line ?? Infinity) <= index) low = middle + 1;
      else high = middle;
    }
    const seek = this.#seeks[low - 1];
    if (!seek) throw new Error("The replacement has no such line.");
    const bands = await this.#windows.read(seek.first, signal, async (reader) => {
      const bands: DiffBand[] = [];
      for await (const band of source.bands(seek.first, seek.count, reader)) bands.push(band);
      return bands;
    });
    let first = seek.line;
    for (const band of bands) {
      if (index < first + band.unified) return { band, first };
      first += band.unified;
    }
    throw new Error("The replacement layout is incomplete.");
  }

  #merge(through: number): void {
    for (;;) {
      const entry = this.unified.entry(this.#cursor);
      if (!entry || entry.logical >= this.#removed || entry.logical > through) return;
      this.#split.append(entry.logical, entry.extra + 1);
      this.#cursor++;
    }
  }
}

interface Seek {
  readonly line: number;
  readonly first: number;
  count: number;
}
