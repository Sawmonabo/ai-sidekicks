// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The git reads the panes make: the branch list, working file byte ranges, gap lines from a comparison, and the signal that a session's working folder changed.

import type { ArtifactPictureSize } from "../artifacts/operations.js";
import type { DiffFileUnreadableReason, WorkflowRunSnapshotPoint } from "../git/local.js";
import type { HostingAddress } from "../git/shared.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { SessionId } from "../session/id.js";
import type { WorkflowRunId } from "../workflow/run/id.js";
import type { WorktreeId } from "../worktree/lifecycle.js";
import type { RepoMountId, WorkspaceId } from "./mount.js";

/** The most context rows in one reply. A wide line can span several replies. */
export const PROJECT_FILE_GAP_LINES = 2048 as const;

/**
 * Byte stride for pieces of an oversized line. A boundary inside a UTF-8
 * character moves back to the start of that character.
 */
export const PROJECT_FILE_GAP_PIECE_BYTES = 8192 as const;

/** Bound the disk work of one verification to the normal attachment budget. */
export const PROJECT_FILE_VERIFY_WINDOWS = 8 as const;

/**
 * A git object name as git prints it: 40 lower-case hex digits for SHA-1, 64 for SHA-256.
 * Commits and blobs are both named this way.
 */
export type GitObjectId = string & { readonly __brand: "GitObjectId" };
/**
 * The service's authentication tag for one reviewed file.
 */
export type ProjectFileGapTag = string & { readonly __brand: "ProjectFileGapTag" };
/**
 * Binds a note to the exact project comparison that the service returned.
 */
export type ReviewComparisonTag = string & { readonly __brand: "ReviewComparisonTag" };
/**
 * The post-image of a file in Review. An individual commit takes precedence over a branch tip.
 */
export type ProjectFileSide =
  | {
      kind: "workingTree";
      /**
       * The entry that supplied the file.
       */
      entry: Sha256Hex;
    }
  | {
      kind: "committed";
      /**
       * The exact commit that supplied the lines.
       */
      commitId: GitObjectId;
    }
  | {
      kind: "workflowRun";
      /**
       * The owning run.
       */
      workflowRunId: WorkflowRunId;
      /**
       * The selected snapshot.
       */
      point: WorkflowRunSnapshotPoint;
      /**
       * The snapshot commit at the time of the comparison.
       */
      commitId: GitObjectId;
    };
/**
 * A subsequent working file read or a disk-side check of an indexed group of ranges.
 */
export type ProjectFileWindow =
  | {
      kind: "read";
      /**
       * The version selected at open, bound to the checkout, path and file facts.
       */
      revision: Sha256Hex;
      /**
       * The first byte to return, counted from zero.
       */
      offset: number;
      /**
       * The digest of that range when the reader has already seen it.
       */
      digest?: Sha256Hex;
    }
  | {
      kind: "verify";
      /**
       * The version selected at open.
       */
      revision: Sha256Hex;
      /**
       * Ranges from that revision, bounded by the disk work of one call.
       *
       * @minItems 1
       * @maxItems 8
       */
      ranges:
        | [ProjectFileRangeDigest]
        | [ProjectFileRangeDigest, ProjectFileRangeDigest]
        | [ProjectFileRangeDigest, ProjectFileRangeDigest, ProjectFileRangeDigest]
        | [
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
          ]
        | [
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
          ]
        | [
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
          ]
        | [
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
          ]
        | [
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
            ProjectFileRangeDigest,
          ];
    };
/**
 * `project.file.read`: a file in the session's working folder, or the lines inside a collapsed gap
 * of a comparison the service returned.
 */
export type ProjectFileReadRequest =
  | {
      /**
       * The session whose working folder is read.
       */
      sessionId: SessionId;
      /**
       * When navigating from a checked path, require its original checkout.
       */
      checkout?: ReviewCheckout;
      /**
       * The file, inside the working folder.
       */
      path: string;
      /**
       * The file's source from that comparison.
       */
      gap: ProjectFileGap;
      /**
       * The lines to read from the comparison.
       */
      lines: ProjectFileLineRange;
      /**
       * Only a standalone working file selects a byte range.
       */
      window?: never;
    }
  | {
      /**
       * The session whose working folder is read.
       */
      sessionId: SessionId;
      /**
       * When navigating from a checked path, require its original checkout.
       */
      checkout?: ReviewCheckout;
      /**
       * The file, inside the working folder.
       */
      path: string;
      /**
       * Only a gap read names a comparison.
       */
      gap?: never;
      /**
       * Only a gap read selects a line range.
       */
      lines?: never;
      /**
       * Read a picture from a checked transcript path without starting a guest or
       * granting editor access. On opening, return dimensions instead of bytes.
       */
      picture?: true;
      /**
       * Omit on opening. Later reads must name the original revision.
       */
      window?: ProjectFileWindow;
    };
