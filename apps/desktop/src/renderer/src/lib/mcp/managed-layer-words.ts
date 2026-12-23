import type { McpManagedLayerKind } from "@ai-sidekicks/contracts/mcp/server";

/** Each managed layer as the selected server's detail line names it, after `Kept out by`. */
export const MCP_MANAGED_LAYER_WORDS: Readonly<Record<McpManagedLayerKind, string>> = {
  deviceManagement: "managed profile",
  administratorFile: "organization policy",
  organizationCloud: "organization policy",
};
