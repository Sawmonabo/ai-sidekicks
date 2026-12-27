import { useContext, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type {
  WorkflowNodeExecuteRequest,
  WorkflowRunStartRequest,
} from "@ai-sidekicks/contracts/workflow/run/control";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { HeldStartContext } from "../start/held.js";
import { useWorkflowCall, type WorkflowCall } from "./useWorkflowCall.js";

/** The selected node, execution extent and any stale data seen on the canvas. */
export type PartialExecution = Pick<
  WorkflowNodeExecuteRequest,
  "nodeId" | "scope" | "dirtyNodeIds"
>;

/** One request and form shared by the toolbar and the selected node. */
export interface WorkflowStart extends WorkflowCall<
  StartRequest,
  { workflowRunId: WorkflowRunId }
> {
  readonly panel: "manual" | PartialExecution | undefined;
  readonly setPanel: (panel: "manual" | PartialExecution | undefined) => void;
}

/** Send one start per press, including starts that wait for the service to resume. */
export function useWorkflowStart(
  bridge: PlatformBridge,
  onStarted: (id: WorkflowRunId) => void,
  openExisting = onStarted,
): WorkflowStart {
  const [panel, show] = useState<"manual" | PartialExecution>();
  const followHeldStart = useContext(HeldStartContext);
  const call = useWorkflowCall<StartRequest, { workflowRunId: WorkflowRunId }>(
    ({ definition, execution, projectId, input }: StartRequest) => {
      const request = {
        clientIdempotencyKey: crypto.randomUUID(),
        workflowVersionId: definition.workflowVersionId,
        ...(projectId === undefined ? {} : { projectId }),
        ...(input === undefined ? {} : { input }),
      };
      const reply =
        execution === undefined
          ? callDaemon(bridge, "workflow.run.start", { ...request, mode: "manual" })
          : callDaemon(bridge, "workflow.node.execute", { ...request, ...execution });
      followHeldStart?.(definition.name, reply);
      return reply;
    },
    ({ workflowRunId }) => {
      show(undefined);
      onStarted(workflowRunId);
    },
    // A held start leaves this form. Its answer belongs to the Runs tab instead.
    followHeldStart === undefined ? openExisting : undefined,
  );
  return {
    ...call,
    panel,
    setPanel: (next) => {
      if (call.state.kind === "sending") return;
      if (next !== panel) call.reset();
      show(next);
    },
  };
}

interface StartRequest {
  readonly definition: Pick<WorkflowDefinitionReadResponse, "name" | "workflowVersionId">;
  readonly execution?: PartialExecution | undefined;
  readonly projectId?: ProjectId;
  readonly input?: WorkflowRunStartRequest["input"];
}
