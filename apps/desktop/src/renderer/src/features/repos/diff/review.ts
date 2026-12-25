import type {
  ChangeRequestDetail,
  GitReviewSubmitRequest,
} from "@ai-sidekicks/contracts/git/hosting";
import type { GitDiffReadRequest } from "@ai-sidekicks/contracts/git/local";
import type { ReviewNote, ReviewNoteSide } from "@ai-sidekicks/contracts/review-note";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { HeldReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** The comparisons that belong to the checkout, independent of workflow and cloud snapshots. */
export type CheckoutComparison = Exclude<GitDiffReadRequest, { scope: "workflowRun" }>;

/** A line on one side of the comparison, with an optional thread to open on arrival. */
export interface ReviewLine {
  readonly path: string;
  readonly side: ReviewNoteSide;
  readonly line: number;
  readonly threadId?: string;
  readonly comparison?: ReviewNote["comparison"];
}

/** The session a review act belongs to, and whether an agent can take a message now. */
export interface ReviewSession {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
  readonly sessionId: SessionId;
  readonly isLive: boolean;
  readonly held: HeldReviewNotes;
}

/** The host facts and actions for the request whose diff is on screen. */
export interface HostedReview extends ReviewSession {
  readonly request: ChangeRequestDetail;
}

/** The request and tip the reviewer saw when the form opened. */
export type ReviewTarget = Pick<
  GitReviewSubmitRequest,
  "changeRequestNumber" | "requestUrl" | "headCommitId" | "reviewContext"
>;

/** The facts at an editable checkout diff. Workflow and conversation comparisons omit these. */
export interface ReviewAnnotations {
  readonly cancelPendingOpen: () => void;
  readonly reload: () => void;
  readonly session: ReviewSession;
  readonly hosted: HostedReview | undefined;
  readonly comparison: CheckoutComparison;
  readonly notes: readonly ReviewNote[];
  readonly filePath: string | undefined;
  /** Repeat presses start at the file again. A reload keeps the previous position. */
  readonly fileVisit: number | undefined;
  readonly target: ReviewLine | undefined;
}

/** Reopen the full range even if a force push removed the selected commit. */
export function selectAllCommits(comparison: CheckoutComparison): CheckoutComparison {
  if (comparison.scope === "changes" || comparison.commitId === undefined) return comparison;
  const { commitId: _selected, ...whole } = comparison;
  return whole;
}

/** A removed line on a rename is part of the old file. */
export function noteLocation(note: ReviewNote): string {
  const path = note.side === "removed" ? (note.oldPath ?? note.path) : note.path;
  const range = note.startLine === undefined ? "" : `${note.startLine}–`;
  return `${path}:${range}${note.line}`;
}

/** A hosted discussion without all three coordinates belongs in Conversation alone. */
export function threadLine(thread: ChangeRequestDetail["threads"][number]): ReviewLine | undefined {
  if (thread.path === undefined || thread.line === undefined || thread.state === "outdated") {
    return undefined;
  }
  return {
    path: thread.path,
    line: thread.line,
    side: thread.side === "old" ? "removed" : "added",
    threadId: thread.threadId,
  };
}
