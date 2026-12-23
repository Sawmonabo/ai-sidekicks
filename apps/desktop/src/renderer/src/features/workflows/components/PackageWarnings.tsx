import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";

/** Mark an unresolved package install with the same words on the node and in the form. */
export const PACKAGES_NOT_LOCKED = "Packages not locked";

/** Each tool's diagnostic belongs to the saved version and the step it tried to lock. */
export function PackageWarnings({
  definition,
}: {
  readonly definition: WorkflowDefinitionReadResponse;
}): React.JSX.Element | null {
  if (definition.packageWarnings.length === 0) return null;
  const names = new Map(definition.document.nodes.map((node) => [node.id, node.name]));
  return (
    <div role="status">
      <strong>{PACKAGES_NOT_LOCKED}</strong>
      {definition.packageWarnings.map(({ nodeId, detail }) => (
        <div key={nodeId}>
          {names.get(nodeId) ?? nodeId} · {detail}
        </div>
      ))}
    </div>
  );
}
