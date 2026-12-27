import type { WorkflowRunSummary } from "@ai-sidekicks/contracts/workflow/run/list";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { formatCount, formatUnitDuration } from "#renderer/lib/wire/figures.js";
import { runDurationWords } from "./duration.js";
import { isGoing } from "./controls.js";

/** Only a live duration needs the list clock. */
export function hasLiveDuration(run: WorkflowRunSummary): boolean {
  return run.durationMs === undefined && isGoing(run.status);
}

/** Time taken or time so far. A failed or stopped run that can resume has neither. */
export function rowDuration(run: WorkflowRunSummary, nowMs: number): readonly FigureSentencePart[] {
  if (run.durationMs !== undefined) {
    return [{ wire: formatUnitDuration(run.durationMs) }];
  }
  return hasLiveDuration(run) ? [runDurationWords(run.startedAt, nowMs)] : [];
}

/** The live step's position in the run. */
export function liveStepPosition(
  liveStep: NonNullable<WorkflowRunSummary["liveStep"]>,
): readonly FigureSentencePart[] {
  return [{ wire: formatCount(liveStep.index) }, " of ", { wire: formatCount(liveStep.total) }];
}

/** Where a going run is: `4 of 9 · Review one PR`. */
export function liveStepWords(
  liveStep: NonNullable<WorkflowRunSummary["liveStep"]>,
): readonly FigureSentencePart[] {
  return [...liveStepPosition(liveStep), ` · ${liveStep.nodeName}`];
}
