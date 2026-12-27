import { type DaemonReply, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type AlwaysOpenWindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Recheck the terminal's installations or the browser's app links on focus and reconnect. */
export function usePluginList<Value>(
  key: string,
  request: (signal: AbortSignal, forceRefetch: boolean) => Promise<DaemonReply<Value>>,
  isPartlyFailed?: (value: Value) => boolean,
): AlwaysOpenWindowTriggeredReadHold<Value> {
  const bridge = usePlatformBridge();
  const clock = useClock();
  return useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () => {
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
