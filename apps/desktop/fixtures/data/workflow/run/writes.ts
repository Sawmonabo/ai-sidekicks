// The writes the playback has answered, applied over the fixture daemon's runs: approvals, forms
// and questions answered, resumes, cancels, Keep, fix sessions, deletes, and the runs a start, a
// retry or a re-run mints. A run that was answered or acted on reads back that way on its next
// read, its answered steps carrying the record of how and when.

import type { ApprovalDecision } from "@ai-sidekicks/contracts/approval";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowVersionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { RequestStampReader } from "#renderer/services/daemon/scenario/reply.fixture.js";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { WorkflowStepStatus } from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type {
  WorkflowRunMode,
  WorkflowTriggerKind,
} from "@ai-sidekicks/contracts/workflow/run/trigger";

import { minutesAgo, WORKFLOW_FIXTURE_NOW_MS } from "../clock.js";
import { SAVED_WORKFLOWS } from "../definitions.js";
import { WORKFLOW_RUN_RECORDS, WORKFLOW_STARTED_BY_PERSON, isParked } from "./records.js";
import {
  singleOutput,
  WORKFLOW_FIX_SESSION,
  WORKFLOW_OWN_SESSION,
  type WorkflowRunRecord,
} from "./seeds.js";
import type { AnsweredRequests } from "#renderer/services/daemon/scenario/reply.fixture.js";
import { readMember, readString } from "../../requests.js";

/** What a workflow reply reads the playback through: its answered writes and a request's stamp. */
export interface WorkflowPlayback {
  readonly answered: AnsweredRequests;
  readonly readStamp: RequestStampReader;
}

/** The instant the playback calls now. */
export const NOW: string = minutesAgo(0);

/** The runs as the playback's answered writes have left them, newest first. */
export function currentRuns(playback: WorkflowPlayback): readonly WorkflowRunRecord[] {
  const bulkCutoffs = playback
    .answered("workflow.run.purge")
    .map((call) => playback.readStamp(readString(call, "olderThan")));
  const runs = runsBeforeBulkDeletes(playback.answered);
  return runs.filter((run) => !bulkCutoffs.some((cutoff) => isBulkDeletable(run, cutoff, runs)));
}

/** The runs with every answered write applied except the bulk deletes, newest first. */
export function runsBeforeBulkDeletes(answered: AnsweredRequests): readonly WorkflowRunRecord[] {
  const deleted = answered("workflow.run.delete").map((call) => readMember(call, "workflowRunId"));
  const started = answered("workflow.run.start").map((call, index) =>
    mintedRun(
      mintedRunId("start", index),
      readString(call, "workflowVersionId") as WorkflowVersionId,
      {
        mode: "manual",
        triggerKind: "trigger.manual",
      },
    ),
  );
  // A retry runs its source's version and keeps the trigger kind its source started on.
  const retried = answered("workflow.run.retry").map((call, index) => {
    const source = sourceRun(call, [...WORKFLOW_RUN_RECORDS, ...started]).read;
    return mintedRun(mintedRunId("retry", index), source.workflowVersionId, {
      mode: "retry",
      triggerKind: source.triggerKind,
      sessionId: source.sessionId,
    });
  });
  // A re-run runs its source's version again, in the mode and trigger kind it started on; its
  // source may be a run minted before it.
  const reruns: WorkflowRunRecord[] = [];
  for (const [index, call] of answered("workflow.run.rerun").entries()) {
    const source = sourceRun(call, [
      ...WORKFLOW_RUN_RECORDS,
      ...started,
      ...retried,
      ...reruns,
    ]).read;
    reruns.push(
      mintedRun(mintedRunId("rerun", index), source.workflowVersionId, {
        mode: source.mode,
        triggerKind: source.triggerKind,
        sessionId: source.sessionId,
      }),
    );
  }
  const minted = [...started, ...retried, ...reruns].reverse();
  return [...minted, ...WORKFLOW_RUN_RECORDS]
    .map((run) => applyWrites(run, answered))
    .filter((run) => !deleted.includes(run.read.workflowRunId));
}

