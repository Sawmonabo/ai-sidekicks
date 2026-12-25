import type { WorkflowWebhookListenerReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

/** Both Settings and the inspector use the service's bind result. A port edit retires the old one. */
export function useWorkflowListener(revision = 0) {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    String(revision),
    () =>
      new PushDrivenRead<WorkflowWebhookListenerReadResponse>({
        origin: "workflow-listener",
        clock,
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "workflow.webhookListener.read", {}, { signal }),
          ),
        subscribe: () => () => undefined,
      }),
  );
  return {
    listener: state.kind === "loaded" ? state.value : undefined,
    refusal: state.kind === "failed" ? state.refusal : undefined,
    retry:
      state.kind === "failed" && state.retryStanding === "spent"
        ? () => read.refresh("user-request")
        : undefined,
  };
}
