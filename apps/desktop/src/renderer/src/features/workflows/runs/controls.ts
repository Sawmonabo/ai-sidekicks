// Which of a run's header controls are drawn, what each of its four controls and a row's
// `Delete run` may do in the run's current state, and the words each refuses in where it may not.
// A control that can never act here is left out, and one that can act after a step stays,
// disabled with its reason beside it. A run that waits on you draws `Cancel` alone beside its
// state: only an answer moves it on, so `Resume` cannot act, and its header keeps to what ends it,
// leaving `Re-run` out too. These are the states the daemon's own refusals name, so a press the
// screen allows and the daemon still refuses shows the daemon's refusal instead.

import type { WorkflowRunSummary } from "@ai-sidekicks/contracts/workflow/run/list";
import type { WorkflowRunStatus } from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import { GOING_RUN_STATUSES } from "@ai-sidekicks/contracts/workflow/run/status";

import { isLaterStep, isPersonWaitCause } from "./steps.js";

/** Whether a control may act now, or the sentence saying why not. */
export type RunControlAvailability =
  | { readonly kind: "allowed" }
  | { readonly kind: "refused"; readonly reason: string };

/** The three controls in a run's header. */
export type RunHeaderControl = "rerun" | "cancel" | "resume";

const ALLOWED: RunControlAvailability = { kind: "allowed" };

/** The header controls drawn on this run, in order: `Cancel` alone on a run that waits on you. */
export function runHeaderControls(run: WorkflowRunReadResponse): readonly RunHeaderControl[] {
  return isAwaitingAnswer(run) ? WAITING_ON_YOU_CONTROLS : EVERY_HEADER_CONTROL;
}

/** Whether a header control may act on this run. */
export function runHeaderControlAvailability(
  control: RunHeaderControl,
  run: WorkflowRunReadResponse,
): RunControlAvailability {
  switch (control) {
    case "rerun":
      // A new run of the pinned version can start beside any run, in any state.
      return ALLOWED;
    case "cancel":
      return cancelAvailability(run);
    case "resume":
      return resumeAvailability(run);
  }
}

/**
 * Whether `Retry from this step` may act on this step: only the latest execution of a node whose
 * step failed, on a run that is no longer going.
 */
export function retryAvailability(
  run: WorkflowRunReadResponse,
  step: WorkflowStep,
): RunControlAvailability {
  if (isGoing(run.status)) {
    return { kind: "refused", reason: "Retry · this run is still going" };
  }
  if (step.status !== "failed") {
    return { kind: "refused", reason: "Retry · this step did not fail" };
  }
  const isSuperseded = run.steps.some(
    (other) => other.nodeId === step.nodeId && isLaterStep(other, step),
  );
  return isSuperseded ? { kind: "refused", reason: "Retry · this step has a later run" } : ALLOWED;
}

/**
 * Whether a row's `Delete run` may act: a run still going, or a failed run parked on its failed
 * step, which carries no duration because it has not ended, is refused until it ends or is
 * canceled.
 */
export function deleteRunAvailability(run: WorkflowRunSummary): RunControlAvailability {
  const isParkedOnFailure = run.status === "failed" && run.durationMs === undefined;
  return isGoing(run.status) || isParkedOnFailure ? DELETE_REFUSED : ALLOWED;
}

/** Whether a run with this status is still going: new, running or waiting. */
export function isGoing(status: WorkflowRunStatus): boolean {
  return GOING_RUN_STATUSES.some((going) => going === status);
}

/**
 * Whether a run waits on you: waiting, and every waiting step waits on a person's answer or its
 * chain's question, which the answer lifts and a Resume does not. A spent account's wait and a
 * failed park are what a Resume lifts, so neither counts. Such a run's header is cut down to its
 * name, the step you act in, its facts, `Cancel` and its state.
 */
export function isAwaitingAnswer(run: WorkflowRunReadResponse): boolean {
  return (
    run.status === "waiting" &&
    run.steps
      .filter((step) => step.status === "waiting")
      .every((step) => isPersonWaitCause(step.waitCause))
  );
}

/**
 * Whether the run is parked, waiting to be resumed: a waiting run, or a failed run that has not
 * ended because it waits on its failed step.
 */
function isParked(run: WorkflowRunReadResponse): boolean {
  return run.status === "waiting" || (run.status === "failed" && run.finishedAt === undefined);
}

function cancelAvailability(run: WorkflowRunReadResponse): RunControlAvailability {
  return isGoing(run.status) || isParked(run) ? ALLOWED : CANCEL_REFUSED;
}

function resumeAvailability(run: WorkflowRunReadResponse): RunControlAvailability {
  return isParked(run) ? ALLOWED : RESUME_REFUSED;
}

/** Why `Cancel` cannot act on a run that has finished, canceled or not. */
const CANCEL_REFUSED: RunControlAvailability = {
  kind: "refused",
  reason: "Cancel · this run has already finished",
};

/** Why `Delete run` cannot act on a run a person can still resume or cancel. */
const DELETE_REFUSED: RunControlAvailability = { kind: "refused", reason: "Cancel it first." };

/** Why `Resume` cannot act on a run that is not parked, going or ended. */
const RESUME_REFUSED: RunControlAvailability = {
  kind: "refused",
  reason: "Resume · this run is not parked",
};

/** Every header control, in the order the header draws them. */
const EVERY_HEADER_CONTROL: readonly RunHeaderControl[] = ["rerun", "cancel", "resume"];

/** The one header control a run that waits on you draws. */
const WAITING_ON_YOU_CONTROLS: readonly RunHeaderControl[] = ["cancel"];
