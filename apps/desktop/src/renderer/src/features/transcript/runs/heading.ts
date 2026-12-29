import { formatCount } from "#renderer/lib/wire/figures.js";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import type { RunState } from "@ai-sidekicks/contracts/run/state";
import { type RunGroup, type ToolCount } from "./groups.js";
import { toolDisplayName, type ToolLabel } from "#renderer/lib/tool-labels.js";

/** The tool counts and current activity shared by the disclosure and a copy of it. */
export interface RunGroupHeading {
  readonly tools: readonly (ToolLabel & { readonly key: string; readonly count: string })[];
  readonly notifications: string | undefined;
  readonly thinking: string | undefined;
  readonly failed: string | undefined;
  readonly childStatus: string | undefined;
  readonly running: string | undefined;
}

/** Count the whole stretch, including calls beyond either edge of a long run's window. */
export function runGroupHeadingOf(runGroup: RunGroup): RunGroupHeading {
  const counts = new Map<string, ToolCount>();
  const { releasedEarlier, releasedLater } = runGroup;
  let notifications =
    (releasedEarlier?.count ?? 0) + runGroup.drawnRowPositions.length + (releasedLater?.count ?? 0);
  let failed = 0;
  let blocked = 0;
  let declined = 0;
  const children = new Map<string, number>();
  for (const state of runGroup.childStates) {
    if (state === "completed") continue;
    if (state === "failed") {
      failed++;
      continue;
    }
    const status = childStateWords(state).toLowerCase();
    children.set(status, (children.get(status) ?? 0) + 1);
  }
  let thinking = 0;
  for (const stretch of [releasedEarlier, runGroup, releasedLater]) {
    if (stretch === undefined) continue;
    failed += stretch.failedCount;
    blocked += stretch.blockedCount;
    declined += stretch.declinedCount;
    thinking += stretch.thinkingCount;
    notifications -= stretch.thinkingCount;
    for (const [key, tool] of stretch.toolCounts) {
      counts.set(key, { ...tool, count: (counts.get(key)?.count ?? 0) + tool.count });
      notifications -= tool.count;
    }
  }
  return {
    tools: Array.from(counts, ([key, tool]) => ({ key, ...tool, count: formatCount(tool.count) })),
    thinking: thinking > 0 ? formatCount(thinking) : undefined,
    notifications:
      notifications > 0
        ? `${formatCount(notifications)} ${notifications === 1 ? "notification" : "notifications"}`
        : undefined,
    failed:
      [
        failed > 0 && `${formatCount(failed)} failed`,
        declined > 0 && `${formatCount(declined)} declined`,
        blocked > 0 && `${formatCount(blocked)} blocked`,
      ]
        .filter(Boolean)
        .join(" · ") || undefined,
    childStatus:
      Array.from(children, ([state, count]) => `${formatCount(count)} ${state}`).join(" · ") ||
      undefined,
    running: runGroup.running,
  };
}

/** The line's words as one string, in the order the header draws them. */
export function runGroupHeadingText(heading: RunGroupHeading): string {
  return [
    ...heading.tools.map((tool) => `${toolDisplayName(tool)} ${tool.count}`),
    heading.notifications,
    heading.thinking === undefined ? undefined : `Thinking ${heading.thinking}`,
    heading.failed,
    heading.childStatus,
    heading.running === undefined ? undefined : `running ${heading.running}`,
  ]
    .filter(Boolean)
    .join(" · ");
}

/** A live child can be waiting on a decision even after its parent has replied. */
export function waitsForPerson(state: RunState): boolean {
  return state === "waitingForApproval" || state === "waitingForInput";
}

/** Use the same visible waiting state for the summary and copied dispatch rows. */
export function childStateWords(state: RunState): string {
  return waitsForPerson(state) ? WAITING_ON_YOU_WORDS : state;
}
