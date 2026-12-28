import type { WorkflowRunSummary } from "@ai-sidekicks/contracts/workflow/run/list";
import type { WorkflowRunStatus } from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import { GOING_RUN_STATUSES } from "@ai-sidekicks/contracts/workflow/run/status";

import { isLaterStep } from "./steps.js";

/** Omit actions that cannot apply. Explain a temporary refusal beside its control. */
export type RunControlAvailability =
  | { readonly kind: "allowed" }
  | { readonly kind: "hidden" }
  | { readonly kind: "refused"; readonly reason: string };

/** A person or timer wait keeps the quiet header with Cancel alone. */
export function runHeaderControls(run: WorkflowRunReadResponse): readonly RunHeaderControl[] {
  if (run.finishedAt !== undefined) return ["rerun"];
  // A parallel branch may still be running or waiting for a person.
  if (
    run.status === "stopped" ||
    run.status === "failed" ||
    run.steps.some(
      (step) => step.isActive && step.status === "waiting" && step.waitCause === "account",
    )
  )
    return ["rerun", "cancel", "resume"];
  return run.status === "waiting" ? ["cancel"] : ["rerun", "cancel"];
}

/** The builder keeps one action and prefers Resume on a parked run. */
export function builderRunControl(run: WorkflowRunReadResponse): "resume" | "cancel" | undefined {
  const controls = runHeaderControls(run);
  if (controls.includes("resume")) return "resume";
  return controls.includes("cancel") ? "cancel" : undefined;
}

/** Only a node's latest active failure or stop can be retried once the run stops. */
export function retryAvailability(
  run: WorkflowRunReadResponse,
  step: WorkflowStep,
): RunControlAvailability {
  if (
    !step.isActive ||
    (step.status !== "failed" && step.status !== "stopped") ||
    run.steps.some(
      (other) => other.isActive && other.nodeId === step.nodeId && isLaterStep(other, step),
    )
  )
    return { kind: "hidden" };
  return isGoing(run.status)
    ? { kind: "refused", reason: "Retry · this run is still going" }
    : { kind: "allowed" };
}

/** A finished run can still hold a result or a link needed by another run. */
export function deleteRunAvailability(run: WorkflowRunSummary): RunControlAvailability {
  if (run.isNeededByAnotherRun)
    return { kind: "refused", reason: "Another workflow run still needs this run." };
  return run.durationMs === undefined
    ? { kind: "refused", reason: "Cancel it first." }
    : { kind: "allowed" };
}

/** Whether a run with this status is still going: new, running or waiting. */
export function isGoing(status: WorkflowRunStatus): boolean {
  return GOING_RUN_STATUSES.some((going) => going === status);
}

/** The three controls in a run's header. */
type RunHeaderControl = "rerun" | "cancel" | "resume";
