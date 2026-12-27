import {
  checkWorkflowGraph,
  checkWorkflowNodeParams,
  deriveWorkflowHandles,
  hasSameWorkflowExecution,
  workflowExpressionBindings,
} from "@ai-sidekicks/contracts/workflow/definition/check";
import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import {
  WORKFLOW_DOCUMENT_SCHEMA_VERSION,
  type WorkflowContentHash,
  type WorkflowDocument,
  type WorkflowDraftDocument,
  type WorkflowEdge,
  type WorkflowExpressionField,
  type WorkflowNodeId,
  type WorkflowTriggerNode,
  type WorkflowCanvasPoint,
  type WorkflowVersionId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type {
  WorkflowDefinitionFinding,
  WorkflowGraphCheckInput,
} from "@ai-sidekicks/contracts/workflow/definition/refusals";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import { latestStepByNode } from "../runs/page/graph/node-views.js";
import { workflowNodes } from "../canvas/nodes.js";
import { kindOf } from "../canvas/kinds.js";
import { layoutCanvas } from "../canvas/node-box.js";
import { codeWords } from "#renderer/lib/code-words.js";

/** Keep node ids until display so each marked node can open its own inspector. */
export interface WorkflowIssue {
  readonly nodeIds: readonly WorkflowNodeId[];
  readonly message: string;
}

/** Only document data reaches the draft store. Parsed paths stay with their revision. */
export interface BoundDocument {
  readonly document: WorkflowDraftDocument;
  readonly fields: ReadonlyMap<WorkflowNodeId, readonly WorkflowExpressionField[]>;
}

/** Bind imported expressions and lay out unplaced nodes, preserving authored positions. */
export function withLayout(
  source: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
): BoundDocument {
  const bound = bindReferences(source);
  const { document } = bound;
  const nodes = document.layout?.nodes;
  if (nodes !== undefined && workflowNodes(document).every(({ id }) => Object.hasOwn(nodes, id)))
    return bound;
  const graph = graphInput(document, kinds);
  const layout = layoutCanvas(document, kinds, Object.entries(graph.nodeHandles));
  return {
    ...bound,
    document: {
      ...document,
      layout: { ...layout, ...document.layout, nodes: { ...layout.nodes, ...nodes } },
    },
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
  return document.trigger?.id === node.id
    ? { ...document, trigger: node }
    : { ...document, nodes: document.nodes.map((item) => (item.id === node.id ? node : item)) };
}

/** Removing nodes also removes their incident edges, positions and pins. */
export function removeSelection(
  document: WorkflowDraftDocument,
  ids: ReadonlySet<string>,
  edges: ReadonlySet<string>,
): WorkflowDraftDocument {
  const remaining = document.edges.filter(
    (edge) => !edges.has(edge.id) && !ids.has(edge.source) && !ids.has(edge.target),
  );
  if (ids.size === 0) return { ...document, edges: remaining };
  const { trigger, layout, pinData, ...body } = document;
  return {
    ...body,
    ...(trigger !== undefined && !ids.has(trigger.id) ? { trigger } : {}),
    nodes: body.nodes.filter((node) => !ids.has(node.id)),
    edges: remaining,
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
  const params: Record<string, unknown> = Object.fromEntries(
    spec.params.flatMap((field) =>
      field.type !== "collection" && field.default !== undefined ? [[field.id, field.default]] : [],
    ),
  );
  // A fresh optional choice starts on General. A deleted sidekick leaves no choice at all.
  if (spec.params.some((field) => field.type === "agent" && !field.required))
    params["binding"] ??= {};
  const node: WorkflowTriggerNode = {
    id: crypto.randomUUID() as WorkflowNodeId,
    kind: spec.kind,
    kindVersion: spec.version,
    name,
    order: nodes.reduce((index, entry) => Math.max(index, entry.order + 1), 0),
    params,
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

/** New references must identify a single node by its label. */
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

const ISSUE_WORDS: Partial<Record<WorkflowDefinitionFinding["rule"], string>> = {
  nameTaken: "Another workflow already has this name.",
  triggerMissing: "Pick a trigger.",
  emptyDocument: "Add a step after the trigger.",
  orphan: "Connect this node to the workflow.",
  cycle: "This connection would create a cycle.",
  nodeNameDuplicate: "Give each node a different name.",
  edgeIntoTrigger: "A trigger can’t have incoming connections.",
  edgeOutOfTerminal: "A terminal node can’t have outgoing connections.",
  edgeDuplicate: "These ports are already connected.",
  handleTypeUnknown: "A connected port is unavailable.",
  handleTypeMismatch: "Connect matching ports. A sidekick used as a tool needs its own node.",
  toolEdgeWithoutToolInput: "Connect this tool to a tool input.",
  inputConnectionsExceeded: "This input has no room for another connection.",
  paramMissing: "Fill in the required fields.",
  paramInvalid: "Check the parameter values.",
  expressionUnknownNode: "An expression refers to an unknown node.",
  repositoryRequired: "Choose a repository on the trigger for this node.",
};

/** Use the same reason for a drag refusal, a draft check and a refused save. */
export function findingIssue(finding: WorkflowDefinitionFinding): WorkflowIssue {
  return {
    nodeIds: finding.nodeIds,
    message:
      "detail" in finding ? finding.detail : (ISSUE_WORDS[finding.rule] ?? codeWords(finding.rule)),
  };
}

/** Validate the graph and the values on every known node with the shared checks. */
export function validationIssues(
  input: WorkflowGraphCheckInput,
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
  catalog: readonly CallbackToolEntry[] | undefined,
): WorkflowIssue[] {
  const messages = checkWorkflowGraph(input).map(findingIssue);
  if (document.name.trim() === "")
    messages.unshift({ nodeIds: [], message: "Give the workflow a name." });
  for (const node of workflowNodes(document)) {
    const spec = kindOf(kinds, node);
    const nodeIds = [node.id];
    if (spec === undefined) {
      messages.push({ nodeIds, message: "This node is unavailable." });
      continue;
    }
    const issues = checkWorkflowNodeParams({
      kind: node.kind,
      params: node.params,
      specs: spec.params,
    });
    for (const issue of issues) {
      const [first, ...rest] = issue.path;
      const field = spec.params.find((param) => param.id === first);
      const path = [field?.label ?? first, ...rest].join(".");
      messages.push({
        nodeIds,
        message:
          path === "" || path === node.name ? issue.message : [path, issue.message].join(" · "),
      });
    }
    if (catalog === undefined) continue;
    for (const field of spec.params) {
      if (field.type !== "callbackTool" || issues.some((issue) => issue.path[0] === field.id))
        continue;
      const name = node.params[field.id];
      if (typeof name === "string" && !catalog.some((tool) => tool.name === name))
        messages.push({ nodeIds, message: "Choose an available app tool." });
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

/** Compare each displayed output to the version and pin that actually produced it. */
export function dirtyNodes(
  document: WorkflowDraftDocument,
  run: WorkflowRunReadResponse,
  versions: ReadonlyMap<WorkflowVersionId, WorkflowDocument>,
  pins: ReadonlyMap<string, WorkflowContentHash>,
): ReadonlySet<WorkflowNodeId> {
  const latest = latestStepByNode(run.steps);
  const nodes = workflowNodes(document);
  const disabled = new Set(nodes.filter((node) => node.disabled).map((node) => node.id));
  const downstream = Map.groupBy(document.edges, (edge) => edge.source);
  const dirty = new Set<WorkflowNodeId>();
  for (const [id, base] of versions) {
    const prior = new Map(workflowNodes(base).map((node) => [node.id, node]));
    const changed = new Set<WorkflowNodeId>();
    for (const node of nodes) {
      const before = prior.get(node.id);
      if (before !== node && (before === undefined || !hasSameWorkflowExecution(before, node)))
        changed.add(node.id);
    }
    const previousEdges = new Map(base.edges.map((edge) => [edge.id, edge]));
    for (const edge of document.edges) {
      const previous = previousEdges.get(edge.id);
      if (!sameConnection(previous, edge)) {
        changed.add(edge.target);
        if (previous !== undefined) changed.add(previous.target);
      }
      previousEdges.delete(edge.id);
    }
    for (const edge of previousEdges.values()) changed.add(edge.target);
    // A tool may have no step. Follow its callers before filtering to this version's steps.
    for (const node of changed) {
      if (!disabled.has(node) || prior.get(node)?.disabled !== true) {
        for (const edge of downstream.get(node) ?? [])
          if (parseWorkflowHandle(edge.sourceHandle).type === "tool") changed.add(edge.target);
      }
      if ((latest.get(node)?.reusedVersionId ?? run.workflowVersionId) === id) dirty.add(node);
    }
  }
  for (const { id } of nodes) {
    const previous = latest.get(id)?.pinHash;
    if (previous !== pins.get(id)) {
      if (!pins.has(id)) dirty.add(id);
      else for (const edge of downstream.get(id) ?? []) dirty.add(edge.target);
    }
  }
  for (const id of dirty) {
    for (const edge of downstream.get(id) ?? [])
      if (parseWorkflowHandle(edge.sourceHandle).type !== "tool") dirty.add(edge.target);
  }
  return new Set(nodes.filter(({ id }) => dirty.has(id) && !pins.has(id)).map(({ id }) => id));
}

/** A reconnected edge retains its id but no longer carries the original run's data. */
export function sameConnection(before: WorkflowEdge | undefined, after: WorkflowEdge): boolean {
  return (
    before !== undefined &&
    before.source === after.source &&
    before.sourceHandle === after.sourceHandle &&
    before.target === after.target &&
    before.targetHandle === after.targetHandle
  );
}

/** Bind changed parameters and any unresolved label that a new or renamed step can now supply. */
export function bindReferences(
  document: WorkflowDraftDocument,
  previous?: BoundDocument,
): BoundDocument {
  if (
    previous !== undefined &&
    document.nodes === previous.document.nodes &&
    document.trigger === previous.document.trigger
  )
    return { document, fields: previous.fields };
  const owners = workflowNodes(document);
  const prior = new Map(
    previous === undefined
      ? []
      : workflowNodes(previous.document).map((node) => [node.id, node] as const),
  );
  const newLabel = owners.some(({ id, name }) => prior.get(id)?.name !== name);
  const changed = newLabel
    ? owners
    : owners.filter(({ id, params, kind }) => {
        const before = prior.get(id);
        return before?.params !== params || before.kind !== kind;
      });
  const references = changed.length === 0 ? [] : workflowExpressionBindings(changed, owners);
  const edits = new Map(changed.map((node, index) => [node.id, references[index]] as const));
  const fields = new Map<WorkflowNodeId, readonly WorkflowExpressionField[]>();
  const bound = owners.map((node) => {
    const entry = edits.get(node.id);
    const reads = entry === undefined ? previous?.fields.get(node.id) : entry.fields;
    if (reads?.length) fields.set(node.id, reads);
    return entry === undefined ? node : withBindings(node, entry.bindings);
  });
  if (bound.every((owner, index) => owner === owners[index])) return { document, fields };
  const [trigger, ...nodes] = bound;
  return {
    fields,
    document:
      document.trigger === undefined || trigger === undefined
        ? { ...document, nodes: bound }
        : { ...document, trigger, nodes },
  };
}

function withBindings(
  node: WorkflowTriggerNode,
  bindings: WorkflowTriggerNode["expressionBindings"],
): WorkflowTriggerNode {
  if (JSON.stringify(node.expressionBindings) === JSON.stringify(bindings)) return node;
  if (bindings !== undefined) return { ...node, expressionBindings: bindings };
  const { expressionBindings: _removed, ...rest } = node;
  return rest;
}
