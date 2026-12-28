// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Workspace files named in conversation.

import type { ArtifactId } from "../artifacts/id.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { ReviewCheckout, ReviewFileOffer } from "../repo/git-reads.js";
import type { SessionId } from "../session/id.js";

/** A batch fits one distribution frame even with fully escaped paths in both directions. */
export const TRANSCRIPT_PATH_BATCH = 128 as const;

/**
 * Why a saved version is checking its original path.
 */
export type SavedPathAction = "offer" | "retry" | "presence";
/**
 * Only a verified absence on the owning disk may mark a saved path deleted.
 */
export type SavedPathPresence =
  | {
      kind: "deleted";
    }
  | {
      kind: "present";
      /**
       * The same file identity that an active read binds to its offer.
       */
      entry: Sha256Hex;
    };
/**
 * Resolve names from a reply or check one open saved version against its original workspace.
 */
export type TranscriptPathResolveRequest =
  | {
      /**
       * The session whose workspace the reply describes.
       */
      sessionId: SessionId;
      /**
       * The names as written, including any line or column suffix.
       *
       * @minItems 1
       * @maxItems 128
       */
      paths: [string, ...string[]];
      /**
       * A tool names a literal path, even when it ends in a colon and digits.
       */
      literal?: true;
    }
  | {
      /**
       * The session showing the version.
       */
      sessionId: SessionId;
      /**
       * The displayed manifest.
       */
      artifactId: ArtifactId;
      /**
       * Its literal workspace path.
       */
      path: string;
      /**
       * Whether the open view needs an offer or only a fresh presence check.
       */
      action: SavedPathAction;
    };

/**
 * A regular file in this workspace, with one-based coordinates when the reply supplied them.
 */
export interface TranscriptFile {
  /**
   * The path relative to the checkout, as the diff and artifact list spell it.
   */
  path: string;
  /**
   * The first line to reveal.
   */
  line?: number;
  /**
   * The column on that line.
   */
  column?: number;
  /**
   * Only a requested, checked file can back an editor grant.
   */
  openFile?: ReviewFileOffer;
}
/**
 * A candidate and its target. A missing or outside name never carries a checked file.
 */
export interface TranscriptPath {
  /**
   * The candidate, unchanged.
   */
  path: string;
  /**
   * The checked file, or null.
   */
  file: TranscriptFile | null;
  /**
   * A literal name, when missing or different from the checked file, in checkout coordinates
   * for matching an existing change such as a deletion or symlink. Grants no file access.
   */
  changeCandidate?: string;
  /**
   * A verified deletion or a passive recheck of a saved file. Never grants access.
   */
  presence?: SavedPathPresence;
}
/**
 * One answer per candidate, in request order.
 */
export interface TranscriptPathResolveResponse {
  /**
   * The workspace and checkout the daemon checked.
   */
  checkout: ReviewCheckout;
  /**
   * Only an open saved version reports the count from its own mount and path.
   */
  versionCount?: number;
  /**
   * The names and the files they refer to.
   */
  paths: TranscriptPath[];
}
