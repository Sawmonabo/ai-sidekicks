import type { ProviderAccountDiscoverResponse } from "@ai-sidekicks/contracts/provider/account/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type AlwaysOpenWindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Only the Providers page checks the terminal. Changes to spend or the default need no scan. */
export function useTerminalSignIn(
  provider: ProviderId,
  accounts: readonly ListedProviderAccount[],
): AlwaysOpenWindowTriggeredReadHold<ProviderAccountDiscoverResponse> {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const identities = accounts
    .map((account) =>
      structuralKey([
        account.accountId,
        String(account.credentialGeneration),
        account.observedAccountEmail ?? "",
        account.observedAccountOrgId ?? "",
        account.observedAuthMode ?? "",
      ]),
    )
    .sort();
  return useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    structuralKey([provider, ...identities]),
    () =>
      new PushDrivenRead<ProviderAccountDiscoverResponse>({
        clock,
        origin: "terminal-sign-in",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "provider.account.discover", { provider }, { signal }),
          ),
        subscribe: () => () => undefined,
      }),
  );
}
