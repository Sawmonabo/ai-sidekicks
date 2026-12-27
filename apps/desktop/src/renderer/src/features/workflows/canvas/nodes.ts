import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type {
  WorkflowDraftDocument,
  WorkflowEdge,
  WorkflowNodeId,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";

/** The trigger and ordinary nodes in drawing order. */
export function workflowNodes(document: WorkflowDraftDocument): readonly WorkflowTriggerNode[] {
  return document.trigger === undefined ? document.nodes : [document.trigger, ...document.nodes];
}

/** Only attached tools outside the trigger's main flow have no step of their own. */
export function attachedToolIds(
  triggerId: WorkflowNodeId | undefined,
  edges: readonly WorkflowEdge[],
): ReadonlySet<string> {
  const attached = new Set<WorkflowNodeId>();
  const next = new Map<WorkflowNodeId, WorkflowNodeId[]>();
  for (const edge of edges) {
    const output = parseWorkflowHandle(edge.sourceHandle);
    const input = parseWorkflowHandle(edge.targetHandle);
    if (
      !output.isTypeKnown ||
      !input.isTypeKnown ||
      output.mode !== "outputs" ||
      input.mode !== "inputs" ||
      output.type !== input.type
    )
      continue;
    if (output.type === "tool") {
      attached.add(edge.source);
    } else {
      const targets = next.get(edge.source);
      if (targets === undefined) next.set(edge.source, [edge.target]);
      else targets.push(edge.target);
    }
  }
  if (triggerId !== undefined && attached.size > 0) {
    const reached = new Set([triggerId]);
    for (const id of reached) {
      attached.delete(id);
      for (const target of next.get(id) ?? []) reached.add(target);
    }
  }
  return attached;
}
