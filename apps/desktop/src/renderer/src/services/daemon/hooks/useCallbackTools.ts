import { useMemo } from "react";
import type {
  AgentCallbackToolListResponse,
  AgentToolContext,
  CallbackToolEntry,
} from "@ai-sidekicks/contracts/callback-tool";
import type { Clock } from "#renderer/lib/clock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

/** The callback catalog as read for an editor and its retry after a failed read. */
export interface CallbackToolReading {
  readonly state: PushDrivenReadState<readonly CallbackToolEntry[]>;
  readonly choices: AgentCallbackToolListResponse["choices"];
  readonly retry: () => void;
}

/** The service fixes its callback catalog at startup. Read it again when the link returns. */
export function useCallbackTools(
  bridge: PlatformBridge,
  clock: Clock,
  enabled = true,
  definition?: AgentToolContext,
): CallbackToolReading {
  const method = "agent.callbackTool.list";
  const key = useMemo(
    () => (enabled ? (definition === undefined ? method : JSON.stringify(definition)) : undefined),
    [definition, enabled],
  );
  const { read, state } = useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () =>
    key === undefined
      ? undefined
      : new PushDrivenRead<AgentCallbackToolListResponse>({
          clock,
          origin: method,
          read: async (signal) =>
            unwrapDaemonReply(
              await callDaemon(bridge, method, definition === undefined ? {} : { definition }, {
                signal,
              }),
            ),
          subscribe: () => () => undefined,
          shouldRetryFailedReads: true,
        }),
  );
  return useMemo<CallbackToolReading>(
    () => ({
      state: state.kind === "loaded" ? { ...state, value: state.value.tools } : state,
      choices: state.kind === "loaded" ? state.value.choices : undefined,
      retry: () => read?.refresh("user-request"),
    }),
    [read, state],
  );
}
