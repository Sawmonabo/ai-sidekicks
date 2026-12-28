// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Stored relationships between sessions and change requests.

import type { GitObjectId } from "../repo/git-reads.js";
import type { RepoMountId } from "../repo/mount.js";
import type { SessionId } from "../session/id.js";
import type { ChangeRequestIdentity, MergeAction, ReviewContext } from "./hosting.js";
import type { ChangeRequestNumber, HostingAddress } from "./shared.js";

/**
 * The person's delivery choice for one relationship.
 */
export type RequestWatch = "off" | "notify" | "followUp";
/**
 * What to do with an eligible managed worktree after a confirmed merge.
 */
export type RequestCleanup = "ask" | "keep" | "remove";
/**
 * Physical removal is final. A retained worktree can be checked again on request.
 */
export type RequestCleanupResult =
  | {
      kind: "kept";
      /**
       * Why removal did not proceed.
       */
      reason: string;
    }
  | {
      kind: "incomplete";
      /**
       * What to inspect before retrying.
       */
      reason: string;
    }
  | {
      kind: "removed";
    };
/**
 * The address the person pasted or a number in one unambiguous repository.
 */
export type ChangeRequestTarget =
  | {
      kind: "url";
      /**
       * The request page.
       */
      url: HostingAddress;
    }
  | {
      kind: "number";
      /**
       * The host's request number.
       */
      number: ChangeRequestNumber;
    };
/**
 * A change to one preference cannot overwrite another window's independent choice.
 */
export type ChangeRequestPreference =
  | {
      kind: "watch";
      /**
       * The account and permanent request identities shown to the person.
       */
      reviewContext: ReviewContext;
      /**
       * Whether updates may also start work in the session.
       */
      followUp: boolean;
    }
  | {
      kind: "stopWatching";
    }
  | {
      kind: "cleanup";
      /**
       * The choice for a confirmed merge.
       */
      value: RequestCleanup;
      /**
       * Required for new removal consent. A retry can use the original identity.
       */
      reviewContext?: ReviewContext;
    };
/**
 * Review supplies an exact identity. Search may match the same number in several repositories.
 */
export type GitChangeRequestSessionsRequest =
  | {
      request: ChangeRequestIdentity;
    }
  | {
      target: ChangeRequestTarget;
    };
/**
 * A local reverse lookup, independent of the current checkout and host access.
 */
export type GitChangeRequestSessionsResponse =
  | {
      sessionIds: SessionId[];
    }
  | {
      matches: ChangeRequestSessions[];
    };

/**
 * The relationship alone. Current request details come from the hosting service.
 */
export interface ChangeRequestLink {
  /**
   * The host, repository and request.
   */
  request: ChangeRequestIdentity;
  /**
   * The saved delivery preference.
   */
  watch: RequestWatch;
  /**
   * Whether delivery must be resumed after an access or ownership change.
   */
  paused: boolean;
  /**
   * The cleanup preference, separate from permission to merge.
   */
  cleanup: RequestCleanup;
  /**
   * Whether the hosting service confirmed a merge.
   */
  merged: boolean;
  /**
   * The reason the worktree was retained, or the result of removing it.
   */
  cleanupResult?: RequestCleanupResult;
}
/**
 * Link a verified request to one session.
 */
export interface GitChangeRequestLinkRequest {
  /**
   * The session receiving the link.
   */
  sessionId: SessionId;
  /**
   * The selection to verify.
   */
  target: ChangeRequestTarget;
}
/**
 * Remove only this session's relationship.
 */
export interface GitChangeRequestUnlinkRequest {
  /**
   * The session losing the link.
   */
  sessionId: SessionId;
  /**
   * The exact target.
   */
  request: ChangeRequestIdentity;
}
/**
 * Change one preference for an existing relationship.
 */
export interface GitChangeRequestConfigureRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The exact target.
   */
  request: ChangeRequestIdentity;
  /**
   * The preference the person changed.
   */
  change: ChangeRequestPreference;
}
/**
 * Every stored relationship for this session.
 */
export interface GitChangeRequestLinksResponse {
  /**
   * Explicit and automatically linked requests, each once.
   */
  links: ChangeRequestLink[];
}
/**
 * Keep similarly numbered requests distinct when they share one or more sessions.
 */
export interface ChangeRequestSessions {
  /**
   * The canonical request to open.
   */
  request: ChangeRequestIdentity;
  /**
   * Locally available linked sessions.
   */
  sessionIds: SessionId[];
}
/**
 * An attached Git folder matching the source, the target or both.
 */
export interface ChangeRequestProject {
  /**
   * Identifies one attachment, even if a folder has since moved.
   */
  repoMountId: RepoMountId;
  /**
   * The preferred remote identifies the source repository.
   */
  isSource: boolean;
  /**
   * A remote identifies the target repository used for review and first send.
   */
  isTarget: boolean;
  /**
   * The target project's root checkout tip, absent unless positively identified.
   */
  checkoutHead?: GitObjectId;
}
/**
 * Attached projects that can supply this request or identify sessions on its source branch.
 */
export interface GitChangeRequestProjectsRequest {
  /**
   * The request in the target repository.
   */
  request: ChangeRequestIdentity;
  /**
   * The host-reported source repository, absent for a missing fork.
   */
  headRepository?: string;
}
/**
 * Matching attached folders from a local read that never starts a stopped distribution.
 */
export interface GitChangeRequestProjectsResponse {
  /**
   * Checked attachments only.
   */
  projects: ChangeRequestProject[];
}
/**
 * One explicitly confirmed hosting action on the reviewed head.
 */
export interface GitChangeRequestMergeRequest {
  /**
   * The session performing this action.
   */
  sessionId: SessionId;
  /**
   * The exact request.
   */
  request: ChangeRequestIdentity;
  /**
   * The head reviewed by the person.
   */
  headCommitId: GitObjectId;
  /**
   * The account, target and request identity shown during confirmation.
   */
  reviewContext: ReviewContext;
  /**
   * Merge, enable automatic merge, or cancel it.
   */
  action: MergeAction;
}
