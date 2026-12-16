import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { nodeKindWords } from "../words.js";

/** The library's sortable columns. */
export const WORKFLOW_COLUMNS: readonly [
  "Name",
  "Trigger",
  "Schedule",
  "Enabled",
  "Last run",
  "Runs",
  "Updated",
] = ["Name", "Trigger", "Schedule", "Enabled", "Last run", "Runs", "Updated"];

/** One sort key with a stable name tie-breaker. */
export function compareDefinitions(
  a: WorkflowDefinitionSummary,
  b: WorkflowDefinitionSummary,
  column: (typeof WORKFLOW_COLUMNS)[number],
): number {
  switch (column) {
    case "Name":
      return a.name.localeCompare(b.name);
    case "Trigger":
      return nodeKindWords(a.triggerKind).localeCompare(nodeKindWords(b.triggerKind));
    case "Schedule":
      return (a.schedule?.expression ?? "").localeCompare(b.schedule?.expression ?? "");
    case "Enabled":
      return Number(a.enabled) - Number(b.enabled);
    case "Runs":
      return a.runCount - b.runCount;
    case "Updated":
      return compareInstants(parseInstant(a.updatedAt), parseInstant(b.updatedAt));
    case "Last run":
      return a.lastRun === undefined || b.lastRun === undefined
        ? Number(a.lastRun !== undefined) - Number(b.lastRun !== undefined)
        : compareInstants(parseInstant(a.lastRun.startedAt), parseInstant(b.lastRun.startedAt));
  }
}

/** The first unused copy name, honoring the library's case-insensitive names. */
export function workflowCopyName(
  name: string,
  definitions: readonly WorkflowDefinitionSummary[],
): string {
  const names = new Set(definitions.map((row) => row.name.toLowerCase()));
  let copy = `${name} copy`;
  let number = 2;
  while (names.has(copy.toLowerCase())) {
    copy = `${name} copy ${number}`;
    number += 1;
  }
  return copy;
}

/** A fire follows the trigger's time zone. A local schedule follows the machine. */
export function scheduledFire(instant: string, locale: string, timeZone: string): string {
  return formatZonedDateTime(instant, locale, timeZone === "Local" ? undefined : timeZone);
}
