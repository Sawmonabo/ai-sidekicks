// The reasoning row's model: the sentence for each availability arm, and how the tail is cut.
// The copy table is total over the contract's `availability` union, so a new state fails to
// compile here instead of rendering blank.

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { TranscriptReasoningReadResponse } from "@ai-sidekicks/contracts/transcript/operations";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** One arm of the contract's closed availability discriminant. */
export type ReasoningAvailability = TranscriptReasoningReadResponse["availability"];

/** The newest wrapped lines of reasoning shown until the reader expands it. */
export const REASONING_TAIL_LINE_COUNT = 3;

/**
 * What the row holds about its reasoning read.
 *
 * `not-asked` (nobody put the question) is a different fact from a read that answered
 * `unavailable`; collapsing them would claim no reasoning was captured whenever a row is
 * simply not expanded.
 */
export type ReasoningReading =
  | { readonly status: "not-asked" }
  | { readonly status: "reading" }
  | { readonly status: "read"; readonly response: TranscriptReasoningReadResponse }
  | { readonly status: "refused"; readonly refusal: Refusal };

/** What one arm says of itself when it carries no entries to show. */
export interface ReasoningAvailabilityCopy {
  /** The sentence: what happened, never a remedy. */
  readonly title: string;
  /** The second line, saying what remains readable. */
  readonly detail: string;
}

/**
 * A sentence per availability arm, total over the contract's union.
 *
 * `available` has one because a read that served an empty page is still a fact, and a reader
 * is owed a sentence rather than a blank region.
 */
export const REASONING_AVAILABILITY_COPY: Readonly<
  Record<ReasoningAvailability, ReasoningAvailabilityCopy>
> = {
  available: {
    title: "This turn's reasoning was captured and this page of it is empty.",
    detail: "The read succeeded and served no entries at this position",
  },
  unavailable: {
    title: "No reasoning was captured for this turn",
    detail: "The provider recorded none",
  },
};

/**
 * The run whose reasoning this row belongs to, or `undefined` for a row with no run
 * attribution (a `general` row), which keeps the expand control off a row the read cannot
 * answer for.
 */
export function reasoningRunIdOf(row: ProjectedTranscriptRow): RunId | undefined {
  return row.kind === "run" ? row.runId : undefined;
}
