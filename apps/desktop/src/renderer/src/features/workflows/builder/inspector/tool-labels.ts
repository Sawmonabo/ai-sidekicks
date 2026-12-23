import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { McpToolReading } from "@ai-sidekicks/contracts/mcp/server";
import { callbackToolLabel } from "#renderer/lib/callback-tool-label.js";

/** Keep the catalog label, adding the original name only when two choices would look alike. */
export function toolLabels(
  tools: readonly (CallbackToolEntry | McpToolReading)[],
): ReadonlyMap<string, string> {
  const groups = Map.groupBy(tools, (tool) =>
    "toolName" in tool
      ? callbackToolLabel(tool.toolName)
      : callbackToolLabel(tool.name, tool.label),
  );
  const labels = new Map<string, string>();
  for (const [label, group] of groups) {
    for (const tool of group) {
      const name = "toolName" in tool ? tool.toolName : tool.name;
      labels.set(name, group.length === 1 ? label : `${label} · ${name}`);
    }
  }
  return labels;
}
