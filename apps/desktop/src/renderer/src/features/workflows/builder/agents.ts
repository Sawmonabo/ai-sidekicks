import type { WorkflowDraftDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowNodeKindSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { kindOf } from "../canvas/kinds.js";

/** Clear missing choices only in the editor. The stored version stays intact until Save. */
export function clearMissingAgents(
  document: WorkflowDraftDocument,
  kinds: WorkflowNodeKindSpec[],
  names: ReadonlyMap<string, string>,
): WorkflowDraftDocument {
  function prune(params: Params, fields: WorkflowParamSpec[]): Params {
    let result = params;
    for (const field of fields) {
      const value = params[field.id];
      if (field.type === "agent" && typeof value === "string" && !names.has(value)) {
        result = { ...result };
        delete result[field.id];
        delete result["binding"];
      }
      if (field.type !== "collection" || value === undefined) continue;
      if (Array.isArray(value)) {
        const rows = value as Params[];
        const changed = rows.map((row) => prune(row, field.fields));
        if (changed.some((entry, index) => entry !== rows[index]))
          result = { ...result, [field.id]: changed };
      } else if (value !== null && typeof value === "object") {
        const next = prune(value as Params, field.fields);
        if (next !== value) result = { ...result, [field.id]: next };
      }
    }
    return result;
  }
  const nodes = document.nodes.map((node) => {
    const spec = kindOf(kinds, node);
    if (spec === undefined || spec.category !== "agent") return node;
    const params = prune(node.params, spec.params);
    return params === node.params ? node : { ...node, params };
  });
  return nodes.every((node, index) => node === document.nodes[index])
    ? document
    : { ...document, nodes };
}

type Params = Record<string, unknown>;
