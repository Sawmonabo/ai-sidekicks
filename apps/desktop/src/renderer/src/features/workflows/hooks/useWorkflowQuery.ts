import { useContext } from "react";
import { WorkflowServiceReadyContext } from "../service-ready.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";

/** A view's current answer and a way to ask again after a refusal. */
export interface WorkflowQuery<T> {
  readonly state: PushDrivenReadState<T>;
  readonly retry: () => void;
}

/** Keep a keyed workflow read current on window focus and service reconnect. */
export function useWorkflowQuery<T>(
  bridge: PlatformBridge,
  key: string | undefined,
  read: (signal: AbortSignal) => Promise<T>,
  { shouldRetryFailedReads = false }: { readonly shouldRetryFailedReads?: boolean } = {},
): WorkflowQuery<T> {
  const clock = useClock();
  const activeKey = useContext(WorkflowServiceReadyContext) ? key : undefined;
  const held = useWindowTriggeredRead(bridge.transportReconnect, bridge, activeKey, () =>
    activeKey === undefined
      ? undefined
      : new PushDrivenRead({
          origin: "workflows",
          clock,
          read,
          shouldRetryFailedReads,
          subscribe: () => () => undefined,
        }),
  );
  return {
    state: held.state,
    retry: () => {
      held.read?.refresh("user-request");
    },
  };
}
