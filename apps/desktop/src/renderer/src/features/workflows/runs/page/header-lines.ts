// A run waiting on a person or stopped by a restart names the step under the workflow name.
// Other runs say what happened and what they need, with a live line while work continues.

import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { WorkflowWaitCause } from "@ai-sidekicks/contracts/workflow/run/status";
import {
  WORKFLOW_STEP_TIMED_OUT_CODE,
  type WorkflowStepTimedOutCause,
} from "@ai-sidekicks/contracts/workflow/run/failures";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { costFigures } from "../cost.js";
import { restartLabel, spentAccountWords, stepSubject, WAIT_CAUSE_WORDS } from "../../words.js";
import { isGoing, retryAvailability, runHeaderControls } from "../controls.js";
import { blockingStep, currentStep, isPersonWaitCause } from "../steps.js";
import { liveStepPosition, liveStepWords } from "../row.js";
import { credentialRemedy, isPersonWaitTimeout } from "./step/receipts.js";

/** One stretch of the live line; `isAttention` marks the one blocker that needs a person. */
export interface RunLiveLinePart {
  /** Its words, with the daemon's counts and any cost it billed as wire figures. */
  readonly words: readonly FigureSentencePart[];
  /** The instant the words end on, the daemon's stamp: `until` it, `resumes itself at` it. */
  readonly at: string | undefined;
  readonly isAttention: boolean;
}

/** The header's opening lines. The step line carries a deadline only for a timed wait. */
type RunHeaderLines =
  | { readonly name: string; readonly step: readonly FigureSentencePart[]; readonly until?: string }
  | { readonly happened: readonly FigureSentencePart[]; readonly needs: string };

/** What the header's lines name a run's steps and the run itself by. */
interface RunHeaderNames {
  /** A step's node kind in the pinned version, `undefined` until the version is read. */
  readonly nodeKind: (nodeId: string) => string | undefined;
  /** A step's node name in the pinned version. */
  readonly nodeName: (nodeId: string) => string;
  /** Every provider's section, which names the provider of a spent account. */
  readonly providerSections: readonly ProviderSection[];
  /** The workflow's name, once it has been read. */
  readonly workflowName: string | undefined;
}

/** The default action for a parked failure. */
const FIX_AND_RESUME = "Fix it and press Resume, or cancel the run";

/** What a run that has nothing left to do needs. */
const NOTHING_FINISHED = "Nothing · this run is finished";

/** The workflow's name and the reason it stopped, or what happened and what it needs. */
export function runHeaderLines(
  run: WorkflowRunReadResponse,
  names: RunHeaderNames,
): RunHeaderLines {
  const runName = names.workflowName ?? "This run";
  switch (run.status) {
    case "new":
      return {
        happened: [`${runName} has not started yet`],
        needs: "Nothing · it starts on its own",
      };
    case "running":
      return { happened: [`${runName} is running`], needs: "Nothing · it is still going" };
    case "waiting":
      return waitingLines(run, names, runName);
    case "stopped": {
      const step = blockingStep(run);
      const kind = step === undefined ? undefined : names.nodeKind(step.nodeId);
      return { name: runName, step: [restartLabel(kind)] };
    }
    case "failed":
      return failedLines(run, names);
    case "succeeded":
      return { happened: [`${runName} finished every step`], needs: NOTHING_FINISHED };
    case "canceled":
      return { happened: [`${runName} was canceled`], needs: NOTHING_FINISHED };
    case "crashed":
      return {
        happened: [`${runName} stopped when the computer went down`],
        needs: "Nothing · re-run it when you want it again",
      };
  }
}

/**
 * The line at the foot of a going run's header: its live step's place, what it is doing or
 * waiting on, the instant it resumes itself or gives up, and what it has spent so far. A run that
 * has finished has no live line.
 */
export function runLiveLine(run: WorkflowRunReadResponse): readonly RunLiveLinePart[] | undefined {
  if (!isGoing(run.status)) {
    return undefined;
  }
  const parts: RunLiveLinePart[] = [];
  if (run.liveStep !== undefined) {
    parts.push(plain(["Step ", ...liveStepPosition(run.liveStep)]));
  }
  const live = currentStep(run);
  if (live?.waitCause !== undefined) {
    parts.push(...waitingParts(run, live, live.waitCause));
  } else if (live?.status === "waitingMemory") {
    parts.push(plain(["waiting for memory"]), plain(["starts itself when memory frees up"]));
  } else if (run.liveStep !== undefined) {
    parts.push(plain([run.liveStep.nodeName]));
  }
  parts.push(plain([...costFigures(run.cost), " so far"]));
  return parts;
}

