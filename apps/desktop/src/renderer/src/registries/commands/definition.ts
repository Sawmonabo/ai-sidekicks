// What a feature contributes to the palette. It imports nothing from this folder, so
// `registry.ts`, `ranking.ts` and `../keybindings/conflicts.ts` form no import cycle (type-only
// cycles count in the layering check).

import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** The folder a palette opened over. A focus change cannot redirect an action to another one. */
export interface CommandFolder {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly repoMountId: RepoMountId;
  readonly folderPath: string;
}

/** One act the app offers. */
export interface CommandDefinition {
  /** Stable, unique, namespaced by owning feature — `session.rename`, not `rename`. */
  readonly id: string;
  /** Sentence case, no trailing punctuation, names the act. */
  readonly title: string;
  /**
   * The command's own name, for a title that adds what it acts on (`Approve once` under
   * `Approve once · src/a.ts`): its failure line reads it in the title's place, so the line names
   * no subject and no id.
   */
  readonly name?: string;
  /** The palette category this row sits under. Also a secondary match field. */
  readonly group: string;
  /** The one line Settings › Keyboard draws under this row, saying what the act does. */
  readonly description?: string;
  /**
   * What the act does, as the verb phrase a taken-chord refusal reads after `already`
   * (`moves to the background`); absent, the refusal reads `opens <title>`.
   */
  readonly actPhrase?: string;
  /** A `when-clause/semantics.ts` expression. Absent means unconditional. */
  readonly when?: string;
  /** Extra words a person might type for this command. Matched below the title. */
  readonly keywords?: readonly string[];
  /**
   * Performs the act. A command that can fail may throw its refusal. The palette and chords
   * report the result in the originating window through `captureCommandResult`. The composer
   * keeps its command failure beside the draft. Only a keybinding supplies an origin, so
   * a shortcut can toggle the pane that an explicit open always brings forward.
   */
  readonly run: (folder?: CommandFolder, origin?: "shortcut") => void | Promise<void>;
  /**
   * Warms whatever `run` will open (a loader-backed destination or pane body); the palette
   * calls it when the row is highlighted. It runs on every arrow key, so it must be
   * idempotent and must not navigate. Returns nothing because nobody waits on it.
   */
  readonly preload?: () => void;
  /**
   * A getter can follow a live target. Commands with no target are omitted at open and
   * cannot run if their target disappears before the press.
   */
  readonly isUnavailable?: boolean;
  /** Keep the command visible with this explanation while it cannot run. */
  readonly disabledReason?: string | undefined;
  /** A live command keeps the subject it was offered on while its availability changes. */
  readonly target?: {
    readonly id: string | undefined;
    readonly subscribe: (listener: () => void) => () => void;
  };
  /** A captured command can keep a refusal with its session after the control disappears. */
  readonly feedback?: {
    /** An embedded conversation can own a command outside the route's session. */
    readonly sessionId: string | undefined;
    /** Keep a refusal only until its subject is settled or the notice leaves. */
    readonly holdFailure?: (dismiss: () => void) => () => void;
  };
  /**
   * `false` for a palette-only act no chord may claim: Settings › Keyboard lists no row for it.
   * Absent for every other command.
   */
  readonly takesChord?: false;
  /** A local shortcut this live command can show without claiming a second binding. */
  readonly localBindingId?: string;
}
