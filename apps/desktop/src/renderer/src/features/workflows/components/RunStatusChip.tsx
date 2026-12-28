import type {
  WorkflowRunStatus,
  WorkflowWaitCause,
} from "@ai-sidekicks/contracts/workflow/run/status";

import { Chip, type ChipTone } from "#renderer/components/Chip/Chip.js";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import { isPersonWaitCause } from "../runs/steps.js";
import { RUN_STATUS_WORDS } from "../words.js";

/**
 * A run's status as one chip. A run waiting on a person reads `Waiting on you` in amber, red marks
 * a run that failed or crashed and the accent one running; a run held on a spent account reads
 * `Waiting` and is not amber.
 */
export function RunStatusChip(props: {
  readonly status: WorkflowRunStatus;
  readonly waitCause?: WorkflowWaitCause | undefined;
}): React.JSX.Element {
  const isWaitingOnPerson = props.status === "waiting" && isPersonWaitCause(props.waitCause);
  return (
    <Chip
      tone={toneOf(props.status, props.waitCause)}
      label={isWaitingOnPerson ? WAITING_ON_YOU_WORDS : RUN_STATUS_WORDS[props.status]}
    />
  );
}

function toneOf(status: WorkflowRunStatus, waitCause: WorkflowWaitCause | undefined): ChipTone {
  switch (status) {
    case "running":
      return "accent";
    case "waiting":
      return isPersonWaitCause(waitCause) ? "attention" : "neutral";
    case "failed":
    case "crashed":
      return "failure";
    case "new":
    case "succeeded":
    case "stopped":
    case "canceled":
      return "neutral";
  }
}
