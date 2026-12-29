import type {
  ProviderUsageAccount,
  ProviderUsageResetRequest,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { useMemo, useState } from "react";

import type { UsageResetControls } from "#renderer/components/UsageResets/UsageResets.js";
import { useDaemonRead } from "../../daemon/hooks/useDaemonRead.js";
import { callDaemon } from "../../daemon/reply.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { useClockLocale } from "../../platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";

/** Keep the ordinary account feed count-only. Fetch exact credit IDs only while the list is open. */
export function useUsageResets(
  { accountId, credentialGeneration }: ProviderUsageAccount,
  visible = true,
): UsageResetControls {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locale = useClockLocale();
  const [open, setOpen] = useState(false);
  const read = useMemo(
    () =>
      open
        ? (signal: AbortSignal) =>
            callDaemon(
              bridge,
              "provider.account.usageResets.list",
              { accountId, credentialGeneration },
              { signal },
            )
        : undefined,
    [accountId, bridge, credentialGeneration, open],
  );
  const { reply, retry, refresh } = useDaemonRead(read, visible ? 0 : "paused");
  return {
    account: { accountId, credentialGeneration },
    clock,
    locale,
    open,
    setOpen,
    list: reply?.status === "refused" ? null : reply?.value,
    retry,
    refresh,
    redeem: async (request: ProviderUsageResetRequest) => {
      const result = await callDaemon(bridge, "provider.account.usageResets.redeem", request);
      return result.status === "served" ? result.value : null;
    },
  };
}
