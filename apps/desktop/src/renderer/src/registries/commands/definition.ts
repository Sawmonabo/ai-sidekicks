// What a feature contributes to the palette. It imports nothing from this folder, so
// `registry.ts`, `ranking.ts` and `../keybindings/conflicts.ts` form no import cycle (type-only
// cycles count in the layering check).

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
   * Performs the act. The registry never awaits it; the palette, a chord and the `/` list state a
   * rejection on the window (see `stateCommandFailure`), so a command that can fail may throw its
   * refusal, whose words become the failure's cause.
   */
  readonly run: () => void | Promise<void>;
  /**
   * Warms whatever `run` will open (a loader-backed destination or pane body); the palette
   * calls it when the row is highlighted. It runs on every arrow key, so it must be
   * idempotent and must not navigate. Returns nothing because nobody waits on it.
   */
  readonly preload?: () => void;
  /**
   * Why this row cannot run now, in the owning feature's words; `undefined` where it can, and a
   * getter where the reason moves with what is on screen. The palette still lists it and shows the
   * reason beside it and in the refusal a press earns; a chord pressed on it does nothing; the
   * composer's command list leaves it out, and typed there the word is sent to the provider as
   * typed. Use `when` for an act that does not exist in this scope.
   */
  readonly unavailable?: string | undefined;
  /**
   * `false` for a palette-only act no chord may claim: Settings › Keyboard lists no row for it.
   * Absent for every other command.
   */
  readonly takesChord?: false;
  /**
   * `false` for a title that is no verb phrase, whose failure reads `<Title> failed` rather than
   * `Couldn't <title>`. Absent for every command whose title starts with its verb.
   */
  readonly isTitleVerbPhrase?: false;
}
