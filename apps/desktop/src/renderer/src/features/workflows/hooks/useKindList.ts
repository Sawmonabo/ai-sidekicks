import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowQuery } from "./useWorkflowQuery.js";

/** The service's available node kinds, including their handles, options and capabilities. */
export function useKindList(bridge: PlatformBridge, enabled = true) {
  const { state, retry } = useWorkflowQuery(
    bridge,
    enabled ? "workflow.kind.list" : undefined,
    async (signal) =>
      unwrapDaemonReply(await callDaemon(bridge, "workflow.kind.list", {}, { signal })),
    { shouldRetryFailedReads: true },
  );
  return {
    state,
    retry: state.kind === "failed" && state.retryStanding === "spent" ? retry : undefined,
  };
}
