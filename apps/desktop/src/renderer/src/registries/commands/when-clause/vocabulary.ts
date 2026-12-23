// The `when` vocabulary this window publishes: the keys its clauses are written against, and the
// command and chord shapes the window contributes in that vocabulary.

import type { CommandDefinition } from "../definition.js";
import type { Keybinding } from "../keybinding.js";

/**
 * The `when`-clause keys the window publishes: one per main-window route kind, `sessionActive`,
 * `transcriptHoldsRunGroup`, whether the window's transcript holds a run group, `paneFocused`,
 * whether the window's focus is in one of a session's panes, and `commandCanMoveToBackground`,
 * whether the open session's lead waits on a command its provider offers to move to the background
 * or on a helper in the foreground. `canInitializeGit` marks a palette opened on a plain folder.
 * `sidekicksBadgeVisible` follows the badge of the focused session.
 */
export const WHEN_CLAUSE_KEYS = [
  "sessionActive",
  "onSessions",
  "onSession",
  "onWorkflows",
  "onSettings",
  "transcriptHoldsRunGroup",
  "paneFocused",
  "previewFocused",
  "commandCanMoveToBackground",
  "sidekicksBadgeVisible",
  "canInitializeGit",
] as const;

/** One key of the window's `when` vocabulary. */
export type WhenClauseKey = (typeof WHEN_CLAUSE_KEYS)[number];

/**
 * The clause a session-scoped command or chord is offered under: true while the window has a
 * session open. Imported rather than spelled, since a mistyped clause silently hides a command.
 */
export const WHEN_SESSION_ACTIVE: WhenClauseKey = "sessionActive";

/** What the window evaluates a `when` clause against; narrower than `WhenClauseContext`. */
export type WindowWhenClauseContext = Readonly<Record<WhenClauseKey, boolean>>;

/** A command the window itself contributes; its `when` is the window's vocabulary. */
export type FrameCommand = Omit<CommandDefinition, "when"> & {
  readonly when?: WhenClauseKey;
};

/** A chord the window itself binds, scoped to the same vocabulary. */
export type FrameKeybinding = Omit<Keybinding, "when"> & {
  readonly when?: WhenClauseKey;
};

/** A focused Find field evaluates these keys locally, independently of window-wide shortcuts. */
export const WHEN_FIND_FOCUSED = "findFocused";
