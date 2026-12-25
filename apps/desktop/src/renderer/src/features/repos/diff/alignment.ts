// Patience alignment with bounded Myers searches between anchors. The unit can be
// a whole source line or one word. Even the fallback preserves both complete inputs.

import { diffArrays } from "diff/lib/diff/array.js";

/**
 * The largest product of two stretch lengths, in tokens, Myers aligns without first splitting at
 * unique tokens: past it the quadratic worst case outgrows a frame.
 */
const EXACT_ALIGNMENT_TOKEN_PRODUCT = 65_536;

/**
 * The work, in tokens walked, the Myers fallback may spend on a stretch with no unique token: its
 * edit bound is this over the stretch's length, so the fallback stays linear in the stretch.
 */
const FALLBACK_ALIGNMENT_TOKEN_WORK = 4_000_000;

/** What one run of tokens is: carried over, or on one side only. */
export type RunKind = "kept" | "removed" | "added";

/** One run of the alignment, as token ranges on each side (end exclusive). */
export interface AlignedRun {
  readonly kind: RunKind;
  readonly previousStart: number;
  readonly previousEnd: number;
  readonly nextStart: number;
  readonly nextEnd: number;
}

/**
 * The runs aligning two token lists, in order. A stack of pending steps rather than recursion,
 * so a deeply nested split cannot exhaust the call stack.
 */
export function alignedRuns(previous: readonly string[], next: readonly string[]): AlignedRun[] {
  const runs: AlignedRun[] = [];
  const pending: AlignmentStep[] = [
    {
      step: "stretch",
      stretch: {
        previousStart: 0,
        previousEnd: previous.length,
        nextStart: 0,
        nextEnd: next.length,
      },
    },
  ];
  for (let item = pending.pop(); item !== undefined; item = pending.pop()) {
    if (item.step === "run") {
      runs.push(item.run);
      continue;
    }
    // Pushed in reverse, so they pop in order.
    pending.push(...stepsFor(previous, next, item.stretch).reverse());
  }
  return runs;
}

/** A stretch still to align: token ranges on each side, end exclusive. */
interface Stretch {
  readonly previousStart: number;
  readonly previousEnd: number;
  readonly nextStart: number;
  readonly nextEnd: number;
}

/** Work left to do, in output order: a stretch to align, or a run already settled. */
type AlignmentStep = { readonly step: "stretch"; readonly stretch: Stretch } | AlignedRunStep;

interface AlignedRunStep {
  readonly step: "run";
  readonly run: AlignedRun;
}

/** One stretch's alignment, as settled runs and smaller stretches, in order. */
function stepsFor(
  previous: readonly string[],
  next: readonly string[],
  stretch: Stretch,
): AlignmentStep[] {
  let { previousStart, previousEnd, nextStart, nextEnd } = stretch;
  const head = previousStart;
  while (
    previousStart < previousEnd &&
    nextStart < nextEnd &&
    previous[previousStart] === next[nextStart]
  ) {
    previousStart += 1;
    nextStart += 1;
  }
  const headLength = previousStart - head;
  let tailLength = 0;
  while (
    previousEnd > previousStart &&
    nextEnd > nextStart &&
    previous[previousEnd - 1] === next[nextEnd - 1]
  ) {
    previousEnd -= 1;
    nextEnd -= 1;
    tailLength += 1;
  }

  const steps: AlignmentStep[] = [];
  if (headLength > 0) {
    steps.push(keptStep(previousStart - headLength, nextStart - headLength, headLength));
  }
  steps.push(...middleSteps(previous, next, { previousStart, previousEnd, nextStart, nextEnd }));
  if (tailLength > 0) {
    steps.push(keptStep(previousEnd, nextEnd, tailLength));
  }
  return steps;
}

/** The middle of a stretch, its common head and tail already taken off. */
function middleSteps(
  previous: readonly string[],
  next: readonly string[],
  stretch: Stretch,
): AlignmentStep[] {
  const previousLength = stretch.previousEnd - stretch.previousStart;
  const nextLength = stretch.nextEnd - stretch.nextStart;
  if (previousLength === 0 && nextLength === 0) {
    return [];
  }
  if (previousLength === 0 || nextLength === 0) {
    return [{ step: "run", run: { kind: previousLength === 0 ? "added" : "removed", ...stretch } }];
  }
  if (previousLength * nextLength <= EXACT_ALIGNMENT_TOKEN_PRODUCT) {
    return myersSteps(previous, next, stretch, undefined);
  }
  const anchors = uniqueTokenAnchors(previous, next, stretch);
  if (anchors.length === 0) {
    const editBound = Math.max(
      1,
      Math.floor(FALLBACK_ALIGNMENT_TOKEN_WORK / (previousLength + nextLength)),
    );
    return myersSteps(previous, next, stretch, editBound);
  }
  const steps: AlignmentStep[] = [];
  let previousCursor = stretch.previousStart;
  let nextCursor = stretch.nextStart;
  for (const anchor of anchors) {
    steps.push({
      step: "stretch",
      stretch: {
        previousStart: previousCursor,
        previousEnd: anchor.previousIndex,
        nextStart: nextCursor,
        nextEnd: anchor.nextIndex,
      },
    });
    steps.push(keptStep(anchor.previousIndex, anchor.nextIndex, 1));
    previousCursor = anchor.previousIndex + 1;
    nextCursor = anchor.nextIndex + 1;
  }
  steps.push({
    step: "stretch",
    stretch: {
      previousStart: previousCursor,
      previousEnd: stretch.previousEnd,
      nextStart: nextCursor,
      nextEnd: stretch.nextEnd,
    },
  });
  return steps;
}

