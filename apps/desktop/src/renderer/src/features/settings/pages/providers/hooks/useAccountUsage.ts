import type {
  ProviderAccountUsageListRequest,
  ProviderAccountUsageListResponse,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { useEffect, useRef } from "react";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type AlwaysOpenWindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Keep a reading while its accounts stay the same. New observations refresh it in place. */
export function useAccountUsage(
  request: Pick<ProviderAccountUsageListRequest, "scope" | "groupBy">,
  revision: string,
  members: readonly string[] = [],
): AlwaysOpenWindowTriggeredReadHold<ProviderAccountUsageListResponse> {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { scope, groupBy } = request;
  const key = structuralKey([
    ...("provider" in scope ? ["provider", scope.provider] : ["account", scope.accountId]),
    groupBy ?? "",
    ...members,
  ]);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    key,
    () =>
      new PushDrivenRead<ProviderAccountUsageListResponse>({
        clock,
        origin: "provider-account-usage",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "provider.account.usage.list", request, { signal }),
          ),
        subscribe: () => () => undefined,
      }),
  );
  // A new subject already requests its initial read through the window triggers.
  const previous = useRef({ read, revision });
  useEffect(() => {
    if (previous.current.read === read && previous.current.revision !== revision) {
      read.refresh("terminal-event");
    }
    previous.current = { read, revision };
  }, [read, revision]);
  return { read, state };
}
