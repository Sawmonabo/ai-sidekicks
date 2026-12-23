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
import type {
  WorkflowInputHandleSpec,
  WorkflowNodeKindSpec,
  WorkflowOutputHandleSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowGraphCheckInput } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { findingIssue, placeKind, sameConnection } from "../document.js";

/** A free drop, one end of a dragged connection or both ends of an edge being split. */
export interface Placement {
  readonly point: WorkflowCanvasPoint;
  readonly connection?:
    | Pick<WorkflowEdge, "source" | "sourceHandle">
    | Pick<WorkflowEdge, "target" | "targetHandle">
    | WorkflowEdge;
}

/** Match both ends of an insertion. A drag from an agent's tool input asks for callable outputs. */
export function matchingKinds(
  kinds: readonly WorkflowNodeKindSpec[],
  graph: WorkflowGraphCheckInput,
  connection: Placement["connection"],
): WorkflowNodeKindSpec[] {
  const available = kinds.filter(
    (kind) => graph.trigger === undefined || kind.category !== "trigger",
  );
  if (connection === undefined) return available;
  return available.filter((spec) => {
    const handles =
      spec.inputsDeriveFromParams || spec.outputsDeriveFromParams
        ? deriveWorkflowHandles(spec, { params: {} })
        : spec;
    const { first, last } = matchingPorts(graph, connection, handles);
    return (!("source" in connection) || !!first) && (!("target" in connection) || !!last);
  });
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

/** The shared checker replaces an edge that has the same id when reconnecting. */
export function connectionIssue(
  graph: WorkflowGraphCheckInput,
  edge: WorkflowEdge,
): string | undefined {
  const issue = checkWorkflowConnection({ ...graph, edge })[0];
  return issue === undefined ? undefined : findingIssue(issue).message;
}

/** A palette drop can complete a pending connection, or replace one edge with two atomically. */
export function insertKind(
  document: WorkflowDraftDocument,
  current: WorkflowGraphCheckInput,
  spec: WorkflowNodeKindSpec,
  where: Placement,
): { nodeId: string; document: WorkflowDraftDocument } {
  if (spec.category === "trigger" && document.trigger !== undefined)
    throw new Error("A workflow can have only one trigger.");
  const placed = placeKind(document, spec, where.point);
  const { connection } = where;
  const nodeId = placed.node.id;
  if (connection === undefined) return { nodeId, document: placed.document };
  const split = "id" in connection ? connection : undefined;
  if (
    split &&
    !sameConnection(
      current.edges.find((edge) => edge.id === split.id),
      split,
    )
  )
    throw new Error("The connection changed. Choose it again.");
  const handles = deriveWorkflowHandles(spec, placed.node);
  const graph: WorkflowGraphCheckInput = {
    ...current,
    ...(spec.category === "trigger" ? { trigger: placed.node } : { nodes: placed.document.nodes }),
    nodeHandles: { ...current.nodeHandles, [nodeId]: handles },
  };
  const edges = current.edges.filter((edge) => edge.id !== split?.id);
  function add(edge: WorkflowEdge): void {
    const reason = connectionIssue({ ...graph, edges }, edge);
    if (reason !== undefined) throw new Error(reason);
    edges.push(edge);
  }
  const { first, last } = matchingPorts(current, connection, handles);
  if ("source" in connection) {
    const { source, sourceHandle } = connection;
    if (first === undefined) throw new Error("Choose a node with a matching input.");
    add({ id: crypto.randomUUID(), source, sourceHandle, target: nodeId, targetHandle: first.id });
  }
  if ("target" in connection) {
    const { target, targetHandle } = connection;
    if (last === undefined) throw new Error("Choose a node with a matching output.");
    add({ id: crypto.randomUUID(), source: nodeId, sourceHandle: last.id, target, targetHandle });
  }
  return { nodeId, document: { ...placed.document, edges } };
}

/** A parameter edit can temporarily remove a connected port. Keep the draft edge for repair. */
export function connectionPorts(
  graph: WorkflowGraphCheckInput,
  connection: NonNullable<Placement["connection"]>,
): { input: WorkflowInputHandleSpec | undefined; output: WorkflowOutputHandleSpec | undefined } {
  const output =
    "source" in connection
      ? graph.nodeHandles[connection.source]?.outputs.find(
          (port) => port.id === connection.sourceHandle,
        )
      : undefined;
  const input =
    "target" in connection
      ? graph.nodeHandles[connection.target]?.inputs.find(
          (port) => port.id === connection.targetHandle,
        )
      : undefined;
  return { input, output };
}

function matchingPorts(
  graph: WorkflowGraphCheckInput,
  connection: NonNullable<Placement["connection"]>,
  handles: Pick<WorkflowNodeKindSpec, "inputs" | "outputs">,
) {
  const { input, output } = connectionPorts(graph, connection);
  return {
    first: handles.inputs.find((port) => port.type === output?.type),
    last: handles.outputs.find((port) => port.type === input?.type),
  };
}
