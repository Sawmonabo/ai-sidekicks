import type {
  ProviderAccountUsageListRequest,
  ProviderAccountUsageListResponse,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Read committed usage on mount, focus, reconnect or a change in the accounts being shown. */
export function useAccountUsage(
  request: Pick<ProviderAccountUsageListRequest, "scope" | "groupBy">,
  revision: string,
): ProviderAccountUsageListResponse | undefined {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { scope, groupBy } = request;
  const key = structuralKey([
    ...("provider" in scope ? ["provider", scope.provider] : ["account", scope.accountId]),
    groupBy ?? "",
    revision,
  ]);
  const { state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    key,
    () =>
      new PushDrivenRead<ProviderAccountUsageListResponse>({
        clock,
        origin: "provider-account-usage",
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "provider.account.usage.list", request, { signal }),
          ),
        subscribe: () => () => undefined,
      }),
  );
  // A refused or outstanding read leaves the figures absent. Only a settled zero is $0.00.
  return state.kind === "loaded" ? state.value : undefined;
}