/** How far a chain has run, `100 runs from one start`, the daemon's count as a wire figure. */
export function chainRunsWords(runCount: number): readonly FigureSentencePart[] {
  return [{ wire: formatCount(runCount) }, " runs from one start"];
}

/**
 * The line under the name of a run that waits on you: the run's place from its live step, the
 * name of the step that waits, and that step's deadline where it has one, such as `Step 9 of 12 ·
 * Approve the post` until `1:56 PM`. A run with no live step reads the step's name alone. The run
 * read refuses a waiting run with no waiting step, so a missing one here is a broken contract and
 * throws.
 */
function waitingLines(
  run: WorkflowRunReadResponse,
  names: RunHeaderNames,
  runName: string,
): RunHeaderLines {
  const step = currentStep(run);
  if (step === undefined) {
    throw new Error(`The waiting run ${run.workflowRunId} carries no step that waits.`);
  }
  if (step.waitCause === "account") {
    const until = step.resumeAt === undefined ? "" : " until the window resets";
    return {
      happened: [
        `The ${spentAccountWords(step.waitAccount, names.providerSections)} is spent${until}`,
      ],
      needs: "Nothing until the account can run again",
    };
  }
  const line =
    run.liveStep === undefined
      ? [names.nodeName(step.nodeId)]
      : ["Step ", ...liveStepWords(run.liveStep)];
  const deadlineAt = waitDeadline(step);
  return deadlineAt === undefined
    ? { name: runName, step: line }
    : { name: runName, step: [...line, " · until"], until: deadlineAt };
}

function waitDeadline(step: WorkflowStep): string | undefined {
  return step.waitCause === "timer" ? step.resumeAt : step.waitDeadlineAt;
}

function failedLines(run: WorkflowRunReadResponse, names: RunHeaderNames): RunHeaderLines {
  const needs = runHeaderControls(run).includes("resume") ? FIX_AND_RESUME : NOTHING_FINISHED;
  // A run cap can end a parked run without replacing its step's earlier failure.
  if (
    run.error?.code === WORKFLOW_STEP_TIMED_OUT_CODE &&
    run.error.details?.["cause"] === ("runCap" satisfies WorkflowStepTimedOutCause)
  ) {
    return { happened: [run.error.message], needs };
  }
  const step = blockingStep(run);
  if (step === undefined) {
    return { happened: [run.error?.message ?? "This run failed"], needs };
  }
  const canRetry = retryAvailability(run, step).kind === "allowed";
  const remedy = credentialRemedy(step);
  if (remedy !== undefined && step.error !== undefined) {
    return { happened: [step.error.message], needs: canRetry ? remedy : needs };
  }
  const kind = names.nodeKind(step.nodeId);
  const subject = stepSubject(kind);
  if (step.error?.code === WORKFLOW_STEP_TIMED_OUT_CODE) {
    // A person's wait that ran out is waited on again from the same input.
    return {
      happened: [`${subject} timed out`],
      needs:
        canRetry && isPersonWaitTimeout(step, kind)
          ? "Press Retry from this step to wait for an answer again"
          : needs,
    };
  }
  if (step.resolution?.kind === "declined") {
    return { happened: [`${subject} was declined`], needs };
  }
  return {
    happened: [`${subject} failed `, ...failedTimes(step.attempt)],
    needs,
  };
}

/** `once`, `twice`, `three times`, `four times`, then the count as a wire figure. */
function failedTimes(attempt: number): readonly FigureSentencePart[] {
  switch (attempt) {
    case 1:
      return ["once"];
    case 2:
      return ["twice"];
    case 3:
      return ["three times"];
    case 4:
      return ["four times"];
    default:
      return [{ wire: formatCount(attempt) }, " times"];
  }
}

function waitingParts(
  run: WorkflowRunReadResponse,
  step: WorkflowStep,
  cause: WorkflowWaitCause,
): RunLiveLinePart[] {
  const deadlineAt = waitDeadline(step);
  const blocker: RunLiveLinePart = {
    words: [`${WAIT_CAUSE_WORDS[cause].toLowerCase()}${deadlineAt === undefined ? "" : " until"}`],
    at: deadlineAt,
    isAttention: isPersonWaitCause(cause),
  };
  if (cause === "chain" && run.chainRoot !== undefined) {
    return [blocker, plain(chainRunsWords(run.chainRoot.runCount))];
  }
  if (cause !== "account") {
    return [blocker];
  }
  return [
    blocker,
    step.resumeAt === undefined
      ? plain(["awaiting resume · no instant is armed"])
      : { words: ["resumes itself at"], at: step.resumeAt, isAttention: false },
  ];
}

function plain(words: readonly FigureSentencePart[]): RunLiveLinePart {
  return { words, at: undefined, isAttention: false };
}
