// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A held review note: a note the person leaves on a line of Review's diff, held by the daemon and scoped to the session.

import type { PendingReview } from "./git/hosting.js";
import type { HostingAddress } from "./git/shared.js";
import type { WireInstant } from "./internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { GitObjectId, ReviewCheckout, ReviewComparisonTag } from "./repo/git-reads.js";
import type { SessionId } from "./session/id.js";

/**
 * The id of one held note, minted by the client, so adding the same note twice makes one note.
 */
export type ReviewNoteId = string & { readonly __brand: "ReviewNoteId" };
/**
 * The scopes a note can be left in: the uncommitted changes, the branch, or a pull request.
 */
export type ReviewNoteScope = "changes" | "branch" | "changeRequest";
/**
 * Which side of the diff the note's line is on.
 */
export type ReviewNoteSide = "added" | "removed";
/**
 * The comparison a note was left in, so pressing the note takes the reader back to it.
 */
export type ReviewNoteComparison =
  | {
      /**
       * The scope.
       */
      scope: ReviewNoteScope;
      /**
       * The exact commit or tree that supplied the comparison's original side.
       */
      base: GitObjectId;
      /**
       * The head commit.
       */
      headCommitId: GitObjectId;
      /**
       * Present only on a local branch with a verified hosted remote.
       */
      branch?: ReviewBranch;
      /**
       * The hosting address the displayed request was read from.
       */
      requestUrl?: HostingAddress;
      /**
       * The pull request, in that scope.
       */
      requestNumber?: number;
    }
  | {
      /**
       * The scope.
       */
      scope: ReviewNoteScope;
      /**
       * The exact commit or tree that supplied the comparison's original side.
       */
      base: GitObjectId;
      /**
       * The working tree's blob, absent only for a deletion.
       */
      workingTreeBlobId?: GitObjectId;
      /**
       * The pull request, in that scope.
       */
      requestNumber?: number;
    };

/**
 * The checkout branch and preferred host repository that supplied a branch draft.
 */
export interface ReviewBranch {
  /**
   * The canonical host and repository path.
   */
  repository: string;
  /**
   * The branch name as Git reported it.
   */
  name: string;
}
/**
 * One held note as the daemon holds it: where it sits, a one-line quote of its line, the
 * person's words, whether its line still exists in the diff, and when it was made and last
 * edited.
 */
export interface ReviewNote {
  /**
   * The comparison it was left in.
   */
  comparison: ReviewNoteComparison;
  /**
   * The file.
   */
  path: string;
  /**
   * The file's earlier path, when it was renamed.
   */
  oldPath?: string;
  /**
   * The line's side.
   */
  side: ReviewNoteSide;
  /**
   * The line, or the last of several.
   */
  line: number;
  /**
   * The first of several lines, at or before `line`.
   */
  startLine?: number;
  /**
   * The note.
   */
  noteId: ReviewNoteId;
  /**
   * A one-line quote of its line.
   */
  quote: string;
  /**
   * The person's words.
   */
  body: string;
  /**
   * Whether its line is gone from the diff.
   */
  stranded: boolean;
  /**
   * When it was made.
   */
  createdAt: WireInstant;
  /**
   * When it was last edited.
   */
  updatedAt: WireInstant;
}
/**
 * `session.reviewNote.add`: holds a new note.
 */
export interface SessionReviewNoteAddRequest {
  /**
   * The comparison it was left in.
   */
  comparison: ReviewNoteComparison;
  /**
   * The file.
   */
  path: string;
  /**
   * The file's earlier path, when it was renamed.
   */
  oldPath?: string;
  /**
   * The line's side.
   */
  side: ReviewNoteSide;
  /**
   * The line, or the last of several.
   */
  line: number;
  /**
   * The first of several lines, at or before `line`.
   */
  startLine?: number;
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The checkout that supplied the patch.
   */
  checkout: ReviewCheckout;
  /**
   * The service's authorization for this comparison in this checkout.
   */
  comparisonTag: ReviewComparisonTag;
  /**
   * The note.
   */
  noteId: ReviewNoteId;
  /**
   * The person's words.
   */
  body: string;
}
/**
 * The note as the daemon holds it.
 */
export interface SessionReviewNoteResponse {
  /**
   * The note.
   */
  note: ReviewNote;
}
/**
 * The version displayed when an edit, discard or handoff began. The words
 * distinguish edits recorded in the same millisecond.
 */
export interface ReviewNoteVersion {
  /**
   * The note.
   */
  noteId: ReviewNoteId;
  /**
   * The displayed words.
   */
  body: string;
  /**
   * The last edit time from the held note.
   */
  updatedAt: WireInstant;
}
/**
 * `session.reviewNote.update`: replaces the words of the note the person edited.
 */
export interface SessionReviewNoteUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The note when editing began.
   */
  original: ReviewNoteVersion;
  /**
   * The new words.
   */
  body: string;
}
/**
 * `session.reviewNote.delete`: discards held notes in one act; the notes chip's `×` discards
 * every note behind one question, and a steer clears every note it carried.
 */
export interface SessionReviewNoteDeleteRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Only unchanged notes from this confirmation or handoff are removed.
   *
   * @minItems 1
   */
  notes: [ReviewNoteVersion, ...ReviewNoteVersion[]];
}
/**
 * The notes actually discarded. Missing and changed notes are left out.
 */
export interface SessionReviewNoteDeleteResponse {
  /**
   * The notes discarded.
   */
  removedNoteIds: ReviewNoteId[];
}
/**
 * The session's held notes.
 */
export interface ReviewNoteSet {
  /**
   * Interrupted submissions, including reviews without line notes.
   */
  pendingReviews: PendingReview[];
  /**
   * The notes.
   */
  notes: ReviewNote[];
}
/**
 * `session.reviewNote.subscribe`: follows a session's held notes, the whole set now and on each
 * change.
 */
export interface SessionReviewNoteSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}

/** The methods of {@link REVIEW_NOTE_METHOD_DESCRIPTORS}, each with its kind. */
export interface ReviewNoteMethodDescriptors {
  readonly "session.reviewNote.add": {
    readonly method: "session.reviewNote.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.reviewNote.update": {
    readonly method: "session.reviewNote.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.reviewNote.delete": {
    readonly method: "session.reviewNote.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.reviewNote.subscribe": {
    readonly method: "session.reviewNote.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link REVIEW_NOTE_METHOD_DESCRIPTORS}. */
export interface ReviewNoteMethodTypes {
  readonly "session.reviewNote.add": {
    readonly params: SessionReviewNoteAddRequest;
    readonly result: SessionReviewNoteResponse;
  };
  readonly "session.reviewNote.update": {
    readonly params: SessionReviewNoteUpdateRequest;
    readonly result: SessionReviewNoteResponse;
  };
  readonly "session.reviewNote.delete": {
    readonly params: SessionReviewNoteDeleteRequest;
    readonly result: SessionReviewNoteDeleteResponse;
  };
  readonly "session.reviewNote.subscribe": {
    readonly params: SessionReviewNoteSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ReviewNoteSet;
  };
}
/** The held-note methods. */
export const REVIEW_NOTE_METHOD_DESCRIPTORS: ReviewNoteMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.reviewNote.add": /* @__PURE__ */ Object.freeze({
      method: "session.reviewNote.add",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.reviewNote.update": /* @__PURE__ */ Object.freeze({
      method: "session.reviewNote.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.reviewNote.delete": /* @__PURE__ */ Object.freeze({
      method: "session.reviewNote.delete",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.reviewNote.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.reviewNote.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
