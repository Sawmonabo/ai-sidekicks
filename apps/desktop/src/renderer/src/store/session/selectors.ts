// The narrow reads a view may make of a session store's state: the transcript, the standing
// events, the pending working-folder move and the one dropped for a removed tree, a whole
// partition or one entity, never a composed whole-pane object, so `useSyncExternalStore` bails on
// `Object.is` for every kind the last transition did not touch.
//
// No selector checks a wire body: a validating body read needs the canonical shape, which only the
// daemon service owns, so a store hook that wants one takes it as an injected reader.

import type { SessionPendingWorkingFolderChangedPayload } from "@ai-sidekicks/contracts/session/directory";
import type { SessionRecord, SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { payloadOf, type ProjectedSessionEvent, type StoredEntity } from "./entities/vocabulary.js";
import type { EntityKind, EntityRef } from "#renderer/lib/entity-kinds.js";
import { PENDING_WORKING_FOLDER_EVENT_KIND } from "./standing-events.js";
import { StreamedText } from "./apply/streamed-rows.js";
import type { SessionStoreState } from "./state.js";

/**
 * The session's transcript: the stored array itself, so the store's `Object.is` check is a pointer
 * check; a mapped array would re-render the reader on every event.
 */
export function selectTranscript(state: SessionStoreState): readonly ProjectedSessionEvent[] {
  return state.transcript;
}

/** A live summary can resume after a tool. A new invocation, reply or turn ends the indication. */
export function selectIsStreamingReasoning(state: SessionStoreState, runId: string): boolean {
  const last = selectTranscript(state).findLast(
    (event) =>
      event.payload?.["runId"] === runId &&
      (event.kind === "agent.thinking.updated" ||
        event.kind === "agent.message.sent" ||
        event.kind === "agent.toolCall.invoked" ||
        event.kind === "agent.turn.started"),
  );
  const content = last?.kind === "agent.thinking.updated" ? last.content : undefined;
  return (
    content?.status === "available" &&
    content.body instanceof StreamedText &&
    !content.body.isComplete
  );
}

/** Whether the session is a chat or a project, or `undefined` until its first read lands. */
export function selectSessionShape(state: SessionStoreState): SessionShape | undefined {
  return state.shape;
}

/**
 * The move waiting for the session's run to end, the folder it goes to, or `undefined` when none
 * waits or before the first read lands: the newest change event where it lies past the read, else
 * the read's.
 */
export function selectPendingWorkingFolder(
  state: SessionStoreState,
): NonNullable<SessionRecord["pendingWorkingFolder"]> | undefined {
  const changed = pendingWorkingFolderChangeAfterRead(state);
  const pending =
    changed === undefined
      ? state.pendingWorkingFolderRead?.pendingWorkingFolder
      : payloadOf(changed, PENDING_WORKING_FOLDER_EVENT_KIND)?.pendingWorkingFolder;
  return pending ?? undefined;
}

/**
 * The pending move the service dropped because the tree it went to was removed, while the change
 * event that reports it lies past the read, else `undefined`. It is the stored payload's own
 * member, so its identity marks the one drop.
 */
export function selectRemovedTreeMove(
  state: SessionStoreState,
): SessionPendingWorkingFolderChangedPayload["removedTreeMove"] {
  const changed = pendingWorkingFolderChangeAfterRead(state);
  return changed === undefined
    ? undefined
    : payloadOf(changed, PENDING_WORKING_FOLDER_EVENT_KIND)?.removedTreeMove;
}

/** The events the newest batch admitted, the transcript's tail held or not. */
export function selectLastAdmittedEvents(
  state: SessionStoreState,
): readonly ProjectedSessionEvent[] {
  return state.lastAdmittedEvents;
}

/**
 * The newest event of each kind and subject a standing fact is read from, whatever rows the window
 * holds: the stored array itself, so a reader folds again only when one of them changed.
 */
export function selectStandingEvents(state: SessionStoreState): readonly ProjectedSessionEvent[] {
  return state.standingEvents;
}

/** The provider's latest list, cleared by a fresh read or a newer event with an empty list. */
export function selectWaitingChanges(
  state: SessionStoreState,
): SessionRecord["waitingChanges"] | undefined {
  const read = state.waitingChangesRead;
  const changed = state.standingEvents.find(
    (event) => event.kind === "session.waitingChanges.changed",
  );
  return changed !== undefined &&
    (read === undefined || changed.sequence > read.readThroughSequence)
    ? payloadOf(changed, "session.waitingChanges.changed")?.waitingChanges
    : read?.waitingChanges;
}

/** Every entity of one kind. A narrow pick, never a whole-pane object. */
export function selectPartition(
  state: SessionStoreState,
  kind: EntityKind,
): Readonly<Record<string, StoredEntity>> {
  return state.partitions[kind];
}

/** One entity, or `undefined` when the store has never seen it. */
export function selectEntity(state: SessionStoreState, ref: EntityRef): StoredEntity | undefined {
  return state.partitions[ref.kind][ref.id];
}

// The newest change of the pending move where it lies past the read, which it then stands over.
function pendingWorkingFolderChangeAfterRead(
  state: SessionStoreState,
): ProjectedSessionEvent | undefined {
  const read = state.pendingWorkingFolderRead;
  const changed = state.standingEvents.find(
    (event) => event.kind === PENDING_WORKING_FOLDER_EVENT_KIND,
  );
  return changed !== undefined &&
    (read === undefined || changed.sequence > read.readThroughSequence)
    ? changed
    : undefined;
}
