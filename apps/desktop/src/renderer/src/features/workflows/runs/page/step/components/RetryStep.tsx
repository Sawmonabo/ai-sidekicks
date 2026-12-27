import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { RunControl } from "#renderer/features/workflows/components/RunControl.js";
import { useWorkflowCall } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import { retryAvailability } from "#renderer/features/workflows/runs/controls.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Retry the pinned run's selected step, including when its error is open in the builder. */
export function RetryStep(props: {
  readonly bridge: PlatformBridge;
  readonly run: WorkflowRunReadResponse;
  readonly step: WorkflowStep | undefined;
  readonly onOpenRun: (id: string) => void;
}): React.JSX.Element {
  const { bridge, run, step, onOpenRun } = props;
  const retry = useWorkflowCall(
    (source: WorkflowStep) =>
      callDaemon(bridge, "workflow.run.retry", {
        workflowRunId: run.workflowRunId,
        fromNodeId: source.nodeId,
        clientIdempotencyKey: crypto.randomUUID(),
      }),
    (retried) => onOpenRun(retried.workflowRunId),
    onOpenRun,
  );
  return (
    <RunControl
      label="Retry from this step"
      availability={
        step === undefined
          ? { kind: "refused", reason: "Retry · this step was not reached" }
          : retryAvailability(run, step)
      }
      act={retry.state}
      onPress={() => {
        if (step !== undefined) retry.take(step);
      }}
    />
  );
}
