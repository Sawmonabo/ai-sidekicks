import type {
  AgentDefinitionListEntry,
  AgentListedProviderBinding,
} from "@ai-sidekicks/contracts/agent/definition";
import type {
  WorkflowDraftDocument,
  WorkflowNodeId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowLeafParamSpec,
  WorkflowNodeKindSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { kindOf } from "../canvas/kinds.js";
import { definitionLoadError } from "#renderer/store/agents/definitions.js";
import type { WorkflowIssue } from "./document.js";

/** Resolve the selected provider against this agent alone, including a team member's own setup. */
export function agentChoice(
  agents: ReadonlyMap<string, AgentDefinitionListEntry> | undefined,
  field: WorkflowLeafParamSpec,
  params: Params,
): {
  selected: AgentDefinitionListEntry | undefined;
  binding: Params;
  general: boolean;
  providerName: string | undefined;
  saved: AgentListedProviderBinding | undefined;
  loadError: AgentDefinitionListEntry["loadErrors"][number] | undefined;
  issue: string | undefined;
} {
  const value = params[field.id];
  const selected = typeof value === "string" ? agents?.get(value) : undefined;
  const binding = (params["binding"] ?? {}) as Params;
  const general = field.required !== true && value === undefined && params["binding"] !== undefined;
  const defaults = selected?.bindings.default;
  const provider = binding["providerName"] ?? defaults?.providerName;
  const providerName = typeof provider === "string" ? provider : undefined;
  const loadError =
    selected === undefined ? undefined : definitionLoadError(selected, providerName);
  const saved =
    providerName === undefined || loadError !== undefined
      ? undefined
      : defaults?.providerName === providerName
        ? defaults
        : selected?.bindings.overrides.find((row) => row.providerName === providerName);
  const issue =
    loadError?.reason ??
    (selected === undefined && !general
      ? "Choose a sidekick."
      : providerName === undefined
        ? "Choose a provider."
        : selected !== undefined && saved === undefined && !binding["modelId"]
          ? "Choose a model for this provider."
          : undefined);
  return { selected, binding, general, providerName, saved, issue, loadError };
}

/** Clear missing choices only in the editor. The stored version stays intact until Save. */
export function clearMissingAgents(
  document: WorkflowDraftDocument,
  kinds: WorkflowNodeKindSpec[],
  agents: ReadonlyMap<string, AgentDefinitionListEntry>,
): { document: WorkflowDraftDocument; issues: WorkflowIssue[] } {
  const issues: WorkflowIssue[] = [];
  function prune(
    params: Params,
    fields: WorkflowParamSpec[],
    nodeId: WorkflowNodeId,
    prefix = "",
  ): Params {
    let result = params;
    for (const field of fields) {
      const value = params[field.id];
      if (field.type === "agent") {
        const { selected, issue } = agentChoice(agents, field, params);
        if (issue !== undefined) issues.push({ nodeIds: [nodeId], message: prefix + issue });
        if (typeof value === "string" && selected === undefined) {
          result = { ...result };
          delete result[field.id];
          delete result["binding"];
        }
      }
      if (field.type !== "collection" || value === undefined) continue;
      if (Array.isArray(value)) {
        const rows = value as Params[];
        const changed = rows.map((row, index) =>
          prune(row, field.fields, nodeId, `${prefix}${field.label} ${index + 1} · `),
        );
        if (changed.some((entry, index) => entry !== rows[index]))
          result = { ...result, [field.id]: changed };
      } else if (value !== null && typeof value === "object") {
        const next = prune(value as Params, field.fields, nodeId, prefix);
        if (next !== value) result = { ...result, [field.id]: next };
      }
    }
    return result;
  }
  const nodes = document.nodes.map((node) => {
    const spec = kindOf(kinds, node);
    if (spec === undefined || spec.category !== "agent") return node;
    const params = prune(node.params, spec.params, node.id);
    return params === node.params ? node : { ...node, params };
  });
  return {
    document: nodes.every((node, index) => node === document.nodes[index])
      ? document
      : { ...document, nodes },
    issues,
  };
}

type Params = Record<string, unknown>;
