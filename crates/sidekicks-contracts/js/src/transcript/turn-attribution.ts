// Which run position of its run an event belongs to: the rules the daemon stamps every event of a
// run by, so a reader stamping a log follows the daemon's rules. A run position counts the
// person's messages the run took, a turn's opening or a steer, not turns. A turn boundary or a
// steer moves the run to its next position, an accepted rollback ends the epoch it rewound and
// opens the next at its point, and a row stamped late or belonging to a tool call takes the
// position it was made at. A message moved, while it waited, to another run takes that run and the
// position that run stood at when it moved. Each accepted rollback cuts the epoch it rewound; a position above its
// epoch's cut is superseded, and a later cut below an earlier epoch's point supersedes that
// epoch's positions down to it too, because the earlier epoch's surviving prefix is part of the
// history the later cut rewound.
import {
  SOURCE_EPOCH_PAYLOAD_KEY,
  SOURCE_POSITION_PAYLOAD_KEY,
  type EventCategory,
  type SourceEpoch,
  type SourcePosition,
} from "../generated/event/envelope.js";
import type { RunId } from "../generated/run/id.js";
import { MESSAGE_MOVED_EVENT_TYPE, type TranscriptRunStamp } from "../generated/transcript/row.js";

/** An execution epoch and a run position within it. */
export interface EpochPosition {
  readonly epoch: SourceEpoch;
  readonly position: SourcePosition;
}

/**
 * A run's superseded turns: one cut per epoch an accepted rollback rewound, oldest first, each
 * with the point its epoch's turns above are superseded from. The k-th rollback rewound epoch k,
 * so `cuts[epoch]` is that epoch's cut.
 */
export interface SupersededTurns {
  readonly runId: RunId;
  readonly cuts: readonly { readonly sourceEpoch: SourceEpoch; readonly point: SourcePosition }[];
}

/**
 * Adds the run's next accepted rollback, which rewound epoch `turns.cuts.length` to `point`. An
 * earlier epoch's point drops to it when it lies lower.
 */
export function addSupersedingCut(turns: SupersededTurns, point: SourcePosition): SupersededTurns {
  return {
    runId: turns.runId,
    cuts: [
      ...turns.cuts.map((cut) => ({
        sourceEpoch: cut.sourceEpoch,
        point: Math.min(cut.point, point),
      })),
      { sourceEpoch: turns.cuts.length, point },
    ],
  };
}

/** The stamp a row of the run made at `source` carries, superseded above its epoch's cut. */
export function transcriptRunStampAt(
  turns: SupersededTurns,
  source: EpochPosition,
): TranscriptRunStamp {
  const cut = turns.cuts[source.epoch];
  const stamp = { runId: turns.runId, position: source.position, epoch: source.epoch };
  return cut !== undefined && source.position > cut.point
    ? { ...stamp, superseded: { targetPosition: cut.point } }
    : stamp;
}

/**
 * Where a turn boundary or a steer moves its run: to the position its payload supplies, which a
 * steer always carries, else the next.
 */
export function standingAfterMessageTaken(
  standing: EpochPosition,
  payload: Readonly<Record<string, unknown>>,
): EpochPosition {
  return {
    epoch: standing.epoch,
    position: wholeNumberOf(payload["position"]) ?? standing.position + 1,
  };
}

/**
 * Where an accepted rollback to `targetPosition` moves its run: the next epoch, at that position.
 */
export function standingAfterRollback(
  standing: EpochPosition,
  targetPosition: SourcePosition,
): EpochPosition {
  return { epoch: standing.epoch + 1, position: targetPosition };
}

/**
 * The epoch and run position a row appended after a cut is stamped with, or `undefined` for a row
 * delivered in time, which carries neither.
 */
export function stampedSourceOf(
  payload: Readonly<Record<string, unknown>>,
): EpochPosition | undefined {
  const epoch = wholeNumberOf(payload[SOURCE_EPOCH_PAYLOAD_KEY]);
  const position = wholeNumberOf(payload[SOURCE_POSITION_PAYLOAD_KEY]);
  return epoch === undefined || position === undefined ? undefined : { epoch, position };
}

/** The tool call a row of `category` belongs to, or `undefined` for a row of no tool call. */
export function transcriptToolCallIdOf(
  category: EventCategory | undefined,
  payload: Readonly<Record<string, unknown>>,
): string | undefined {
  const toolCallId = payload["toolCallId"];
  return category === "toolActivity" && typeof toolCallId === "string" ? toolCallId : undefined;
}

/**
 * The queue item whose sent row a row of `eventType` moves to the run it names, or `undefined` for
 * a row that moves none.
 */
export function movedMessageIdOf(
  eventType: string,
  payload: Readonly<Record<string, unknown>>,
): string | undefined {
  const queueItemId = payload["queueItemId"];
  return eventType === MESSAGE_MOVED_EVENT_TYPE && typeof queueItemId === "string"
    ? queueItemId
    : undefined;
}

/** A JSON number that is a whole number from 0 to 2^53 − 1, else `undefined`. */
function wholeNumberOf(value: unknown): number | undefined {
  return Number.isSafeInteger(value) && (value as number) >= 0 ? (value as number) : undefined;
}
