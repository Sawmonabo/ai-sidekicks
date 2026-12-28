// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Local Git facts, Review, ship actions, Generate and git.settled.

import type { AgentAccentHue, AgentDefinitionId, AgentId } from "../agent/definition.js";
import type { ChildHandle } from "../agent/tree.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscriptionId } from "../jsonrpc/streaming.js";
import type { ProviderId } from "../provider/id.js";
import type { Sha256Hex } from "../release-manifest.js";
import type {
  GitDiffRange,
  GitObjectId,
  ProjectFileGap,
  ReviewCheckout,
  ReviewComparisonTag,
  ReviewFileOffer,
} from "../repo/git-reads.js";
import type { ReviewBranch } from "../review-note.js";
import type { RunId } from "../run/id.js";
import type { SessionId } from "../session/id.js";
import type { WorkflowNodeId } from "../workflow/definition/document.js";
import type { WorkflowRunId } from "../workflow/run/id.js";
import type { WorkflowRunEpoch, WorkflowRunPauseNumber } from "../workflow/run/snapshot.js";
import type { ChangeRequestSummary, GitHostKind, ReviewSubmitVerdict } from "./hosting.js";
import type { ChangeRequestNumber, GitShortObjectId, HostingAddress } from "./shared.js";

/** Maximum checkpoints read into one active band at a time. */
export const DIFF_BAND_BLOCKS = 128 as const;

/** File metadata read together for a viewport. The byte limit can shorten the page. */
export const DIFF_FILE_GROUP = 64 as const;

/**
 * One press, identified before submission so the same progress can be read on reconnect.
 */
export type GitActId = string & { readonly __brand: "GitActId" };
/**
 * The half-finished git operations that stop a commit until they are ended.
 */
export type PendingGitOperationKind = "merge" | "rebase" | "bisect";
/**
 * Where one command of a running act stands.
 */
export type GitActCommandState = "pending" | "running" | "done" | "failed";
/**
 * Why a changed file's contents cannot be shown.
 */
export type DiffFileUnreadableReason = "permissionDenied" | "notRegularFile";
/**
 * One of a workflow run's snapshot points: its start, an approval pause, or its end, within one
 * execution of the run (each re-execution opens the next epoch, counted from 0).
 */
export type WorkflowRunSnapshotPoint =
  | {
      point: "start";
      /**
       * The execution.
       */
      epoch: WorkflowRunEpoch;
    }
  | {
      point: "pause";
      /**
       * The execution.
       */
      epoch: WorkflowRunEpoch;
      /**
       * The pause.
       */
      pauseNumber: WorkflowRunPauseNumber;
    }
  | {
      point: "end";
      /**
       * The execution.
       */
      epoch: WorkflowRunEpoch;
    };
/**
 * `git.diff.subscribe`, one arm per comparison.
 */
export type GitDiffReadRequest =
  | {
      scope: "changes";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * When navigating from a checked path, require its original checkout.
       */
      checkout?: ReviewCheckout;
    }
  | {
      scope: "branch";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The base.
       */
      base?: string;
      /**
       * An exact pair instead of one commit.
       */
      range?: GitDiffRange;
      /**
       * One commit of the branch.
       */
      commitId?: GitObjectId;
    }
  | {
      scope: "changeRequest";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The change request.
       */
      changeRequestNumber: ChangeRequestNumber;
      /**
       * The selected repository and request, even if the branch changes.
       */
      requestUrl: HostingAddress;
      /**
       * An exact pair from this request instead of one commit.
       */
      range?: GitDiffRange;
      /**
       * One commit of the request.
       */
      commitId?: GitObjectId;
    }
  | {
      scope: "workflowRun";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run.
       */
      workflowRunId: WorkflowRunId;
      /**
       * The earlier point.
       */
      from: WorkflowRunSnapshotPoint;
      /**
       * The later point.
       */
      to: WorkflowRunSnapshotPoint;
    };
/**
 * One changed path, composed into a single patch however many edits touched it, by what
 * happened to it between the two sides; a copy reads `added`, and only a rename carries
 * the old path.
 */
