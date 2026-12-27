// What a run's steps say beyond their own fields: which execution came last, which pass of its
// node a step belongs to, and whether a wait needs a person. The header, the step panel, the
// status chip and the graph all ask, so each rule is written once here.

import type {
  WorkflowDocument,
  WorkflowVersionId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { attachedToolIds } from "../canvas/nodes.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { WorkflowWaitCause } from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

/** One of a node's step records, and the pass of the node it belongs to. */
export interface NodePass {
  readonly step: WorkflowStep;
  /** One-based: a loop's third pass is `3`, whatever attempts that pass took. */
  readonly pass: number;
}

/** Resolve the version that produced a step's data, including a reuse from another run. */
export function stepDataVersionId(step: WorkflowStep): WorkflowVersionId {
  return step.reusedVersionId ?? step.workflowVersionId;
}

/** Whether this wait needs a person. Spent accounts and timers resume by themselves. */
export function isPersonWaitCause(cause: WorkflowWaitCause | undefined): boolean {
  return cause !== undefined && cause !== "account" && cause !== "timer";
}

/** The service picks the live execution. Its position is one-based on screen. */
export function currentStep(run: WorkflowRunReadResponse): WorkflowStep | undefined {
  const index = run.liveStep?.index;
  if (index !== undefined) return run.steps.find((step) => step.executionIndex === index - 1);
  return run.status === "waiting" ? run.steps.find((step) => step.status === "waiting") : undefined;
}

/** Whether `step` ran after `current` by execution order; anything is later than nothing. */
export function isLaterStep(step: WorkflowStep, current: WorkflowStep | undefined): boolean {
  return current === undefined || step.executionIndex > current.executionIndex;
}

/** The failed or stopped step to show in the header and open in its panel. */
export function blockingStep(run: WorkflowRunReadResponse): WorkflowStep | undefined {
  if (run.status !== "failed" && run.status !== "stopped") return undefined;
  const nodeId = run.error?.nodeId;
  let latest: WorkflowStep | undefined;
  for (const step of run.steps) {
    if (
      step.isActive &&
      step.status === run.status &&
      (nodeId === undefined || step.nodeId === nodeId) &&
      isLaterStep(step, latest)
    ) {
      latest = step;
    }
  }
  return latest;
}

/**
 * A node's step records in execution order, each with its pass. A first attempt opens a pass and
 * a retry stays in the pass it retried, so `run 3` names the loop's third pass and `attempt 2`
 * the retry within it.
 */
export function nodePasses(steps: readonly WorkflowStep[], nodeId: string): readonly NodePass[] {
  const records = steps
    .filter((step) => step.nodeId === nodeId)
    .sort((left, right) => left.executionIndex - right.executionIndex);
  let pass = 0;
  return records.map((step) => {
    if (step.attempt === 1 || pass === 0) {
      pass += 1;
    }
    return { step, pass };
  });
}

/** Follow the latest active pass. A replaced execution is available only by explicit selection. */
export function nodeExecution(
  steps: readonly WorkflowStep[],
  nodeId: string,
  index: number | undefined,
  document: WorkflowDocument | undefined,
): {
  readonly passes: readonly NodePass[];
  readonly picked: NodePass | undefined;
  readonly latest: WorkflowStep | undefined;
  readonly attached: boolean;
} {
  const passes = nodePasses(steps, nodeId);
  const active = passes.findLast((entry) => entry.step.isActive);
  const picked = passes.find((entry) => entry.step.executionIndex === index) ?? active;
  const attached =
    picked === undefined &&
    document !== undefined &&
    attachedToolIds(document.trigger.id, document.edges).has(nodeId);
  return { passes, picked, latest: active?.step, attached };
}

/** A pass or attempt as the execution picker names it: `Run 2 · attempt 3`. */
export function executionWords(entry: NodePass, passes: readonly NodePass[]): string {
  const attempt = formatCount(entry.step.attempt);
  if (passes.at(-1)?.pass === 1) {
    return `Attempt ${attempt}`;
  }
  const run = `Run ${formatCount(entry.pass)}`;
  return entry.step.attempt === 1 ? run : `${run} · attempt ${attempt}`;
}
