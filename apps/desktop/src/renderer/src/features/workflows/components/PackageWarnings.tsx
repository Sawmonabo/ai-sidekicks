import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowNode } from "@ai-sidekicks/contracts/workflow/definition/document";
import { NodeLink } from "./NodeLink.js";

/** Mark an unresolved package install with the same words on the node and in the form. */
export const PACKAGES_NOT_LOCKED = "Packages not locked";

/** Each tool's diagnostic belongs to the saved version and the step it tried to lock. */
export function PackageWarnings({
  definition,
  nodes,
  select,
}: {
  readonly definition: WorkflowDefinitionReadResponse;
  readonly nodes?: readonly WorkflowNode[];
  readonly select?: (ids: readonly string[]) => void;
}): React.JSX.Element | null {
  if (definition.packageWarnings.length === 0) return null;
  const draft = new Map(nodes?.map((node) => [node.id, node]));
  return (
    <div role="status">
      <strong>{PACKAGES_NOT_LOCKED}</strong>
      {definition.packageWarnings.map(({ nodeId, detail }) => {
        const node = draft.get(nodeId);
        return (
          <div key={nodeId}>
            {node !== undefined && select !== undefined ? (
              <NodeLink node={node} select={select} />
            ) : (
              (definition.document.nodes.find(({ id }) => id === nodeId)?.name ?? nodeId)
            )}
            {" · "}
            {detail}
          </div>
        );
      })}
    </div>
  );
}