export type DiffFile =
  | {
      kind: "added";
      /**
       * Only a rename carries the old path.
       */
      oldPath?: never;
      /**
       * The path.
       */
      path: string;
      /**
       * Whether its mode changed.
       */
      modeChanged?: boolean;
      /**
       * Whether it is binary.
       */
      binary?: boolean;
      /**
       * Why its contents cannot be shown.
       */
      unreadable?: DiffFileUnreadableReason;
      /**
       * Lines added.
       */
      additions: number;
      /**
       * Lines deleted.
       */
      deletions: number;
      /**
       * Size of the selected unified patch, absent for binary or unreadable files.
       */
      patchBytes?: number;
      /**
       * Digest of the original bytes, including headers and newline markers.
       */
      patchDigest?: Sha256Hex;
      /**
       * The pinned source of unchanged lines in this file.
       */
      gap?: ProjectFileGap;
      /**
       * The blob before.
       */
      oldBlobId?: GitObjectId;
      /**
       * The blob after.
       */
      newBlobId?: GitObjectId;
      /**
       * The newest turn that touched it; absent for a change made outside a turn.
       */
      newestTurn?: number;
      /**
       * On a workflow run's diff, the step that changed it; absent for an edit made in
       * the checkout by anyone else.
       */
      step?: DiffFileStep;
    }
  | {
      kind: "deleted";
      /**
       * Only a rename carries the old path.
       */
      oldPath?: never;
      /**
       * The path.
       */
      path: string;
      /**
       * Whether its mode changed.
       */
      modeChanged?: boolean;
      /**
       * Whether it is binary.
       */
      binary?: boolean;
      /**
       * Why its contents cannot be shown.
       */
      unreadable?: DiffFileUnreadableReason;
      /**
       * Lines added.
       */
      additions: number;
      /**
       * Lines deleted.
       */
      deletions: number;
      /**
       * Size of the selected unified patch, absent for binary or unreadable files.
       */
      patchBytes?: number;
      /**
       * Digest of the original bytes, including headers and newline markers.
       */
      patchDigest?: Sha256Hex;
      /**
       * The pinned source of unchanged lines in this file.
       */
      gap?: ProjectFileGap;
      /**
       * The blob before.
       */
      oldBlobId?: GitObjectId;
      /**
       * The blob after.
       */
      newBlobId?: GitObjectId;
      /**
       * The newest turn that touched it; absent for a change made outside a turn.
       */
      newestTurn?: number;
      /**
       * On a workflow run's diff, the step that changed it; absent for an edit made in
       * the checkout by anyone else.
       */
      step?: DiffFileStep;
    }
  | {
      kind: "renamed";
      /**
       * The path before the rename.
       */
      oldPath: string;
      /**
       * The path.
       */
      path: string;
      /**
       * Whether its mode changed.
       */
      modeChanged?: boolean;
      /**
       * Whether it is binary.
       */
      binary?: boolean;
      /**
       * Why its contents cannot be shown.
       */
      unreadable?: DiffFileUnreadableReason;
      /**
       * Lines added.
       */
      additions: number;
      /**
       * Lines deleted.
       */
      deletions: number;
      /**
       * Size of the selected unified patch, absent for binary or unreadable files.
       */
      patchBytes?: number;
      /**
       * Digest of the original bytes, including headers and newline markers.
       */
      patchDigest?: Sha256Hex;
      /**
       * The pinned source of unchanged lines in this file.
       */
      gap?: ProjectFileGap;
      /**
       * The blob before.
       */
      oldBlobId?: GitObjectId;
      /**
       * The blob after.
       */
      newBlobId?: GitObjectId;
      /**
       * The newest turn that touched it; absent for a change made outside a turn.
       */
      newestTurn?: number;
      /**
       * On a workflow run's diff, the step that changed it; absent for an edit made in
       * the checkout by anyone else.
       */
      step?: DiffFileStep;
    }
  | {
      kind: "modified";
      /**
       * Only a rename carries the old path.
       */
      oldPath?: never;
      /**
       * The path.
       */
      path: string;
      /**
       * Whether its mode changed.
       */
      modeChanged?: boolean;
      /**
       * Whether it is binary.
       */
      binary?: boolean;
      /**
       * Why its contents cannot be shown.
       */
      unreadable?: DiffFileUnreadableReason;
      /**
       * Lines added.
       */
      additions: number;
      /**
       * Lines deleted.
       */
      deletions: number;
      /**
       * Size of the selected unified patch, absent for binary or unreadable files.
       */
      patchBytes?: number;
      /**
       * Digest of the original bytes, including headers and newline markers.
       */
      patchDigest?: Sha256Hex;
      /**
       * The pinned source of unchanged lines in this file.
       */
      gap?: ProjectFileGap;
      /**
       * The blob before.
       */
      oldBlobId?: GitObjectId;
      /**
       * The blob after.
       */
      newBlobId?: GitObjectId;
      /**
       * The newest turn that touched it; absent for a change made outside a turn.
       */
      newestTurn?: number;
      /**
       * On a workflow run's diff, the step that changed it; absent for an edit made in
       * the checkout by anyone else.
       */
      step?: DiffFileStep;
    };
