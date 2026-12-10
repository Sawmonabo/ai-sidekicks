// The words the page draws for a managed layer, a policy no file on the computer holds, that keeps
// a server out. The wire's layer word never reaches the screen.

import type { McpManagedLayerKind } from "@ai-sidekicks/contracts/mcp/server";

/** Each managed layer as the selected server's detail line names it, after `Kept out by`. */
export const MCP_MANAGED_LAYER_WORDS: Readonly<Record<McpManagedLayerKind, string>> = {
  deviceManagement: "managed profile",
  organizationCloud: "organization policy",
  userPolicy: "user policy",
};
