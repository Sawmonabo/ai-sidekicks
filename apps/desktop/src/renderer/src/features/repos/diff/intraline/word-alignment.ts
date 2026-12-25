// One replaced line pair, segmented at Unicode word boundaries and aligned by the same
// bounded sequence comparison as saved-file lines.

import { alignedRuns, type RunKind } from "../alignment.js";
import { wholeLineSegments, type DiffIntralineSegment } from "../model.js";

/** Both sides of one line pair's comparison, from the one alignment. */
export interface IntralineSegmentPair {
  readonly deleted: readonly DiffIntralineSegment[];
  readonly inserted: readonly DiffIntralineSegment[];
}

/**
 * Segment one changed line pair at its word boundaries, for both sides from one comparison,
 * so the two highlights cannot disagree about which words survived. Whitespace runs are tokens,
 * so an indentation change stays visible.
 */
export function intralineSegments(previousText: string, nextText: string): IntralineSegmentPair {
  const previousWords = wordsOf(previousText);
  const nextWords = wordsOf(nextText);
  const deleted: DiffIntralineSegment[] = [];
  const inserted: DiffIntralineSegment[] = [];
  for (const run of alignedRuns(previousWords, nextWords)) {
    if (run.kind !== "added") {
      appendSegment(deleted, previousWords, run.previousStart, run.previousEnd, run.kind);
    }
    if (run.kind !== "removed") {
      appendSegment(inserted, nextWords, run.nextStart, run.nextEnd, run.kind);
    }
  }
  return {
    deleted: deleted.length === 0 ? wholeLineSegments("") : deleted,
    inserted: inserted.length === 0 ? wholeLineSegments("") : inserted,
  };
}

function wordsOf(text: string): readonly string[] {
  // An identifier can mix scripts, digits and combining marks. Keep whitespace runs
  // intact and take other punctuation and symbols one Unicode code point at a time.
  return text.match(/[\p{ID_Continue}$\u200c\u200d]+|\s+|./gu) ?? [];
}

/** Append one side's words as a segment, joined to the last one when it is of the same kind. */
function appendSegment(
  segments: DiffIntralineSegment[],
  words: readonly string[],
  start: number,
  end: number,
  kind: RunKind,
): void {
  if (start === end) {
    return;
  }
  const text = words.slice(start, end).join("");
  const changed = kind !== "kept";
  const last = segments.at(-1);
  if (last !== undefined && last.changed === changed) {
    segments[segments.length - 1] = { text: last.text + text, changed };
    return;
  }
  segments.push({ text, changed });
}
