import type {
  ChangeRequestDetail,
  ChangeRequestIdentity,
  GitReviewSubmitRequest,
  GitReviewSubmitResponse,
} from "@ai-sidekicks/contracts/git/hosting";
import type { GitDiffReadRequest } from "@ai-sidekicks/contracts/git/local";
import type { ReviewNote, ReviewNoteSide } from "@ai-sidekicks/contracts/review-note";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { HeldReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { DiffFile, DiffModel } from "./model.js";

/** The comparisons that belong to the checkout, independent of workflow and cloud snapshots. */
export type CheckoutComparison = Exclude<GitDiffReadRequest, { scope: "workflowRun" }>;

/** A line on one side of the comparison, with an optional thread to open on arrival. */
export interface ReviewLine {
  readonly path: string;
  readonly oldPath?: string;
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
  readonly canEdit: boolean;
  readonly held: HeldReviewNotes;
}

/** The host facts and actions for the request whose diff is on screen. */
export interface HostedReview extends ReviewSession {
  readonly request: ChangeRequestDetail;
  readonly identity: ChangeRequestIdentity;
  readonly currentBranch: boolean;
  readonly writable: boolean;
}

/** Preserve the note locations the person saw even after posting removes the notes. */
export interface SubmittedReview {
  readonly response: GitReviewSubmitResponse;
  readonly isComplete: boolean;
  readonly locations: ReadonlyMap<string, string>;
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
  /** Stable even while a refresh checks whether the line still belongs to this comparison. */
  readonly requested?: ReviewLine | undefined;
  readonly checking?: boolean;
  readonly ordinal?: number | undefined;
  readonly target: ReviewLine | undefined;
}

/** Pin the side that supplied the patch, including the original side of Changes. */
export function noteAnchor(
  diff: DiffModel,
  comparison: CheckoutComparison,
  file: DiffFile,
): ReviewNote["comparison"] | undefined {
  const base = diff.baseCommitId;
  if (!base) return;
  if (comparison.scope === "changes") {
    if (file.change.kind === "deleted") return { scope: comparison.scope, base };
    if (!file.newBlobId) return;
    return { scope: comparison.scope, base, workingTreeBlobId: file.newBlobId };
  }
  const headCommitId = comparison.commitId ?? comparison.range?.headCommitId ?? diff.headCommitId;
  if (!headCommitId) return;
  if (comparison.scope === "changeRequest") {
    if (!diff.requestUrl) return;
    return {
      scope: comparison.scope,
      base,
      headCommitId,
      requestNumber: comparison.changeRequestNumber,
      requestUrl: diff.requestUrl,
    };
  }
  return {
    scope: comparison.scope,
    base,
    headCommitId,
    ...(diff.reviewBranch && { branch: diff.reviewBranch }),
  };
}

/** Navigation, held notes and the unsaved draft agree on the same pair and rename. */
export function matchesNoteAnchor(
  diff: DiffModel,
  comparison: CheckoutComparison,
  file: DiffFile | undefined,
  note: Pick<ReviewNote, "comparison" | "path" | "oldPath">,
): boolean {
  if (!file || file.path !== note.path) return false;
  const oldPath = file.change.kind === "renamed" ? file.change.renamedFrom : undefined;
  if (oldPath !== note.oldPath) return false;
  const here = noteAnchor(diff, comparison, file);
  const there = note.comparison;
  if (
    !here ||
    here.scope !== there.scope ||
    here.base !== there.base ||
    here.requestNumber !== there.requestNumber
  )
    return false;
  if ("headCommitId" in here) {
    return (
      "headCommitId" in there &&
      here.headCommitId === there.headCommitId &&
      here.branch?.name === there.branch?.name &&
      here.branch?.repository === there.branch?.repository &&
      here.requestUrl === there.requestUrl
    );
  }
  return !("headCommitId" in there) && here.workingTreeBlobId === there.workingTreeBlobId;
}

/** Reopen the full range even if a force push removed the selected commit. */
export function selectAllCommits(comparison: CheckoutComparison): CheckoutComparison {
  if (comparison.scope === "changes" || (!comparison.commitId && !comparison.range))
    return comparison;
  const { commitId: _selected, range: _range, ...whole } = comparison;
  return whole;
}

/** A removed line on a rename is part of the old file. */
export function noteLocation(note: ReviewNote): string {
  const path = note.side === "removed" ? (note.oldPath ?? note.path) : note.path;
  const range = note.startLine === undefined ? "" : `${note.startLine}–`;
  return `${path}:${range}${note.line}`;
}

/** Pair an answer with the notes at the send or recovery press. */
export function submittedReview(
  response: GitReviewSubmitResponse,
  notes: readonly ReviewNote[],
): SubmittedReview {
  return {
    response,
    isComplete: response.verdictFailure === undefined && response.failures.length === 0,
    locations: new Map(notes.map((note) => [note.noteId, noteLocation(note)])),
  };
}

/** A hosted discussion without all three coordinates belongs in Discussion alone. */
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
