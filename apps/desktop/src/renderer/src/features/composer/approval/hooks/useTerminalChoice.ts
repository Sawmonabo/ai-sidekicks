import { useEffect } from "react";
import type { ApprovalProjectionRow } from "@ai-sidekicks/contracts/approval";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalDirection, TerminalListEntry } from "@ai-sidekicks/contracts/terminal";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { followShellList } from "#renderer/services/daemon/terminal/list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

export interface TerminalChoice {
  readonly unavailable: boolean;
  readonly tabs: readonly TerminalListEntry[] | undefined;
  readonly chosen: TerminalDirection | undefined;
  readonly choose: (tab: TerminalListEntry) => void;
}

/** Interactive provider programs are visible to the person only. */
export function canShareTerminal(tab: TerminalListEntry): boolean {
  return tab.isConversation !== true;
}

/** One choice shared by the composer and the requesting Sidekick's card.
 * Following the list never opens a tab or subscribes to its output. */
export function useTerminalChoice(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
  record: ApprovalProjectionRow | undefined,
): TerminalChoice | undefined {
  const request = record?.terminal;
  const key = request && sessionId && record ? JSON.stringify([sessionId, record.id]) : undefined;
  const { value, publish } = useSubjectScopedState<Selection>(bridge, key, () => ({}));
  const follow = key !== undefined && request?.action !== "openAndRun";
  useEffect(() => {
    if (!follow || !sessionId) return;
    return followShellList(bridge, sessionId, (frame) => {
      if (frame.kind === "reopenRefusal") {
        if (frame.refusal) publish({ unavailable: true });
        return;
      }
      const tabs = frame.terminals;
      publish(({ chosen }) => {
        const tab = tabs.find((item) => item.terminalId === chosen?.terminalId);
        if (!tab || !canShareTerminal(tab) || !chosen) return { tabs };
        if (chosen.action === "run" && tab.status.state !== "running") return { tabs };
        const latest = tab.recentOutput;
        const pinned = chosen.output;
        if (
          pinned &&
          (!latest ||
            pinned.id !== latest.id ||
            pinned.from < latest.from ||
            pinned.through > latest.through)
        ) {
          return { tabs };
        }
        return { tabs, chosen };
      });
    });
  }, [bridge, sessionId, follow, publish]);
  if (!request || key === undefined) return undefined;
  return {
    unavailable: value.unavailable === true,
    tabs: value.tabs,
    chosen: request.action === "openAndRun" ? request : value.chosen,
    choose(tab) {
      if (!canShareTerminal(tab)) return;
      const output = request.action === "read" ? tab.recentOutput : undefined;
      if (request.action === "read" && !output) return;
      publish((current) => ({
        ...current,
        chosen: { action: request.action, terminalId: tab.terminalId, ...(output && { output }) },
      }));
    },
  };
}

interface Selection {
  readonly unavailable?: boolean;
  readonly tabs?: readonly TerminalListEntry[];
  readonly chosen?: TerminalDirection;
}