function applyWrites(run: WorkflowRunRecord, answered: AnsweredRequests): WorkflowRunRecord {
  const id = run.read.workflowRunId;
  const forRun = (call: string): readonly unknown[] =>
    answered(call).filter((request) => readMember(request, "workflowRunId") === id);
  let applied = run;
  for (const answer of forRun("workflow.gate.resolve")) {
    const decision = readMember(answer, "decision") === "approved" ? "approved" : "rejected";
    const executionIndex = readMember(answer, "executionIndex");
    applied =
      typeof executionIndex === "number"
        ? settleWait(applied, executionIndex, { kind: decision })
        : decideChain(applied, decision);
  }
  for (const answer of forRun("workflow.humanForm.submit")) {
    applied = settleWait(applied, readMember(answer, "executionIndex") as number, {
      kind: "answered",
      json: readMember(answer, "fields"),
    });
  }
  for (const answer of answered("question.resolve")) {
    applied = answerQuestion(applied, answer);
  }
  if (forRun("workflow.run.resume").length > 0 && isParked(applied)) {
    applied = resumed(applied);
  }
  if (forRun("workflow.run.cancel").length > 0 && applied.read.status !== "succeeded") {
    applied = canceled(applied);
  }
  const keep = forRun("workflow.run.keep.update").at(-1);
  const fixed = forRun("workflow.fixSession.create").length > 0;
  return {
    ...applied,
    read: {
      ...applied.read,
      ...(keep === undefined ? {} : { keep: readMember(keep, "keep") === true }),
      ...(fixed ? { fixSessionId: WORKFLOW_FIX_SESSION } : {}),
    },
  };
}

function settleWait(
  run: WorkflowRunRecord,
  executionIndex: number,
  answer: { kind: ApprovalDecision } | { kind: "answered"; json: unknown },
): WorkflowRunRecord {
  const steps = run.read.steps.map((step): WorkflowStep => {
    if (step.executionIndex !== executionIndex || step.status !== "waiting") {
      return step;
    }
    if (step.inputRef.kind !== "inline") throw new Error("Seeded waits need inline input.");
    const input = step.inputRef.items;
    const output =
      answer.kind === "answered"
        ? singleOutput({
            kind: "inline",
            items: [
              { json: answer.json, ...(input.length > 0 ? { pairedItem: { item: 0 } } : {}) },
            ],
          })
        : {
            outputRef: {
              kind: "inline" as const,
              items: input.map((value, item) => ({ ...value, pairedItem: { item } })),
            },
            outputItemCounts: answer.kind === "approved" ? [input.length, 0] : [0, input.length],
          };
    return {
      ...withoutWait(step, "succeeded"),
      ...output,
      finishedAt: NOW,
      resolution: { kind: answer.kind, at: NOW },
    };
  });
  const { finishedAt: _finished, error: _error, review: _review, ...read } = run.read;
  return { ...run, read: { ...read, status: "running", steps } };
}

/**
 * The chain's question on its first run through `workflow.gate.resolve` without an execution.
 * `approved` starts the held step's child, so the step runs on, and `rejected` cancels the run,
 * with the decision kept for the question's receipt.
 */
function decideChain(run: WorkflowRunRecord, decision: ApprovalDecision): WorkflowRunRecord {
  if (run.read.chainRoot === undefined) {
    throw new Error("The chain question has no first run.");
  }
  const decided: WorkflowRunRecord = {
    ...run,
    read: {
      ...run.read,
      chainQuestion: {
        state: "answered",
        decision,
        runCount: run.read.chainRoot.runCount,
        answeredAt: NOW,
      },
    },
  };
  if (decision === "rejected") {
    return canceled(decided);
  }
  const steps = decided.read.steps.map(
    (step): WorkflowStep => (step.waitCause === "chain" ? withoutWait(step, "running") : step),
  );
  const { finishedAt: _finished, error: _error, review: _review, ...read } = decided.read;
  return { ...decided, read: { ...read, status: "running", steps } };
}

/** One `question.resolve` applied to a run: the reply wait holding that question is answered. */
function answerQuestion(run: WorkflowRunRecord, answer: unknown): WorkflowRunRecord {
  const questionId = readMember(answer, "questionId");
  const replyStep = run.read.steps.find(
    (step) => step.status === "waiting" && step.question?.questionId === questionId,
  );
  if (replyStep === undefined) return run;
  const answers = readMember(answer, "answers");
  if (!Array.isArray(answers) || readMember(answers[0], "kind") !== "typed") {
    throw new Error("A workflow reply needs a typed answer.");
  }
  const reply = readString(answers[0], "text");
  return settleWait(run, replyStep.executionIndex, { kind: "answered", json: { reply } });
}

/**
 * A step with its wait taken off, moved to a status that does not wait: no cause, spent account,
 * instants, question or process exit.
 */
export function withoutWait(
  step: WorkflowStep,
  status: Exclude<WorkflowStepStatus, "waiting">,
): Exclude<WorkflowStep, { status: "waiting" }> {
  const {
    status: _status,
    waitCause: _cause,
    waitAccount: _account,
    resumeAt: _resume,
    waitDeadlineAt: _deadline,
    question: _question,
    prompt: _prompt,
    processExit: _exit,
    ...rest
  }: WorkflowStep & { prompt?: string } = step;
  return { ...rest, status };
}

