// The console's entity vocabulary and the shape of a store mutation, which encode three rules:
//   - Entity-keyed and partitioned. State is a map per entity kind, so a mutation replaces one
//     partition's identity and an untouched kind's row selector bails on `Object.is`. A flat map
//     would copy every entity per event; a partitioned one copies only the touched kind's.
//   - A store never caches a flag another store owns. A projection needing two kinds composes
//     them at read time; a denormalized copy is a second source of truth the reconnect path
//     cannot heal.
//   - Projections never persist. `persistence/` holds UI state only, and every entity here is
//     re-derived from the daemon on reconnect.
import type {
  WorkflowResultsPostedPayload,
  WorkflowRunStartedPayload,
} from "@ai-sidekicks/contracts/workflow/run/events";
import type { SessionStreamChange } from "@ai-sidekicks/contracts/session/methods";
import type { SessionMessageUpdatedPayload } from "@ai-sidekicks/contracts/session/messaging";
import type { SessionToolUpdatedPayload } from "@ai-sidekicks/contracts/session/tool";
import type {
  ToolActivityPayload,
  ToolCallBackgroundedPayload,
} from "@ai-sidekicks/contracts/event/declared-variants";
import type { AgentCommandEndedPayload } from "@ai-sidekicks/contracts/command";
import type { ApprovalReviewerDeniedPayload } from "@ai-sidekicks/contracts/approval";
import type { EventEnvelope } from "@ai-sidekicks/contracts/event/envelope";
import type { SessionEvent } from "@ai-sidekicks/contracts/event/session";
import type {
  TranscriptReadRow,
  TranscriptRowContent,
  TranscriptRunStamp,
} from "@ai-sidekicks/contracts/transcript/row";
import type { TranscriptRunFactsFold } from "@ai-sidekicks/contracts/transcript/run-facts";

import type { FilePathRef } from "#shared/preload-api.js";
import { ENTITY_KINDS, type EntityKind, type EntityRef } from "#renderer/lib/entity-kinds.js";
import type { StoredText } from "#renderer/lib/text/published.js";

/**
 * The base every stored entity carries: identity and the wire-verbatim fields every view reads.
 * Bodies are added per kind by the features that render them.
 */
export interface StoredEntity {
  readonly kind: EntityKind;
  readonly id: string;
  /** Wire-verbatim state string, rendered as received and never re-parsed. */
  readonly state?: string;
  /** ISO-8601 timestamp of the newest event that touched this entity. */
  readonly touchedAt?: string;
  /**
   * Who this entity is attributed to, when the wire names anyone. It carries
   * `ProjectedSessionEvent.actorId` unchanged, so it is a user id, an agent id or nobody; naming
   * a kind here would be a guess the decode boundary refuses to make.
   */
  readonly attributedTo?: string;
  /** Kind-specific body, owned by the feature that registered the projector. */
  readonly body?: Readonly<Record<string, unknown>>;
  /**
   * A run's facts, on a run entity only: written with its `state` by `events/run/facts.ts`, the
   * one writer of both.
   */
  readonly runFacts?: TranscriptRunFactsFold;
}

/** Upsert one entity. The projector's normal output. */
export interface EntityUpsert {
  readonly operation: "upsert";
  readonly entity: StoredEntity;
}

/**
 * Remove one entity. Rare: the daemon's log is append-only, so a removal is a lifecycle fact
 * (a worktree torn down, a browser page closed), never a renderer-side garbage collection.
 */
export interface EntityRemoval {
  readonly operation: "remove";
  readonly ref: EntityRef;
}

/** A single change the apply chokepoint will merge. */
export type EntityMutation = EntityUpsert | EntityRemoval;

/**
 * An event as the console consumes it. A renderer-local projection contract, not a wire type:
 * bridge payloads are `unknown` until the bridge adapter narrows them into this shape at the
 * boundary, so exactly one module knows the wire.
 */
export interface ProjectedSessionEvent extends Readonly<
  Pick<SessionStreamChange, "piece" | "endedRows" | "childRunSummary" | "skippedBefore">
