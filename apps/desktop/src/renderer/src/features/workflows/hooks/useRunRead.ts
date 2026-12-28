import type { CardAccess } from "#renderer/services/daemon/answers/reading.js";
import { useCardReading } from "#renderer/services/daemon/answers/hooks/useCardReading.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useEffect } from "react";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { createRunRead, type RunReadSources } from "../reading.js";
import type { WorkflowQuery } from "./useWorkflowQuery.js";

/** Keep one read until the view changes run or closes. A progress row refreshes on its
 * session sequence while the run page follows its own feed. */
export function useRunRead(
  sources: RunReadSources & { readonly answerFrame?: WindowStore | undefined },
  workflowRunId: WorkflowRunId | undefined,
  sequence?: number,
): WorkflowQuery<WorkflowRunReadResponse> & { readonly access: CardAccess } {
  const { bridge } = sources;
  const { read } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sources.feed ?? bridge,
    workflowRunId,
    () => (workflowRunId === undefined ? undefined : createRunRead(sources, workflowRunId)),
  );
  const { state, access } = useCardReading(bridge, sources.answerFrame, read);
  useEffect(() => {
    if (sequence !== undefined) read?.refresh("terminal-event");
  }, [read, sequence]);
  return {
    state,
    access,
    retry: () => read?.refresh("user-request"),
  };
}
