import { formatCount } from "#renderer/lib/wire/figures.js";
import { type RunGroup, type ToolCount } from "./groups.js";
import { toolDisplayName, type ToolLabel } from "#renderer/lib/tool-labels.js";

/** The tool counts and current activity shared by the disclosure and a copy of it. */
export interface RunGroupHeading {
  readonly tools: readonly (ToolLabel & { readonly key: string; readonly count: string })[];
  readonly notifications: string | undefined;
  readonly failed: string | undefined;
  readonly running: string | undefined;
}

/** Count the whole stretch, including calls beyond either edge of a long run's window. */
export function runGroupHeadingOf(runGroup: RunGroup): RunGroupHeading {
  const counts = new Map<string, ToolCount>();
  const { releasedEarlier, releasedLater } = runGroup;
  let notifications =
    (releasedEarlier?.count ?? 0) + runGroup.drawnRowPositions.length + (releasedLater?.count ?? 0);
  let failed = 0;
  for (const stretch of [releasedEarlier, runGroup, releasedLater]) {
    if (stretch === undefined) continue;
    failed += stretch.failedCount;
    for (const [key, tool] of stretch.toolCounts) {
      counts.set(key, { ...tool, count: (counts.get(key)?.count ?? 0) + tool.count });
      notifications -= tool.count;
    }
  }
  return {
    tools: Array.from(counts, ([key, tool]) => ({ key, ...tool, count: formatCount(tool.count) })),
    notifications:
      notifications > 0
        ? `${formatCount(notifications)} ${notifications === 1 ? "notification" : "notifications"}`
        : undefined,
    failed: failed > 0 ? `${formatCount(failed)} failed` : undefined,
    running: runGroup.running,
  };
}

/** The line's words as one string, in the order the header draws them. */
export function runGroupHeadingText(heading: RunGroupHeading): string {
  return [
    ...heading.tools.map((tool) => `${toolDisplayName(tool)} ${tool.count}`),
    heading.notifications,
    heading.failed,
    heading.running === undefined ? undefined : `running ${heading.running}`,
  ]
    .filter(Boolean)
    .join(" · ");
}
