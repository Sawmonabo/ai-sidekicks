import type { WorkflowKindListResponse } from "@ai-sidekicks/contracts/workflow/kind";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { useWorkflowQuery } from "./useWorkflowQuery.js";

/** The service's available node kinds, including their handles, options and capabilities. */
export function useKindList(bridge: PlatformBridge): {
  readonly state: PushDrivenReadState<WorkflowKindListResponse>;
  readonly retry: (() => void) | undefined;
} {
  const { state, retry } = useWorkflowQuery(
    bridge,
    "workflow.kind.list",
    async (signal) =>
      unwrapDaemonReply(await callDaemon(bridge, "workflow.kind.list", {}, { signal })),
    { shouldRetryFailedReads: true },
  );
  return {
    state,
    retry: state.kind === "failed" && state.retryStanding === "spent" ? retry : undefined,
  };
}
