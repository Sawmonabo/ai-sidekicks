// The workflow checks on the page: `crates/sidekicks-contracts`' graph, connection and parameter
// checks and the condition a param's `showWhen` and a kind's sandbox are read by, compiled to
// WebAssembly and instantiated once from a module compiled elsewhere and handed over, since the
// page that runs them may compile nothing itself. The daemon runs the same Rust on a save, so the
// builder refuses what the save would. Arguments cross as one JSON text and findings come back as
// one, each node's handles carried in the arguments as data. A trap leaves the instance's memory in
// no known state, so a new instance is started from the kept module before the trap is thrown on.

import type {
  WorkflowContentHash,
  WorkflowDraftDocument,
  WorkflowLayout,
  WorkflowNode,
  WorkflowTriggerNode,
} from "../../generated/workflow/definition/document.js";
import type { WorkflowPinnedItem } from "../../generated/workflow/definition/item.js";
import type {
  WorkflowConnectionCheckInput,
  WorkflowDefinitionFinding,
  WorkflowGraphCheckInput,
  WorkflowNodeHandles,
} from "../../generated/workflow/definition/refusals.js";
import type {
  WorkflowConditionCheckInput,
  WorkflowNodeParamsCheckInput,
  WorkflowParamIssue,
} from "../../generated/workflow/definition/params.js";
import type { WorkflowNodeKindSpec } from "../../generated/workflow/kind.js";
// The glue `wasm-bindgen` writes beside the module in `dist/`, the same file from `src/` and
// `dist/`.
import * as workflowCheckModule from "../../../dist/workflow-check.js";

const listeners = new Set<() => void>();
let isProvided = false;

/**
 * Instantiates `module`, the compiled `workflow-check.wasm`, and tells every subscriber; a module
 * in hand is kept over a later one. Throws when the module does not start, leaving the checks
 * waiting for another.
 */
export function provideWorkflowCheckModule(module: WebAssembly.Module): void {
  if (isProvided) {
    return;
  }
  workflowCheckModule.initSync({ module });
  isProvided = true;
  for (const listener of [...listeners]) {
    listener();
  }
}

/** Whether the checks hold their module, so they answer. */
export function isWorkflowCheckModuleProvided(): boolean {
  return isProvided;
}

/** Bind literal node readers to ids in owner order. A node without references returns null. */
export function workflowExpressionBindings(
  owners: readonly Pick<WorkflowNode, "kind" | "params" | "expressionBindings">[],
  nodes: readonly Pick<WorkflowNode, "name" | "id">[],
): (NonNullable<WorkflowNode["expressionBindings"]> | null)[] {
  const input = [
    owners.map(({ kind, params, expressionBindings }) => [kind, params, expressionBindings]),
    nodes.map(({ name, id }) => [name, id]),
  ];
  return JSON.parse(
    callModule(() => workflowCheckModule.workflow_expression_bindings_json(JSON.stringify(input))),
  ) as (NonNullable<WorkflowNode["expressionBindings"]> | null)[];
}

/** Whether two nodes have the same settings for reusing a step's data in a partial run. */
export function hasSameWorkflowExecution(
  before: WorkflowTriggerNode,
  after: WorkflowTriggerNode,
): boolean {
  return callModule(() =>
    workflowCheckModule.same_workflow_execution_json(JSON.stringify([before, after])),
  );
}

/** The content hash the engine records when a step outputs these pinned items. */
export function workflowPinHash(items: readonly WorkflowPinnedItem[]): WorkflowContentHash {
  return callModule(() => workflowCheckModule.workflow_pin_hash_json(JSON.stringify(items)));
}