/**
 * A commit trailer resolved to a run in this repository's mount lineage.
 */
export type DiffCommitAgent =
  | {
      kind: "run";
      /**
       * The agent.
       */
      agentId: AgentId;
      /**
       * Its name.
       */
      name: string;
      /**
       * The saved definition it started from, where present.
       */
      definitionId?: AgentDefinitionId;
      /**
       * The hue chosen by that definition when the agent joined its session.
       */
      accentHue?: AgentAccentHue;
    }
  | {
      kind: "providerChild";
      /**
       * The provider that started the helper.
       */
      providerName: ProviderId;
      /**
       * The role the helper started in, where its provider reported one.
       */
      name?: string;
      /**
       * Only the reviewing session can use its own helper's handle.
       */
      childHandle?: ChildHandle;
    };
/**
 * A zero-based address in the selected comparison.
 */
export type GitDiffWindow =
  | {
      kind: "files";
      /**
       * Index of the first file.
       */
      start: number;
      /**
       * Requested number of consecutive files.
       */
      count: number;
    }
  | {
      kind: "find";
      /**
       * The literal destination or deleted path.
       */
      path: string;
    }
  | {
      kind: "editor";
      /**
       * Index of the selected file.
       */
      file: number;
    }
  | {
      kind: "picture";
      /**
       * The immutable file ordinal.
       */
      file: number;
      /**
       * The original when true, the replacement otherwise.
       */
      before: boolean;
      /**
       * Remaining preview budget for encoded bytes and decoded pixels.
       */
      budget: number;
      /**
       * Byte offset on this side.
       */
      offset: number;
    }
  | {
      kind: "commits";
      /**
       * Index of the first commit.
       */
      start: number;
    }
  | {
      kind: "commitSubject";
      /**
       * Index of the selected commit.
       */
      commit: number;
      /**
       * Byte offset in its subject.
       */
      offset: number;
      /**
       * Requested bytes, also bounded by the page budget.
       */
      length: number;
    }
  | {
      kind: "layout";
      /**
       * Global ordinal of the first band.
       */
      start: number;
    }
  | {
      kind: "blocks";
      /**
       * Global ordinal of the first block.
       */
      start: number;
      /**
       * Requested number of consecutive blocks.
       */
      count: number;
    }
  | {
      kind: "patch";
      /**
       * Index of the file.
       */
      file: number;
      /**
       * Byte offset within the complete unified patch for this file.
       */
      offset: number;
      /**
       * Maximum number of bytes to return, also limited by the page budget.
       */
      length: number;
    };
/**
 * Advance by the returned entry or byte count, up to the selected total.
 */
export type GitDiffPageResponse =
  | {
      kind: "files";
      /**
       * Changed paths and their pinned sources.
       */
      files: DiffCatalogFile[];
    }
  | {
      kind: "find";
      /**
       * Zero-based file ordinal when present.
       */
      file?: number;
    }
  | {
      kind: "editor";
      /**
       * The selected checkout.
       */
      checkout: ReviewCheckout;
      /**
       * Editor target for the selected file.
       */
      openFile: ReviewFileOffer;
    }
  | {
      kind: "picture";
      /**
       * Cost of the complete side, including its decoded pixels.
       */
      cost: number;
      /**
       * Total bytes of this side.
       */
      size: number;
      /**
       * The next bytes in order.
       */
      data: Uint8Array;
    }
  | {
      kind: "pictureTooLarge";
    }
  | {
      kind: "commits";
      /**
       * Commit headers.
       */
      commits: DiffCommit[];
      /**
       * Total byte length if only a prefix of the final subject fit.
       */
      subjectBytes?: number;
    }
  | {
      kind: "commitSubject";
      /**
       * Unmodified subject bytes.
       */
      data: Uint8Array;
    }
  | {
      kind: "layout";
      /**
       * Consecutive summaries in file order.
       */
      bands: DiffBand[];
    }
  | {
      kind: "blocks";
      /**
       * Checkpoints in Git order.
       */
      blocks: DiffBlock[];
    }
  | {
      kind: "patch";
      /**
       * Unmodified bytes at the requested offset.
       */
      data: Uint8Array;
    };
