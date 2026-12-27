// The newest event of each kind a standing fact is read from, held apart from the window: a shell's
// newest change of holder, each event that brought an agent into the session, each agent's newest
// change of provider binding and newest failed switch, pending changes, the latest worktree setup,
// each distinct provider warning and the most recent provider update until the next user message.
// The window releases distant rows and the tail detaches, but these facts stand until a
// newer event of the same kind and subject replaces them, so the store keeps the events and every
// reader folds them as it would the log.
//
// A read seeds them (`session.read`'s standing events), and every row the stream admits, a page
// recovers or a window read carries advances them. Newest by sequence wins whatever order rows
// arrive in, since a backward page delivers older rows after newer ones. The read's record, not
// its standing events, seeds the pending move; a change event stands over it only once newer.

import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { TERMINAL_CONTROL_CHANGED_EVENT } from "@ai-sidekicks/contracts/terminal";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";

import { readWireString } from "#renderer/lib/wire/strings.js";
import { payloadOf, type ProjectedSessionEvent } from "./entities/vocabulary.js";
import { readResolvedAgentId } from "./events/run/entity-body.js";
import { RUN_QUEUED_EVENT_KIND } from "./events/run/state-kinds.js";

/**
 * The event a change of the session's pending working-folder move arrives as, carrying the move
 * that waits now or `null`.
 */
export const PENDING_WORKING_FOLDER_EVENT_KIND: Extract<
  SessionEventType,
  "session.pendingWorkingFolder.changed"
> = "session.pendingWorkingFolder.changed";

/**
 * The event kind of the session's birth, which brings the lead into the session. Typed against the
 * taxonomy so a misspelling fails to compile.
 */
export const SESSION_CREATED_EVENT_KIND: Extract<SessionEventType, "session.created"> =
  "session.created";

/**
 * `held` with each event of `events` a standing fact reads in place of the held event of its kind
 * and subject, where it is newer, in sequence order. Answers `held` itself when nothing changed, so
 * a reader keyed on its identity does not fold again.
 */
export function mergeStandingEvents(
  held: readonly ProjectedSessionEvent[],
  events: readonly ProjectedSessionEvent[],
  source: "page" | "stream" | "read" = "page",
): readonly ProjectedSessionEvent[] {
  let merged: ProjectedSessionEvent[] | undefined;
  // A read omits a build notice once a message followed it. Older pages cannot reinstate it.
  if (source === "read" && held.some(isBuildUpdate)) {
    merged = held.filter((event) => !isBuildUpdate(event));
  }
  let positions: Map<string, number> | undefined;
  for (const event of events) {
    if (source === "stream" && event.kind === USER_MESSAGE_EVENT_TYPE) {
      const current = merged ?? held;
      const index = current.findIndex(isBuildUpdate);
      if (index >= 0 && current[index]!.sequence < event.sequence) {
        merged ??= [...held];
        merged.splice(index, 1);
        positions = undefined;
      }
      continue;
    }
    if (source === "page" && isBuildUpdate(event)) continue;
    const key = standingKey(event);
    if (key === undefined) continue;
    const current = merged ?? held;
    positions ??= new Map(current.map((standing, index) => [standingKey(standing)!, index]));
    const index = positions.get(key);
    const standing = index === undefined ? undefined : current[index];
    if (standing !== undefined && standing.sequence >= event.sequence) {
      continue;
    }
    merged ??= [...held];
    if (index === undefined) {
      positions.set(key, merged.length);
      merged.push(event);
    } else {
      merged[index] = event;
    }
  }
  return merged === undefined ? held : merged.sort((left, right) => left.sequence - right.sequence);
}

function isBuildUpdate(event: ProjectedSessionEvent): boolean {
  return payloadOf(event, "session.notice.posted")?.kind === "providerUpdated";
}

function standingKey(event: ProjectedSessionEvent): string | undefined {
  const subject = standingSubjectOf(event);
  return subject === undefined ? undefined : event.kind + ":" + subject;
}

// The subject of an event whose kind has one per session, and of a lease change naming no shell,
// which every shell's fold reads. No run, shell or agent id is empty, so it names none of them.
const UNNAMED_SUBJECT = "";

/** What a standing event is about, or `undefined` for an event no standing fact reads. */
function standingSubjectOf(event: ProjectedSessionEvent): string | undefined {
  switch (event.kind) {
    // Readable or not: an unreadable change is what keeps a shell's lease unread.
    case TERMINAL_CONTROL_CHANGED_EVENT:
      return readWireString(event.payload?.["terminalId"]) ?? UNNAMED_SUBJECT;
    case "session.notice.posted": {
      const notice = payloadOf(event, "session.notice.posted");
      if (notice?.kind === "providerUpdated") return notice.kind;
      if (notice?.kind === "lowerCreditModelAnswered") return notice.kind;
      if (
        (notice?.kind === "usageNoticeChanged" || notice?.kind === "lowerCreditModelOffered") &&
        !notice.inheritedFromParent
      )
        return notice.kind;
      // Match the service's grouping, including distinct reasons under the same summary.
      return notice?.kind === "providerWarning"
        ? JSON.stringify([notice.source, notice.text, notice.details])
        : undefined;
    }
    case "worktree.created":
      return payloadOf(event, "worktree.created")?.restoredFrom === undefined
        ? UNNAMED_SUBJECT
        : undefined;
    case SESSION_CREATED_EVENT_KIND:
    case "session.waitingChanges.changed":
    case PENDING_WORKING_FOLDER_EVENT_KIND:
      return UNNAMED_SUBJECT;
    case RUN_QUEUED_EVENT_KIND:
      return readResolvedAgentId(event.payload);
    // A failure can change the payer while the last applied binding still stands.
    case AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT:
    case AGENT_PROVIDER_BINDING_CHANGED_EVENT:
      return readWireString(event.payload?.["agentId"]);
    default:
      return undefined;
  }
}
