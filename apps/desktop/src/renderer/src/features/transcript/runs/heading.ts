import { formatCount } from "#renderer/lib/wire/figures.js";
import { type RunGroup } from "./groups.js";

/** The tool counts and current activity shared by the disclosure and a copy of it. */
export interface RunGroupHeading {
  readonly tools: readonly { readonly word: string; readonly count: string }[];
  readonly notifications: string | undefined;
  readonly failed: string | undefined;
  readonly running: string | undefined;
}

/** Count the whole stretch, including calls beyond either edge of a long run's window. */
export function runGroupHeadingOf(runGroup: RunGroup): RunGroupHeading {
  const counts = new Map<string, number>();
  const { releasedEarlier, releasedLater } = runGroup;
  let notifications =
    (releasedEarlier?.count ?? 0) + runGroup.drawnRowPositions.length + (releasedLater?.count ?? 0);
  let failed = 0;
  for (const stretch of [releasedEarlier, runGroup, releasedLater]) {
    if (stretch === undefined) continue;
    failed += stretch.failedCount;
    for (const [word, count] of stretch.toolCounts) {
      counts.set(word, (counts.get(word) ?? 0) + count);
      notifications -= count;
    }
  }
  return {
    tools: Array.from(counts, ([word, count]) => ({ word, count: formatCount(count) })),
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
    ...heading.tools.map(({ word, count }) => `${word} ${count}`),
    heading.notifications,
    heading.failed,
    heading.running === undefined ? undefined : `running ${heading.running}`,
  ]
    .filter(Boolean)
    .join(" · ");
}
