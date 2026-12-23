import { refusedActWords } from "#renderer/lib/code-words.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import {
  accountIdentity,
  listedAccount,
  type ListedProviderAccount,
} from "#renderer/lib/provider-accounts/listing.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { createDriverCatalogRead } from "../catalog.js";
import { createProviderAccountRead } from "../../provider-accounts/reading.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";

/** One account and model reading shared by the bindings and the resolved Try it reply. */
export interface BindingCatalog {
  readonly sections: readonly ProviderSection[];
  readonly catalog: DriverCatalogReading | undefined;
  readonly accounts: readonly ListedProviderAccount[] | undefined;
  readonly accountError: string | undefined;
  readonly modelError: string | undefined;
  readonly retryAccounts: () => void;
  readonly retryModels: () => void;
}

/** Read through the same model and account sources as a new conversation. */
export function useBindingCatalog(enabled = true): BindingCatalog {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const sections = useProviderSections();
  const accounts = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    enabled ? "accounts" : undefined,
    () => (enabled ? createProviderAccountRead(bridge, clock) : undefined),
  );
  const registry = accounts.state.kind === "loaded" ? accounts.state.value : undefined;
  const key = registry === undefined ? accounts.state.kind : accountIdentity(registry);
  const listing = useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () =>
    accounts.state.kind === "not-loaded" ? undefined : createDriverCatalogRead(bridge, clock),
  );
  return {
    sections,
    accounts: registry?.accounts.flatMap(
      (account) => listedAccount(account, providerSectionOf(sections, account.provider)) ?? [],
    ),
    catalog: listing.state.kind === "loaded" ? listing.state.value : undefined,
    modelError:
      listing.state.kind === "failed"
        ? refusedActWords("load models", listing.state.refusal)
        : undefined,
    accountError:
      accounts.state.kind === "failed"
        ? refusedActWords("load accounts", accounts.state.refusal)
        : undefined,
    retryAccounts: () => accounts.read?.refresh("user-request"),
    retryModels: () => listing.read?.refresh("user-request"),
  };
}