> {
  /**
   * The canonical event's own opaque identifier, wire-verbatim (`EventEnvelope.id`). It is kept
   * because the hydrated-event read is keyed `{sessionId, eventId}`, and a composed
   * `session:sequence` string resolves for no caller.
   */
  readonly id: string;
  /** The session the event belongs to, wire-verbatim. */
  readonly sessionId: string;
  /** Monotonic position within the session. Dedupe and gap detection key on it. */
  readonly sequence: number;
  /**
   * The position the session's log holds the event at, wire-verbatim and opaque, so a link that
   * names a message by its cursor can find its row. The stream delivers it with each change, and
   * a backward `transcript.read` page with each row.
   */
  readonly cursor: string;
  /** Wire-verbatim event type, e.g. `agent.run.queued`. Rendered as received. */
  readonly kind: string;
  /** ISO-8601, wire-verbatim. Formatted at render time, never re-parsed into a store. */
  readonly occurredAt: string;
  /**
   * Who the event is attributed to, wire-verbatim, when the wire names anyone
   * (`EventEnvelope.actor`). The contract registers a user id, an agent id or `null` for a
   * system event, with no discriminator between the first two, so this holds whichever id the
   * daemon named and the console never guesses its kind.
   *
   * Absent is the one no-value state: the decode boundary
   * (`services/daemon/session/event/payload.ts`) folds present-`null` and omitted into it.
   */
  readonly actorId?: string;
  /** The event's own payload, narrowed by the projector that claims its kind. */
  readonly payload?: Readonly<Record<string, unknown>>;
  /**
   * The daemon's stamp of the run turn this event belongs to, present exactly when the daemon
   * stamped it: on every event of a run, and on no session-level event.
   */
  readonly runStamp?: TranscriptRunStamp;
  /**
   * The token main minted to open each file the payload names, keyed by the path as the payload
   * spells it; absent when the event names no file a person can open.
   */
  readonly fileRefs?: Readonly<Record<string, FilePathRef>>;
  /** The whole row body, packed as it grows. The stream places fragments before storing it. */
  readonly content?: ProjectedRowContent;
  /** The newest fragment this row holds. Its own sequence and cursor always name its first. */
  readonly joinedThrough?: number;
  /** The landing still records the payer, but its notice no longer stands in the transcript. */
  readonly isAccountMoveOmitted?: true;
}

/**
 * A row's body as the console holds it: the wire's arms, the `available` one's text packed and
 * sealed when complete, so no string of it is kept beside the holder.
 */
export type ProjectedRowContent =
  | (Omit<AvailableRowContent, "body"> & { readonly body: StoredText })
  | Exclude<TranscriptRowContent, AvailableRowContent>;

/** A large body read in full as the console holds it: available, packed, or unavailable. */
export type ProjectedFullBody = Exclude<ProjectedRowContent, { readonly status: "large" }>;

/** A review of one action. Several actions can belong to the same command. */
export interface ReviewerBlock {
  readonly denial: ApprovalReviewerDeniedPayload;
  readonly allowed?: true;
  readonly superseded?: true;
}

/**
 * A transcript row as the console consumes it: the contract's row, discriminated on `kind`, with
 * its body optional and held as {@link ProjectedRowContent}.
 */
