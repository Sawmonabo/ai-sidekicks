import type { WorkflowStepTab } from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";

/** The two members that name a step inside its run. */
export type StepAddress = Pick<WorkflowStep, "nodeId" | "executionIndex">;

/**
 * One step's address inside its run as one string, `node#executionIndex`, for keying what this
 * sitting remembers about a step (its receipt) and for keying its panel.
 */
export function stepKeyText(step: StepAddress): string {
  return `${step.nodeId}#${String(step.executionIndex)}`;
}

/** Distinguishes a live step's data from the snapshot it has once settled. */
export function stepTabKey(step: WorkflowStep, which: WorkflowStepTab): string {
  const { workflowRunId, nodeId, attempt, executionIndex } = step;
  return (
    `${workflowRunId}/${nodeId}/${String(attempt)}/${String(executionIndex)}/${which}/` +
    `${step.status}/${step.finishedAt ?? ""}`
  );
}