/**
 * A working file travels as byte ranges, so a line can cross any number of replies.
 * A comparison reads its lines at the requested blob.
 */
export type ProjectFileReadResponse =
  | {
      outcome: "lines";
      /**
       * The file.
       */
      path: string;
      /**
       * The lines.
       *
       * @maxItems 2048
       */
      lines: string[];
      /**
       * Only an oversized line travels alone in pieces. Its complete byte length
       * excludes the line ending and determines how many pieces it has.
       */
      lineBytes?: number;
      /**
       * When present, request the next piece of this same line at this byte offset.
       */
      nextOffset?: number;
      /**
       * The first line's number, from 1.
       */
      firstLine: number;
      /**
       * How many lines the file has.
       */
      totalLines: number;
    }
  | {
      outcome: "picture";
      /**
       * The checkout that owns the picture.
       */
      checkout: ReviewCheckout;
      /**
       * The selected revision for subsequent byte windows.
       */
      revision: Sha256Hex;
      /**
       * Size of the original file in bytes.
       */
      size: number;
      /**
       * Display dimensions, absent for an unsupported or unreadable picture header.
       */
      naturalSize?: ArtifactPictureSize;
    }
  | {
      outcome: "window";
      /**
       * The checkout checked before and after the read.
       */
      checkout: ReviewCheckout;
      /**
       * The version every range of this file must name.
       */
      revision: Sha256Hex;
      /**
       * Size of the file in bytes.
       */
      size: number;
      /**
       * The first byte in this range.
       */
      offset: number;
      /**
       * The range's SHA-256 digest.
       */
      digest: Sha256Hex;
      /**
       * Exact bytes including any line endings, up to one file window.
       */
      bytes: Uint8Array;
      /**
       * Whether the reader needs a disk-side check before displaying this scan.
       */
      verify: boolean;
      /**
       * A checked editor target for the selected working file.
       */
      openFile?: ReviewFileOffer;
    }
  | {
      outcome: "verified";
    }
  | {
      outcome: "stale";
    }
  | {
      outcome: "unavailable";
    }
  | {
      outcome: "binary";
    }
  | {
      outcome: "unreadable";
      /**
       * Why no lines were returned.
       */
      reason: DiffFileUnreadableReason;
    };
/**
 * How the daemon noticed a working folder change: a file watch, or a slow tick for a folder too
 * large for the machine's watch limit, so a late mark is never read as a tree that did not change.
 */
export type WorkingTreeChangeMode = "watch" | "slowTick";

/**
 * The proposed branch name, checked in the same repository that would create the tree.
 */
export interface ProjectBranchCheckRequest {
  /**
   * The project's attached repository.
   */
  repoMountId: RepoMountId;
  /**
   * The complete name after filling the project's pattern.
   */
  branchName: string;
}
/**
 * Git's refusal of the proposed branch, absent when a branch of that name can be made.
 */
export interface ProjectBranchCheckResponse {
  /**
   * The line under the branch field.
   */
  refusal?: string;
}
/**
 * `project.branch.list`: the mount whose branches both base pickers list.
 */
export interface ProjectBranchListRequest {
  /**
   * The mount.
   */
  repoMountId: RepoMountId;
}
/**
 * The worktree that has a branch checked out, which the create form's list grays.
 */
export interface BranchHolder {
  /**
   * Present only for a tree the app made; the main checkout and a tree the person made carry a
   * name alone.
   */
  worktreeId?: WorktreeId;
  /**
   * The tree's name.
   */
  name: string;
}
/**
 * One branch in a base list. `ahead` and `behind` count commits against the branch's upstream and
 * are absent when it has none.
 */