/**
 * `git.action.preview`: one ship act with the values of its form. The preview and the
 * execution take this one shape, so the commands shown before the press are built by the code
 * that runs them.
 */
export type GitActionPreviewRequest =
  | {
      act: "commit";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The commit form.
       */
      formValues: CommitFormValues;
    }
  | {
      act: "push";
      /**
       * The session.
       */
      sessionId: SessionId;
    }
  | {
      act: "pull";
      /**
       * The session.
       */
      sessionId: SessionId;
    }
  | {
      act: "openChangeRequest";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The change-request form.
       */
      formValues: ChangeRequestFormValues;
    };
/**
 * `git.action.execute`: the act, and with `retryFromCommand` the earlier act's failed
 * command it resumes at instead of starting over.
 */
export type GitActionExecuteRequest =
  | {
      act: "commit";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The commit form.
       */
      formValues: CommitFormValues;
      /**
       * The caller's id for this press, including a new id for an explicit retry.
       */
      actId: GitActId;
      /**
       * Pins the preview's checkout, tip, index and arguments across the confirmation.
       */
      previewKey: string;
      /**
       * The failed command to resume at.
       */
      retryFromCommand?: GitActRetryPoint;
    }
  | {
      act: "push";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The caller's id for this press, including a new id for an explicit retry.
       */
      actId: GitActId;
      /**
       * Pins the preview's checkout, tip, index and arguments across the confirmation.
       */
      previewKey: string;
      /**
       * The failed command to resume at.
       */
      retryFromCommand?: GitActRetryPoint;
    }
  | {
      act: "pull";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The caller's id for this press, including a new id for an explicit retry.
       */
      actId: GitActId;
      /**
       * Pins the preview's checkout, tip, index and arguments across the confirmation.
       */
      previewKey: string;
      /**
       * The failed command to resume at.
       */
      retryFromCommand?: GitActRetryPoint;
    }
  | {
      act: "openChangeRequest";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The change-request form.
       */
      formValues: ChangeRequestFormValues;
      /**
       * The caller's id for this press, including a new id for an explicit retry.
       */
      actId: GitActId;
      /**
       * Pins the preview's checkout, tip, index and arguments across the confirmation.
       */
      previewKey: string;
      /**
       * The failed command to resume at.
       */
      retryFromCommand?: GitActRetryPoint;
    };
/**
 * A completed Git action in the conversation. The run identifies an agent's commit or
 * opened request. A push names only the action.
 */
export type GitSettledPayload =
  | {
      cause: "failed";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The failed action.
       */
      action: string;
      /**
       * The last error line after removing credentials.
       */
      detail: string;
    }
  | {
      cause: "committed";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The commit.
       */
      commitId: GitObjectId;
      /**
       * Git's own abbreviation.
       */
      shortId: GitShortObjectId;
      /**
       * The subject as committed, including any hook edits.
       */
      subject: string;
      /**
       * The agent's run that made it.
       */
      runId?: RunId;
    }
  | {
      cause: "pushed";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The branch pushed.
       */
      branch: string;
    }
  | {
      cause: "pulled";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The branch pulled.
       */
      branch: string;
      /**
       * The commit it pulled to.
       */
      commitId: GitObjectId;
    }
  | {
      cause: "pullRequestOpened";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The service whose request vocabulary the conversation uses.
       */
      hostKind: GitHostKind;
      /**
       * Its number.
       */
      requestNumber: ChangeRequestNumber;
      /**
       * Its address.
       */
      requestUrl: HostingAddress;
      /**
       * The agent's run that opened it.
       */
      runId?: RunId;
    }
  | {
      cause: "reviewPosted";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The service whose request vocabulary the conversation uses.
       */
      hostKind: GitHostKind;
      /**
       * The change request.
       */
      requestNumber: ChangeRequestNumber;
      /**
       * The canonical request page when the review recorded its repository.
       */
      requestUrl?: HostingAddress;
      /**
       * The verdict.
       */
      verdict: ReviewSubmitVerdict;
    };

/**
 * The details of a `git.generateFailed` refusal: the provider's own words; nothing falls
 * back to another provider, model or account.
 */
