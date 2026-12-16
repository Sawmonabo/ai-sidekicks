import type { Connection, Edge } from "@xyflow/react";
import {
  checkWorkflowConnection,
  deriveWorkflowHandles,
} from "@ai-sidekicks/contracts/workflow/definition/check";
import type {
  WorkflowCanvasPoint,
  WorkflowDraftDocument,
  WorkflowEdge,
  WorkflowNodeId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowGraphCheckInput } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { findingWords, graphInput, placeKind } from "../document.js";

/** An unfinished connection or a midpoint insertion, held while the person picks a kind. */
export interface Placement {
  readonly point: WorkflowCanvasPoint;
  readonly source?: WorkflowNodeId;
  readonly sourceHandle?: string;
  readonly split?: WorkflowEdge;
}

/** A graph connection has named handles on both ends, including the first data handle. */
export function wireEdge(edge: Connection | Edge, id: string): WorkflowEdge {
  return {
    id,
    source: edge.source as WorkflowNodeId,
    target: edge.target as WorkflowNodeId,
    sourceHandle: edge.sourceHandle ?? "",
    targetHandle: edge.targetHandle ?? "",
  };
}

/** Validate a prospective connection with the replaced edge already taken out. */
export function connectionIssue(
  graph: WorkflowGraphCheckInput,
  edge: WorkflowEdge,
  document: WorkflowDraftDocument,
): string | undefined {
  const issue = checkWorkflowConnection({
    ...graph,
    edges: graph.edges.filter((row) => row.id !== edge.id),
    edge,
  })[0];
  return issue === undefined ? undefined : findingWords(issue, document);
}

/** A palette drop can complete a pending connection, or replace one edge with two atomically. */
export function insertKind(
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
  spec: WorkflowNodeKindSpec,
  where: Placement,
): { nodeId: string; document: WorkflowDraftDocument } {
  if (spec.category === "trigger" && document.trigger !== undefined)
    throw new Error("A workflow can have only one trigger.");
  const placed = placeKind(document, spec, where.point);
  const { source, sourceHandle, split } = where;
  const nodeId = placed.node.id;
  if (source === undefined || sourceHandle === undefined)
    return { nodeId, document: placed.document };
  const handles = deriveWorkflowHandles(spec, placed.node);
  const graph = graphInput(placed.document, kinds);
  const output = graph.nodeHandles[source]?.outputs.find((handle) => handle.id === sourceHandle);
  const first = handles.inputs.find((handle) => handle.type === output?.type);
  if (first === undefined) throw new Error("Choose a node with a matching input.");
  const edges = graph.edges.filter((edge) => edge.id !== split?.id);
  function add(edge: WorkflowEdge): void {
    const reason = connectionIssue({ ...graph, edges }, edge, placed.document);
    if (reason !== undefined) throw new Error(reason);
    edges.push(edge);
  }
  add({ id: crypto.randomUUID(), source, sourceHandle, target: nodeId, targetHandle: first.id });
  if (split !== undefined) {
    const input = graph.nodeHandles[split.target]?.inputs.find(
      (handle) => handle.id === split.targetHandle,
    );
    const last = handles.outputs.find((handle) => handle.type === input?.type);
    if (last === undefined) throw new Error("Choose a node with a matching output.");
    add({ ...split, id: crypto.randomUUID(), source: nodeId, sourceHandle: last.id });
  }
  return { nodeId, document: { ...placed.document, edges } };
}
