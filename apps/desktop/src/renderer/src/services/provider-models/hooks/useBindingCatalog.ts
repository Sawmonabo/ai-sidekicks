import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import {
  modelAccountRequirement,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import type { WindowTriggeredReadHold } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { ProviderReadFailure } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ProviderAccountReadHold } from "../../provider-accounts/hooks/useProviderAccountRead.js";
import { listedAccounts } from "#renderer/store/provider-accounts/fold.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { useDriverCatalog } from "./useDriverCatalog.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";

/** One account and model reading shared by the bindings and the resolved Try it reply. */
export interface BindingCatalog {
  readonly sections: readonly ProviderSection[];
  readonly catalog: DriverCatalogReading | undefined;
  readonly accounts: readonly ListedProviderAccount[] | undefined;
  readonly accountError: ProviderAccountReadHold["failure"];
  readonly modelError: { readonly words: string; readonly attempt: Refusal } | undefined;
  /** A manual retry for a failed read or one provider after the automatic attempts. */
  readonly modelRetryFor: (failure?: ProviderReadFailure) => (() => void) | undefined;
}

/** Read through the same model and account sources as a new conversation. */
export function useBindingCatalog(enabled = true): BindingCatalog {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const sections = useProviderSections();
  const { accounts, registry, listing } = useDriverCatalog(bridge, clock, { enabled });
  return {
    sections,
    accounts: registry && listedAccounts(registry.accounts, sections),
    accountError: accounts.failure,
    ...bindingModels(listing),
  };
}

/** Model failures use the same retry schedule for a default payer and a pinned account. */
export function bindingModels({
  state,
  read,
}: WindowTriggeredReadHold<DriverCatalogReading>): Pick<
  BindingCatalog,
  "catalog" | "modelError" | "modelRetryFor"
> {
  const retry =
    state.kind !== "not-loaded" && state.retryStanding === "spent" && read !== undefined
      ? () => read.refresh("user-request")
      : undefined;
  return {
    catalog: state.kind === "loaded" ? state.value : undefined,
    modelError:
      state.kind === "failed"
        ? { words: refusedActWords("load models", state.refusal), attempt: state.refusal }
        : undefined,
    // A login failure follows account changes, even if another provider exhausted its retries.
    modelRetryFor: (failure) =>
      failure !== undefined && modelAccountRequirement(failure) !== undefined ? undefined : retry,
  };
}
