import type {
  WorkflowDraftDocument,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";

/** The trigger and ordinary nodes in drawing order. */
export function workflowNodes(document: WorkflowDraftDocument): readonly WorkflowTriggerNode[] {
  return document.trigger === undefined ? document.nodes : [document.trigger, ...document.nodes];
}
