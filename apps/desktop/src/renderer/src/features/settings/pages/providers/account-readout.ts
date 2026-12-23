import type { ProviderWakeHelperState } from "@ai-sidekicks/contracts/provider/account/methods";
import type {
  ProviderAccount,
  ProviderAccountUsageWindow,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";

import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ProviderAccountDeliveries } from "#renderer/services/provider-accounts/deliveries.js";
import type { SecretsPlace } from "./secrets-place.js";

/** The snapshot and subscription shared by the account list and quota rows in one window. */
export interface ProviderAccountReadout {
  readonly accounts: readonly ListedProviderAccount[];
  readonly readiness: readonly ProviderReadiness[];
  readonly usageWindows: readonly ProviderAccountUsageWindow[];
  readonly signIns: Pick<ProviderAccountDeliveries["signIns"], "subscribe">;
}

/** The account list and secret storage details once the first read lands. */
export interface ReadAccountList extends ProviderAccountReadout {
  readonly phase: "read";
  /** `undefined` while the service's status names no place, read or refused. */
  readonly secretsPlace: SecretsPlace | undefined;
  readonly wakeHelper?: ProviderWakeHelperState | undefined;
}

/** The first registry read may still be in flight when the page mounts. */
export type AccountListReading = { readonly phase: "reading" } | ReadAccountList;

/** A pasted token or key stays on its own account even after its login has expired. */
export function hasPastedCredential(account: ProviderAccount): boolean {
  return (
    account.displayLabel !== undefined ||
    account.observedAuthMode === "oauthToken" ||
    account.observedAuthMode === "apiKey"
  );
}