export interface ProjectBranchListEntry {
  /**
   * The branch.
   */
  name: string;
  /**
   * Commits ahead of its upstream.
   */
  ahead?: number;
  /**
   * Commits behind its upstream.
   */
  behind?: number;
  /**
   * The worktree that has it checked out.
   */
  heldBy?: BranchHolder;
}
/**
 * The `project.branch.list` result, in the daemon's one order: the default branch, then the
 * branches this project's last picks came from, most recent first, then the rest by their newest
 * commit.
 */
export interface ProjectBranchListResponse {
  /**
   * The default branch.
   */
  defaultBranch: string;
  /**
   * The branches.
   */
  branches: ProjectBranchListEntry[];
  /**
   * Present when the last background fetch failed: when the figures were last true.
   */
  countsAsOf?: WireInstant;
}
/**
 * The checkout in which the daemon resolved a file. The service derives the folder
 * from its own records again before using the path.
 */
export interface ReviewCheckout {
  /**
   * The workspace whose Review pane can show this file.
   */
  workspaceId: WorkspaceId;
  /**
   * The session, mount, workspace revision and disk identities, without exposing paths.
   */
  version: Sha256Hex;
  /**
   * Only a workflow's editor offer names the run whose recorded checkout owns the file.
   */
  workflowRunId?: WorkflowRunId;
}
/**
 * A branch or change request offers a working file only when its tip and blob match.
 */
export interface ReviewFileCommit {
  /**
   * The checked-out commit that supplied this comparison.
   */
  head: GitObjectId;
  /**
   * The file's content after Git applies its clean filters.
   */
  blob: GitObjectId;
}
/**
 * An editor offer follows edits to a working file, but never silently changes a commit.
 */
export interface ReviewFileVersion {
  /**
   * The name and identity of the regular file on the owning disk.
   */
  entry: Sha256Hex;
  /**
   * Present only for a file reviewed against a branch or change request.
   */
  commit?: ReviewFileCommit;
}
/**
 * A regular file checked on the disk that owns the session.
 */
export interface ReviewFileOffer {
  /**
   * The absolute name used by the editor or file manager.
   */
  path: string;
  /**
   * The entry and any commit constraint on its contents.
   */
  version: ReviewFileVersion;
}
/**
 * The file and checkout that a Review token must still name when redeemed.
 */
export interface ReviewFileOrigin {
  /**
   * The checkout that offered the path.
   */
  checkout: ReviewCheckout;
  /**
   * The identity from that file's offer.
   */
  version: ReviewFileVersion;
}
/**
 * Reopen a displayed pair in the authorized history of the selected branch or request.
 */
export interface GitDiffRange {
  /**
   * The selected merge base or parent.
   */
  baseCommitId: GitObjectId;
  /**
   * The head that supplied the reviewed file.
   */
  headCommitId: GitObjectId;
  /**
   * Required for a hosted comparison, absent for a local branch.
   */
  requestUrl?: HostingAddress;
}
/**
 * The source offered for unchanged lines. Return it intact with the original checkout and path.
 */
export interface ProjectFileGap {
  /**
   * Present when the verified comparison reads another attached repository.
   */
  requestUrl?: HostingAddress;
  /**
   * The Git blob whose line numbers the post-image uses.
   */
  blobId: GitObjectId;
  /**
   * Where the service found it.
   */
  side: ProjectFileSide;
  /**
   * Binds the selection to this session, file and source.
   */
  tag: ProjectFileGapTag;
}
/**
 * A window of context lines. A count of zero asks only for the file's line count.
 */
export interface ProjectFileLineRange {
  /**
   * The first line, from 1.
   */
  from: number;
  /**
   * How many lines.
   */
  count: number;
  /**
   * Select a piece of one long line by a multiple of the byte stride.
   */
  offset?: number;
}
/**
 * A digest of a previously indexed range, starting at a byte offset in the source.
 */
export interface ProjectFileRangeDigest {
  /**
   * First byte of this range, counted from zero.
   */
  offset: number;
  /**
   * SHA-256 of the entire range returned by that read.
   */
  digest: Sha256Hex;
}
/**
 * `session.workingFolder.subscribe`: the session whose working folder the daemon watches.
 */
export interface SessionWorkingFolderSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * A working folder change or its initial slow watch mode.
 */
export interface WorkingTreeChange {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * When it changed. Absent for the initial mode alone.
   */
  changedAt?: WireInstant;
  /**
   * How the daemon watches the folder.
   */
  mode: WorkingTreeChangeMode;
}

export { validateGitObjectId } from "../checks/repo/git-reads.js";
