import type { WorkflowWebhookListenerReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { WORKFLOW_DEFINITION_NOT_FOUND_CODE } from "@ai-sidekicks/contracts/workflow/run/failures";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { useClock } from "../../platform/hooks/useClock.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

/** Settings reads just the bind. The inspector also follows one workflow on its existing feed. */
export function useWorkflowListener(
  revision: number,
  inspector?: Inspector,
): {
  readonly missing: boolean;
  readonly listener: WorkflowWebhookListenerReadResponse | undefined;
  readonly refusal: ExtendedRefusal | undefined;
  readonly retry: (() => void) | undefined;
} {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    inspector?.feed ?? bridge,
    JSON.stringify([revision, inspector?.definitionId]),
    () =>
      new PushDrivenRead<WorkflowWebhookListenerReadResponse | undefined>({
        origin: "workflow-listener",
        clock,
        shouldRetryFailedReads: true,
        read: async (signal) => {
          const request = inspector ? { definitionId: inspector.definitionId } : {};
          const reply = await callDaemon(bridge, "workflow.webhookListener.read", request, {
            signal,
          });
          if (
            inspector &&
            reply.status === "refused" &&
            reply.refusal.code === WORKFLOW_DEFINITION_NOT_FOUND_CODE
          ) {
            return undefined;
          }
          const result = unwrapDaemonReply(reply);
          if (result.activity?.definitionId !== inspector?.definitionId) {
            throw new Error("The webhook status belongs to a different workflow.");
          }
          return result;
        },
        subscribe: (refresh) =>
          inspector?.feed.onWebhookSignal(inspector.definitionId, refresh) ?? (() => undefined),
      }),
  );
  return {
    missing: state.kind === "loaded" && state.value === undefined,
    listener: state.kind === "loaded" ? state.value : undefined,
    refusal: state.kind === "failed" ? state.refusal : undefined,
    retry:
      state.kind === "failed" && state.retryStanding === "spent"
        ? () => read.refresh("user-request")
        : undefined,
  };
}

interface Inspector {
  readonly feed: {
    readonly onWebhookSignal: (id: WorkflowDefinitionId, listener: () => void) => Unsubscribe;
  };
  readonly definitionId: WorkflowDefinitionId;
}
