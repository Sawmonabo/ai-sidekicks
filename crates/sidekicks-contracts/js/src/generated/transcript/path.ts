// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Workspace files named in conversation.

import type { SessionId } from "../session/id.js";

/** A batch fits one distribution frame even with fully escaped paths in both directions. */
export const TRANSCRIPT_PATH_BATCH = 128 as const;

/**
 * Check a batch against the session's current workspace, without opening any file in an editor.
 */
export interface TranscriptPathResolveRequest {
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
   * A tool or artifact names a literal path, even when it ends in a colon and digits.
   */
  literal?: true;
  /**
   * An explicit editor action also asks for a path the desktop can grant.
   */
  offer?: true;
}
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
   * Only a requested, checked absolute path can back an editor grant.
   */
  openPath?: string;
}
/**
 * A candidate and its target. Missing and outside names have the same answer.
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
}
/**
 * One answer per candidate, in request order.
 */
export interface TranscriptPathResolveResponse {
  /**
   * The names and the files they refer to.
   */
  paths: TranscriptPath[];
}
