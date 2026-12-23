import type { McpServerBindingRef } from "@ai-sidekicks/contracts/mcp/server";

/** Where a server applies. A plugin server names its plugin instead. */
export const MCP_SCOPE_WORDS: Readonly<
  Record<Exclude<McpServerBindingRef["scope"], "plugin">, string>
> = {
  user: "All projects",
  project: "This project · in the repo",
  local: "This project · not in the repo",
  connector: "Connector",
  managed: "Organization",
};
