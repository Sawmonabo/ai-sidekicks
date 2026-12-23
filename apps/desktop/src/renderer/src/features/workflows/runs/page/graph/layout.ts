// A partial layout has no place for a node added since the canvas was last saved. Place the
// whole graph then, using the same boxes and ranker as the daemon.

import type { NodeHandleIds } from "./elements.js";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { workflowNodes } from "#renderer/features/workflows/canvas/nodes.js";
import { layoutCanvas } from "#renderer/features/workflows/canvas/node-box.js";
import type {
  WorkflowCanvasPoint,
  WorkflowDocument,
} from "@ai-sidekicks/contracts/workflow/definition/document";

/** The top left of each node's box, keeping every saved position on a complete canvas. */
export function placeRunGraphNodes(
  document: WorkflowDocument,
  countFigure: string,
  kinds: readonly WorkflowNodeKindSpec[],
  handles: ReadonlyMap<string, NodeHandleIds>,
): ReadonlyMap<string, WorkflowCanvasPoint> {
  const saved = document.layout?.nodes;
  const nodes = workflowNodes(document);
  const placed =
    saved !== undefined && nodes.every(({ id }) => Object.hasOwn(saved, id))
      ? saved
      : layoutCanvas(document, kinds, handles, countFigure).nodes;
  const positions = new Map<string, WorkflowCanvasPoint>();
  for (const { id } of nodes) {
    const point = placed[id];
    if (point !== undefined) {
      positions.set(id, point);
    }
  }
  return positions;
}
