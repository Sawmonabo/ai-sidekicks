import type { McpServerBindingRef } from "@ai-sidekicks/contracts/mcp/server";

/** Where a server applies when the provider gives no more specific label. */
export const MCP_SCOPE_WORDS: Readonly<Record<McpServerBindingRef["scope"], string>> = {
  user: "All projects",
  project: "This project · in the repo",
  local: "This project · not in the repo",
  connector: "Connector",
  plugin: "Plugin",
  managed: "Organization",
};

/** Plugin names are for display. The binding can include a private provider identifier. */
export function pluginScopeWords(label: string | undefined): string {
  return label ? `From plugin ${label}` : MCP_SCOPE_WORDS.plugin;
}