export interface GitGenerateFailedDetails {
  /**
   * The provider's words.
   */
  providerFailureDetail: string;
}
/**
 * The details of a `git.generateRefused` refusal: why, in the provider's own words; nothing
 * falls back to another provider, model or account.
 */
export interface GitGenerateRefusedDetails {
  /**
   * Why.
   */
  reason: "providerRefused";
  /**
   * The provider's words.
   */
  providerFailureDetail: string;
}
/**
 * A half-finished merge, rebase or bisect, with the command that ends it.
 */
export interface PendingGitOperation {
  /**
   * The operation.
   */
  kind: PendingGitOperationKind;
  /**
   * The command that ends it.
   */
  endCommand: string;
}
/**
 * The `git.branchContext.read` result: the branch's ship facts, which also carry what the
 * change-request form opens with.
 */
export interface GitBranchContextReadResponse {
  /**
   * The session's branch.
   */
  headBranch: string;
  /**
   * The branch it ships to.
   */
  baseBranch: string;
  /**
   * The repository's default branch.
   */
  defaultBranch: string;
  /**
   * The subject and body of the branch tip seed the editable request.
   */
  proposedTitle: string;
  /**
   * The branch tip's body.
   */
  proposedDescription: string;
  /**
   * Whether there is a remote to push to or pull from.
   */
  hasRemote: boolean;
  /**
   * Its upstream.
   */
  upstreamRef?: string;
  /**
   * Uncommitted files.
   */
  uncommittedFileCount: number;
  /**
   * Commits ahead of the base.
   */
  aheadOfBase: number;
  /**
   * Commits behind the base.
   */
  behindBase: number;
  /**
   * Commits not pushed.
   */
  unpushedCommitCount: number;
  /**
   * The branch was never pushed, so opening a change request pushes it first.
   */
  neverLeftMachine: boolean;
  /**
   * A half-finished operation.
   */
  pendingOperation?: PendingGitOperation;
  /**
   * The branch's change requests, newest first.
   */
  changeRequests: ChangeRequestSummary[];
  /**
   * The hosting service; absent where the daemon cannot say which service the remote is.
   */
  hostKind?: GitHostKind;
  /**
   * When the background fetch `behindBase` comes from last succeeded.
   */
  countsAsOf?: WireInstant;
}
/**
 * The workflow step that changed a file, named as the run's pinned version names it.
 */
export interface DiffFileStep {
  /**
   * The step's node.
   */
  nodeId: WorkflowNodeId;
  /**
   * Its name.
   */
  nodeName: string;
}
/**
 * A branch comparison commit. Commits without a resolved maker carry no mark.
 */
export interface DiffCommit {
  /**
   * The commit.
   */
  commitId: GitObjectId;
  /**
   * Its short id.
   */
  shortId: GitShortObjectId;
  /**
   * Its subject.
   */
  subject: string;
  /**
   * When it landed.
   */
  landedAt: WireInstant;
  /**
   * The agent whose run made it.
   */
  agent?: DiffCommitAgent;
}
/**
 * The selected comparison. Its subscription holds every file until cancellation.
 * `head` and `base` name the two ends. Branch and change request comparisons include commits.
 */
export interface GitDiffFrame {
  /**
   * Ordered file, patch and commit identity for reconnecting a checkout comparison. Workflow
   * snapshots have immutable endpoints and omit this digest.
   */
  contentDigest?: Sha256Hex;
  /**
   * Proof for a note in this exact comparison. Workflow snapshots do not offer notes.
   */
  comparisonTag?: ReviewComparisonTag;
  /**
   * The checkout that supplied the comparison, absent for workflow snapshots.
   */
  checkout?: ReviewCheckout;
  /**
   * The original branch and hosted remote for publishing a branch draft.
   */
  reviewBranch?: ReviewBranch;
  /**
   * The head end.
   */
  head: string;
  /**
   * The branch or request tip, even when the comparison shows only one commit.
   */
  headCommitId?: GitObjectId;
  /**
   * The host's base before resolving the merge base or selecting one commit.
   */
  requestBaseCommitId?: GitObjectId;
  /**
   * The address of the change request whose patch was read.
   */
  requestUrl?: HostingAddress;
  /**
   * The base end.
   */
  base: string;
  /**
   * The exact base commit or tree used for this project comparison.
   */
  baseCommitId?: GitObjectId;
  /**
   * Number of changed files.
   */
  fileCount: number;
  /**
   * Layout bands across all files, including closed ones.
   */
  bandCount: number;
  /**
   * Lines added in this selection.
   */
  additions: number;
  /**
   * Lines deleted in this selection.
   */
  deletions: number;
  /**
   * Number of commits on a branch or change request.
   */
  commitCount?: number;
}
/**
 * A single path and its half-open layout span. Opening is a separate, checked action.
 */