function resumed(run: WorkflowRunRecord): WorkflowRunRecord {
  const steps = run.read.steps.map((step): WorkflowStep => {
    if (step.status !== "waiting") {
      return step;
    }
    return withoutWait(step, "running");
  });
  const parked = steps.findLast((step) => step.status === "failed" || step.status === "stopped");
  if (parked !== undefined) {
    const {
      finishedAt: _stepFinished,
      error: _stepError,
      ...again
    } = withoutWait(parked, "running");
    steps.push({
      ...again,
      attempt: parked.attempt + 1,
      executionIndex: steps.length,
      startedAt: NOW,
    });
  }
  const { finishedAt: _finished, error: _error, review: _review, ...read } = run.read;
  const { durationMs: _duration, ...rest } = run;
  return { ...rest, read: { ...read, status: "running", steps } };
}

function canceled(run: WorkflowRunRecord): WorkflowRunRecord {
  if (run.read.status === "canceled") {
    return run;
  }
  const steps = run.read.steps.map((step): WorkflowStep => {
    if (step.status !== "running" && step.status !== "waiting") {
      return step;
    }
    return { ...withoutWait(step, "canceled"), finishedAt: NOW };
  });
  const { liveStep: _live, ...read } = run.read;
  return {
    ...run,
    durationMs: run.startedMinutesAgo * 60_000,
    read: {
      ...read,
      status: "canceled",
      steps,
      finishedAt: NOW,
      ...(read.executionContextCaptured ? { review: { state: "pinned", epoch: 1 } as const } : {}),
    },
  };
}

/** The run an answered retry or re-run names, which the daemon checked exists before answering. */
function sourceRun(call: unknown, runs: readonly WorkflowRunRecord[]): WorkflowRunRecord {
  const workflowRunId = readString(call, "workflowRunId");
  const source = runs.find((run) => run.read.workflowRunId === workflowRunId);
  if (source === undefined) {
    throw new RangeError(`an answered act names run ${workflowRunId}, which no run is`);
  }
  return source;
}

function mintedRun(
  workflowRunId: WorkflowRunId,
  workflowVersionId: WorkflowVersionId,
  started: {
    readonly mode: WorkflowRunMode;
    readonly triggerKind: WorkflowTriggerKind;
    /** The session the run lives in; the workflow's own unless the act names another. */
    readonly sessionId?: SessionId;
  },
): WorkflowRunRecord {
  const definition = SAVED_WORKFLOWS.find((candidate) =>
    candidate.versions.some((version) => version.versionId === workflowVersionId),
  );
  if (definition === undefined) {
    throw new RangeError(`a minted run names ${workflowVersionId}, which no saved workflow has`);
  }
  const definitionId = definition.summary.id;
  const workflowName = definition.summary.name;
  return {
    definitionName: workflowName,
    startedMinutesAgo: 0,
    read: {
      workflowRunId,
      sessionId: started.sessionId ?? WORKFLOW_OWN_SESSION,
      definitionId,
      workflowVersionId,
      status: "new",
      mode: started.mode,
      triggerKind: started.triggerKind,
      startedBy: WORKFLOW_STARTED_BY_PERSON,
      chainRoot: { runId: workflowRunId, definitionId, workflowName, startedAt: NOW, runCount: 1 },
      executionContextCaptured: true,
      keep: false,
      steps: [],
      startedAt: NOW,
      edgeItemCounts: [],
    },
  };
}

/**
 * A delete is refused while the run is unfinished, or while a later run in the chain it started
 * is unfinished. This includes runs parked on failed or stopped steps.
 */
export function isDeleteRefused(
  run: WorkflowRunRecord,
  runs: readonly WorkflowRunRecord[],
): boolean {
  const isHeldByLaterRun = runs.some(
    (later) =>
      later.read.chainRoot?.runId === run.read.workflowRunId &&
      later.read.workflowRunId !== run.read.workflowRunId &&
      later.read.finishedAt === undefined,
  );
  return run.read.finishedAt === undefined || isHeldByLaterRun;
}

/** Whether a bulk delete at this cutoff takes the run from `runs`: older, not kept, not refused. */
export function isBulkDeletable(
  run: WorkflowRunRecord,
  cutoffMs: number,
  runs: readonly WorkflowRunRecord[],
): boolean {
  return startedAtMs(run) < cutoffMs && !run.read.keep && !isDeleteRefused(run, runs);
}

/** When the run started, as epoch milliseconds on the playback's clock. */
export function startedAtMs(run: WorkflowRunRecord): number {
  return WORKFLOW_FIXTURE_NOW_MS - run.startedMinutesAgo * 60_000;
}

/** The digit that tells apart the runs a start, a retry and a re-run mint. */
const MINTED_RUN_STEMS = { start: "6", retry: "7", rerun: "8" } as const;

/** The id the fixture daemon gives the run a start, a retry or a re-run mints, by its order. */
export function mintedRunId(kind: keyof typeof MINTED_RUN_STEMS, index: number): WorkflowRunId {
  const stem = MINTED_RUN_STEMS[kind];
  const serial = String(index).padStart(3, "0");
  return `019b7a30-0280-75e5-8510-ada11a5a${stem}${serial}` as WorkflowRunId;
}
