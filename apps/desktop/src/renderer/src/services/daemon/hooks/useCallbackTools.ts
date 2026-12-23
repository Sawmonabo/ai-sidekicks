import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { Clock } from "#renderer/lib/clock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

/** The callback catalog as read for an editor and its retry after a failed read. */
export interface CallbackToolReading {
  readonly state: PushDrivenReadState<readonly CallbackToolEntry[]>;
  readonly retry: () => void;
}

/** The service fixes its callback catalog at startup. Read it again when the link returns. */
export function useCallbackTools(
  bridge: PlatformBridge,
  clock: Clock,
  enabled = true,
): CallbackToolReading {
  const key = enabled ? "agent.callbackTool.list" : undefined;
  const { read, state } = useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () =>
    key === undefined
      ? undefined
      : new PushDrivenRead<readonly CallbackToolEntry[]>({
          clock,
          origin: key,
          read: async (signal) =>
            unwrapDaemonReply(await callDaemon(bridge, key, {}, { signal })).tools,
          subscribe: () => () => undefined,
          shouldRetryFailedReads: true,
        }),
  );
  return { state, retry: () => read?.refresh("user-request") };
}
