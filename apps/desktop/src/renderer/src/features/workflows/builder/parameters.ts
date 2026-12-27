import type { McpToolReading } from "@ai-sidekicks/contracts/mcp/server";
import { savedToolLabel, toolLabels } from "#renderer/lib/tool-labels.js";
import {
  isWorkflowConditionMet,
  isWorkflowLiteralParam,
} from "@ai-sidekicks/contracts/workflow/definition/check";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type {
  WorkflowNodeKindSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";

/** A visible field as shown in both the inspector and the node's summary. */
export interface VisibleParameter {
  readonly value: unknown;
  readonly mode: "literal" | "fixed" | "expression";
}

/** The schedule command can save Off. Only cron and every are active modes. */
export function scheduleIsOff(kind: string, params: Record<string, unknown>): boolean {
  return kind === "trigger.schedule" && params["mode"] === "off";
}

/** Populate the inspector, canvas and version labels from the same live library. */
export function workflowChoices(
  kinds: WorkflowNodeKindSpec[],
  definitions: readonly WorkflowDefinitionSummary[] | undefined,
): WorkflowNodeKindSpec[] {
  const option = (row: WorkflowDefinitionSummary) => ({ value: row.id, label: row.name });
  const options = definitions?.map(option);
  const callable = definitions
    ?.filter((row) => row.enabled && row.triggerKind === "trigger.subWorkflow")
    .map(option);
  return kinds.map((kind) => {
    if (!kind.params.some(isWorkflowField)) return kind;
    const params = kind.params.map((field) => {
      if (field.type === "collection" || !isWorkflowField(field)) return field;
      const choices = field.type === "workflow" ? options : callable;
      return choices === undefined ? field : { ...field, options: choices };
    });
    return { ...kind, params };
  });
}

/** These fields keep a definition id while showing the workflow's name. */
export function isWorkflowField(field: WorkflowParamSpec): boolean {
  return field.type === "workflow" || field.type === "subWorkflow";
}

/** Resolve a field against its siblings. The agent picker owns its associated binding. */
export function visibleParameter(
  kind: string,
  field: WorkflowParamSpec,
  params: Record<string, unknown>,
  specs: WorkflowParamSpec[],
): VisibleParameter | undefined {
  if (field.type === "collection") return { value: params[field.id], mode: "literal" };
  if (field.id === "binding" && specs.some((candidate) => candidate.type === "agent"))
    return undefined;
  if (
    field.showWhen !== undefined &&
    !isWorkflowConditionMet({ condition: field.showWhen, params, specs })
  )
    return undefined;
  const value = params[field.id] ?? field.default;
  const mode =
    field.type === "workflow" || isWorkflowLiteralParam(kind, field.id)
      ? "literal"
      : typeof value === "string" && value.startsWith("=")
        ? "expression"
        : "fixed";
  return { value, mode };
}

/** Disambiguate selectable tools together, preserving the last known word for an unlisted tool. */
export function mcpToolLabels(tools: readonly McpToolReading[]): ReadonlyMap<string, string> {
  const labels = new Map(toolLabels(tools.filter((tool) => tool.isListed)));
  for (const tool of tools) {
    if (!tool.isListed) labels.set(tool.toolName, savedToolLabel(tool.toolName, tool.toolWord));
  }
  return labels;
}
