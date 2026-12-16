import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowStepTab } from "@ai-sidekicks/contracts/workflow/run/step/methods";

import { useState } from "react";
import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowCall } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import { ArtifactDialog } from "#renderer/features/workflows/components/ArtifactDialog.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";

/** Save this exact execution's tab, then open the bytes the service kept. */
export function OpenTabArtifact(props: {
  readonly bridge: PlatformBridge;
  readonly step: WorkflowStep;
  readonly which: WorkflowStepTab;
  readonly label: string;
}): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const create = useWorkflowCall(
    () => {
      const { workflowRunId, nodeId, executionIndex, attempt } = props.step;
      return callDaemon(props.bridge, "workflow.step.tabArtifact.create", {
        workflowRunId,
        nodeId,
        executionIndex,
        attempt,
        which: props.which,
      });
    },
    () => setOpen(true),
  );
  return (
    <>
      <ActionButton
        disabled={create.state.kind === "sending"}
        onClick={() => create.take(undefined)}
      >
        Open as artifact
      </ActionButton>
      {create.state.kind === "refused" ? (
        <WorkflowRefusal action="open artifact" refusal={create.state.refusal} />
      ) : null}
      {open && create.state.kind === "done" ? (
        <ArtifactDialog
          label={props.label}
          bridge={props.bridge}
          artifactId={create.state.result.artifactId}
          onClose={() => setOpen(false)}
        />
      ) : null}
    </>
  );
}
