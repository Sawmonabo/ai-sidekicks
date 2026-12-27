import { type DaemonReply, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Recheck the terminal's installations or the browser's app links on focus and reconnect. */
export function usePluginList<Value>(
  key: string,
  request: (signal: AbortSignal, forceRefetch: boolean) => Promise<DaemonReply<Value>>,
  isPartlyFailed?: (value: Value) => boolean,
): WindowTriggeredReadHold<Value> {
  const bridge = usePlatformBridge();
  const clock = useClock();
  // A retained provider label cannot authorize a change. Reopen with a fresh inventory.
  const paused = useDraftProviderFailure() !== undefined;
  return useWindowTriggeredRead(bridge.transportReconnect, bridge, paused ? undefined : key, () => {
    if (paused) return undefined;
    let forceRefetch = false;
    return new PushDrivenRead<Value>({
      clock,
      origin: "plugin-list",
      shouldRetryFailedReads: true,
      ...(isPartlyFailed && { isPartlyFailed }),
      subscribe: () => () => undefined,
      read: async (signal) => {
        const pending = request(signal, forceRefetch);
        forceRefetch = true;
        return unwrapDaemonReply(await pending);
      },
    });
  });
}
