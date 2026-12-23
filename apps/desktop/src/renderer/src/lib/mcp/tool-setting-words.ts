import type {
  McpApprovalMode,
  McpToolOverrideFacet,
  McpToolReading,
} from "@ai-sidekicks/contracts/mcp/server";
import type { IdempotencyClass } from "@ai-sidekicks/contracts/provider/driver/tools";

/** One tool setting with its effective value, source and any overridden server value. */
export type McpToolSetting = McpToolReading[McpToolOverrideFacet];

/** Where a tool setting came from. */
export type McpToolSettingSource = McpToolSetting["source"];

/** The on-screen words for each approval mode, under `Ask before running`. */
export const APPROVAL_MODE_WORDS: Readonly<Record<McpApprovalMode, string>> = {
  auto: "Decided from the tool's own description",
  prompt: "Always asks",
  writes: "Asks before a tool that writes",
  approve: "Pre-approved, never asks",
};

/** The on-screen words for each interrupted-call class, under `If a call is interrupted`. */
export const IDEMPOTENCY_CLASS_WORDS: Readonly<Record<IdempotencyClass, string>> = {
  idempotent: "Safe to run again",
  compensable: "Can be undone",
  manualReconcileOnly: "Leave it to a person",
};

/** How the source reads on the page where an override is set. */
export const TOOL_SETTING_SOURCE_WORDS: Readonly<Record<McpToolSettingSource, string>> = {
  server: "The server's own",
  override: "Set here",
};
