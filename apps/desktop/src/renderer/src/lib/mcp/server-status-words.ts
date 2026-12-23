import type { McpServerStatus } from "@ai-sidekicks/contracts/mcp/server";

/** The on-screen word for each server status, total over the contract's status set. */
export const MCP_SERVER_STATUS_WORDS: Readonly<Record<McpServerStatus, string>> = {
  connected: "Connected",
  starting: "Starting",
  needsAuth: "Needs sign-in",
  failed: "Failed",
  unknown: "Status unavailable",
};

/** A status or tool refresh can start configured programs outside a running session. */
export const MCP_PROBE_NOTICE = "Includes disabled servers · May run local commands";

/** An ordinary retry can recover the list without completing a requested check. */
export const MCP_PROBE_FAILURE = "Couldn't check all connections";
