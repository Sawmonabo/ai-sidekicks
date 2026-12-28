import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { RunControl } from "#renderer/features/workflows/components/RunControl.js";
import { useWorkflowCall } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import { retryAvailability } from "#renderer/features/workflows/runs/controls.js";
import { useRunStarts } from "#renderer/features/workflows/hooks/useRunStarts.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Retry the pinned run's selected step, including when its error is open in the builder. */
export function RetryStep(props: {
  readonly bridge: PlatformBridge;
  readonly run: WorkflowRunReadResponse;
  readonly step: WorkflowStep;
  readonly onOpenRun: (id: string) => void;
}): React.JSX.Element {
  const { bridge, run, step, onOpenRun } = props;
  const starts = useRunStarts(bridge);
  const retry = useWorkflowCall(
    (source: WorkflowStep) =>
      starts.send({
        method: "workflow.run.retry",
        params: { workflowRunId: run.workflowRunId, fromNodeId: source.nodeId },
        version: run.workflowVersionId,
        attempt: source.attempt,
        executionIndex: source.executionIndex,
      }),
    (retried) => onOpenRun(retried.workflowRunId),
    onOpenRun,
  );
  return (
    <RunControl
      label="Retry from this step"
      availability={retryAvailability(run, step)}
      act={retry.state}
      onPress={() => {
        retry.take(step);
      }}
    />
  );
}
