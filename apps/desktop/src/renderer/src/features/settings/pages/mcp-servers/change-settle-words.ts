// When a change made on the MCP servers page takes effect, in the one line the page settles it
// with for each grade the background service answered. The grade itself never reaches the screen.

import type { McpApplicationGrade } from "@ai-sidekicks/contracts/mcp/server";

/** When the service applied the change. */
export function settleLineFor(grade: McpApplicationGrade): string {
  switch (grade) {
    case "liveReconcile":
      return "Applied to running sessions";
    case "userConfigWrite":
    case "nextRun":
      return "Applies to new sessions";
    case "daemonEnforced":
      return "In force now";
  }
}
