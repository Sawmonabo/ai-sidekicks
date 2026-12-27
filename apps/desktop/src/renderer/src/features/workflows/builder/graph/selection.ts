import type {
  WorkflowDraftDocument,
  WorkflowCanvasPoint,
  WorkflowNodeId,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { SPACE_SCALE_REM } from "#renderer/styles/palette.js";
import { readCanvasUnits } from "../../canvas/measures.js";
import { workflowNodes } from "../../canvas/nodes.js";
import { freeNodeName, withLayout } from "../document.js";

/** A canvas unit, fixed under text size changes and scaled by the viewport. */
export const GRID: number = readCanvasUnits(SPACE_SCALE_REM, "space-4");

/** The induced subgraph. No external connection, pin or workflow setting rides the clipboard. */
export function selectionOf(
  document: WorkflowDraftDocument,
  ids: ReadonlySet<string>,
): WorkflowDraftDocument {
  const { trigger, layout } = document;
  return {
    schemaVersion: document.schemaVersion,
    name: document.name,
    ...(trigger !== undefined && ids.has(trigger.id) ? { trigger } : {}),
    nodes: document.nodes.filter((node) => ids.has(node.id)),
    edges: document.edges.filter((edge) => ids.has(edge.source) && ids.has(edge.target)),
    layout: {
      nodes: Object.fromEntries(Object.entries(layout?.nodes ?? {}).filter(([id]) => ids.has(id))),
      notes: layout?.notes?.filter((note) => ids.has(note.id)) ?? [],
    },
  };
}

/** Paste a self-contained subgraph beside the selected nodes, remapping both edge endpoints. */
export function pasteSelection(
  document: WorkflowDraftDocument,
  fragment: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
): { document: WorkflowDraftDocument; ids: string[] } {
  if (fragment.trigger !== undefined && document.trigger !== undefined)
    throw new Error("A workflow can have only one trigger.");
  const ids = new Map<string, WorkflowNodeId>();
  for (const node of workflowNodes(fragment)) {
    if (ids.has(node.id)) throw new Error("The selection contains duplicate node ids.");
    ids.set(node.id, crypto.randomUUID() as WorkflowNodeId);
  }
  if (ids.size === 0 && !fragment.layout?.notes?.length) {
    throw new Error("Copy at least one node or note.");
  }
  const edges = [
    ...document.edges,
    ...fragment.edges.map((edge) => {
      const source = ids.get(edge.source);
      const target = ids.get(edge.target);
      if (source === undefined || target === undefined) {
        throw new Error("A connection is missing a node. Copy both ends and paste again.");
      }
      return { ...edge, id: crypto.randomUUID(), source, target };
    }),
  ];
  const positions = { ...document.layout?.nodes };
  const { document: original } = withLayout(fragment, kinds);
  const names = new Set(workflowNodes(document).map((node) => node.name));
  const shift = (point: WorkflowCanvasPoint) => ({ x: point.x + 2 * GRID, y: point.y + 2 * GRID });
  function add(node: WorkflowTriggerNode): WorkflowTriggerNode {
    const id = ids.get(node.id);
    const point = original.layout?.nodes[node.id];
    if (id === undefined || point === undefined)
      throw new Error("Couldn’t place the pasted nodes.");
    positions[id] = shift(point);
    const name = freeNodeName(node.name, names);
    names.add(name);
    if (node.expressionBindings === undefined) return { ...node, id, name };
    const expressionBindings = Object.fromEntries(
      Object.entries(node.expressionBindings).flatMap(([key, target]) =>
        target === undefined ? [] : [[key, ids.get(target) ?? target] as const],
      ),
    );
    return { ...node, id, name, expressionBindings };
  }
  const trigger = original.trigger === undefined ? document.trigger : add(original.trigger);
  const nodes = [...document.nodes, ...original.nodes.map(add)];
  const notes = (fragment.layout?.notes ?? []).map((note) => ({
    ...note,
    ...shift(note),
    id: crypto.randomUUID(),
  }));
  return {
    ids: [...ids.values(), ...notes.map((note) => note.id)],
    document: {
      ...document,
      ...(trigger === undefined ? {} : { trigger }),
      nodes,
      edges,
      layout: {
        ...document.layout,
        nodes: positions,
        notes: [...(document.layout?.notes ?? []), ...notes],
      },
    },
  };
}
