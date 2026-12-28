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
  | (SessionListing & {
      readonly status: "served";
      /** A new list invalidates all open webhook views. A change names only its session. */
      readonly webhookChange?: { readonly sessionId?: string };
      /** Whether the connection that supplied the whole list still holds. */
      readonly isCurrent?: () => boolean;
    })
  | {
      readonly status: "failed";
      readonly refusal: Refusal;
      readonly retryStanding: RetryStanding;
      /** For display and navigation only. Absent until this feed completes its first listing. */
      readonly lastListing?: SessionListing;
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

/** The last complete list on this feed, even while a replacement read is being retried. */
export function lastSessionListing(directory: SessionDirectoryState): SessionListing | undefined {
  if (directory.status === "served") return directory;
  return directory.status === "failed" ? directory.lastListing : undefined;
}

/**
 * The session as the service's list names it. Only display and read-only checks may opt
 * into the last complete answer during a refusal.
 */
export function listedSessionOf(
  directory: SessionDirectoryState,
  sessionId: string,
  reading: "served" | "lastListed" = "served",
): SessionListEntry | undefined {
  if (reading === "served" && directory.status !== "served") return undefined;
  return lastSessionListing(directory)?.sessions.find((session) => session.sessionId === sessionId);
}

/** A kept window can return only to a session still open and readable. */
export function canRestoreSession(row: SessionListEntry | undefined): boolean {
  return !!row && row.state !== "archived" && row.state !== "closed" && canOpenSession(row);
}

/** Only sessions with readable history may be opened from a row, command or result. */
export function canOpenSession(row: SessionListEntry): boolean {
  return row.state !== "purgeRequested" && row.historyDamage?.state !== "damaged";
}

/** Rows kept apart from live sessions, including an interrupted deletion. */
export function isRetiredSession(row: SessionListEntry): boolean {
  return row.state === "archived" || row.state === "closed" || row.state === "purgeRequested";
}

/** A retired session or one awaiting a recovery decision opens read-only. */
export function canEditSession(row: SessionListEntry): boolean {
  return !row.frozen && !isRetiredSession(row) && row.historyDamage === undefined;
}

/** Recovery follows accepted work even after the source has been closed or archived. */
export function canInspectTransfer(row: SessionListEntry): boolean {
  return (
    !!row.frozen ||
    (row.workflowDefinitionId === undefined &&
      row.state !== "provisioning" &&
      row.state !== "purgeRequested")
  );
}

/** Only live sessions offer a new transfer. */
export function canStartTransfer(row: SessionListEntry): boolean {
  return row.state === "active" && canInspectTransfer(row) && canEditSession(row);
}

/** A workflow's history has no chat workspace to copy into a project. */
export function canConvertSession(row: SessionListEntry): boolean {
  return row.shape === "chat" && row.workflowDefinitionId === undefined && canEditSession(row);
}

/** A complete directory and its daemon-supplied count, kept together across paged reads. */
interface SessionListing {
  readonly sessions: readonly SessionListEntry[];
  readonly chatCount: number;
}
