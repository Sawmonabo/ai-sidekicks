import type { WorkflowKindListResponse } from "@ai-sidekicks/contracts/workflow/kind";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowQuery, type WorkflowQuery } from "./useWorkflowQuery.js";

/** The service's available node kinds, including their handles, options and capabilities. */
export function useKindList(bridge: PlatformBridge): WorkflowQuery<WorkflowKindListResponse> {
  return useWorkflowQuery(bridge, "workflow.kind.list", async (signal) =>
    unwrapDaemonReply(await callDaemon(bridge, "workflow.kind.list", {}, { signal })),
  );
}
