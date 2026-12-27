import type { WorktreeRemovalRisks } from "@ai-sidekicks/contracts/worktree/lifecycle";
import { formatCount } from "./wire/figures.js";

/** Why neither the worktree trash nor a project removal can proceed. */
export function busyFolderWords(name: string | undefined): string {
  return `Busy: ${name ?? "A session"} is running in it.`;
}

/** The confirm's risk line from what the row shows, or `undefined` for a clean, unused tree. */
export function removalRisks(row: WorktreeRemovalRisks): string | undefined {
  const risks = [
    countWords(row.uncommittedFileCount, "uncommitted file", "uncommitted files"),
    countWords(row.ignoredFileCount, "ignored file", "ignored files"),
    row.hasSubmoduleData ? "Local submodule data" : undefined,
    countWords(row.unpushedCommitCount, "unpushed commit", "unpushed commits"),
    occupancyCount(row),
  ].filter((risk) => risk !== undefined);
  return risks.length === 0 ? undefined : risks.join(" · ");
}

/** The occupancy phrase, `1 session attached` or `2 sessions attached`, absent with none. */
export function occupancyCount(row: WorktreeRemovalRisks): string | undefined {
  return countWords(row.occupyingSessionIds.length, "session attached", "sessions attached");
}

/** `<count> <noun>` in the noun's number, absent at zero. */
function countWords(count: number, singular: string, plural: string): string | undefined {
  return count === 0 ? undefined : `${formatCount(count)} ${count === 1 ? singular : plural}`;
}
