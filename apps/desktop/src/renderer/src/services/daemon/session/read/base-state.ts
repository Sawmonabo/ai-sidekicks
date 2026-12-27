// The window's session read: the daemon's `session.read`, then, for a read that places the window,
// one `transcript.read` window of the log, and the stream opened after the window's newest row. A
// window opens at `latest`, the log's newest row; where a person was reading is this device's to
// keep, never the daemon's. A repair keeps the window and reads only the record, the stream
// reopened where the opening says. The record's live runs become the run entities, their facts
// holding through the record's newest position, since a window opened below a run's events never
// reads the events that set its state; the window's reply serves the facts of the runs its rows
// name; the record's standing events become the store's, for the facts they carry; and its pending
// working-folder move holds through the record's newest position, as its live runs do. Every other
// position is relayed as the daemon issued it and never read for a sequence: the window's rows
// carry their own.

import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { SessionReadResponse } from "@ai-sidekicks/contracts/session/methods";

import { callDaemon, unwrapDaemonReply } from "../../reply.js";
import {
  readTranscriptPage,
  transcriptPageReadThroughDaemon,
  TRANSCRIPT_ROW_NOT_FOUND_CODE,
} from "../../transcript/page.js";
import { readSessionId } from "../../wire/identifiers.js";
import { projectSessionEvent } from "../event/payload.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import type {
  ProjectedSessionEvent,
  StoredEntity,
} from "#renderer/store/session/entities/vocabulary.js";
import { projectLiveRun } from "#renderer/store/session/events/run/lifecycle-projector.js";
import {
  heldRowCursor,
  type RepairReopening,
  type SessionBaseState,
} from "#renderer/store/session/state.js";
import type { TranscriptWindowPage } from "#renderer/store/session/transcript-window.js";
import { type SessionBaseStateReader } from "#renderer/store/session/open/entry.js";

/** The subsystem a refusal from this read names as its author. */
const SESSION_READ_ORIGIN = "session-read";

/**
 * The read that gives a session store its base state, through one bridge: the record, then the
 * window at the position `opening` names, or for a repair the record alone, the stream then opened
 * where the base state says. A refusal of either call, or a read whose stream could open only at
 * a position the stream refused, is raised so the store's refresh scheduler marks the session
 * degraded instead of reading nothing.
 */
export function sessionReadThroughDaemon(bridge: PlatformBridge): SessionBaseStateReader {
  return async (sessionId, _reasons, opening, retainedMoves): Promise<SessionBaseState> => {
    const wireSessionId = readSessionId(sessionId);
    if (wireSessionId === undefined) {
      throw new RefusalError(
        refuse(SESSION_READ_ORIGIN, "session-unreadable", "Couldn't load session"),
      );
    }
    const record = unwrapDaemonReply(
      await callDaemon(bridge, "session.read", { sessionId: wireSessionId }),
    );
    if (opening.opensAt === "repair") {
      return repairBaseStateOf(record, opening.reopening, opening.refusedCursors);
    }
    const read = transcriptPageReadThroughDaemon(bridge);
    const reply = await read({
      sessionId: wireSessionId,
      beforeCursor: record.transcriptCursors.latest,
      limit: opening.pageLimit,
    });
    if (reply.status === "refused") {
      throw new RefusalError(reply.refusal);
    }
    const page = readTranscriptPage(reply);
    const base = windowBaseStateOf(record, page, opening.refusedCursors);
    const moves = retainedMoves?.(page.events);
    if (!moves?.length) return base;
    // A refusal may have fallen entirely in the gap. Ask whether the original notice still
    // stands. An unreadable anchor is also absent. Other failures leave the repair outstanding.
    const omittedAccountMoveIds = new Set<string>();
    for (const move of moves) {
      const anchor = await read({
        sessionId: wireSessionId,
        aroundCursor: heldRowCursor(move),
        limit: 1,
      });
      if (anchor.status === "refused") {
        if (anchor.refusal.code !== TRANSCRIPT_ROW_NOT_FOUND_CODE) {
          throw new RefusalError(anchor.refusal);
        }
        omittedAccountMoveIds.add(move.id);
      }
    }
    return { ...base, omittedAccountMoveIds };
  };
}

