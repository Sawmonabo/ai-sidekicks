import {
  checkWorkflowGraph,
  checkWorkflowNodeParams,
  deriveWorkflowHandles,
} from "@ai-sidekicks/contracts/workflow/definition/check";
import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import {
  WORKFLOW_DOCUMENT_SCHEMA_VERSION,
  type WorkflowDraftDocument,
  type WorkflowNodeId,
  type WorkflowTriggerNode,
  type WorkflowCanvasPoint,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type {
  WorkflowDefinitionFinding,
  WorkflowGraphCheckInput,
} from "@ai-sidekicks/contracts/workflow/definition/refusals";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { kindOf } from "../canvas/kinds.js";
import { layoutCanvas } from "../canvas/node-box.js";
import { codeWords } from "#renderer/lib/code-words.js";

/** The trigger and ordinary nodes in drawing order. */
export function workflowNodes(document: WorkflowDraftDocument): readonly WorkflowTriggerNode[] {
  return document.trigger === undefined ? document.nodes : [document.trigger, ...document.nodes];
}

/** Keep layout positions the author supplied and lay out unplaced nodes in graph order. */
export function withLayout(
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
): WorkflowDraftDocument {
  const nodes = document.layout?.nodes;
  if (nodes !== undefined && workflowNodes(document).every(({ id }) => Object.hasOwn(nodes, id)))
    return document;
  const graph = graphInput(document, kinds);
  const layout = layoutCanvas(document, kinds, Object.entries(graph.nodeHandles));
  return {
    ...document,
    layout: { ...layout, ...document.layout, nodes: { ...layout.nodes, ...nodes } },
  };
}

/** A new canvas before a trigger has been selected. */
export function blankWorkflow(): WorkflowDraftDocument {
  return {
    schemaVersion: WORKFLOW_DOCUMENT_SCHEMA_VERSION,
    name: "Untitled workflow",
    nodes: [],
    edges: [],
    layout: { nodes: {} },
  };
}

/** Replace one trigger or step in its original position. */
export function replaceNode(
  document: WorkflowDraftDocument,
  node: WorkflowTriggerNode,
): WorkflowDraftDocument {
  return node.id === document.trigger?.id
    ? { ...document, trigger: node }
    : { ...document, nodes: document.nodes.map((item) => (item.id === node.id ? node : item)) };
}

/** Removing nodes also removes their incident edges, positions and pins. */
export function removeSelection(
  document: WorkflowDraftDocument,
  ids: ReadonlySet<string>,
  edges: ReadonlySet<string>,
): WorkflowDraftDocument {
  const { trigger, layout, pinData, ...body } = document;
  return {
    ...body,
    ...(trigger !== undefined && !ids.has(trigger.id) ? { trigger } : {}),
    nodes: body.nodes.filter((node) => !ids.has(node.id)),
    edges: body.edges.filter(
      (edge) => !edges.has(edge.id) && !ids.has(edge.source) && !ids.has(edge.target),
    ),
    ...(pinData === undefined
      ? {}
      : { pinData: Object.fromEntries(Object.entries(pinData).filter(([id]) => !ids.has(id))) }),
    layout: {
      ...layout,
      nodes: Object.fromEntries(Object.entries(layout?.nodes ?? {}).filter(([id]) => !ids.has(id))),
      notes: layout?.notes?.filter((note) => !ids.has(note.id)) ?? [],
    },
  };
}

/** Place a catalog kind with its declared defaults and the first unused name. */
export function placeKind(
  document: WorkflowDraftDocument,
  spec: WorkflowNodeKindSpec,
  point: WorkflowCanvasPoint,
): { document: WorkflowDraftDocument; node: WorkflowTriggerNode } {
  const nodes = workflowNodes(document);
  const name = freeNodeName(spec.displayName, new Set(nodes.map((node) => node.name)));
  const node: WorkflowTriggerNode = {
    id: crypto.randomUUID() as WorkflowNodeId,
    kind: spec.kind,
    kindVersion: spec.version,
    name,
    order: nodes.reduce((index, entry) => Math.max(index, entry.order + 1), 0),
    params: Object.fromEntries(
      spec.params.flatMap((field) =>
        field.type !== "collection" && field.default !== undefined
          ? [[field.id, field.default]]
          : [],
      ),
    ),
  };
  return {
    node,
    document: {
      ...document,
      ...(spec.category === "trigger" ? { trigger: node } : { nodes: [...document.nodes, node] }),
      layout: { ...document.layout, nodes: { ...document.layout?.nodes, [node.id]: point } },
    },
  };
}

/** A node's display name is also an expression's reference to that node. */
export function freeNodeName(name: string, used: ReadonlySet<string>): string {
  let candidate = name;
  let sequence = 2;
  while (used.has(candidate)) {
    candidate = `${name} ${sequence}`;
    sequence += 1;
  }
  return candidate;
}

/** The same declared handles serve the canvas and both graph checks. */
export function graphInput(
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
): WorkflowGraphCheckInput {
  const { trigger, nodes, edges } = document;
  const nodeHandles: WorkflowGraphCheckInput["nodeHandles"] = Object.fromEntries(
    workflowNodes(document).flatMap((node) => {
      const spec = kindOf(kinds, node);
      return spec === undefined ? [] : [[node.id, deriveWorkflowHandles(spec, node)] as const];
    }),
  );
  return { ...(trigger === undefined ? {} : { trigger }), nodes, edges, nodeHandles };
}

/** An attached tool has a step of its own only if a main path leads to it from the trigger. */
export function isToolOnly(graph: WorkflowGraphCheckInput, id: WorkflowNodeId): boolean {
  const handles = graph.nodeHandles[id];
  if (!handles?.outputs.some((output) => output.type === "tool")) return false;
  if (handles.inputs.length === 0) return true;
  const attached = graph.edges.some(
    (edge) =>
      edge.source === id &&
      handles.outputs.some((output) => output.type === "tool" && output.id === edge.sourceHandle),
  );
  if (!attached) return false;
  const incoming = Map.groupBy(graph.edges, (edge) => edge.target);
  const ancestors = new Set([id]);
  for (const node of ancestors) {
    if (node === graph.trigger?.id) return false;
    for (const edge of incoming.get(node) ?? []) {
      if (
        parseWorkflowHandle(edge.sourceHandle).type === "main" &&
        parseWorkflowHandle(edge.targetHandle).type === "main"
      )
        ancestors.add(edge.source);
    }
  }
  return true;
}

/** The refusal with its node names in place of wire ids. */
export function findingWords(
  finding: WorkflowDefinitionFinding,
  document: WorkflowDraftDocument,
): string {
  const names = workflowNodes(document)
    .filter((node) => finding.nodeIds.includes(node.id))
    .map((node) => node.name);
  const issue =
    "detail" in finding
      ? finding.detail
      : finding.rule === "nameTaken"
        ? "Another workflow already has this name."
        : finding.rule === "triggerMissing"
          ? "Pick a trigger"
          : codeWords(finding.rule);
  return [...names, issue].join(" · ");
}

/** Validate the graph and the values on every known node with the shared checks. */
export function validationIssues(
  input: WorkflowGraphCheckInput,
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
  catalog: readonly CallbackToolEntry[] | undefined,
): string[] {
  const messages = checkWorkflowGraph(input).map((finding) => findingWords(finding, document));
  if (document.name.trim() === "") messages.unshift("Give the workflow a name.");
  for (const node of workflowNodes(document)) {
    const spec = kindOf(kinds, node);
    if (spec === undefined) {
      messages.push(`${node.name} · This node is unavailable.`);
      continue;
    }
    const issues = checkWorkflowNodeParams({ params: node.params, specs: spec.params });
    for (const issue of issues) {
      messages.push(`${node.name} · ${issue.path.join(".")} ${issue.message}`);
    }
    if (catalog === undefined) continue;
    for (const field of spec.params) {
      if (field.type !== "callbackTool" || issues.some((issue) => issue.path[0] === field.id))
        continue;
      const name = node.params[field.id];
      if (typeof name === "string" && !catalog.some((tool) => tool.name === name))
        messages.push(`${node.name} · Choose an available app tool.`);
    }
  }
  return messages;
}

/** Version comparisons omit layout, pins and tags, which save independently. */
export function unsavedWords(
  document: WorkflowDraftDocument,
  base: WorkflowDraftDocument,
  version: number | undefined,
): string | undefined {
  const before = new Map(workflowNodes(base).map((node) => [node.id, node]));
  let count = 0;
  for (const node of workflowNodes(document)) {
    const prior = before.get(node.id);
    if (prior !== node && JSON.stringify(node) !== JSON.stringify(prior)) count += 1;
    before.delete(node.id);
  }
  count += before.size;
  if (
    count === 0 &&
    document.name === base.name &&
    document.description === base.description &&
    JSON.stringify(document.edges) === JSON.stringify(base.edges)
  )
    return undefined;
  const nodes = `${count} ${count === 1 ? "node" : "nodes"}`;
  return version === undefined
    ? `Unsaved changes · never saved, ${nodes} to save.`
    : `Unsaved changes · ${nodes} ${count === 1 ? "differs" : "differ"} from version ${version}.`;
}

/** A changed computation invalidates its consumers, including loop peers reached by a back edge. */
export function dirtyNodes(
  base: WorkflowDraftDocument,
  document: WorkflowDraftDocument,
): WorkflowNodeId[] {
  const prior = new Map(workflowNodes(base).map((node) => [node.id, node]));
  const dirty = new Set<WorkflowNodeId>();
  const downstream = new Map<WorkflowNodeId, WorkflowNodeId[]>();
  const markAfter = new Set<WorkflowNodeId>();
  for (const node of workflowNodes(document)) {
    const before = prior.get(node.id);
    if (
      before !== node &&
      (before === undefined ||
        JSON.stringify(computation(before)) !== JSON.stringify(computation(node)))
    )
      dirty.add(node.id);
    const pin = document.pinData?.[node.id];
    if (pin !== base.pinData?.[node.id]) {
      if (pin === undefined) dirty.add(node.id);
      else markAfter.add(node.id);
    }
  }
  const previousEdges = new Map(base.edges.map((edge) => [edge.id, edge]));
  for (const edge of document.edges) {
    const previous = previousEdges.get(edge.id);
    if (previous !== edge && JSON.stringify(previous) !== JSON.stringify(edge)) {
      dirty.add(edge.target);
      if (previous !== undefined) dirty.add(previous.target);
    }
    previousEdges.delete(edge.id);
    const next = downstream.get(edge.source) ?? [];
    next.push(edge.target);
    downstream.set(edge.source, next);
    if (markAfter.has(edge.source)) dirty.add(edge.target);
  }
  for (const edge of previousEdges.values()) dirty.add(edge.target);
  for (const id of dirty) for (const target of downstream.get(id) ?? []) dirty.add(target);
  return workflowNodes(document)
    .filter((node) => dirty.has(node.id) && document.pinData?.[node.id] === undefined)
    .map((node) => node.id);
}

function computation({
  name: _name,
  notes: _notes,
  ...node
}: WorkflowTriggerNode): Omit<WorkflowTriggerNode, "name" | "notes"> {
  return node;
}
