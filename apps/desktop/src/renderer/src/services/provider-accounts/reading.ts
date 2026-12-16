import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";

import type { Clock } from "#renderer/lib/clock.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { PROVIDER_ACCOUNT_NOTICE_STREAM } from "#shared/daemon/streams.js";
import { callDaemon, unwrapDaemonReply } from "../daemon/reply.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";

/** Current accounts and readiness, refreshed on each registry change and after a gap in its feed. */
export function createProviderAccountRead(
  bridge: PlatformBridge,
  clock: Clock,
): PushDrivenRead<ProviderAccountListResponse> {
  return new PushDrivenRead({
    clock,
    origin: "provider-accounts",
    shouldRetryFailedReads: true,
    read: async (signal) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.account.list", {}, { signal })),
    // A stream opened again after it ended reads again, since a rename in the gap went unheard.
    subscribe: (onChange) =>
      openReopeningSubscription({
        signal: bridge.transportReconnect,
        subject: PROVIDER_ACCOUNT_NOTICE_STREAM,
        clock,
        open: (deliver, onEnded) =>
          bridge.daemon.subscribe(PROVIDER_ACCOUNT_NOTICE_STREAM, {}, deliver, onEnded),
        onFrame: onChange,
        onReopened: onChange,
      }),
  });
}
