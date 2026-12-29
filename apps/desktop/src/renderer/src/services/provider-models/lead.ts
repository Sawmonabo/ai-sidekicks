import type {
  ProviderLeadReadRequest,
  ProviderLeadReadResponse,
} from "@ai-sidekicks/contracts/provider/driver/methods";

import type { Clock } from "#renderer/lib/clock.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Read a lead's active or starting choices and the selected model's limits. */
export function createLeadRead(
  bridge: PlatformBridge,
  clock: Clock,
  request: ProviderLeadReadRequest,
  immediateInitialSubscribe = false,
): PushDrivenRead<ProviderLeadReadResponse> {
  return new PushDrivenRead({
    clock,
    immediateInitialSubscribe,
    origin: "provider-lead",
    shouldRetryFailedReads: true,
    read: async (signal) =>
      unwrapDaemonReply(await callDaemon(bridge, "provider.lead.read", request, { signal })),
    // The lead binding and account supply the triggers. This answer has no stream of its own.
    subscribe: () => () => undefined,
  });
}