/**
 * The base state one record and its window establish. The stream opens after the window's newest
 * row; a window with no rows holds nothing at or before its position, so the stream opens after
 * `earliest`, the position before the oldest surviving event.
 */
function windowBaseStateOf(
  record: SessionReadResponse,
  page: TranscriptWindowPage,
  refusedCursors: ReadonlySet<EventCursor>,
): SessionBaseState {
  const newest = page.events.at(-1);
  const streamAfterCursor = openableCursor(
    newest === undefined ? record.transcriptCursors.earliest : heldRowCursor(newest),
    refusedCursors,
  );
  return {
    ...(newest === undefined ? {} : { cursor: newest.sequence }),
    shape: record.session.shape,
    identity: identityOf(record),
    workflowDefinitionId: record.session.workflowDefinitionId,
    maxStepsPerTurn: record.session.maxStepsPerTurn,
    ...pendingChangesOf(record),
    entities: liveRunEntitiesOf(record),
    runs: page.runs,
    transcript: page.events,
    standingEvents: standingEventsOf(record),
    streamAfterCursor,
    transcriptHead: page.edge,
  };
}

/**
 * The base state a repair takes: the record's live runs and standing events, and the stream
 * reopened after the row the repair names, or before the window's head, `earliest` standing for a
 * window that opened at the log's floor.
 */
function repairBaseStateOf(
  record: SessionReadResponse,
  reopening: RepairReopening,
  refusedCursors: ReadonlySet<EventCursor>,
): SessionBaseState {
  const position =
    reopening.from === "row"
      ? reopening.rowCursor
      : (reopening.headCursor ?? record.transcriptCursors.earliest);
  return {
    shape: record.session.shape,
    identity: identityOf(record),
    workflowDefinitionId: record.session.workflowDefinitionId,
    maxStepsPerTurn: record.session.maxStepsPerTurn,
    ...pendingChangesOf(record),
    entities: liveRunEntitiesOf(record),
    standingEvents: standingEventsOf(record),
    streamAfterCursor: openableCursor(position, refusedCursors),
  };
}

function identityOf({ session }: SessionReadResponse): SessionBaseState["identity"] {
  return {
    addresses: session.addresses,
    createdAt: session.createdAt,
    muted: session.muted,
    tags: session.tags,
  };
}

/** The record's live runs as run entities, their facts holding through its newest position. */
function liveRunEntitiesOf(record: SessionReadResponse): StoredEntity[] {
  const readThroughSequence = decodeEventCursor(record.transcriptCursors.latest);
  return record.liveRuns.map((run) => projectLiveRun(run, readThroughSequence));
}

/** Replay and backward pages cannot put a settled change back on screen. */
function pendingChangesOf(record: SessionReadResponse) {
  const readThroughSequence = decodeEventCursor(record.transcriptCursors.latest);
  const { pendingWorkingFolder, waitingChanges } = record.session;
  return {
    pendingWorkingFolderRead: { pendingWorkingFolder, readThroughSequence },
    waitingChangesRead: { waitingChanges, readThroughSequence },
  };
}

/**
 * The record's standing events as app events. One whose category disagrees with its type is left
 * out, as the stream leaves it out of a frame.
 */
function standingEventsOf(record: SessionReadResponse): ProjectedSessionEvent[] {
  return record.standingEvents.flatMap((standing) => {
    const event = projectSessionEvent(standing.event, standing.cursor, undefined);
    return event === undefined ? [] : [event];
  });
}

/** `cursor`, unless the stream refused it, so no read opens the stream there again. */
function openableCursor(
  cursor: EventCursor,
  refusedCursors: ReadonlySet<EventCursor>,
): EventCursor {
  if (refusedCursors.has(cursor)) {
    throw new RefusalError(
      refuse(SESSION_READ_ORIGIN, "session-unreadable", "Couldn't load session"),
    );
  }
  return cursor;
}
