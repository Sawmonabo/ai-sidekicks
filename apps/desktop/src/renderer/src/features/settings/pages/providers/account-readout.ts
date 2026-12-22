import type {
  ProviderAccountUsageWindow,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";

import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ProviderAccountDeliveries } from "#renderer/services/provider-accounts/deliveries.js";

/** The snapshot and subscription shared by the account list and quota rows in one window. */
export interface ProviderAccountReadout {
  readonly accounts: readonly ListedProviderAccount[];
  readonly readiness: readonly ProviderReadiness[];
  readonly usageWindows: readonly ProviderAccountUsageWindow[];
  readonly signIns: Pick<ProviderAccountDeliveries["signIns"], "subscribe">;
}
