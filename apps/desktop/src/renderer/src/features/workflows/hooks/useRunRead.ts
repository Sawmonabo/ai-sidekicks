import { useEffect } from "react";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { createRunRead, type RunReadSources } from "../reading.js";
import type { WorkflowQuery } from "./useWorkflowQuery.js";

/** Keep one read until the view changes run or closes. A progress row refreshes on its
 * session sequence while the run page follows its own feed. */
export function useRunRead(
  sources: RunReadSources,
  workflowRunId: WorkflowRunId | undefined,
  sequence?: number,
): WorkflowQuery<WorkflowRunReadResponse> {
  const { bridge } = sources;
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sources.feed ?? bridge,
    workflowRunId,
    () => (workflowRunId === undefined ? undefined : createRunRead(sources, workflowRunId)),
  );
  useEffect(() => {
    if (sequence !== undefined) read?.refresh("terminal-event");
  }, [read, sequence]);
  return {
    state,
    retry: () => read?.refresh("user-request"),
  };
}
