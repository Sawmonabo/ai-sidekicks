// The sessions on the service, as a view can know them. The service's directory is a different
// question from the set this window has open (`useOpenSessionIds`): a service with six sessions
// and a window that opened none is not empty.

import type {
  SessionListChange,
  SessionListEntry,
} from "@ai-sidekicks/contracts/session/directory";

import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

import type { Feed } from "../../shared-feed.js";

/**
 * What a view knows about the service's sessions at one moment. A served list carries
 * `chatCount`, the chats the service counts for the Chats header, so no view counts them.
 * `failed` carries its refusal, for diagnostics only, and where its retries stand; the screen says
 * only that the list could not be read.
 */
export type SessionDirectoryState =
  | { readonly status: "reading" }
  | {
      readonly status: "served";
      /** Whether the connection that supplied the whole list still holds. */
      readonly isCurrent?: () => boolean;
      readonly sessions: readonly SessionListEntry[];
      readonly chatCount: number;
    }
  | {
      readonly status: "failed";
      readonly refusal: Refusal;
      readonly retryStanding: RetryStanding;
    };

/**
 * One delivery on the service's session list feed: the list as it stands with its chat count,
 * whole once `isComplete` is true and otherwise continued by `page` changes; one change to it,
 * which carries the count after it; or word that the feed lost its place, with why and where its
 * retries stand, so the list is not to be trusted until it is restated.
 */
export type SessionDirectoryFrame =
  | {
      readonly kind: "list";
      /** Whether the connection that supplied the whole list still holds. */
      readonly isCurrent?: () => boolean;
      readonly sessions: readonly SessionListEntry[];
      readonly chatCount: number;
      readonly isComplete: boolean;
    }
  | { readonly kind: "change"; readonly change: SessionListChange }
  | {
      readonly kind: "lost";
      readonly refusal: Refusal;
      readonly retryStanding: RetryStanding;
    };

/**
 * Open the service's session list feed, handing each frame on, until the handle releases it. The
 * composition holds it stable per window.
 */
export type SessionDirectoryFeed = Feed<SessionDirectoryFrame>;

/**
 * The session `sessionId` as the service's list names it, or `undefined` while the list is not
 * served or does not name that session yet.
 */
export function listedSessionOf(
  directory: SessionDirectoryState,
  sessionId: string,
): SessionListEntry | undefined {
  return directory.status === "served"
    ? directory.sessions.find((session) => session.sessionId === sessionId)
    : undefined;
}

/** A kept window can return only to a session still open and readable. */
export function canRestoreSession(row: SessionListEntry | undefined): boolean {
  return !!row && row.state !== "archived" && row.state !== "closed" && canOpenSession(row);
}

/** Only sessions with readable history may be opened from a row, command or result. */
export function canOpenSession(row: SessionListEntry): boolean {
  return row.state !== "purgeRequested" && row.historyDamage?.state !== "damaged";
}
