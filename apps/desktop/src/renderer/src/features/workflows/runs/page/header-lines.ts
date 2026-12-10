// What a run's header says in words: the two lines it opens with, what happened and then what
// it needs, and while the run is going the live line at its foot; or, on a run that waits on you,
// its name and the line naming the step you act in. Each is composed from the run's status and
// its blocking or failing step, so every kind of stop is written the same way and none is kept by
// hand. A waiting run's cause is read in the first line and nowhere else.

import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { WorkflowWaitCause } from "@ai-sidekicks/contracts/workflow/run/status";
import { WORKFLOW_STEP_TIMED_OUT_CODE } from "@ai-sidekicks/contracts/workflow/run/failures";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { codeWords } from "#renderer/lib/code-words.js";
import { costFigure } from "../cost.js";
import { spentAccountWords, WAIT_CAUSE_WORDS } from "../../words.js";
import { isGoing } from "../controls.js";
import { isPersonWaitCause, latestStepWith } from "../steps.js";
import { isPersonWaitKind } from "./step/receipts.js";

/** The header's two opening lines; what happened carries the daemon's counts as wire figures. */
export interface RunHeaderLines {
  readonly happened: readonly FigureSentencePart[];
  readonly needs: string;
}

/** One stretch of the live line; `isAttention` marks the one blocker that needs a person. */
export interface RunLiveLinePart {
  /** Its words, with the daemon's counts and any cost it billed as wire figures. */
  readonly words: readonly FigureSentencePart[];
  /** The instant the words end on, the daemon's stamp: `until` it, `resumes itself at` it. */
  readonly at: string | undefined;
  readonly isAttention: boolean;
}

/** The line under a waiting run's name: the step you act in, and the instant it waits until. */
export interface RunWaitingStepLine {
  /** `Step 9 of 12 · Approve the post`, the daemon's counts as wire figures. */
  readonly words: readonly FigureSentencePart[];
  /** The step's deadline, the daemon's stamp, drawn after `until`; `undefined` with none. */
  readonly until: string | undefined;
}

/** What the header's lines name a run's steps and the run itself by. */
export interface RunHeaderNames {
  /** A step's node kind in the pinned version, `undefined` until the version is read. */
  readonly nodeKind: (nodeId: string) => string | undefined;
  /** A step's node name in the pinned version. */
  readonly nodeName: (nodeId: string) => string;
  /** Every provider's section, which names the provider of a spent account. */
  readonly providerSections: readonly ProviderSection[];
  /** The workflow's name, once it has been read. */
  readonly workflowName: string | undefined;
}

/** What a failed run needs, unless the failure was a person's wait running out. */
const FIX_AND_RESUME = "Fix it and press Resume, or cancel the run";

/** What a run that has nothing left to do needs. */
const NOTHING_FINISHED = "Nothing · this run is finished";

/**
 * The two lines a run's header opens with, such as `The run tests step failed twice` over
 * `Fix it and press Resume, or cancel the run`. A stopped step is named by its node's kind; the
 * run by its workflow's name.
 */
export function runHeaderLines(
  run: WorkflowRunReadResponse,
  names: RunHeaderNames,
): RunHeaderLines {
  const runName = runNameWords(names.workflowName);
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
    case "failed":
      return failedLines(run, latestStepWith(run.steps, "failed"), names);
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

/** The run's name, its workflow's, which reads `This run` until the workflow is read. */
export function runNameWords(workflowName: string | undefined): string {
  return workflowName ?? "This run";
}

/**
 * The line under the name of a run that waits on you: the run's place from its live step, the
 * name of the step that waits, and that step's deadline where it has one, such as `Step 9 of 12 ·
 * Approve the post` until `1:56 PM`. A run with no live step reads the step's name alone. The run
 * read refuses a waiting run with no waiting step, so a missing one here is a broken contract and
 * throws.
 */
export function runWaitingStepLine(
  run: WorkflowRunReadResponse,
  nodeName: (nodeId: string) => string,
): RunWaitingStepLine {
  const step = latestStepWith(run.steps, "waiting");
  if (step === undefined) {
    throw new Error(`The waiting run ${run.workflowRunId} carries no step that waits.`);
  }
  const place: readonly FigureSentencePart[] =
    run.liveStep === undefined
      ? []
      : [
          "Step ",
          { wire: formatCount(run.liveStep.index) },
          " of ",
          { wire: formatCount(run.liveStep.total) },
          " · ",
        ];
  const deadlineAt = step.waitDeadlineAt;
  const name = nodeName(step.nodeId);
  return {
    words: deadlineAt === undefined ? [...place, name] : [...place, name, " · until"],
    until: deadlineAt,
  };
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
    parts.push(
      plain([
        "Step ",
        { wire: formatCount(run.liveStep.index) },
        " of ",
        { wire: formatCount(run.liveStep.total) },
      ]),
    );
  }
  const waiting = latestStepWith(run.steps, "waiting");
  const holding = latestStepWith(run.steps, "waitingMemory");
  if (waiting?.waitCause !== undefined) {
    parts.push(...waitingParts(run, waiting, waiting.waitCause));
  } else if (holding !== undefined) {
    parts.push(plain(["waiting for memory"]), plain(["starts itself when memory frees up"]));
  } else if (run.liveStep !== undefined) {
    parts.push(plain([run.liveStep.nodeName]));
  }
  parts.push(plain([costFigure(run.cost), " so far"]));
  return parts;
}

