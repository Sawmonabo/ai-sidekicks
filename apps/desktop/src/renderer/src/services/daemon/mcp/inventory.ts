// The inventory shared by server settings and tool choices: one reply, three refresh signals, and the
// timed retries of a read that failed or named a provider or a project root it could not read.
//
// One unified read across both providers and every scope, as the daemon already decided that
// `(claude, user, filesystem)` and `(codex, project, …, filesystem)` are two rows. It refreshes
// on live status (the subscription passed in), window focus (installed beside the read by the
// component that owns its lifetime) and reconnect (the console's transport signal). There is no
// timer: the live-status subscription is the update channel; the retries' waits are bounded and
// stop once a reply names no failed part or they are spent.

import type { Clock } from "#renderer/lib/clock.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { McpServerSignInCompletedPayload } from "@ai-sidekicks/contracts/mcp/governance";
import type { McpServerListResponse } from "@ai-sidekicks/contracts/mcp/server";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Names this read in a refusal, so a failure says which read failed. */
const MCP_INVENTORY_READ_ORIGIN = "mcp-servers";

/**
 * Asks the daemon for the unified inventory. The signal aborts when a newer read supersedes this
 * one or the read is disposed.
 */
export type ListMcpInventory = (signal: AbortSignal) => Promise<McpInventory>;

/** Opens the daemon's live-status subscription; the callback fires when a status changed. */
export type SubscribeMcpInventoryChanges = (
  onChange: () => void,
  onSignIn?: (completion: McpServerSignInCompletedPayload) => void,
  onPaused?: (paused: boolean) => void,
) => Unsubscribe;

/** How many sources could not contribute to this server list, independent of successes. */
export function missingSourceCount(inventory: McpInventory): number {
  return (
    inventory.failedProviders.length +
    inventory.failedRoots.length +
    inventory.failedAccounts.length +
    inventory.failedConfigFiles.length
  );
}

/**
 * Build the inventory read, constructed by whoever owns its lifetime (the page's mount
 * effect, never a render body) and disposed with that owner.
 */
export function createMcpInventoryRead(options: {
  readonly listInventory: ListMcpInventory;
  readonly subscribeInventoryChanges: SubscribeMcpInventoryChanges;
  readonly clock: Clock;
}): PushDrivenRead<McpInventory> {
  const { listInventory, subscribeInventoryChanges, clock } = options;
  return new PushDrivenRead<McpInventory>({
    clock,
    origin: MCP_INVENTORY_READ_ORIGIN,
    // `refresh` is not sent: it means "re-probe now", an act somebody must ask for, and sending
    // it on every focus would spend a probe per window switch.
    read: listInventory,
    subscribe: subscribeInventoryChanges,
    shouldRetryFailedReads: true,
    // A reply naming a failed provider or root is drawn and still read again by itself.
    isPartlyFailed: (inventory) =>
      missingSourceCount(inventory) > 0 ||
      inventory.servers.some((entry) => entry.bindingStoreUnavailable === true),
  });
}

type McpInventory = {
  readonly [Key in keyof McpServerListResponse]: Readonly<McpServerListResponse[Key]>;
};
