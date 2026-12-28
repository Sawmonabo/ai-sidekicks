import { useId } from "react";
import { WorkflowRefusal } from "./WorkflowRefusal.js";
import type { WorkflowCallState } from "../hooks/useWorkflowCall.js";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { RunControlAvailability } from "../runs/controls.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import { ActionButton } from "./ActionButton.js";

/** Explain a blocked action beside its button. A refused press stays at the action. */
export function RunControl(props: {
  readonly label: string;
  readonly availability: RunControlAvailability;
  readonly act: WorkflowCallState<unknown>;
  readonly onPress: () => void;
  /** Extra classes for the button, such as the destructive face. */
  readonly className?: string;
}): React.JSX.Element | null {
  const reasonId = useId();
  const { availability, act } = props;
  if (availability.kind === "hidden") return null;
  const reason = availability.kind === "refused" ? availability.reason : undefined;
  return (
    <span className="meridian-workflow-run__control">
      <ActionButton
        disabled={reason !== undefined || act.kind === "sending"}
        focusableWhenDisabled
        aria-describedby={reason === undefined ? undefined : reasonId}
        className={props.className}
        onClick={props.onPress}
      >
        {props.label}
      </ActionButton>
      {reason !== undefined && <small id={reasonId}>{reason}</small>}
      {act.kind === "refused" ? (
        <WorkflowRefusal action={props.label.toLowerCase()} refusal={act.refusal} />
      ) : null}
    </span>
  );
}

/** Cancel or resume the displayed execution from the run page or builder toolbar. */
export function RunProgressControl(props: {
  readonly run: WorkflowRunReadResponse;
  readonly bridge: PlatformBridge;
  readonly action: "cancel" | "resume";
}): React.JSX.Element {
  const { action, bridge, run } = props;
  const method = action === "cancel" ? "workflow.run.cancel" : "workflow.run.resume";
  const call = useWorkflowCall(() =>
    callDaemon(bridge, method, { workflowRunId: run.workflowRunId }),
  );
  return (
    <RunControl
      label={action === "cancel" ? "Cancel" : "Resume"}
      availability={{ kind: "allowed" }}
      act={call.state}
      onPress={() => {
        call.take(undefined);
      }}
    />
  );
}
