import type { ApprovalDecision } from "@ai-sidekicks/contracts/approval";
import { useSubmitAnswer } from "#renderer/features/workflows/hooks/useWorkflowAnswer.js";
import type {
  WorkflowStepKey,
  WorkflowStepResolution,
} from "@ai-sidekicks/contracts/workflow/run/step/record";

import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowCommandTarget } from "#renderer/features/workflows/hooks/useWorkflowCommandTarget.js";
import { useWorkflowCall } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import { useWorkflowCommandTargets } from "#renderer/features/workflows/hooks/useWorkflowCommandTargets.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";
import { stepKeyText } from "../step/address.js";

/**
 * A step blocked on an approval, answered where it stands: `Reject` and `Approve`. The answer
 * replaces both with a one-line past-tense receipt, `Approved at 2:14 PM`, which has no way back;
 * the run's own Cancel and Resume are what act next. `Approve` is what `Answer this run` presses.
 */
export function ApprovalAnswer(props: {
  readonly step: WorkflowStepKey;
  readonly bridge: PlatformBridge;
  /** Called with the answer once the daemon has recorded it. */
  readonly onAnswered: (answer: WorkflowStepResolution) => void;
}): React.JSX.Element {
  const { bridge, step } = props;
  const { workflowRunId, executionIndex } = step;
  const submit = useSubmitAnswer();
  const answer = useWorkflowCall(
    (decision: ApprovalDecision) =>
      submit(
        callDaemon(bridge, "workflow.gate.resolve", { workflowRunId, executionIndex, decision }),
      ),
    (resolved, decision) => {
      props.onAnswered({ kind: decision, at: resolved.decidedAt });
    },
  );
  const isSending = answer.state.kind === "sending";
  const commandTargets = useWorkflowCommandTargets();
  useWorkflowCommandTarget(commandTargets.answerThisRun, {
    subject: stepKeyText(step),
    unavailable: () => undefined,
    take: () => {
      if (!isSending) {
        answer.take("approved");
      }
    },
  });
  return (
    <div className="meridian-workflow-step__answer">
      <ActionButton
        disabled={isSending}
        onClick={() => {
          answer.take("rejected");
        }}
      >
        Reject
      </ActionButton>
      <ActionButton
        tone="primary"
        disabled={isSending}
        onClick={() => {
          answer.take("approved");
        }}
      >
        Approve
      </ActionButton>
      {answer.state.kind === "refused" ? (
        <WorkflowRefusal action="answer approval" refusal={answer.state.refusal} />
      ) : null}
    </div>
  );
}
