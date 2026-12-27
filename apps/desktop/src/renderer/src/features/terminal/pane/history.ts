import type { TerminalId, TerminalListEntry } from "@ai-sidekicks/contracts/terminal";
import { HeldValueKey } from "#renderer/store/session/held-values.js";

/** What one view restores after leaving a session. No terminal output is retained here. */
export class ShellHistory {
  public active: TerminalId | undefined;
  public split: readonly [TerminalId, TerminalId] | undefined;
  public readonly scroll: Map<TerminalId, number> = new Map();
  public readonly queries: Map<TerminalId, string> = new Map();

  /** Retain layout by tab, keeping scroll positions and searches tied to their actual process. */
  public remember(
    terminals: readonly TerminalListEntry[],
    active: TerminalId | undefined,
    split: readonly [TerminalId, TerminalId] | undefined,
  ): void {
    this.active = active === undefined ? undefined : tabIdOf(terminals, active);
    this.split = split && [tabIdOf(terminals, split[0]), tabIdOf(terminals, split[1])];
    const listed = new Set(terminals.map((shell) => shell.terminalId));
    for (const id of this.scroll.keys()) if (!listed.has(id)) this.scroll.delete(id);
    for (const id of this.queries.keys()) if (!listed.has(id)) this.queries.delete(id);
  }
}

/** A session's own last terminal view, shared only for the lifetime of the session store. */
export const SHELL_HISTORY: HeldValueKey<ShellHistory> = new HeldValueKey();

/** Only selection and split layout follow a tab through a service restart. */
export function tabIdOf(
  terminals: readonly TerminalListEntry[] | undefined,
  id: TerminalId,
): TerminalId {
  return terminals?.find((entry) => entry.terminalId === id)?.restoredTabId ?? id;
}
