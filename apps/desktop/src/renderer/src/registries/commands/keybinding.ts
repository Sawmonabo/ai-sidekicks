// A chord a feature binds to one of its commands. It imports nothing from this folder, so the
// registry and the keybinding table form no import cycle (type-only cycles count in the layering
// check).

/** One chord bound to one command, optionally scoped. */
export interface Keybinding {
  /** tinykeys syntax, single press, `$mod` for Cmd on macOS and Ctrl elsewhere. */
  readonly chord: string;
  readonly commandId: string;
  /** A row owned by the window or focused control, so it has no palette command to describe it. */
  readonly local?: {
    readonly title: string;
    readonly group: string;
    readonly description: string;
    /** Continue on repeat and settle when a held modifier is released. */
    readonly hold?: true;
  };
  /** A `when-clause/semantics.ts` expression. Absent means the binding is always live. */
  readonly when?: string;
  /**
   * Fire even while focus is in a text field. Default false: a chord that wrongly fires
   * while typing destroys text, while one that wrongly declines only sends a person to a menu.
   */
  readonly allowInTextInput?: boolean;
  /**
   * `false` for an act that cannot act while the terminal has focus: it has no key there, and the
   * press goes to the program. Absent, the chord answers inside the terminal on the key the table
   * derives for it.
   */
  readonly answersInTerminal?: false;
  /** Leave Ctrl+C to the focused field or the page when it would copy selected text. */
  readonly yieldsToCopy?: true;
  /** Let a dialog, menu or inline confirmation keep the key. */
  readonly yieldsToOverlay?: true;
}
