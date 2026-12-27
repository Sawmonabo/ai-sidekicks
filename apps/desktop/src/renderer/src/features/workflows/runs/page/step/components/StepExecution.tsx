import { ATTACHED_TOOL } from "../../graph/node-views.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { STEP_STATUS_WORDS } from "#renderer/features/workflows/words.js";
import {
  isPersonWaitCause,
  executionWords,
  type NodePass,
} from "#renderer/features/workflows/runs/steps.js";

/** Keep replaced attempts available even when this node has no current execution. */
export function StepExecution(props: {
  readonly attached: boolean;
  readonly picked: NodePass | undefined;
  readonly passes: readonly NodePass[];
  readonly onSelectExecution: (index: number | undefined) => void;
}): React.JSX.Element {
  const { picked, passes } = props;
  const step = picked?.step;
  const historyOnly = passes.length > 0 && passes.every((entry) => !entry.step.isActive);
  return (
    <>
      {step === undefined ? (
        <Chip label={props.attached ? ATTACHED_TOOL : "Not reached"} />
      ) : (
        <StepStateChip step={step} />
      )}
      {passes.length > 1 || historyOnly ? (
        <select
          className="meridian-workflow-step__execution"
          aria-label="Execution"
          value={step?.executionIndex ?? ""}
          onChange={(event) => {
            const value = event.currentTarget.value;
            props.onSelectExecution(value === "" ? undefined : Number(value));
          }}
        >
          {historyOnly && <option value="">Current</option>}
          {passes.map((entry) => (
            <option key={entry.step.executionIndex} value={entry.step.executionIndex}>
              {executionWords(entry, passes)}
              {entry.step.isActive ? "" : " · Replaced"}
            </option>
          ))}
        </select>
      ) : step === undefined || step.attempt === 1 ? null : (
        <span className="meridian-workflow-step__attempt">
          Attempt <WireFigure value={formatCount(step.attempt)} />
        </span>
      )}
    </>
  );
}

function StepStateChip(props: { readonly step: WorkflowStep }): React.JSX.Element {
  const { step } = props;
  const isPersonWait = step.status === "waiting" && isPersonWaitCause(step.waitCause);
  return (
    <Chip
      tone={
        step.status === "failed"
          ? "failure"
          : isPersonWait
            ? "attention"
            : step.status === "running"
              ? "accent"
              : "neutral"
      }
      label={STEP_STATUS_WORDS[step.status]}
    />
  );
}
