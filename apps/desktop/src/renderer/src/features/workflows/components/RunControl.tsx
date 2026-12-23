import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WorkflowRefusal } from "./WorkflowRefusal.js";
import type { WorkflowCallState } from "../hooks/useWorkflowCall.js";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { runHeaderControlAvailability, type RunControlAvailability } from "../runs/controls.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import { ActionButton } from "./ActionButton.js";

/**
 * One of a run's controls. It keeps its place in every state: where the state does not allow it,
 * it stands disabled, still reachable by Tab, and the reason is its description, read by a screen
 * reader and shown in its hover label, so the control never grows a second line; where the daemon
 * refused a press, its refusal stands beside it instead.
 */
export function RunControl(props: {
  readonly label: string;
  readonly availability: RunControlAvailability;
  readonly act: WorkflowCallState<unknown>;
  readonly onPress: () => void;
  /** Extra classes for the button, such as the destructive face. */
  readonly className?: string;
}): React.JSX.Element {
  const { availability, act } = props;
  const reason = availability.kind === "refused" ? availability.reason : undefined;
  return (
    <span className="meridian-workflow-run__control">
      <HoverLabel text={reason} textRole="description">
        <ActionButton
          disabled={reason !== undefined || act.kind === "sending"}
          focusableWhenDisabled
          className={props.className}
          onClick={props.onPress}
        >
          {props.label}
        </ActionButton>
      </HoverLabel>
      {reason === undefined && act.kind === "refused" ? (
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
      availability={runHeaderControlAvailability(action, run)}
      act={call.state}
      onPress={() => {
        call.take(undefined);
      }}
    />
  );
}
