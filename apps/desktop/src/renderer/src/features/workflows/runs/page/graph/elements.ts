// The run's nodes and edges in the shapes the graph library reads. Each node carries its stated
// size, so the picture is complete on its first commit rather than waiting on a measurement, and
// tools join their callers vertically. This module imports the library for values, so only
// the lazy canvas chunk reaches it.

import { createElement } from "react";
import { MarkerType, Position, type Edge, type Node } from "@xyflow/react";

import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type {
  WorkflowCanvasPoint,
  WorkflowDocument,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowHandleType } from "@ai-sidekicks/contracts/workflow/definition/handle";
import { deriveWorkflowHandles } from "@ai-sidekicks/contracts/workflow/definition/check";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type { WorkflowEdgeItemCount } from "@ai-sidekicks/contracts/workflow/run/records";

import { workflowNodes } from "#renderer/features/workflows/canvas/nodes.js";
import { deriveNodeBoxSize } from "#renderer/features/workflows/canvas/node-box.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatCompactCount } from "#renderer/lib/wire/figures.js";
import { joinFigureSentence } from "#renderer/lib/figure-sentence.js";
import { itemCountWords, nodeKindWords } from "#renderer/features/workflows/words.js";
import { workflowHandlePlacement } from "#renderer/features/workflows/canvas/handles.js";
import { EDGE_LABEL_PADDING } from "#renderer/features/workflows/canvas/measures.js";
import type { RunGraphNodeView } from "./node-views.js";

/**
 * What a node carries into its own renderer.
 *
 * An alias, not an interface: the library constrains node data to `Record<string, unknown>` and
 * only an alias has the implicit index signature that satisfies it.
 */
export type RunGraphNodeData = {
  readonly view: RunGraphNodeView;
  /** The kind needs its own line only on a node with a different name. */
  readonly kindWords: string | undefined;
  readonly kind: WorkflowNodeKindSpec | undefined;
  /** The port geometry used for both edge anchors and visible handles. */
  readonly handles: readonly PlacedHandle[];
};

/** The ports on one node, grouped by type in index order. */
export interface NodeHandleIds {
  readonly inputs: readonly string[];
  readonly outputs: readonly string[];
}

interface PlacedHandle {
  readonly id: string;
  readonly type: "source" | "target";
  readonly position: Position;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly style: React.CSSProperties;
}

/** A node no edge touches, with no handle on either side. */
const NO_HANDLES: NodeHandleIds = { inputs: [], outputs: [] };

/** The one node kind this graph draws; the string is the `nodeTypes` key. */
export const RUN_GRAPH_NODE_TYPE = "run-node" as const;

/** A placed node in the library's own shape. */
export type RunGraphFlowNode = Node<RunGraphNodeData, typeof RUN_GRAPH_NODE_TYPE>;

/**
 * The library's nodes for one run: every node at its place, carrying its state. Each node
 * states what the library would otherwise measure — its size and a handle for each id the
 * catalog or document names — so a node rebuilt by a step
 * update is drawn whole on that commit and its edges never drop out while it is measured again.
 */
export function toRunGraphFlowNodes(
  views: readonly RunGraphNodeView[],
  handlesByNode: ReadonlyMap<string, NodeHandleIds>,
  positions: ReadonlyMap<string, WorkflowCanvasPoint>,
  selectedNodeId: string | undefined,
  countFigure: string,
  kinds: ReadonlyMap<string, WorkflowNodeKindSpec>,
): RunGraphFlowNode[] {
  return views.map((view) => {
    const handles = handlesByNode.get(view.node.id) ?? NO_HANDLES;
    const kind = kinds.get(view.node.id);
    const kindName = kind?.displayName ?? nodeKindWords(view.node.kind);
    const kindWords = kindName === view.node.name ? undefined : kindName;
    const { width, height } = deriveNodeBoxSize({
      kindWords: kindName,
      handles,
      countFigure,
      hasExtraLine: view.errorLine !== undefined || view.resumeFigure !== undefined,
    });
    const ports = placePorts(handles, width, height);
    return {
      id: view.node.id,
      type: RUN_GRAPH_NODE_TYPE,
      position: positions.get(view.node.id) ?? { x: 0, y: 0 },
      width,
      height,
      measured: { width, height },
      handles: ports,
      sourcePosition: Position.Right,
      targetPosition: Position.Left,
      selected: view.node.id === selectedNodeId,
      ariaLabel:
        kindWords === undefined ? view.accessibleName : `${view.accessibleName} · ${kindWords}`,
      data: { view, handles: ports, kindWords, kind },
    };
  });
}

/**
 * Each node's ports, including any an older kind left connected, in handle-id order so a
 * node's `outputs/main/0` stands above its `outputs/main/1`.
 */
