// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Setting up a new worktree, its progress, cancellation and retry.

import type { WorktreeId } from "./lifecycle.js";

/**
 * The longest captured output a setup step carries; the daemon keeps the tail of a longer
 * output, cut to this many code points of the text a terminal shows.
 */
export const WORKTREE_SETUP_OUTPUT_MAX_LEN = 32768 as const;

/**
 * One attempt at setting up a new worktree.
 */
export type WorktreeSetupAttemptId = string & { readonly __brand: "WorktreeSetupAttemptId" };
/**
 * The stages of setting a tree up, in the order they run.
 */
export type WorktreeSetupStage = "makeTree" | "projectSteps" | "warmCaches";
/**
 * Where one setup step stands.
 */
export type WorktreeSetupStepState = "pending" | "running" | "succeeded" | "canceled" | "failed";
/**
 * The latest setup state, kept while the daemon holds the tree.
 */
export type WorktreeSetupState =
  | "running"
  | "succeeded"
  | "canceling"
  | "canceled"
  | "failed"
  | "notRun";

/**
 * One step of the setup, in run order. `error` and `output` are present on a failed step,
 * `output` also on a made tree's step whose checkout hook failed, and `elapsedMs` once the step
 * has run.
 */
export interface WorktreeSetupStep {
  /**
   * Its stage.
   */
  stage: WorktreeSetupStage;
  /**
   * What it is: the command, for a project step.
   */
  label: string;
  /**
   * Where it stands.
   */
  state: WorktreeSetupStepState;
  /**
   * How long it ran, in milliseconds.
   */
  elapsedMs?: number;
  /**
   * Why it failed.
   */
  error?: string;
  /**
   * The tail of its captured output, as a terminal shows it.
   */
  output?: string;
}
/**
 * One `worktree.setup.subscribe` emission: all steps for one tree.
 */
export interface WorktreeSetupStatus {
  /**
   * The tree.
   */
  worktreeId: WorktreeId;
  /**
   * The attempt to act on. Absent when no setup has run.
   */
  attemptId?: WorktreeSetupAttemptId;
  /**
   * Where setup stands.
   */
  state: WorktreeSetupState;
  /**
   * Its steps.
   */
  steps: WorktreeSetupStep[];
}
/**
 * Subscribe to setup of this tree, including later retries.
 */
export interface WorktreeSetupRequest {
  /**
   * The tree.
   */
  worktreeId: WorktreeId;
}
/**
 * Cancel or retry the exact setup attempt shown on the working line.
 */
export interface WorktreeSetupControl {
  /**
   * The tree.
   */
  worktreeId: WorktreeId;
  /**
   * The attempt whose progress was shown.
   */
  attemptId: WorktreeSetupAttemptId;
}
