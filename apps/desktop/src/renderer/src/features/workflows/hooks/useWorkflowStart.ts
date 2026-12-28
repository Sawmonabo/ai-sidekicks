import { useContext, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type {
  WorkflowNodeExecuteRequest,
  WorkflowRunStartRequest,
} from "@ai-sidekicks/contracts/workflow/run/control";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { useRunStarts } from "./useRunStarts.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { RunIntent, StartResult } from "../start/requests.js";
import { WorkflowServiceReadyContext } from "../service-ready.js";
import { HeldStartContext } from "../start/held.js";
import { useWorkflowCall, type WorkflowCall } from "./useWorkflowCall.js";

/** The selected node, execution extent and any stale data seen on the canvas. */
export type PartialExecution = Pick<
  WorkflowNodeExecuteRequest,
  "nodeId" | "scope" | "dirtyNodeIds"
>;

/** One request and form shared by the toolbar and the selected node. */
export interface WorkflowStart extends WorkflowCall<StartRequest, StartResult> {
  readonly panel: "manual" | PartialExecution | undefined;
  readonly setPanel: (panel: "manual" | PartialExecution | undefined) => void;
}

/** Send one start per press, including starts that wait for the service to resume. */
export function useWorkflowStart(
  bridge: PlatformBridge,
  onStarted: (id: WorkflowRunId) => void,
  openExisting: typeof onStarted = onStarted,
): WorkflowStart {
  const [panel, show] = useState<"manual" | PartialExecution>();
  const { call, discard } = useWorkflowStartCall<StartRequest>(
    bridge,
    ({ definition, execution, projectId, input, reuseRun }: StartRequest) => {
      const request = {
        workflowVersionId: definition.workflowVersionId,
        ...(projectId === undefined ? {} : { projectId }),
        ...(input === undefined ? {} : { input }),
      };
      return {
        name: definition.name,
        intent:
          execution === undefined
            ? { method: "workflow.run.start", params: { ...request, mode: "manual" } }
            : { method: "workflow.node.execute", params: { ...request, ...execution }, reuseRun },
      };
    },
    onStarted,
    openExisting,
    () => show(undefined),
  );
  return {
    ...call,
    reset: discard,
    panel,
    setPanel: (next) => {
      if (call.state.kind === "sending") return;
      if (next !== panel) call.reset();
      show(next);
    },
  };
}

/** All four start commands queue while paused. Runs follows the answer once the control leaves. */
export function useWorkflowStartCall<Request>(
  bridge: PlatformBridge,
  prepare: (request: Request) => { name: string; intent: RunIntent },
  onStarted: (id: WorkflowRunId) => void,
  openExisting: typeof onStarted = onStarted,
  closeForm?: () => void,
): {
  readonly call: WorkflowCall<Request, StartResult>;
  readonly discard: () => void;
} {
  const starts = useRunStarts(bridge);
  const ready = useContext(WorkflowServiceReadyContext);
  const followHeldStart = useContext(HeldStartContext);
  const call = useWorkflowCall<Request, StartResult>(
    (request) => {
      const { name, intent } = prepare(request);
      const reply = starts.send(intent, followHeldStart === undefined ? undefined : name);
      if (followHeldStart === undefined) {
        // The form closes on success even if its tab is hidden and navigation is no longer ours.
        if (!closeForm) return reply;
        return reply.then((answer) => {
          if (answer.status === "served") closeForm();
          return answer;
        });
      }
      closeForm?.();
      followHeldStart(reply);
      return "handedOff";
    },
    ({ workflowRunId }) => {
      if (ready) onStarted(workflowRunId);
    },
    openExisting,
  );
  return {
    call,
    discard: () => {
      if (call.state.kind === "refused") starts.discard(call.state.refusal);
      call.reset();
    },
  };
}

interface StartRequest {
  readonly definition: Pick<WorkflowDefinitionReadResponse, "name" | "workflowVersionId">;
  readonly execution?: PartialExecution | undefined;
  readonly reuseRun?: WorkflowRunId | undefined;
  readonly projectId?: ProjectId;
  readonly input?: WorkflowRunStartRequest["input"];
}
