import type { AgentProviderBinding } from "@ai-sidekicks/contracts/agent/definition";
import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { Clock } from "#renderer/lib/clock.js";
import { accountIdentity, type CatalogAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { createProviderAccountRead } from "../../provider-accounts/reading.js";
import { createDriverCatalogRead } from "../catalog.js";

/** Read the models again when a login changes, without restarting on a quota update or rename. */
export function useDriverCatalog(
  bridge: PlatformBridge,
  clock: Clock,
  scope: CatalogScope = {},
): {
  readonly accounts: WindowTriggeredReadHold<ProviderAccountListResponse>;
  readonly registry: ProviderAccountListResponse | undefined;
  readonly identities: readonly CatalogAccount[] | undefined;
  readonly listing: WindowTriggeredReadHold<DriverCatalogReading>;
} {
  const { enabled = true, sessionId, binding, switchSequence } = scope;
  const accounts = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    enabled ? "accounts" : undefined,
    () => (enabled ? createProviderAccountRead(bridge, clock) : undefined),
  );
  const registry = accounts.state.kind === "loaded" ? accounts.state.value : undefined;
  const identities = registry === undefined ? undefined : accountIdentity(registry, binding);
  const key = JSON.stringify([
    sessionId,
    binding?.providerName,
    binding?.providerAccountId,
    switchSequence,
    identities ?? accounts.state.kind,
  ]);
  // A failed registry read still allows the service to resolve the catalog's own accounts.
  const listing = useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () =>
    accounts.state.kind === "not-loaded"
      ? undefined
      : createDriverCatalogRead(bridge, clock, sessionId),
  );
  return { accounts, registry, identities, listing };
}

interface CatalogScope {
  readonly enabled?: boolean;
  readonly sessionId?: SessionId;
  readonly binding?: AgentProviderBinding | undefined;
  readonly switchSequence?: number | undefined;
}
