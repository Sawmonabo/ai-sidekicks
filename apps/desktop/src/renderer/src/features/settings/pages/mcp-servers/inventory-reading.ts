// The inventory read the MCP servers page is built on: one reply, three refresh signals, and the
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
import type {
  McpProviderReadFailure,
  McpRootReadFailure,
  McpServerInventoryEntry,
} from "@ai-sidekicks/contracts/mcp/server";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Names this read in a refusal, so a failure says which read failed. */
export const MCP_INVENTORY_READ_ORIGIN = "mcp-servers";

/**
 * What the inventory read answers with: the servers, each provider whose list failed, and each
 * project root part of whose config a provider could not read.
 */
export interface McpInventory {
  readonly servers: readonly McpServerInventoryEntry[];
  readonly failedProviders: readonly McpProviderReadFailure[];
  readonly failedRoots: readonly McpRootReadFailure[];
}

/** The read the MCP servers page is built on. */
export type McpInventoryRead = PushDrivenRead<McpInventory>;

/**
 * Asks the daemon for the unified inventory. The signal aborts when a newer read supersedes this
 * one or the read is disposed.
 */
export type ListMcpInventory = (signal: AbortSignal) => Promise<McpInventory>;

/** Opens the daemon's live-status subscription; the callback fires when a status changed. */
export type SubscribeMcpInventoryChanges = (onChange: () => void) => Unsubscribe;

/**
 * Build the inventory read, constructed by whoever owns its lifetime (the page's mount
 * effect, never a render body) and disposed with that owner.
 */
export function createMcpInventoryRead(options: {
  readonly listInventory: ListMcpInventory;
  readonly subscribeInventoryChanges: SubscribeMcpInventoryChanges;
  readonly clock: Clock;
}): McpInventoryRead {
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
      inventory.failedProviders.length > 0 || inventory.failedRoots.length > 0,
  });
}