export function nodeHandleIds(
  document: WorkflowDocument,
  kinds: ReadonlyMap<string, WorkflowNodeKindSpec>,
): ReadonlyMap<string, NodeHandleIds> {
  const inputs = new Map<string, Set<string>>();
  const outputs = new Map<string, Set<string>>();
  for (const edge of document.edges) {
    inputs.set(edge.target, (inputs.get(edge.target) ?? new Set()).add(edge.targetHandle));
    outputs.set(edge.source, (outputs.get(edge.source) ?? new Set()).add(edge.sourceHandle));
  }
  const byNode = new Map<string, NodeHandleIds>();
  for (const node of workflowNodes(document)) {
    const kind = kinds.get(node.id);
    const inlets = inputs.get(node.id) ?? new Set<string>();
    const outlets = outputs.get(node.id) ?? new Set<string>();
    if (kind !== undefined) {
      const handles = deriveWorkflowHandles(kind, node);
      for (const { id } of handles.inputs) inlets.add(id);
      for (const { id } of handles.outputs) outlets.add(id);
    }
    byNode.set(node.id, {
      inputs: [...inlets].sort(byHandle),
      outputs: [...outlets].sort(byHandle),
    });
  }
  return byNode;
}

/** A placed node's center, the point the view centers on when it follows or reveals it. */
export function runGraphNodeCenter(node: RunGraphFlowNode): WorkflowCanvasPoint {
  return {
    x: node.position.x + (node.width ?? 0) / 2,
    y: node.position.y + (node.height ?? 0) / 2,
  };
}

/**
 * The library's edges for one run. Each joins the two handles the document names and carries
 * the count of items on a data connection, summed over every pass, as a short mono figure whose
 * hover label is the whole count; an edge nothing has gone through yet carries `0`. An edge a run
 * is flowing through is animated, and an edge into or out of a disabled node is drawn struck
 * through, as the node is grayed.
 */
export function toRunGraphFlowEdges(
  document: WorkflowDocument,
  itemCounts: readonly WorkflowEdgeItemCount[],
  flowingEdgeIds: ReadonlySet<string>,
): Edge[] {
  const countByEdge = new Map(itemCounts.map((entry) => [entry.edgeId, entry.itemCount]));
  const disabledNodeIds = new Set(
    workflowNodes(document)
      .filter((node) => node.disabled === true)
      .map((node) => node.id),
  );
  return document.edges.map((edge) => {
    const isFlowing = flowingEdgeIds.has(edge.id);
    const isDisabled = disabledNodeIds.has(edge.source) || disabledNodeIds.has(edge.target);
    const className = edgeClassName(isFlowing, isDisabled);
    return {
      id: edge.id,
      source: edge.source,
      sourceHandle: edge.sourceHandle,
      target: edge.target,
      targetHandle: edge.targetHandle,
      label:
        parseWorkflowHandle(edge.sourceHandle).type === "main"
          ? edgeCountLabel(countByEdge.get(edge.id) ?? 0)
          : undefined,
      labelBgPadding: [EDGE_LABEL_PADDING[0], EDGE_LABEL_PADDING[1]],
      markerEnd: { type: MarkerType.ArrowClosed },
      animated: isFlowing,
      ...(className === undefined ? {} : { className }),
    };
  });
}

function placePorts(handles: NodeHandleIds, width: number, height: number): PlacedHandle[] {
  const ports: PlacedHandle[] = [];
  for (const side of ["inputs", "outputs"] as const) {
    const groups: Record<WorkflowHandleType, string[]> = { main: [], tool: [] };
    for (const id of handles[side]) {
      groups[parseWorkflowHandle(id).type].push(id);
    }
    for (const type of ["main", "tool"] as const) {
      const peers = groups[type];
      peers.forEach((id, index) => {
        const { offset, position, style } = workflowHandlePlacement(
          side,
          type,
          index,
          peers.length,
        );
        ports.push({
          id,
          position,
          style,
          type: side === "inputs" ? "target" : "source",
          x: type === "tool" ? width * offset : side === "inputs" ? 0 : width,
          y: type === "main" ? height * offset : side === "inputs" ? height : 0,
          width: 0,
          height: 0,
        });
      });
    }
  }
  return ports;
}

// Keep each side's ports together before laying out their edges.
const HANDLE_TYPE_RANK: Readonly<Record<WorkflowHandleType, number>> = { main: 0, tool: 1 };

/**
 * Handle ids by type then index, so `outputs/main/2` stands above
 * `outputs/main/10`; ids the parse reads alike keep the order of their spelling.
 */
function byHandle(left: string, right: string): number {
  const leftHandle = parseWorkflowHandle(left);
  const rightHandle = parseWorkflowHandle(right);
  return (
    HANDLE_TYPE_RANK[leftHandle.type] - HANDLE_TYPE_RANK[rightHandle.type] ||
    leftHandle.index - rightHandle.index ||
    left.localeCompare(right)
  );
}

/** The sheet's class for an edge's run state; an edge with neither state takes the default. */
function edgeClassName(isFlowing: boolean, isDisabled: boolean): string | undefined {
  if (isFlowing) {
    return "meridian-run-graph__edge--flowing";
  }
  return isDisabled ? "meridian-run-graph__edge--disabled" : undefined;
}

// The short count on the edge, with the whole count in its hover label, which the pointer opens
// and a screen reader reads as the count's description. A figure, so it takes no Tab stop.
function edgeCountLabel(count: number): React.ReactNode {
  return createElement(HoverLabel, {
    text: joinFigureSentence(itemCountWords(count, "wire")),
    textRole: "description",
    children: createElement("tspan", null, formatCompactCount(count)),
  });
}
