import type { WorkflowNodeId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type { WorkflowItem } from "@ai-sidekicks/contracts/workflow/definition/item";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { WorkflowStepPayloadKind } from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { kindOf } from "../canvas/kinds.js";
import { workflowNodes } from "../canvas/nodes.js";
import { latestStepByNode } from "../runs/page/graph/node-views.js";
import type { BoundDocument, WorkflowIssue } from "./document.js";

/** A complete artifact already open in the inspector. Never fetch a payload to check a field. */
export interface FieldSample {
  readonly step: WorkflowStep;
  readonly which: Exclude<WorkflowStepPayloadKind, "log">;
  readonly items: readonly WorkflowItem[];
}

/** Compare literal reads to observed keys only. A sample cannot constrain a future run. */
export function fieldIssues(
  { document, fields }: BoundDocument,
  kinds: readonly WorkflowNodeKindSpec[],
  overlay:
    | { readonly run: WorkflowRunReadResponse; readonly dirty: ReadonlySet<WorkflowNodeId> }
    | undefined,
  loaded: FieldSample | undefined,
): WorkflowIssue[] {
  if (fields.size === 0 || (overlay === undefined && document.pinData === undefined)) return [];
  const nodes = new Map(workflowNodes(document).map((node) => [node.id, node]));
  const steps = latestStepByNode(overlay?.run.steps ?? []);
  const incoming = Map.groupBy(
    document.edges.filter((edge) => parseWorkflowHandle(edge.targetHandle).type === "main"),
    (edge) => edge.target,
  );
  const outputs = new Map<WorkflowNodeId, Items[]>();
  const samples = new Map<Items, Branch>();
  const checks: { id: WorkflowNodeId; branch: Branch; message: string }[] = [];

  function output(id: WorkflowNodeId, index: number): Items | undefined {
    if (!nodes.has(id)) return undefined;
    const pin =
      document.pinData && Object.hasOwn(document.pinData, id) ? document.pinData[id] : undefined;
    if (pin !== undefined) return index === 0 ? pin : undefined;
    if (overlay?.dirty.has(id)) return undefined;
    const step = steps.get(id);
    if (step?.status !== "succeeded" && step?.status !== "skipped") return undefined;
    const items = payload(step, "output", loaded);
    if (items === undefined) return undefined;
    // The step stores one flat payload. Keep named reads (first output) and wired ports distinct.
    let ports = outputs.get(id);
    if (ports === undefined) {
      let offset = 0;
      ports = step.outputItemCounts.map((count) => {
        const start = offset;
        offset += count;
        return start === 0 && offset === items.length ? items : items.slice(start, offset);
      });
      if (offset !== items.length) return undefined;
      outputs.set(id, ports);
    }
    return ports[index];
  }

  function input(id: WorkflowNodeId): Items | undefined {
    const step = steps.get(id);
    const feeds = incoming.get(id) ?? [];
    if (feeds.length === 0) {
      if (
        step === undefined ||
        overlay?.dirty.has(id) ||
        step.source.some((source) => source !== null)
      )
        return undefined;
      return payload(step, "input", loaded);
    }
    // A changed parameter can invalidate this node's output without invalidating its input.
    // Never reuse that input across a changed feed, a pin or a later execution of the source.
    let recorded =
      step !== undefined && step.source.filter((source) => source !== null).length === feeds.length;
    for (const edge of feeds) {
      const port = parseWorkflowHandle(edge.sourceHandle);
      const slot = parseWorkflowHandle(edge.targetHandle);
      if (
        !port.isTypeKnown ||
        !slot.isTypeKnown ||
        port.type !== "main" ||
        port.mode !== "outputs" ||
        slot.mode !== "inputs"
      )
        return undefined;
      const from = step?.source[slot.index];
      if (
        from?.nodeId !== edge.source ||
        from.outputIndex !== port.index ||
        from.executionIndex !== steps.get(edge.source)?.executionIndex ||
        document.pinData?.[edge.source] !== undefined ||
        overlay?.dirty.has(edge.source)
      )
        recorded = false;
    }
    if (recorded && step !== undefined) {
      const items = payload(step, "input", loaded);
      if (items !== undefined) return items;
    }
    const [edge] = feeds;
    return feeds.length === 1 && edge !== undefined
      ? output(edge.source, parseWorkflowHandle(edge.sourceHandle).index)
      : undefined;
  }

  for (const [id, reads] of fields) {
    const owner = nodes.get(id);
    if (owner === undefined || owner.disabled) continue;
    const spec = kindOf(kinds, owner);
    const local = reads.some((read) => read.sourceId === undefined) ? input(id) : undefined;
    const reported = new Set<string>();
    for (const { param, sourceId, path } of reads) {
      const items = sourceId === undefined ? local : output(sourceId, 0);
      if (!items?.length) continue;
      const label = spec?.params.find((field) => field.id === param)?.label ?? param;
      const source = sourceId === undefined ? undefined : nodes.get(sourceId);
      const sample =
        source === undefined ? "the sample input" : `the sample output of ${source.name}`;
      const field = path
        .map((key) => (key === "" || key.includes(".") ? JSON.stringify(key) : key))
        .join(".");
      const message = `${label} · ${field} is missing from ${sample}.`;
      if (reported.has(message)) continue;
      reported.add(message);
      let branch = samples.get(items);
      if (branch === undefined) {
        branch = new Branch();
        samples.set(items, branch);
      }
      for (const key of path) branch = branch.child(key);
      checks.push({ id, branch, message });
    }
  }
  for (const [items, root] of samples) for (const item of items) root.observe(item.json);
  return checks.flatMap(({ id, branch, message }) =>
    branch.missing() ? [{ nodeIds: [id], message }] : [],
  );
}

type Items = readonly WorkflowItem[];

function payload(
  step: WorkflowStep,
  which: FieldSample["which"],
  loaded: FieldSample | undefined,
): Items | undefined {
  const ref = which === "input" ? step.inputRef : step.outputRef;
  if (ref.kind === "inline") return ref.items;
  return loaded?.step === step && loaded.which === which && loaded.items.length === ref.itemCount
    ? loaded.items
    : undefined;
}

/** Index just the requested paths once per sample. Arrays contribute all observed object keys. */
class Branch {
  readonly #children = new Map<string, Branch>();
  #seen = false;
  #object = false;
  readonly #parent: Branch | undefined;

  constructor(parent?: Branch) {
    this.#parent = parent;
  }

  child(key: string): Branch {
    let branch = this.#children.get(key);
    if (branch === undefined) {
      branch = new Branch(this);
      this.#children.set(key, branch);
    }
    return branch;
  }

  observe(value: unknown): void {
    this.#seen = true;
    if (this.#children.size === 0 || value === null || typeof value !== "object") return;
    if (Array.isArray(value)) {
      for (const item of value) this.observe(item);
      return;
    }
    this.#object = true;
    for (const [key, member] of Object.entries(value)) this.#children.get(key)?.observe(member);
  }

  missing(): boolean {
    if (this.#seen || this.#parent === undefined) return false;
    return this.#parent.#object || this.#parent.missing();
  }
}