/** How far a chain has run, `100 runs from one start`, the daemon's count as a wire figure. */
export function chainRunsWords(runCount: number): readonly FigureSentencePart[] {
  return [{ wire: formatCount(runCount) }, " runs from one start"];
}

/**
 * The lines of a waiting run, read from the step that waits. The run read refuses a waiting run
 * with no waiting step, so a missing one here is a broken contract and throws.
 */
function waitingLines(
  run: WorkflowRunReadResponse,
  names: RunHeaderNames,
  runName: string,
): RunHeaderLines {
  const step = latestStepWith(run.steps, "waiting");
  if (step?.waitCause === undefined) {
    throw new Error(`The waiting run ${run.workflowRunId} carries no step that waits.`);
  }
  switch (step.waitCause) {
    case "account": {
      const account = step.waitAccount;
      // The window's reset is named only where the wait armed the instant it resumes.
      const until = step.resumeAt === undefined ? "" : " until the window resets";
      return {
        happened: [`The ${spentAccountWords(account, names.providerSections)} is spent${until}`],
        needs: "Nothing until the account can run again",
      };
    }
    case "approval": {
      // The approval asks about what the step before it did, so that step is named.
      const feeder = step.source.find((source) => source !== null);
      const asker = feeder === undefined ? runName : names.nodeName(feeder.nodeId);
      return {
        happened: [`${asker} finished and asked for an approval`],
        needs: "Approve it or reject it in the step that is waiting",
      };
    }
    case "chain":
      // The chain's question stands on its first run's page and nowhere else.
      return run.chainRoot.runId === run.workflowRunId
        ? {
            happened: [
              "This run has started ",
              { wire: formatCount(run.chainRoot.runCount) },
              " runs, itself included, and the next one is waiting",
            ],
            needs: "Answer the question below: keep going, or stop them all",
          }
        : {
            happened: [
              `${names.nodeName(step.nodeId)} is holding its next run behind the chain's question`,
            ],
            needs: "Answer it on the first run's page",
          };
    case "form":
    case "reply": {
      const subject = stepSubject(names.nodeKind(step.nodeId));
      return {
        happened: [`${subject} is waiting on ${WAIT_CAUSE_WORDS[step.waitCause]}`],
        needs:
          step.waitCause === "form"
            ? "Fill in its form in the step that is waiting"
            : "Answer it in the step that is waiting, or on its question in the session",
      };
    }
  }
}

function failedLines(
  run: WorkflowRunReadResponse,
  step: WorkflowStep | undefined,
  names: RunHeaderNames,
): RunHeaderLines {
  if (step === undefined) {
    return { happened: [run.error?.message ?? "This run failed"], needs: FIX_AND_RESUME };
  }
  const kind = names.nodeKind(step.nodeId);
  const subject = stepSubject(kind);
  if (step.error?.code === WORKFLOW_STEP_TIMED_OUT_CODE) {
    // A person's wait that ran out is waited on again from the same input.
    return {
      happened: [`${subject} timed out`],
      needs:
        kind !== undefined && isPersonWaitKind(kind)
          ? "Press Retry from this step to wait for an answer again"
          : FIX_AND_RESUME,
    };
  }
  if (step.resolution?.kind === "declined") {
    return { happened: [`${subject} was declined`], needs: FIX_AND_RESUME };
  }
  return {
    happened: [`${subject} failed `, ...failedTimes(step.attempt)],
    needs: FIX_AND_RESUME,
  };
}

/**
 * A step named by its node's kind, the kind's own last word split into lowercase words:
 * `human.approval` reads `The approval step` and `developer.runTests` `The run tests step`. Until
 * the pinned version is read, `A step`.
 */
function stepSubject(kind: string | undefined): string {
  if (kind === undefined) {
    return "A step";
  }
  const words = codeWords(kind.slice(kind.lastIndexOf(".") + 1));
  return `The ${words.charAt(0).toLowerCase()}${words.slice(1)} step`;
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
  const deadlineAt = step.waitDeadlineAt;
  const blocker: RunLiveLinePart = {
    words: [`waiting on ${WAIT_CAUSE_WORDS[cause]}${deadlineAt === undefined ? "" : " until"}`],
    at: deadlineAt,
    isAttention: isPersonWaitCause(cause),
  };
  if (cause === "chain") {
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
