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

import { isLaterStep } from "./steps.js";

/** Whether a control may act now, or the sentence saying why not. */
export type RunControlAvailability =
  | { readonly kind: "allowed" }
  | { readonly kind: "refused"; readonly reason: string };

/** The three controls in a run's header. */
export type RunHeaderControl = "rerun" | "cancel" | "resume";

const ALLOWED: RunControlAvailability = { kind: "allowed" };

/** The header controls drawn on this run, in order: `Cancel` alone while a timer or an answer is pending. */
export function runHeaderControls(run: WorkflowRunReadResponse): readonly RunHeaderControl[] {
  return run.status === "waiting" && resumeAvailability(run).kind === "refused"
    ? WAIT_CONTROLS
    : EVERY_HEADER_CONTROL;
}

/** The builder shows one action for the attached run until it ends. */
export function builderRunControl(run: WorkflowRunReadResponse): "resume" | "cancel" | undefined {
  if (resumeAvailability(run).kind === "allowed") return "resume";
  return cancelAvailability(run).kind === "allowed" ? "cancel" : undefined;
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
 * Retry acts on a node's latest execution if it failed or stopped and the run is no longer going.
 */
export function retryAvailability(
  run: WorkflowRunReadResponse,
  step: WorkflowStep | undefined,
): RunControlAvailability {
  if (step === undefined) {
    return { kind: "refused", reason: "Retry · this step was not reached" };
  }
  if (isGoing(run.status)) {
    return { kind: "refused", reason: "Retry · this run is still going" };
  }
  if (step.status !== "failed" && step.status !== "stopped") {
    return { kind: "refused", reason: "Retry · this step did not fail" };
  }
  if (!step.isActive) return { kind: "refused", reason: "Retry · this step was replaced" };
  const isSuperseded = run.steps.some(
    (other) => other.nodeId === step.nodeId && isLaterStep(other, step),
  );
  return isSuperseded ? { kind: "refused", reason: "Retry · this step has a later run" } : ALLOWED;
}

/** A finished run can still hold a result or a link needed by another run. */
export function deleteRunAvailability(run: WorkflowRunSummary): RunControlAvailability {
  if (run.isNeededByAnotherRun)
    return { kind: "refused", reason: "Another workflow run still needs this run." };
  return run.durationMs === undefined ? DELETE_REFUSED : ALLOWED;
}

/** Whether a run with this status is still going: new, running or waiting. */
export function isGoing(status: WorkflowRunStatus): boolean {
  return GOING_RUN_STATUSES.some((going) => going === status);
}

function cancelAvailability(run: WorkflowRunReadResponse): RunControlAvailability {
  return run.finishedAt === undefined ? ALLOWED : CANCEL_REFUSED;
}

function resumeAvailability(run: WorkflowRunReadResponse): RunControlAvailability {
  // Resume lifts every spent account, even when another branch waits for an answer.
  if (run.status === "waiting") {
    return run.steps.some((step) => step.status === "waiting" && step.waitCause === "account")
      ? ALLOWED
      : RESUME_REFUSED;
  }
  return run.status === "stopped" || (run.status === "failed" && run.finishedAt === undefined)
    ? ALLOWED
    : RESUME_REFUSED;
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

/** A person’s answer or a timer can lift these waits. A manual resume cannot. */
const WAIT_CONTROLS: readonly RunHeaderControl[] = ["cancel"];