export interface DiffCatalogFile {
  /**
   * The selected file without any absolute checkout path.
   */
  file: DiffFile;
  /**
   * Whether this file has a checked editor target.
   */
  editor: boolean;
  /**
   * Whether this row offers a picture read. The actual format is checked on open.
   */
  picture: boolean;
  /**
   * First global band ordinal.
   */
  firstBand: number;
  /**
   * Number of consecutive bands, zero for a file without a text layout.
   */
  bandCount: number;
}
/**
 * Coordinates needed to skip a group of complete hunks or a run inside
 * a larger hunk without reading the individual checkpoints.
 */
export interface DiffBand {
  /**
   * Zero-based file ordinal.
   */
  file: number;
  /**
   * First global checkpoint ordinal.
   */
  start: number;
  /**
   * Number of checkpoints. A single long line can span multiple pages.
   */
  count: number;
  /**
   * Original zero-based hunk number in the file.
   */
  hunk: number;
  /**
   * Number of distinct hunks.
   */
  hunks: number;
  /**
   * Number of gaps between these hunks, excluding any preceding gap.
   */
  gaps: number;
  /**
   * Original side cursor before this range.
   */
  oldStart: number;
  /**
   * Exclusive original side cursor.
   */
  oldEnd: number;
  /**
   * New side cursor before this range.
   */
  newStart: number;
  /**
   * Exclusive new side cursor.
   */
  newEnd: number;
  /**
   * Unified body rows, excluding continuations and gaps.
   */
  unified: number;
  /**
   * Paired body rows before continuations and cross-band replacements.
   */
  split: number;
  /**
   * Fragment counts for a run of long lines. Empty for ordinary blocks.
   */
  pieces: number[];
  /**
   * The new side identifies generated code.
   */
  generated: boolean;
  /**
   * The final body line has no terminating newline.
   */
  unterminated: boolean;
}
/**
 * A bounded slice of one hunk, in patch order. Adjacent deletion and insertion
 * groups can occupy several slices. A continued line repeats its coordinates.
 */
export interface DiffBlock {
  /**
   * Ordinal in the selection.
   */
  file: number;
  /**
   * Start in the file's unified patch.
   */
  offset: number;
  /**
   * Bytes of complete prefixed lines or one piece of unprefixed text.
   */
  length: number;
  /**
   * First old-side cursor, also for a pure insertion.
   */
  oldStart: number;
  /**
   * First new-side cursor, also for a pure removal.
   */
  newStart: number;
  /**
   * Number of old-side lines.
   */
  oldLines: number;
  /**
   * Number of new-side lines.
   */
  newLines: number;
  /**
   * Body rows before pairing or continuing long lines.
   */
  lines: number;
  /**
   * Rows after pairing within this block.
   */
  split: number;
  /**
   * Starts a real hunk, possibly after skipped context.
   */
  hunk: boolean;
  /**
   * The opening lines identify generated code.
   */
  generated: boolean;
  /**
   * The last line is marked as lacking its terminating newline.
   */
  unterminated: boolean;
  /**
   * For a piece, its UTF-16 offset in the logical line, starting at zero.
   */
  column?: number;
}
/**
 * A page belongs to the connection and session which selected the comparison.
 */
export interface GitDiffPageRequest {
  /**
   * Session that admitted the read.
   */
  sessionId: SessionId;
  /**
   * Live subscription that owns the selected bytes.
   */
  subscriptionId: SubscriptionId;
  /**
   * Where to start.
   */
  window: GitDiffWindow;
}
/**
 * Selects whether the checkout's totals should carry a line for each changed file.
 */
export interface GitDiffSummaryRequest {
  /**
   * The session whose working folder to compare.
   */
  sessionId: SessionId;
  /**
   * Include changed paths for the Inspector.
   */
  includePaths: boolean;
}
/**
 * One path in the working comparison, without the patch.
 */