/**
 * A stretch aligned by jsdiff's Myers differ, exactly, or within `editBound` edits. Past the
 * bound the stretch is one removal and one addition.
 */
function myersSteps(
  previous: readonly string[],
  next: readonly string[],
  stretch: Stretch,
  editBound: number | undefined,
): AlignmentStep[] {
  const previousSlice = previous.slice(stretch.previousStart, stretch.previousEnd);
  const nextSlice = next.slice(stretch.nextStart, stretch.nextEnd);
  const changes =
    editBound === undefined
      ? diffArrays(previousSlice, nextSlice)
      : diffArrays(previousSlice, nextSlice, { maxEditLength: editBound });
  if (changes === undefined) {
    return [
      { step: "run", run: { kind: "removed", ...stretch, nextEnd: stretch.nextStart } },
      { step: "run", run: { kind: "added", ...stretch, previousStart: stretch.previousEnd } },
    ];
  }
  const steps: AlignmentStep[] = [];
  let previousCursor = stretch.previousStart;
  let nextCursor = stretch.nextStart;
  for (const change of changes) {
    const kind: RunKind = change.added ? "added" : change.removed ? "removed" : "kept";
    const previousCount = kind === "added" ? 0 : change.count;
    const nextCount = kind === "removed" ? 0 : change.count;
    steps.push({
      step: "run",
      run: {
        kind,
        previousStart: previousCursor,
        previousEnd: previousCursor + previousCount,
        nextStart: nextCursor,
        nextEnd: nextCursor + nextCount,
      },
    });
    previousCursor += previousCount;
    nextCursor += nextCount;
  }
  return steps;
}

/** A token that occurs once on each side of a stretch, at its index on each. */
interface TokenAnchor {
  readonly previousIndex: number;
  readonly nextIndex: number;
}

/**
 * The tokens occurring exactly once on each side of a stretch, as the longest run of them in the
 * same order on both sides (patience sorting, `O(k log k)` in the `k` candidates).
 */
function uniqueTokenAnchors(
  previous: readonly string[],
  next: readonly string[],
  stretch: Stretch,
): TokenAnchor[] {
  const occurrences = new Map<string, TokenOccurrence>();
  for (let index = stretch.previousStart; index < stretch.previousEnd; index += 1) {
    const token = previous[index] ?? "";
    const occurrence = occurrences.get(token);
    if (occurrence === undefined) {
      occurrences.set(token, {
        previousCount: 1,
        previousIndex: index,
        nextCount: 0,
        nextIndex: -1,
      });
    } else {
      occurrence.previousCount += 1;
    }
  }
  for (let index = stretch.nextStart; index < stretch.nextEnd; index += 1) {
    const occurrence = occurrences.get(next[index] ?? "");
    if (occurrence !== undefined) {
      occurrence.nextCount += 1;
      occurrence.nextIndex = index;
    }
  }
  const candidates: TokenAnchor[] = [];
  for (let index = stretch.previousStart; index < stretch.previousEnd; index += 1) {
    const occurrence = occurrences.get(previous[index] ?? "");
    if (occurrence !== undefined && occurrence.previousCount === 1 && occurrence.nextCount === 1) {
      candidates.push({ previousIndex: index, nextIndex: occurrence.nextIndex });
    }
  }
  return longestIncreasingRun(candidates);
}

/** How often a token occurs on each side of a stretch, and where it last did. */
interface TokenOccurrence {
  previousCount: number;
  previousIndex: number;
  nextCount: number;
  nextIndex: number;
}

/**
 * The longest subsequence of `candidates` (already ordered by `previousIndex`) whose
 * `nextIndex` also increases.
 */
function longestIncreasingRun(candidates: readonly TokenAnchor[]): TokenAnchor[] {
  // `tails[length - 1]` is the candidate index ending the best run of that length so far.
  const tails: number[] = [];
  const predecessors: number[] = new Array<number>(candidates.length).fill(-1);
  for (let candidateIndex = 0; candidateIndex < candidates.length; candidateIndex += 1) {
    const nextIndex = candidates[candidateIndex]?.nextIndex ?? 0;
    let low = 0;
    let high = tails.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if ((candidates[tails[middle] ?? 0]?.nextIndex ?? 0) < nextIndex) {
        low = middle + 1;
      } else {
        high = middle;
      }
    }
    predecessors[candidateIndex] = low > 0 ? (tails[low - 1] ?? -1) : -1;
    tails[low] = candidateIndex;
  }
  const run: TokenAnchor[] = [];
  for (let at = tails.at(-1) ?? -1; at !== -1; at = predecessors[at] ?? -1) {
    const candidate = candidates[at];
    if (candidate !== undefined) {
      run.push(candidate);
    }
  }
  return run.reverse();
}

function keptStep(previousStart: number, nextStart: number, length: number): AlignedRunStep {
  return {
    step: "run",
    run: {
      kind: "kept",
      previousStart,
      previousEnd: previousStart + length,
      nextStart,
      nextEnd: nextStart + length,
    },
  };
}
