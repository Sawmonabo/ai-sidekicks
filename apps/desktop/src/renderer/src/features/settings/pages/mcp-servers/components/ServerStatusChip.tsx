import type { ReactNode } from "react";
import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp/server-status-words.js";
import { toneForServerStatus } from "../status-tone.js";

/** A working service connection can still be unavailable to a provider that must sign in itself. */
export function ServerStatusChip(props: {
  readonly entry: McpServerInventoryEntry;
  readonly providerName: string;
}): ReactNode {
  const { entry, providerName } = props;
  return entry.proofOfPossessionRequired ? (
    <Chip label={`Not available to ${providerName}`} tone="attention" />
  ) : (
    <Chip label={MCP_SERVER_STATUS_WORDS[entry.status]} tone={toneForServerStatus(entry.status)} />
  );
}