export interface GitDiffPath {
  /**
   * The destination of a rename, or the deleted path.
   */
  path: string;
  /**
   * Lines added.
   */
  additions: number;
  /**
   * Lines deleted.
   */
  deletions: number;
}
/**
 * Working changes. A file can change without any text edits.
 */
export interface GitDiffSummaryResponse {
  /**
   * Lines added.
   */
  additions: number;
  /**
   * Lines deleted.
   */
  deletions: number;
  /**
   * Changed files, including binary and unreadable files.
   */
  files: number;
  /**
   * The checkout to require when selecting one of the requested paths.
   */
  checkout?: ReviewCheckout;
  /**
   * The changed paths when requested.
   */
  paths?: GitDiffPath[];
}
/**
 * The commit form. The subject has no length limit: its counter past 72 is a reading, never a
 * refusal.
 */
export interface CommitFormValues {
  /**
   * The subject.
   */
  subject: string;
  /**
   * The body.
   */
  body?: string;
}
/**
 * The change-request form.
 */
export interface ChangeRequestFormValues {
  /**
   * The base branch.
   */
  base: string;
  /**
   * The title.
   */
  title: string;
  /**
   * The description.
   */
  description: string;
  /**
   * Whether it opens as a draft.
   */
  draft: boolean;
  /**
   * The reviewers asked.
   */
  reviewers: string[];
  /**
   * The labels.
   */
  labels: string[];
}
/**
 * The failed command of an earlier act that a retry runs again from.
 */
export interface GitActRetryPoint {
  /**
   * The earlier act.
   */
  actId: GitActId;
  /**
   * Its failed command, from 0.
   */
  commandIndex: number;
}
/**
 * The `git.action.preview` result: the exact commands the act will run, in order.
 */
export interface GitActionPreviewResponse {
  /**
   * The checkout, tip and commands that pressing the button will authorize.
   */
  previewKey: string;
  /**
   * The commands.
   *
   * @minItems 1
   */
  commands: [string, ...string[]];
}
/**
 * The `git.action.execute` result: the act's id, whose progress `git.action.subscribe`
 * streams, and the commands it runs. A failed command is a failed command on that stream, not an
 * error reply.
 */
export interface GitActionExecuteResponse {
  /**
   * The act.
   */
  actId: GitActId;
  /**
   * The commands.
   *
   * @minItems 1
   */
  commands: [string, ...string[]];
}
/**
 * `git.action.subscribe`: the act to follow.
 */
export interface GitActionSubscribeRequest {
  /**
   * The session that accepted the act.
   */
  sessionId: SessionId;
  /**
   * The act.
   */
  actId: GitActId;
}
/**
 * One command of a running act; `output` is its credential-scrubbed output.
 */
export interface GitActCommand {
  /**
   * Its place in the exact preview, from 0. The pane keeps those labels.
   */
  index: number;
  /**
   * Where it stands.
   */
  state: GitActCommandState;
  /**
   * A failed command can run again only when the write itself failed.
   */
  retryable: boolean;
  /**
   * Its output.
   */
  output?: string;
}
/**
 * One frame of `git.action.subscribe`: every command of the act and where it stands.
 */
export interface GitActFrame {
  /**
   * The act.
   */
  actId: GitActId;
  /**
   * Its commands.
   *
   * @minItems 1
   */
  commands: [GitActCommand, ...GitActCommand[]];
}
/**
 * The `git.commitMessage.generate` result.
 */
export interface GitCommitMessageGenerateResponse {
  /**
   * The subject.
   */
  subject: string;
  /**
   * The body.
   */
  body: string;
  /**
   * Each changed file no pass could read, which the text does not cover; empty when every file
   * was read.
   */
  unreadPaths: string[];
}
/**
 * The change request includes the branch's commits relative to the base chosen in its form.
 */
export interface GitChangeRequestTextGenerateRequest {
  /**
   * The session whose working folder holds the branch.
   */
  sessionId: SessionId;
  /**
   * The selected target branch.
   */
  base: string;
}
/**
 * The `git.changeRequest.text.generate` result.
 */
export interface GitChangeRequestTextGenerateResponse {
  /**
   * The title.
   */
  title: string;
  /**
   * The description.
   */
  description: string;
  /**
   * Each changed file no pass could read, which the text does not cover; empty when every file
   * was read.
   */
  unreadPaths: string[];
}

export { validateGitActId, validateGitSettledPayload } from "../checks/git/local.js";
