import { useMemo } from "react";
import type { Edge } from "@xyflow/react";

import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type {
  WorkflowCanvasPoint,
  WorkflowDocument,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowEdgeItemCount } from "@ai-sidekicks/contracts/workflow/run/records";

import {
  nodeHandleIds,
  runGraphNodeCenter,
  toRunGraphFlowEdges,
  toRunGraphFlowNodes,
  type RunGraphFlowNode,
} from "../elements.js";
import { placeRunGraphNodes } from "../layout.js";
import { flowingEdgeIds, liveNodeId, runGraphNodeViews } from "../node-views.js";
import { kindOf } from "#renderer/features/workflows/canvas/kinds.js";
import { widestCompactCount } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

/**
 * What the canvas hands the library, and where the live step stands.
 *
 * The arrays are mutable because the library's props are; nothing here mutates them.
 */
export interface RunGraphElements {
  readonly nodes: RunGraphFlowNode[];
  readonly edges: Edge[];
  /** The live node's center; absent once nothing in the run is live. */
  readonly liveCenter: WorkflowCanvasPoint | undefined;
}

/**
 * The run's nodes and edges, each rebuilt only when what it reads moves: handles and places with
 * the document, every box and column gap sized for the widest compact count;
 * edges with the item counts and the steps they flow with; states with the steps and counts; the
 * mark with the selection. The library re-enters its store whenever an array's identity moves.
 */
export function useRunGraphElements(
  document: WorkflowDocument,
  steps: readonly WorkflowStep[],
  edgeItemCounts: readonly WorkflowEdgeItemCount[],
  selectedNodeId: string | undefined,
  nowMs: number,
  kinds: readonly WorkflowNodeKindSpec[],
): RunGraphElements {
  const clockLocale = useClockLocale();
  const catalog = useMemo(() => {
    const byNode = new Map<string, WorkflowNodeKindSpec>();
    for (const node of [document.trigger, ...document.nodes]) {
      const kind = kindOf(kinds, node);
      if (kind !== undefined) byNode.set(node.id, kind);
    }
    return byNode;
  }, [document, kinds]);
  const handles = useMemo(() => nodeHandleIds(document, catalog), [document, catalog]);
  const edges = useMemo(
    () => toRunGraphFlowEdges(document, edgeItemCounts, flowingEdgeIds(document, steps)),
    [document, edgeItemCounts, steps],
  );
  const views = useMemo(
    () => runGraphNodeViews(document, steps, edgeItemCounts, nowMs, clockLocale),
    [document, steps, edgeItemCounts, nowMs, clockLocale],
  );
  // Every box and gap keeps room for the widest compact count, so no count ever moves a node.
  const countFigure = useMemo(() => widestCompactCount(), []);
  const positions = useMemo(
    () => placeRunGraphNodes(document, countFigure, kinds, handles),
    [document, countFigure, kinds, handles],
  );
  const nodes = useMemo(
    () => toRunGraphFlowNodes(views, handles, positions, selectedNodeId, countFigure, catalog),
    [views, handles, positions, selectedNodeId, countFigure, catalog],
  );
  const liveCenter = useMemo(() => {
    const liveId = liveNodeId(steps);
    const liveNode = nodes.find((node) => node.id === liveId);
    return liveNode === undefined ? undefined : runGraphNodeCenter(liveNode);
  }, [nodes, steps]);
  return { nodes, edges, liveCenter };
}
