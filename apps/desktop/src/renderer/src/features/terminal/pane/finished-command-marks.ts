// Which shell tabs carry the quiet mark of a command that finished while the tab was not shown.
// Each shell keeps the end it had when its tab was last shown, or when a list first carried it; a
// tab not shown whose shell's last command end has moved since is marked, and showing the tab takes
// the end in, which clears it. Two ends with one code in the same millisecond read as one. What was
// seen is kept per session over the bridge, as the shells outlive their pane: a mark stays while
// the pane is shut, and a command that ends meanwhile marks its tab once the pane opens again.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  TerminalCommandEnd,
  TerminalId,
  TerminalListEntry,
} from "@ai-sidekicks/contracts/terminal";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** The last command end each of one session's shells was seen with, kept across its panes. */
export class FinishedCommandMarks {
  readonly #seenEnds = new Map<TerminalId, TerminalCommandEnd | null>();

  /**
   * The tabs whose command finished since they were last shown, changing nothing, so a render may
   * ask it. The shown tab and a shell no list has carried before are never among them.
   */
  public markedAmong(
    terminals: readonly TerminalListEntry[],
    activeTerminalId: TerminalId | undefined,
  ): ReadonlySet<TerminalId> {
    const marked = new Set<TerminalId>();
    for (const shell of terminals) {
      const seenEnd = this.#seenEnds.get(shell.terminalId);
      if (
        shell.terminalId !== activeTerminalId &&
        seenEnd !== undefined &&
        !isSameEnd(seenEnd, shell.lastCommandEnd)
      ) {
        marked.add(shell.terminalId);
      }
    }
    return marked;
  }

  /**
   * Take in a list once it is drawn: the shown tab's end and each new shell's are seen, and a shell
   * the list no longer carries is forgotten.
   */
  public takeInDrawn(
    terminals: readonly TerminalListEntry[],
    activeTerminalId: TerminalId | undefined,
  ): void {
    for (const shell of terminals) {
      if (shell.terminalId === activeTerminalId || !this.#seenEnds.has(shell.terminalId)) {
        this.#seenEnds.set(shell.terminalId, shell.lastCommandEnd);
      }
    }
    const listedTerminalIds = new Set(terminals.map((shell) => shell.terminalId));
    for (const terminalId of this.#seenEnds.keys()) {
      if (!listedTerminalIds.has(terminalId)) {
        this.#seenEnds.delete(terminalId);
      }
    }
  }
}

/** The marks of `sessionId`'s shells over `bridge`, one record for every pane that shows them. */
export function finishedCommandMarksFor(
  bridge: PlatformBridge,
  sessionId: SessionId,
): FinishedCommandMarks {
  return sessionsFinishedCommandMarks.marksFor(bridge, sessionId);
}

/**
 * Every bridge's marks, by session. One bridge serves the app, so a session's record lives with it;
 * the `WeakMap` keeps a test's own bridge from sharing another's.
 */
class SessionsFinishedCommandMarks {
  readonly #byBridge = new WeakMap<PlatformBridge, Map<SessionId, FinishedCommandMarks>>();

  public marksFor(bridge: PlatformBridge, sessionId: SessionId): FinishedCommandMarks {
    let sessions = this.#byBridge.get(bridge);
    if (sessions === undefined) {
      sessions = new Map<SessionId, FinishedCommandMarks>();
      this.#byBridge.set(bridge, sessions);
    }
    const held = sessions.get(sessionId);
    if (held !== undefined) {
      return held;
    }
    const created = new FinishedCommandMarks();
    sessions.set(sessionId, created);
    return created;
  }
}

const sessionsFinishedCommandMarks = new SessionsFinishedCommandMarks();

function isSameEnd(seen: TerminalCommandEnd | null, listed: TerminalCommandEnd | null): boolean {
  if (seen === null || listed === null) {
    return seen === listed;
  }
  return seen.exitCode === listed.exitCode && seen.endedAt === listed.endedAt;
}
