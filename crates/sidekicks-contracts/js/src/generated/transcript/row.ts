// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The transcript row every transcript read returns, discriminated on the closed `kind`, and the run stamp of an event delivered without its row.

import type {
  EventCategory,
  HydratedContentUnavailableReason,
  SourceEpoch,
  SourcePosition,
} from "../event/envelope.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { AgentRunRolledBackEvent } from "../run/control.js";
import type { RunId } from "../run/id.js";
import type { EventCursor, SessionId } from "../session/id.js";
import type { ChildRunSummary } from "./child-run-summary.js";

/** The event type the `rollbackBoundary` arm pins. */
export const TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE = "agent.run.rolledBack" as const;

/**
 * The category every `runLifecycle` event belongs to, and the one the boundary arm pins.
 * Every type in it but a stop of every agent the session dispatched is run-scoped, so the
 * `general` arm takes the category only on that type.
 */
export const TRANSCRIPT_RUN_LIFECYCLE_CATEGORY = "runLifecycle" as const;

/**
 * The payload paths that name the run an event is its own: `runId`, and an ask holder's
 * `runId`.
 */
export const TRANSCRIPT_OWN_RUN_PAYLOAD_PATHS = [["runId"], ["holder", "runId"]] as const;

/** The payload key an intervention names the run it targets by. */
export const TRANSCRIPT_TARGET_RUN_PAYLOAD_KEY = "targetRunId" as const;

/**
 * The event type of a turn boundary, which moves its run to the position its opening message
 * takes.
 */
export const TURN_STARTED_EVENT_TYPE = "agent.turn.started" as const;

/**
 * The event types that move a run to a position of its own, one per message of the person's
 * the run took: a turn boundary and a steer.
 */
export const RUN_POSITION_EVENT_TYPES = ["agent.turn.started", "agent.turn.steered"] as const;

/**
 * The event type that opens a tool call; the call's later rows take the run position it
 * opened at.
 */
export const TOOL_CALL_OPENING_EVENT_TYPE = "agent.toolCall.invoked" as const;

/**
 * The event type that moves one of the person's waiting messages to another run; the
 * message's sent row takes the run this row names and the stamp this row takes.
 */
export const MESSAGE_MOVED_EVENT_TYPE = "user.message.moved" as const;

/** The payload key a person's sent message and its move name the message's queue item by. */
export const QUEUE_ITEM_ID_PAYLOAD_KEY = "queueItemId" as const;

/**
 * Where every run starts: the first epoch, before the first of the person's messages it
 * takes.
 */
export const RUN_START_POSITION = { epoch: 0, position: 0 } as const;

/**
 * Why a prose body carries no block starts: its markdown cut failed, so the screen draws the row
 * with the failure rather than leaving it out. A failed cut fails that row alone.
 */
export type BlockCutFailure = "stalled" | "overPage";
/**
 * What a row read from history carries of its body: the body itself, why there is none, or the
 * size alone of a large one. An `available` body serializes to at most 32,768 JSON bytes.
 */
export type TranscriptRowContent =
  | {
      status: "available";
      /**
       * The whole body. A body whose JSON takes more than
       * [`TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES`] bytes belongs on the `large` arm.
       */
      body: string;
      /**
       * The whole body's UTF-8 byte length, echoed from the stored payload.
       */
      contentLength?: number;
      /**
       * The body's block starts, on a prose body; on a row whose reply is still arriving, only
       * those no later text can move.
       */
      blockStarts?: Uint8Array;
      /**
       * Why a prose body carries no block starts, when its cut failed; never beside them.
       */
      blockCutFailure?: BlockCutFailure;
    }
  | {
      status: "unavailable";
      /**
       * Why.
       */
      reason: HydratedContentUnavailableReason;
    }
  | {
      status: "large";
      /**
       * The whole body's UTF-8 byte length, as the stored event states it.
       */
      contentLength: number;
    };
/**
 * A transcript row as a read returns it, its body required, discriminated on `kind`. The arm is
 * chosen by `kind`, so a failure is reported against that arm and never retried against a
 * sibling.
 */
