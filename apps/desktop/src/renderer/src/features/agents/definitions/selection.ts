import type {
  AgentDefinitionDeleteRequest,
  AgentDefinitionListEntry,
} from "@ai-sidekicks/contracts/agent/definition";

/** Updates and deletions compare the original row. Keep the service's exact path, even in WSL. */
export function definitionSelection(entry: AgentDefinitionListEntry): AgentDefinitionDeleteRequest {
  return {
    definitionId: entry.definitionId,
    expectedUpdatedAt: entry.updatedAt,
    expectedOrphaned: entry.orphaned,
    expectedSourcePath: entry.sourcePath,
  };
}

/** A refresh may invalidate a selection. It must never replace the row an action started on. */
export function definitionChanged(
  selected: AgentDefinitionListEntry,
  current: AgentDefinitionListEntry | undefined,
): boolean {
  return (
    current === undefined ||
    current.definitionId !== selected.definitionId ||
    current.updatedAt !== selected.updatedAt ||
    current.orphaned !== selected.orphaned ||
    current.sourcePath !== selected.sourcePath
  );
}
