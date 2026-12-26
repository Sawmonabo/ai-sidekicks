import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { Clock } from "#renderer/lib/clock.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { listedAccounts } from "#renderer/store/provider-accounts/fold.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import {
  useProviderAccountRead,
  type ProviderAccountReadHold,
} from "../../provider-accounts/hooks/useProviderAccountRead.js";

/** Read account labels only when a connector or policy needs to name its owner. */
export function useMcpAccounts(
  bridge: PlatformBridge,
  clock: Clock,
  servers: readonly McpServerInventoryEntry[],
): {
  readonly providerSections: readonly ProviderSection[];
  readonly accounts: readonly ListedProviderAccount[];
  readonly accountRead: ProviderAccountReadHold;
} {
  const providerSections = useProviderSections();
  const needsNames = servers.some(
    (entry) =>
      entry.scope === "connector" ||
      entry.keptOutBy.some(
        ({ providerAccountId, origin }) =>
          providerAccountId || (origin && "managedLayer" in origin && origin.providerAccountId),
      ) ||
      entry.disabledIn?.some((origin) => "managedLayer" in origin && origin.providerAccountId),
  );
  const accountRead = useProviderAccountRead(bridge, clock, needsNames);
  const accounts =
    accountRead.state.kind === "loaded"
      ? listedAccounts(accountRead.state.value.accounts, providerSections)
      : [];
  return { providerSections, accounts, accountRead };
}
