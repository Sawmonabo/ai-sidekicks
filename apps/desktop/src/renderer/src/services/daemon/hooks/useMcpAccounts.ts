import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { Clock } from "#renderer/lib/clock.js";
import {
  listedAccount,
  type ListedProviderAccount,
} from "#renderer/lib/provider-accounts/listing.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { createProviderAccountRead } from "../../provider-accounts/reading.js";

/** Read account labels only when a connector or policy needs to name its owner. */
export function useMcpAccounts(
  bridge: PlatformBridge,
  clock: Clock,
  servers: readonly McpServerInventoryEntry[],
): {
  readonly providerSections: readonly ProviderSection[];
  readonly accounts: readonly ListedProviderAccount[];
  readonly accountRead: WindowTriggeredReadHold<ProviderAccountListResponse>;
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
  const accountRead = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    needsNames ? "accounts" : undefined,
    () => (needsNames ? createProviderAccountRead(bridge, clock) : undefined),
  );
  const accounts =
    accountRead.state.kind === "loaded"
      ? accountRead.state.value.accounts.flatMap(
          (account) =>
            listedAccount(account, providerSectionOf(providerSections, account.provider)) ?? [],
        )
      : [];
  return { providerSections, accounts, accountRead };
}
