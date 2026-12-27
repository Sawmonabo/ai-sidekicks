import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { McpToolReading } from "@ai-sidekicks/contracts/mcp/server";
import type {
  ToolActivityPayload,
  ToolCallBackgroundedPayload,
} from "@ai-sidekicks/contracts/event/declared-variants";
import type { AppToolFamily } from "@ai-sidekicks/contracts/provider/tool-call";

/** The facts a folded group keeps when it releases the call itself. */
export interface ToolLabel {
  readonly word: string;
  readonly server: string | undefined;
  readonly family: AppToolFamily | undefined;
}

/** Use only the driver's verified display fields, never the protocol id or an action's subject. */
export function toolLabelOf(
  opening: ToolActivityPayload,
  result?: ToolActivityPayload,
  handoff?: ToolCallBackgroundedPayload,
  fallback = "Tool",
): ToolLabel {
  const family =
    result?.action?.appToolFamily ??
    handoff?.action?.appToolFamily ??
    opening.action?.appToolFamily;
  return {
    word: result?.toolWord ?? handoff?.toolWord ?? opening.toolWord ?? fallback,
    server:
      family === undefined
        ? (result?.mcpServerLabel ?? handoff?.mcpServerLabel ?? opening.mcpServerLabel)
        : undefined,
    family,
  };
}

/** The tool word and its separate server label as spoken, drawn and copied. */
export function toolDisplayName({ word, server }: ToolLabel): string {
  return server === undefined ? word : `${word} · ${server}`;
}

/** A saved selection may outlive its catalog entry. Keep its literal ID for inspection. */
export function savedToolLabel(name: string, word?: string): string {
  const label = word ?? "Tool";
  return label === name ? label : `${label} · ${name}`;
}

/** Keep the catalog word and identify ambiguous choices by their original names. */
export function toolLabels(
  tools: readonly (CallbackToolEntry | McpToolReading)[],
): ReadonlyMap<string, string> {
  const groups = Map.groupBy(
    tools,
    (tool) => ("toolName" in tool ? tool.toolWord : tool.label) ?? "Tool",
  );
  const labels = new Map<string, string>();
  for (const [label, group] of groups) {
    for (const tool of group) {
      const name = "toolName" in tool ? tool.toolName : tool.name;
      const word = "toolName" in tool ? tool.toolWord : tool.label;
      labels.set(
        name,
        group.length > 1 || word === undefined ? savedToolLabel(name, label) : label,
      );
    }
  }
  return labels;
}
