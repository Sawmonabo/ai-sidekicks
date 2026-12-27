import type {
  WorkflowDocument,
  WorkflowEdge,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowGraphCheckInput,
  WorkflowNodeHandles,
} from "@ai-sidekicks/contracts/workflow/definition/refusals";
import type {
  WorkflowVersionReadResponse,
  WorkflowVersionDiffReadResponse,
} from "@ai-sidekicks/contracts/workflow/definition/versions";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { layoutCanvas } from "../../canvas/node-box.js";
import { workflowNodes } from "../../canvas/nodes.js";
import { graphInput } from "../document.js";

/** The union is for drawing only. Restore always takes the original, unmodified source. */
export interface VersionDrawing {
  readonly source: WorkflowVersionReadResponse;
  readonly current: number;
  readonly document: WorkflowDocument;
  readonly graph: WorkflowGraphCheckInput;
  readonly pairs: ReadonlyMap<string, NodePair>;
  readonly added: ReadonlySet<string>;
  readonly removed: ReadonlySet<WorkflowEdge>;
  readonly first: string;
}

/** Draw both ends of a rewire, even when changing a node's settings removed a port. */
export function drawComparison(
  source: WorkflowVersionReadResponse,
  current: { readonly versionNumber: number; readonly document: WorkflowDocument },
  diff: WorkflowVersionDiffReadResponse,
  kinds: readonly WorkflowNodeKindSpec[],
): VersionDrawing {
  const present = current.document;
  const pairs = new Map<string, NodePair>();
  for (const { before, after } of diff.nodesChanged)
    pairs.set(after.id, { before, after, mark: "Changed" });
  for (const after of diff.nodesAdded) pairs.set(after.id, { after, mark: "Added" });
  for (const before of diff.nodesRemoved) pairs.set(before.id, { before, mark: "Removed" });
  for (const node of workflowNodes(present))
    if (!pairs.has(node.id)) pairs.set(node.id, { before: node, after: node });
  const first =
    diff.nodesChanged[0]?.after.id ??
    diff.nodesAdded[0]?.id ??
    diff.nodesRemoved[0]?.id ??
    diff.edgesAdded[0]?.target ??
    diff.edgesRemoved[0]?.target ??
    present.trigger.id;
  const union: WorkflowDocument = {
    name: present.name,
    schemaVersion: present.schemaVersion,
    trigger: present.trigger,
    nodes: [...present.nodes, ...diff.nodesRemoved],
    edges: [...diff.edgesRemoved, ...present.edges],
  };
  const graph = graphInput(union, kinds);
  // A node keeps its id through a kind or branch change. Its new ports alone can hide old edges.
  const previous = graphInput(source.document, kinds);
  for (const { after } of diff.nodesChanged) {
    const now = graph.nodeHandles[after.id];
    const old = previous.nodeHandles[after.id];
    if (old !== undefined)
      graph.nodeHandles[after.id] = now === undefined ? old : pairedHandles(now, old);
  }
  return {
    source,
    current: current.versionNumber,
    pairs,
    first,
    graph,
    document: { ...union, layout: layoutCanvas(union, kinds, Object.entries(graph.nodeHandles)) },
    added: new Set(diff.edgesAdded.map((edge) => edge.id)),
    // An edge with the same id may now join different nodes. Both must remain visible.
    removed: new Set(diff.edgesRemoved),
  };
}

/** A selected node can exist on either side, including a trigger that was replaced. */
interface NodePair {
  readonly before?: WorkflowTriggerNode;
  readonly after?: WorkflowTriggerNode;
  readonly mark?: "Added" | "Removed" | "Changed";
}

function pairedHandles(now: WorkflowNodeHandles, old: WorkflowNodeHandles): WorkflowNodeHandles {
  function union<T extends { id: string }>(after: T[], before: T[]): T[] {
    const kept = new Set(after.map((port) => port.id));
    return [...after, ...before.filter((port) => !kept.has(port.id))];
  }
  return {
    ...now,
    inputs: union(now.inputs, old.inputs),
    outputs: union(now.outputs, old.outputs),
  };
}