/** Calls `listener` once the module arrives; the returned function stops it. */
export function subscribeToWorkflowCheckModule(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/**
 * A workflow node's box in canvas units. The heights and padding use the same scale as the
 * service when it places a document without a saved layout.
 */
export function deriveWorkflowNodeBox(
  kindLabel: string,
  countWidth: number,
  handleCount: number,
  hasExtraLine: boolean,
): { readonly width: number; readonly height: number } {
  const size = callModule(() =>
    workflowCheckModule.workflow_node_box(kindLabel, countWidth, handleCount, hasExtraLine),
  );
  const [width, height] = size;
  if (width === undefined || height === undefined) {
    throw new Error("The workflow layout did not return a node size.");
  }
  return { width, height };
}

/**
 * The left-to-right layout of a document, whether or not it has a saved layout. Only a node's
 * id and kind enter the drawing. Throws if the module is unavailable or layout fails.
 */
export function layoutWorkflow(
  document: Pick<WorkflowDraftDocument, "trigger" | "nodes" | "edges">,
  countWidth?: number,
  kindLabels?: Readonly<Record<string, string>>,
  handleCounts?: Readonly<Record<string, number>>,
): WorkflowLayout {
  const nodes =
    document.trigger === undefined ? document.nodes : [document.trigger, ...document.nodes];
  const input = {
    nodes: nodes.map(({ id, kind }) => [id, kind]),
    edges: document.edges,
    kindLabels,
    handleCounts,
  };
  return JSON.parse(
    callModule(() => workflowCheckModule.layout_workflow_json(JSON.stringify(input), countWidth)),
  ) as WorkflowLayout;
}

/** The ports of a configured node, with the same branch counts and error output as a run. */
export function deriveWorkflowHandles(
  kind: WorkflowNodeKindSpec,
  node: Pick<WorkflowNode, "params" | "onError">,
): WorkflowNodeHandles {
  return JSON.parse(
    callModule(() =>
      workflowCheckModule.workflow_handles_json(JSON.stringify([kind, node.params, node.onError])),
    ),
  ) as WorkflowNodeHandles;
}

/**
 * The graph check's findings for a document, empty when its graph is accepted. Throws before the
 * module arrives, and when the module traps, after starting it again for the next call.
 */
export function checkWorkflowGraph(input: WorkflowGraphCheckInput): WorkflowDefinitionFinding[] {
  return JSON.parse(
    callModule(() => workflowCheckModule.check_workflow_graph_json(JSON.stringify(input))),
  ) as WorkflowDefinitionFinding[];
}

/**
 * The findings one connection adds to a document, empty when it is accepted. Throws as
 * `checkWorkflowGraph` does.
 */
export function checkWorkflowConnection(
  input: WorkflowConnectionCheckInput,
): WorkflowDefinitionFinding[] {
  return JSON.parse(
    callModule(() => workflowCheckModule.check_workflow_connection_json(JSON.stringify(input))),
  ) as WorkflowDefinitionFinding[];
}

/** Whether this field keeps literal text even when it looks like an expression. */
export function isWorkflowLiteralParam(kind: string, id: string): boolean {
  return callModule(() => workflowCheckModule.is_literal_param(kind, id));
}

/**
 * Each parameter value a node's kind refuses, empty when every value is accepted. Throws as
 * `checkWorkflowGraph` does.
 */
export function checkWorkflowNodeParams(input: WorkflowNodeParamsCheckInput): WorkflowParamIssue[] {
  return JSON.parse(
    callModule(() => workflowCheckModule.check_workflow_node_params_json(JSON.stringify(input))),
  ) as WorkflowParamIssue[];
}

/**
 * Whether each param the condition names holds one of its listed values, a param's default
 * standing in for a value left out. Throws as `checkWorkflowGraph` does.
 */
export function isWorkflowConditionMet(input: WorkflowConditionCheckInput): boolean {
  return callModule(() =>
    workflowCheckModule.is_workflow_condition_met_json(JSON.stringify(input)),
  );
}

/**
 * `call` on the running instance. Throws before the module arrives; on a trap, starts a new
 * instance from the kept module, synchronously, and throws the trap on.
 */
function callModule<Result>(call: () => Result): Result {
  if (!isProvided) {
    throw new Error("The workflow checks' module has not arrived");
  }
  try {
    return call();
  } catch (error: unknown) {
    if (error instanceof WebAssembly.RuntimeError) {
      workflowCheckModule.__wbg_reset_state();
    }
    throw error;
  }
}
