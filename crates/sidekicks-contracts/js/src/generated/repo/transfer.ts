// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Workspace changes and file selection for a session move or copy.

import type { Sha256Hex } from "../release-manifest.js";

/**
 * A name relative to the checkout. A file edited after staging has both change flags.
 */
export interface WorkspaceTransferFile {
  /**
   * The exact relative name, with slashes even when the source uses drive letters.
   */
  path: string;
  /**
   * The index differs from the current commit.
   */
  staged: boolean;
  /**
   * The working version differs from the index.
   */
  unstaged: boolean;
  /**
   * A new file requiring selection, or a plain folder's file.
   */
  untracked: boolean;
  /**
   * Excluded by the source. Never eligible for transfer.
   */
  ignored: boolean;
  /**
   * Absent in the index or the working tree.
   */
  deleted: boolean;
}
/**
 * What can move with the session, including ignored names for disclosure alone.
 */
export interface WorkspaceTransferPreview {
  /**
   * A Git checkout carries its commit and index alongside the selected files.
   */
  git: boolean;
  /**
   * Commits reachable from HEAD but from no local remote-tracking ref.
   */
  localCommits: number;
  /**
   * Staged, unstaged, selectable and excluded entries.
   */
  files: WorkspaceTransferFile[];
  /**
   * The source selection the service must check again at capture.
   */
  revision: Sha256Hex;
}
/**
 * The approved preview and explicit additions. Git always includes tracked changes.
 */
export interface WorkspaceTransferSelection {
  /**
   * The exact source preview.
   */
  revision: Sha256Hex;
  /**
   * Selected new files only. A plain folder has no implicit selections.
   */
  files: string[];
}
