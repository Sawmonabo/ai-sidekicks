// How one derivation's input moved since its last pass, read off the two arrays by identity, and
// where a row sits in a list kept in log order.

import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import type {
  ProjectedSessionEvent,
  ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import { isReplyBodyEvent } from "../rows/kind.js";
import { hasSameMembers } from "./row-retention.js";

/** How a row list grew: rows replaced in place by a same-id object, and the rows appended. */
export interface RowGrowth {
  /** Positions, ascending, whose row is a new object with the same id. */
  readonly replacedPositions: readonly number[];
  /** Where the appended rows start: the earlier list's length. */
  readonly appendedFrom: number;
}

/** A stretch at the end or a single growing text body. Mixed changes require a full pass. */
export function transcriptGrowthOf(
  previous: readonly ProjectedSessionEvent[],
  next: readonly ProjectedSessionEvent[],
  childRunId?: string,
): TranscriptGrowth | undefined {
  if (previous === next) return { kind: "append", events: [] };
  if (next.length < previous.length) {
    return undefined;
  }
  let continued: number | undefined;
  for (let index = 0; index < previous.length; index += 1) {
    const before = previous[index]!;
    const after = next[index]!;
    if (before === after) continue;
    if (
      next.length !== previous.length ||
      continued !== undefined ||
      !continuesText(before, after, childRunId)
    )
      return undefined;
    continued = index;
  }
  return continued === undefined
    ? { kind: "append", events: next.slice(previous.length) }
    : { kind: "continuation", position: continued };
}

/** Whether two lists hold the same objects in the same order. Allocates nothing. */
export function holdsSameObjects<TItem>(left: readonly TItem[], right: readonly TItem[]): boolean {
  if (left === right) {
    return true;
  }
  if (left.length !== right.length) {
    return false;
  }
  for (let index = 0; index < left.length; index += 1) {
    if (left[index] !== right[index]) {
      return false;
    }
  }
  return true;
}

/**
 * How `next` grew from `previous`, or `undefined` when a row was removed, moved, or replaced by one
 * with another id. A row replaced by a new object of its id is a row projected again.
 */
export function rowGrowthOf(
  previous: readonly ProjectedTranscriptRow[],
  next: readonly ProjectedTranscriptRow[],
): RowGrowth | undefined {
  if (next.length < previous.length) {
    return undefined;
  }
  const replacedPositions: number[] = [];
  for (let index = 0; index < previous.length; index += 1) {
    const previousRow = previous[index] as ProjectedTranscriptRow;
    const nextRow = next[index] as ProjectedTranscriptRow;
    if (previousRow !== nextRow) {
      if (previousRow.id !== nextRow.id) {
        return undefined;
      }
      replacedPositions.push(index);
    }
  }
  return { replacedPositions, appendedFrom: previous.length };
}

/**
 * Where `row` sits in `rows`, a list in log order, or `-1`. A log is in sequence order, so a
 * binary search finds it; one it does not find there is looked for in every position.
 */
export function positionOfRow(
  rows: readonly ProjectedTranscriptRow[],
  row: ProjectedTranscriptRow,
): number {
  const position = sequenceInsertionPosition(rows, row.sequence);
  return rows[position] === row ? position : rows.indexOf(row);
}

/**
 * The first position in `rows`, a list in log order and so in sequence order, whose row's sequence
 * is not below `sequence`: where a row of that sequence goes to keep the list in log order.
 */
export function sequenceInsertionPosition(
  rows: readonly ProjectedTranscriptRow[],
  sequence: number,
): number {
  let low = 0;
  let high = rows.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if ((rows[middle] as ProjectedTranscriptRow).sequence < sequence) {
      low = middle + 1;
    } else {
      high = middle;
    }
  }
  return low;
}

/** Only the selected child's own fragment count can advance beside its text. */
export function advancesChildCount(
  before: ProjectedSessionEvent["childRunSummary"],
  after: ProjectedSessionEvent["childRunSummary"],
): boolean {
  return (
    before !== undefined &&
    after !== undefined &&
    before.completeness.state === "complete" &&
    hasSameMembers(before.completeness, after.completeness) &&
    after.eventCount > before.eventCount &&
    hasSameMembers(before, {
      ...after,
      eventCount: before.eventCount,
      completeness: before.completeness,
    })
  );
}

type TranscriptGrowth =
  | { readonly kind: "append"; readonly events: readonly ProjectedSessionEvent[] }
  | { readonly kind: "continuation"; readonly position: number };

// The store appends to the same live body and replaces its length and fragment watermark.
// Compare all other fields, including the original cursor, payload and run stamp, by identity.
function continuesText(
  before: ProjectedSessionEvent,
  after: ProjectedSessionEvent,
  childRunId: string | undefined,
): boolean {
  const { content, joinedThrough, childRunSummary } = before;
  const next = after.content;
  return (
    (isReplyBodyEvent(before.kind) || before.kind === "agent.thinking.updated") &&
    (childRunSummary === undefined ||
      (childRunId === before.runStamp?.runId &&
        childRunId === childRunSummary.runId &&
        advancesChildCount(childRunSummary, after.childRunSummary))) &&
    before.runStamp?.superseded === undefined &&
    before.runStamp?.unseen === undefined &&
    !before.isAccountMoveOmitted &&
    joinedThrough !== undefined &&
    after.joinedThrough !== undefined &&
    after.joinedThrough > joinedThrough &&
    content?.status === "available" &&
    next?.status === "available" &&
    content.body instanceof StreamedText &&
    content.body === next.body &&
    !content.body.isComplete &&
    content.contentLength !== undefined &&
    next.contentLength === content.body.byteLength &&
    next.contentLength > content.contentLength &&
    hasSameMembers(content, { ...next, contentLength: content.contentLength }) &&
    hasSameMembers(before, {
      ...after,
      content,
      joinedThrough,
      ...(childRunSummary && { childRunSummary }),
    })
  );
}
