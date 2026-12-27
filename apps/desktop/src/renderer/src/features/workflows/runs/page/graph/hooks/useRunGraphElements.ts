import { useMemo } from "react";
import type { Edge } from "@xyflow/react";

import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type {
  WorkflowCanvasPoint,
  WorkflowDocument,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import {
  nodeHandleIds,
  runGraphNodeCenter,
  toRunGraphFlowEdges,
  toRunGraphFlowNodes,
  type RunGraphFlowNode,
} from "../elements.js";
import { placeRunGraphNodes } from "../layout.js";
import { flowingEdgeIds, runNodeReader } from "../node-views.js";
import { currentStep } from "#renderer/features/workflows/runs/steps.js";
import { workflowNodes } from "#renderer/features/workflows/canvas/nodes.js";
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
  run: WorkflowRunReadResponse,
  selectedNodeId: string | undefined,
  nowMs: number,
  kinds: readonly WorkflowNodeKindSpec[],
): RunGraphElements {
  const clockLocale = useClockLocale();
  const { steps, edgeItemCounts } = run;
  const orderedNodes = useMemo(() => workflowNodes(document), [document]);
  const catalog = useMemo(() => {
    const byNode = new Map<string, WorkflowNodeKindSpec>();
    for (const node of orderedNodes) {
      const kind = kindOf(kinds, node);
      if (kind !== undefined) byNode.set(node.id, kind);
    }
    return byNode;
  }, [orderedNodes, kinds]);
  const handles = useMemo(() => nodeHandleIds(document, catalog), [document, catalog]);
  const edges = useMemo(
    () => toRunGraphFlowEdges(document, edgeItemCounts, flowingEdgeIds(document, steps)),
    [document, edgeItemCounts, steps],
  );
  const views = useMemo(
    () => orderedNodes.map(runNodeReader(document, steps, nowMs, clockLocale)),
    [orderedNodes, document, steps, nowMs, clockLocale],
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
    const liveId = currentStep(run)?.nodeId;
    const liveNode = nodes.find((node) => node.id === liveId);
    return liveNode === undefined ? undefined : runGraphNodeCenter(liveNode);
  }, [nodes, run]);
  return { nodes, edges, liveCenter };
}
