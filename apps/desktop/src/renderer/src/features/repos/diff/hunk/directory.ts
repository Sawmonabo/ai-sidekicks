// Above a single page the patch directory is sparse. Each entry describes
// enough complete change runs to skip them in either view without loading text.
import { DIFF_BAND_BLOCKS, type DiffBand } from "@ai-sidekicks/contracts/git/local";
import type { DiffHunk } from "../model.js";
import { HunkBatch, indexPatch, type PatchSource } from "./bands.js";
import { HunkPages } from "./pages.js";
import { Replacement } from "./replacement.js";

/** Keep just the endpoints until a large file's body is actually needed. */
export function indexDirectory(
  bands: readonly DiffBand[],
  source: PatchSource,
  count: number,
): readonly DiffHunk[] {
  if (bands.length === count) return indexPatch(bands, source);
  const first = bands[0],
    last = bands.at(-1);
  if (!first || !last) throw new Error("The patch has no layout.");
  const band = {
    ...first,
    oldEnd: last.oldEnd,
    newEnd: last.newEnd,
    hunks: last.hunk + last.hunks,
    generated: first.generated || last.generated,
    unified: count,
    split: Math.ceil(count / 2),
    gaps: 0,
  };
  return [
    placeholder(new HunkBatch(band, source, (signal) => directory(source, count, signal), true)),
  ];
}

function placeholder(batch: HunkBatch): DiffHunk {
  return { header: "", lines: [], precedingContext: [], ordinal: batch.band.hunk, batch };
}

async function directory(
  source: PatchSource,
  count: number,
  signal: AbortSignal,
): Promise<readonly DiffHunk[]> {
  const hunks: DiffHunk[] = [];
  let prior: DiffBand | undefined;
  let previous: DiffBand | undefined;
  let start = 0;
  let bands: DiffBand[] = [];
  let replacement: Replacement | undefined;
  let cut = 0;

  function publish(hunk: DiffHunk, first: DiffBand, last: DiffBand): void {
    hunks.push({
      ...hunk,
      ...(prior && prior.hunk === first.hunk && { fragment: first.start }),
    });
    prior = last;
  }

  function flushRegular(size: number): void {
    const slice = bands.splice(0, size);
    const first = slice[0],
      last = slice.at(-1);
    if (!first || !last) throw new Error("The patch interval is missing.");
    const offset = start;
    const batch = new HunkBatch(summary(slice, first, last), source, async (reader) => {
      const active: DiffBand[] = [];
      for await (const band of source.bands(offset, size, reader)) active.push(band);
      return indexPatch(active, source);
    });
    publish(placeholder(batch), first, last);
    start += size;
    cut = 0;
  }

  function flushReplacement(): void {
    const first = replacement?.sides[0],
      last = replacement?.sides.at(-1);
    if (!replacement || !first || !last) throw new Error("The replacement is missing.");
    replacement.finish();
    const pages = new HunkPages(replacement.sides, source, undefined, replacement);
    publish(
      { header: "", lines: [], precedingContext: [], ordinal: first.hunk, pages },
      first,
      last,
    );
    replacement = undefined;
  }

  for await (const band of source.bands(0, count, signal)) {
    if (previous && previous.start + previous.count !== band.start)
      throw new Error("The patch checkpoints are incomplete.");
    const restart =
      previous && (band.newStart < previous.newEnd || band.oldStart < previous.oldEnd);
    const boundary = !previous || independent(previous, band);
    if (replacement && boundary) flushReplacement();
    if (bands.length && restart) flushRegular(bands.length);
    if (boundary) cut = bands.length;
    if (bands.length === DIFF_BAND_BLOCKS) {
      if (cut) flushRegular(cut);
      else {
        // There is no safe cut inside one replacement. Retain seek points
        // instead of accumulating its complete sequence of old and new bands.
        replacement = new Replacement();
        for (const part of bands) replacement.append(part, start++);
        bands = [];
      }
    }
    if (replacement) replacement.append(band, start++);
    else bands.push(band);
    previous = band;
  }
  if (replacement) flushReplacement();
  if (bands.length) flushRegular(bands.length);
  return hunks;
}

// Only adjacent pure removals and additions in one hunk can be paired
// across bands. A mixed checkpoint already includes both halves of each run.
function independent(previous: DiffBand, band: DiffBand): boolean {
  return (
    previous.hunk !== band.hunk ||
    (previous.oldEnd !== previous.oldStart && previous.newEnd !== previous.newStart) ||
    (band.oldEnd !== band.oldStart && band.newEnd !== band.newStart) ||
    (previous.oldEnd === previous.oldStart && band.newEnd === band.newStart)
  );
}

function summary(bands: readonly DiffBand[], first: DiffBand, last: DiffBand): DiffBand {
  let unified = 0,
    split = 0,
    gaps = 0;
  let run: Replacement | undefined;
  let prior: DiffBand | undefined;
  function finishRun(): void {
    if (!run) return;
    run.finish();
    const sides = run.sides;
    unified += (sides[0]?.unified ?? 0) + (sides[1]?.unified ?? 0) + run.unified.total;
    split += Math.max(sides[0]?.unified ?? 0, sides[1]?.unified ?? 0) + run.split.total;
    run = undefined;
  }
  for (const [index, band] of bands.entries()) {
    gaps += band.gaps + Number(!!prior && band.newStart > prior.newEnd);
    if (prior && independent(prior, band)) finishRun();
    const next = bands[index + 1];
    if (run || (next && !independent(band, next))) {
      run ??= new Replacement();
      run.append(band, index);
    } else {
      const extra = band.pieces.length ? band.count - band.unified : 0;
      unified += band.unified + extra;
      split += band.split + extra;
    }
    prior = band;
  }
  finishRun();
  return {
    ...first,
    hunks: last.hunk + last.hunks - first.hunk,
    oldEnd: last.oldEnd,
    newEnd: last.newEnd,
    generated: bands.some((band) => band.generated),
    unified,
    split,
    gaps,
  };
}
