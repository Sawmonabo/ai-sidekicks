import type { TerminalId, TerminalListEntry } from "@ai-sidekicks/contracts/terminal";
import { HeldValueKey } from "#renderer/store/session/held-values.js";

/** What one view restores after leaving a session. No terminal output is retained here. */
export class ShellHistory {
  public active: TerminalId | undefined;
  public split: readonly [TerminalId, TerminalId] | undefined;
  public readonly scroll: Map<TerminalId, number> = new Map();
  public readonly queries: Map<TerminalId, string> = new Map();

  /** Forget a shell's view when its tab closes. */
  public keepListed(terminals: readonly TerminalListEntry[]): void {
    const listed = new Set(terminals.map((shell) => shell.terminalId));
    for (const id of this.scroll.keys()) if (!listed.has(id)) this.scroll.delete(id);
    for (const id of this.queries.keys()) if (!listed.has(id)) this.queries.delete(id);
  }
}

/** A session's own last terminal view, shared only for the lifetime of the session store. */
export const SHELL_HISTORY: HeldValueKey<ShellHistory> = new HeldValueKey();