export type TranscriptReadRow =
  | {
      kind: "rollbackBoundary";
      /**
       * The id of the event this row projects from; opaque on the wire.
       */
      id: string;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The session event sequence, never a run position: re-execution reuses run
       * ordinals.
       */
      sequence: number;
      /**
       * The position the session's stream delivers this event at, relayed verbatim, so a
       * link naming a message by its cursor finds the row however the row was read.
       */
      cursor: EventCursor;
      /**
       * Who acted.
       */
      actor?: string;
      /**
       * When the event occurred.
       */
      timestamp: WireInstant;
      /**
       * Present when this row is a summarized child-run row.
       */
      childRunSummary?: ChildRunSummary;
      /**
       * Present on a tool call's row that left out one or more patches.
       *
       * @minItems 1
       */
      omittedPatches?: [TranscriptOmittedPatch, ...TranscriptOmittedPatch[]];
      /**
       * The row's body.
       */
      content: TranscriptRowContent;
      /**
       * Pinned with `type`: `agent.run.rolledBack` belongs to this category only.
       */
      category: "runLifecycle";
      /**
       * The rollback event's type.
       */
      type: "agent.run.rolledBack";
      /**
       * The run the rollback rewound.
       */
      runId: RunId;
      /**
       * The boundary row's own originating position, the confirmed rewind floor.
       */
      position: SourcePosition;
      /**
       * The epoch the rollback rewound.
       */
      epoch: SourceEpoch;
      /**
       * Present when a later, lower rollback superseded the boundary row itself.
       */
      superseded?: SupersededMarker;
      /**
       * Present on rows the provider no longer has in its context.
       */
      unseen?: UnseenMarker;
      /**
       * The rollback, which names the row's run, session and position.
       */
      payload: AgentRunRolledBackEvent;
    }
  | {
      kind: "run";
      /**
       * The id of the event this row projects from; opaque on the wire.
       */
      id: string;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The session event sequence, never a run position: re-execution reuses run
       * ordinals.
       */
      sequence: number;
      /**
       * The position the session's stream delivers this event at, relayed verbatim, so a
       * link naming a message by its cursor finds the row however the row was read.
       */
      cursor: EventCursor;
      /**
       * Who acted.
       */
      actor?: string;
      /**
       * When the event occurred.
       */
      timestamp: WireInstant;
      /**
       * Present when this row is a summarized child-run row.
       */
      childRunSummary?: ChildRunSummary;
      /**
       * Present on a tool call's row that left out one or more patches.
       *
       * @minItems 1
       */
      omittedPatches?: [TranscriptOmittedPatch, ...TranscriptOmittedPatch[]];
      /**
       * The row's body.
       */
      content: TranscriptRowContent;
      /**
       * The event's category.
       */
      category: EventCategory;
      /**
       * The event's type; never `agent.run.rolledBack`, which only the boundary arm carries.
       */
      type: string;
      /**
       * The run the row belongs to.
       */
      runId: RunId;
      /**
       * The row's originating run position; above any superseded marker's cutoff.
       */
      position: SourcePosition;
      /**
       * The row's execution epoch.
       */
      epoch: SourceEpoch;
      /**
       * Present exactly when the row's turn is superseded.
       */
      superseded?: SupersededMarker;
      /**
       * Present on rows the provider no longer has in its context.
       */
      unseen?: UnseenMarker;
      /**
       * The event's payload, an open record whose echoed attribution agrees with the row's.
       */
      payload: {
        runId?: unknown;
        holder?: unknown;
        targetRunId?: unknown;
        sourceEpoch?: unknown;
        sourcePosition?: unknown;
        [k: string]: unknown | undefined;
      };
    }
  | {
      kind: "general";
      /**
       * The id of the event this row projects from; opaque on the wire.
       */
      id: string;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The session event sequence, never a run position: re-execution reuses run
       * ordinals.
       */
      sequence: number;
      /**
       * The position the session's stream delivers this event at, relayed verbatim, so a
       * link naming a message by its cursor finds the row however the row was read.
       */
      cursor: EventCursor;
      /**
       * Who acted.
       */
      actor?: string;
      /**
       * When the event occurred.
       */
      timestamp: WireInstant;
      /**
       * Present when this row is a summarized child-run row.
       */
      childRunSummary?: ChildRunSummary;
      /**
       * Present on a tool call's row that left out one or more patches.
       *
       * @minItems 1
       */
      omittedPatches?: [TranscriptOmittedPatch, ...TranscriptOmittedPatch[]];
      /**
       * The row's body.
       */
      content: TranscriptRowContent;
      /**
       * The event's category; `runLifecycle` only on a type of it that names no run.
       */
      category: EventCategory;
      /**
       * The event's type, free-form by contract: narrow on `kind`, never on this.
       */
      type: string;
      /**
       * The event's payload, an open record that names no run.
       */
      payload: {
        runId?: unknown;
        holder?: unknown;
        targetRunId?: unknown;
        [k: string]: unknown | undefined;
      };
    };

/**
 * The superseded marker: present exactly when the row's run position is superseded.
 * `targetPosition` is the rewind cutoff of the first accepted rollback in the run's lineage, at
 * the row's epoch or later, that rewound the surviving history containing the row.
 */
export interface SupersededMarker {
  /**
   * The rewind cutoff.
   */
  targetPosition: SourcePosition;
}
/**
 * A range the provider's conversation lacks, ending before the event that recorded the range.
 */
export interface UnseenMarker {
  /**
   * First event of this run outside the agent's context.
   */
  fromSequence: number;
}
/**
 * One file whose patch a tool call's row left out, and the patch's size in bytes;
 * `transcript.patch.list` fetches every left-out patch of the call in one read.
 */
export interface TranscriptOmittedPatch {
  /**
   * The file's path; a file the call moved is named by its new path.
   */
  path: string;
  /**
   * The old path of a file the call moved.
   */
  oldPath?: string;
  /**
   * The patch's size in bytes.
   */
  size: number;
}
/**
 * The run attribution the daemon stamps on one event of a run: the run it belongs to, its run
 * position, its execution epoch and, when the position was rolled back, the superseded marker,
 * which ranks below the position.
 */
export interface TranscriptRunStamp {
  /**
   * The run the event belongs to: the one its payload names, or for a message that moved while
   * it waited, the run that holds it.
   */
  runId: RunId;
  /**
   * The run position: the person's messages the run took (a turn's opening or a steer).
   */
  position: SourcePosition;
  /**
   * The execution epoch.
   */
  epoch: SourceEpoch;
  /**
   * Present when the turn was rolled back.
   */
  superseded?: SupersededMarker;
  /**
   * Present on rows the provider no longer has in its context.
   */
  unseen?: UnseenMarker;
}

export {
  validateBlockCutFailure,
  validateSupersededMarker,
  validateTranscriptOmittedPatch,
  validateTranscriptReadRow,
  validateTranscriptRowContent,
  validateTranscriptRunStamp,
  validateUnseenMarker,
} from "../checks/transcript/row.js";
