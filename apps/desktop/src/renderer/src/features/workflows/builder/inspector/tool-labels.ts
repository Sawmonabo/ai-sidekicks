import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { McpToolReading } from "@ai-sidekicks/contracts/mcp/server";
import { callbackToolLabel } from "#renderer/lib/callback-tool-label.js";

/** Keep the catalog word and identify ambiguous choices by their original names. */
export function toolLabels(
  tools: readonly (CallbackToolEntry | McpToolReading)[],
): ReadonlyMap<string, string> {
  const groups = Map.groupBy(tools, (tool) =>
    "toolName" in tool ? (tool.toolWord ?? "Tool") : callbackToolLabel(tool.name, tool.label),
  );
  const labels = new Map<string, string>();
  for (const [label, group] of groups) {
    for (const tool of group) {
      const name = "toolName" in tool ? tool.toolName : tool.name;
      const needsName = group.length > 1 || ("toolName" in tool && tool.toolWord === undefined);
      labels.set(name, needsName ? `${label} · ${name}` : label);
    }
  }
  return labels;
}
