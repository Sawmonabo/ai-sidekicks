import type { ReactNode } from "react";
import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp/server-status-words.js";
import { toneForServerStatus } from "../status-tone.js";

/** A working service connection can still be unavailable to a provider that must sign in itself. */
export function ServerStatusChip(props: {
  readonly entry: McpServerInventoryEntry;
  readonly providerName: string;
  readonly hasChecked: boolean;
}): ReactNode {
  const { entry, providerName } = props;
  if (entry.proofOfPossessionRequired) {
    return <Chip label={`Not available to ${providerName}`} tone="attention" />;
  }
  if (entry.status === "unknown" && !props.hasChecked && !entry.observedAt && !entry.legs?.length) {
    return entry.enabled === false ? (
      <Chip label="Off for runs" />
    ) : (
      <Nothing kind="not-checked" title="No status yet" />
    );
  }
  return (
    <>
      <Chip
        label={MCP_SERVER_STATUS_WORDS[entry.status]}
        tone={toneForServerStatus(entry.status)}
      />
      {entry.enabled === false && <Chip label="Off for runs" />}
    </>
  );
}