export type ProjectedTranscriptRow = TranscriptReadRow extends infer Row
  ? Row extends TranscriptReadRow
    ? Omit<Row, "content"> &
        Pick<ProjectedSessionEvent, "content" | "fileRefs"> & {
          /** Only the offered labels selected for an asynchronous question. */
          readonly pickedLabels?: readonly string[];
          /** A run's changing progress, replaced in place by its automatic results. */
          readonly workflow?: WorkflowMessage;
          /** A session call or arrival, updated in place as the message moves. */
          readonly sessionTool?: SessionToolActivity;
          /** The provider event is represented on the session tool's own row. */
          readonly hasSessionOpening?: true;
          /** The Sidekick dispatch that represents this native launch instead of a tool card. */
          readonly dispatchChildRunId?: string;
          /** A message or call drawn only in the conversation of the child that owns it. */
          readonly isChildBody?: true;
          /** The command's ending, filed on the tool call that started it. */
          readonly commandEnd?: AgentCommandEndedPayload;
          /** When another opening shares the id, wait for a handoff or withhold an ambiguous line. */
          readonly toolStatusAmbiguous?: "beforeHandoff" | "always";
          /** Verified changes learned when the provider put the call in the background. */
          readonly toolHandoff?: ToolCallBackgroundedPayload;
          /** The latest event of each kind that supplies the call's result, timing or decision. */
          readonly toolSourceIds?: Readonly<Record<string, string>>;
          /** A person or the provider's reviewer stopped the call before it could run. */
          readonly toolDecision?:
            | { readonly kind: "declined"; readonly reason: string | undefined }
            | { readonly kind: "blocked"; readonly blocks: readonly ReviewerBlock[] };
          /** The actual command or path the person approved, including whitespace. */
          readonly editedAction?: string;
          /** The result is drawn on its opening. Large bodies are still read by the result's id. */
          readonly toolResult?: {
            readonly id: string;
            /** The ending event's clock, independent of which event supplied the body. */
            readonly timestamp?: string | undefined;
            readonly payload: ToolActivityPayload | undefined;
            readonly failed: boolean;
            readonly arguments: ProjectedRowContent | undefined;
          };
          /** This result is already represented on its opening. */
          readonly hasToolOpening?: true;
        }
    : never
  : never;

/**
 * Turns one event into entity mutations. Registered per event kind, so a feature owns the
 * projection of the events it renders.
 *
 * A projector is pure: it reads the event and nothing else (not the store, clock or bridge),
 * which makes rebuilding from a log deterministic and lets gap healing re-run a prefix safely.
 */
export type EntityProjector = (event: ProjectedSessionEvent) => readonly EntityMutation[];

/** The projector registry: event kind to the projector that claims it. */
export type EntityProjectorTable = Readonly<Record<string, EntityProjector>>;

/** The facts that share a single session tool row, however they reached this window. */
export interface SessionToolActivity {
  readonly call?: SessionToolUpdatedPayload;
  readonly message?: SessionMessageUpdatedPayload;
  readonly waiting?: readonly SessionMessageUpdatedPayload[];
}

/** The payload the contracts give an event of `Type`. */
export type SessionEventPayload<Type extends SessionEvent["type"]> = Extract<
  SessionEvent,
  { readonly type: Type }
>["payload"];

/** The start that owns the row, or a posted result that can stand alone. */
export type WorkflowMessage =
  | {
      readonly kind: "progress";
      readonly start: WorkflowRunStartedPayload;
      readonly sequence: number;
    }
  | { readonly kind: "result"; readonly posted: WorkflowResultsPostedPayload };

/** An empty partition set, one map per kind. */
export function emptyPartitions(): Record<EntityKind, Readonly<Record<string, StoredEntity>>> {
  const partitions = {} as Record<EntityKind, Readonly<Record<string, StoredEntity>>>;
  for (const kind of ENTITY_KINDS) {
    partitions[kind] = {};
  }
  return partitions;
}
/**
 * `event`'s payload as the contracts type an event of `type`, or `undefined` for an event of
 * another type. The service checks each event when it stores it, and the payload is read as the
 * current contract for its type.
 */
export function payloadOf<Type extends SessionEvent["type"]>(
  event: EventWithPayload,
  type: Type,
): SessionEventPayload<Type> | undefined;
// The store holds every payload as an open record, its type known only from `kind`, so the body
// reads it untyped and the signature above names the contract's type.
export function payloadOf(event: EventWithPayload, type: string): unknown {
  return ("kind" in event ? event.kind : event.type) === type ? event.payload : undefined;
}
type EventWithPayload =
  | Pick<ProjectedSessionEvent, "kind" | "payload">
  | Pick<EventEnvelope, "type" | "payload">;

/** The wire's `available` arm, which carries a body's text as a string. */
type AvailableRowContent = Extract<TranscriptRowContent, { readonly status: "available" }>;
