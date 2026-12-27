// Decodes one `session.event.subscribe` frame into app events, each with the run stamp the daemon
// gave it, whether the daemon marked the stream far behind, and the cursor a re-opened stream
// resumes after. This is the only place that reads fields off the value the bridge delivers. The
// session read's standing events are narrowed into app events by the same projection.
//
// The envelope keeps an event type as written, so a type newer than this build still reaches the
// app. The envelope does not tie an event's category to its type, and every projector routes on
// `kind` alone, so `projectSessionEvent` checks the pairing against the contracts census.

import type { EventEnvelope } from "@ai-sidekicks/contracts/event/envelope";
import { SESSION_EVENT_CATEGORY_BY_TYPE } from "@ai-sidekicks/contracts/event/category-by-type";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { SessionStreamFrame } from "@ai-sidekicks/contracts/session/methods";
import type { TranscriptRunStamp } from "@ai-sidekicks/contracts/transcript/row";

import type { FilePathRef } from "#shared/preload-api.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import { projectedContentOf } from "#renderer/store/session/entities/projected-content.js";
import { withBytesPlaced } from "#shared/daemon/attachments.js";

/** What one frame tells the app. */
export interface SessionStreamFrameReading {
  /** The frame's events the app can hold, in stream order. */
  readonly events: readonly ProjectedSessionEvent[];
  /** The frame's events whose type the census pairs with another category. */
  readonly unreadableEventCount: number;
  /**
   * The daemon marked the stream far behind its head and sent no changes, so the screen takes
   * one read of the daemon's record and carries on from the head cursor.
   */
  readonly isBehind: boolean;
  /**
   * The last change's cursor, readable or not, or the head on a behind frame. An empty
   * catch-up has none and keeps the prior position.
   */
  readonly resumeCursor: EventCursor | undefined;
  /** The last page owed on a resume, including an empty one. */
  readonly caughtUp?: true;
}

/**
 * Reads one delivered frame. The delivery's `attachments` take the places of their
 * `{"$bytes": n}` placeholders. Each change's cursor rides on its event, where a link to a message
 * finds it, and the store orders events by `sequence`. Each event keeps the tokens main minted for
 * the paths its payload names.
 */
export function readSessionStreamFrame(
  frame: unknown,
  attachments: readonly Uint8Array[],
  fileRefs: Readonly<Record<string, FilePathRef>> | undefined,
): SessionStreamFrameReading {
  const delivered = withBytesPlaced(frame, attachments) as SessionStreamFrame;
  if (delivered.kind === "behind") {
    return {
      events: [],
      unreadableEventCount: 0,
      isBehind: true,
      resumeCursor: delivered.headCursor,
    };
  }
  const events: ProjectedSessionEvent[] = [];
  let unreadableEventCount = 0;
  // An empty catch-up leaves the stream's prior delivered position intact.
  let resumeCursor: EventCursor | undefined;
  for (const change of delivered.changes) {
    resumeCursor = change.cursor;
    const event = projectSessionEvent(change.event, change.cursor, change.runStamp);
    if (event === undefined) {
      unreadableEventCount += 1;
      continue;
    }
    const { piece, endedRows, childRunSummary, content, skippedBefore } = change;
    events.push({
      ...withEventFileRefs(event, fileRefs),
      ...(piece === undefined ? {} : { piece }),
      ...(endedRows === undefined ? {} : { endedRows }),
      ...(childRunSummary === undefined ? {} : { childRunSummary }),
      ...(content === undefined ? {} : { content: projectedContentOf(content) }),
      ...(skippedBefore === undefined ? {} : { skippedBefore }),
    });
  }
  return {
    events,
    unreadableEventCount,
    isBehind: false,
    resumeCursor,
    ...(delivered.kind === "caughtUp" ? { caughtUp: true } : {}),
  };
}

/**
 * Narrows one envelope, the cursor it was delivered at and the run stamp it came with into
 * the app's event shape, or `undefined` when its category disagrees with the census for its type.
 *
 * `type` becomes `kind` and `actor` becomes `actorId`; a `null` or absent actor is left unset
 * because the wire does not say whether an id is a user or an agent. `category` is checked but not
 * carried, since no reader uses it. A type the census does not know passes unchanged, which keeps
 * an event type newer than this build readable. The run stamp is carried as the daemon sent it,
 * absent when it sent none. The payload is carried as stored: the service checked it when it
 * stored the event, and a row another build stored under the same type keeps that build's shape.
 */
export function projectSessionEvent(
  envelope: EventEnvelope,
  cursor: string,
  runStamp: TranscriptRunStamp | undefined,
): ProjectedSessionEvent | undefined {
  // The envelope's `type` is a free-form string; a `ReadonlyMap` returns `undefined` for an
  // unregistered key, including prototype-chain names, which is the "unknown type" case.
  const registeredCategory = SESSION_EVENT_CATEGORY_BY_TYPE.get(envelope.type as SessionEventType);
  if (registeredCategory !== undefined && envelope.category !== registeredCategory) {
    return undefined;
  }
  return {
    id: envelope.id,
    sessionId: envelope.sessionId,
    sequence: envelope.sequence,
    cursor,
    kind: envelope.type,
    occurredAt: envelope.occurredAt,
    ...(envelope.actor === undefined || envelope.actor === null ? {} : { actorId: envelope.actor }),
    payload: envelope.payload,
    ...(runStamp === undefined ? {} : { runStamp }),
  };
}

/** Attach only this notice's editor token, whether it arrived live or in a transcript page. */
export function withEventFileRefs(
  event: ProjectedSessionEvent,
  fileRefs: ProjectedSessionEvent["fileRefs"],
): ProjectedSessionEvent {
  if (fileRefs === undefined) {
    return event;
  }
  const notice = payloadOf(event, "session.notice.posted");
  const file = notice?.kind === "settingsIgnored" ? notice.file : undefined;
  const ref = file !== undefined && Object.hasOwn(fileRefs, file) ? fileRefs[file] : undefined;
  return file === undefined || ref === undefined ? event : { ...event, fileRefs: { [file]: ref } };
}
