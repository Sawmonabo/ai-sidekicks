import type { WorkflowNode } from "@ai-sidekicks/contracts/workflow/definition/document";

/** Select a named node and open its inspector from any of the builder’s lists. */
export function NodeLink(props: {
  readonly node: Pick<WorkflowNode, "id" | "name">;
  readonly select: (ids: readonly string[]) => void;
}): React.JSX.Element {
  return (
    <button
      type="button"
      className="meridian-link-button"
      onClick={() => props.select([props.node.id])}
    >
      {props.node.name}
    </button>
  );
}
