// What the workflows screens are answered with: the runs table and its attention section, one
// run's page and its steps, the step form, and every act the run page and the Runs tab send. The
// runs are the machine's, not a session's, so a scenario that plays a session spreads these into
// its own replies, beside the provider-account registry the paying account is named from.
//
// The acts behave as the daemon's do: an approval or a form answered elsewhere leaves the
// attention section and moves its run on, a cancel ends a run that has not ended and replays on a
// canceled one, a resume lifts a wait, a delete refuses a run that is still going, Keep sticks, a
// started, retried or re-run run reads back as new, and the start hold opens the live stream with
// its current state. Each act pushes a run change on `workflow.subscribe`, as the daemon's
// projector does.

import {
  WORKFLOW_NODE_KIND_NAMES,
  type WorkflowKindListResponse,
  type WorkflowNodeKindSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import type { WORKFLOW_NOTICE_STREAM } from "#shared/daemon/streams.js";
import type {
  WorkflowRunListCursor,
  WorkflowRunListResponse,
} from "@ai-sidekicks/contracts/workflow/run/list";
import type {
  WorkflowRunDeleteResponse,
  WorkflowRunKeepSet,
  WorkflowRunPurgePreviewResponse,
  WorkflowRunPurgeResponse,
} from "@ai-sidekicks/contracts/workflow/run/retention";
import type {
  WorkflowRunAttentionEntry,
  WorkflowRunAttentionListResponse,
} from "@ai-sidekicks/contracts/workflow/run/attention";
import type { WorkflowNodeId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionListResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type {
  WorkflowVersionListEntry,
  WorkflowVersionListResponse,
  WorkflowVersionReadResponse,
} from "@ai-sidekicks/contracts/workflow/definition/versions";
import type { WorkflowPinDataUpdateResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import {
  WORKFLOW_INVALID_TRANSITION_CODE,
  WORKFLOW_RUN_NOT_CANCELABLE_CODE,
  WORKFLOW_RUN_RESUME_NOT_PARKED_CODE,
  WORKFLOW_RUN_STILL_RUNNING_CODE,
  type WorkflowRunStillRunningDetails,
  type WorkflowRunCancelResponse,
  type WorkflowRunResumeResponse,
  type WorkflowRunRetryResponse,
  type WorkflowRunStartResponse,
} from "@ai-sidekicks/contracts/workflow/run/control";
import {
  WORKFLOW_RUN_NOT_FOUND_CODE,
  WORKFLOW_STEP_NOT_FOUND_CODE,
} from "@ai-sidekicks/contracts/workflow/run/failures";
import type { WorkflowGateResolutionId } from "@ai-sidekicks/contracts/workflow/run/gate-resolution";
import type { WorkflowNewRunHoldState } from "@ai-sidekicks/contracts/workflow/run/new-run-hold";
import {
  WORKFLOW_RUN_NOT_DELETABLE_CODE,
  type WorkflowRunReadResponse,
} from "@ai-sidekicks/contracts/workflow/run/records";
import type { WorkflowSubscribeNotification } from "@ai-sidekicks/contracts/workflow/subscription";
import {
  WORKFLOW_HUMAN_FORM_REVISION_STALE_CODE,
  WORKFLOW_STEP_NOT_WAITING_CODE,
  type WorkflowFixSessionCreateResponse,
  type WorkflowGateResolveResponse,
  type WorkflowHumanFormDraftUpdateResponse,
  type WorkflowHumanFormPathAnswer,
  type WorkflowHumanFormReadResponse,
  type WorkflowHumanFormSubmitResponse,
  type WorkflowStepReadResponse,
} from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type { QuestionId, QuestionResolveResponse } from "@ai-sidekicks/contracts/question";
import type {
  ScenarioNotice,
  ScenarioOpeningNotice,
  ScenarioRefusalEnvelope,
  ScenarioReply,
} from "#renderer/services/daemon/scenario/reply.fixture.js";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { minutesAgo } from "./clock.js";
import { SAVED_WORKFLOWS } from "./definitions.js";
import { WORKFLOW_RUN_RECORDS, isGoing, isParked, summaryOfRun } from "./run/records.js";
import {
  WORKFLOW_FIX_SESSION,
  WORKFLOW_FORM_PROMPT,
  WORKFLOW_OWN_SESSION,
  WORKFLOW_SPENT_ACCOUNT,
  type WorkflowRunRecord,
} from "./run/seeds.js";
import {
  NOW,
  currentRuns,
  isBulkDeletable,
  isDeleteRefused,
  mintedRunId,
  runsBeforeBulkDeletes,
  startedAtMs,
  type WorkflowPlayback,
} from "./run/writes.js";
import { readMember, readString } from "../requests.js";

/** The stream every run change is pushed on, typed by its one name so a rename fails the build. */
const WORKFLOW_STREAM: typeof WORKFLOW_NOTICE_STREAM = "workflow.subscribe";

/** How many starts wait behind the hold while it is on. */
const STARTS_WAITING_WHILE_HELD = 3;

/** How long the fixture daemon takes to read a run list, a run or a step's form. */
export const WORKFLOW_READ_LATENCY_MS = 120;

// The saved workflows in this playback are chains, each with one main port on either side.
function kindList(): WorkflowKindListResponse {
  const kinds = new Map<string, WorkflowNodeKindSpec>();
  for (const record of SAVED_WORKFLOWS) {
    for (const { document } of record.versions) {
      for (const { kind, kindVersion } of [document.trigger, ...document.nodes]) {
        if (kinds.has(kind)) continue;
        const displayName = WORKFLOW_NODE_KIND_NAMES[kind as keyof typeof WORKFLOW_NODE_KIND_NAMES];
        const category = kind.slice(0, kind.indexOf(".")) as WorkflowNodeKindSpec["category"];
        kinds.set(kind, {
          kind,
          version: kindVersion,
          displayName,
          category,
          description: displayName,
          icon: category === "agent" ? "agent" : "workflow",
          inputs:
            category === "trigger" ? [] : [{ type: "main", id: "inputs/main/0", label: "Input" }],
          outputs: [{ type: "main", id: "outputs/main/0", label: "Output" }],
          outputsDeriveFromParams: false,
          params: [],
        });
      }
    }
  }
  return { kinds: [...kinds.values()] };
}

/** Every call the workflows screens make, and what each is answered with. */
export const WORKFLOW_REPLIES: readonly ScenarioReply[] = [
  { call: "workflow.kind.list", result: kindList() },
  {
    call: "workflow.definition.list",
    resultFor: (_request, _at, _ordinal, answered, readStamp) =>
      definitionList({ answered, readStamp }),
  },
  { call: "workflow.version.list", resultFor: answerVersionChain },
  { call: "workflow.version.read", resultFor: answerVersionRead },
  {
    call: "workflow.run.list",
    afterMs: WORKFLOW_READ_LATENCY_MS,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerRunList(request, { answered, readStamp }),
  },
  {
    call: "workflow.run.read",
    afterMs: WORKFLOW_READ_LATENCY_MS,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerRunRead(request, { answered, readStamp }),
  },
  {
    call: "workflow.run.attention.list",
    resultFor: (_request, _at, _ordinal, answered, readStamp) =>
      answerAttention({ answered, readStamp }),
  },
  {
    call: "workflow.step.read",
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerStepRead(request, { answered, readStamp }),
  },
  {
    call: "workflow.humanForm.read",
    afterMs: WORKFLOW_READ_LATENCY_MS,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerFormRead(request, { answered, readStamp }),
  },
  {
    call: "workflow.humanForm.draft.update",
    resultFor: (
      request,
      _at,
      _ordinal,
      answered,
      readStamp,
    ): WorkflowHumanFormDraftUpdateResponse => ({
      revision: formDrafts(request, { answered, readStamp }).length + 1,
      savedAt: NOW,
    }),
  },
  {
    call: "workflow.humanForm.submit",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerFormSubmit(request, { answered, readStamp }),
    noticesFor: stepAnswered,
  },
  {
    call: "workflow.gate.resolve",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerGate(request, { answered, readStamp }),
    noticesFor: stepAnswered,
  },
  {
    call: "workflow.run.cancel",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerCancel(request, { answered, readStamp }),
    noticesFor: runChanged,
  },
  {
    call: "workflow.run.resume",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerResume(request, { answered, readStamp }),
    noticesFor: runChanged,
  },
  {
    call: "workflow.run.start",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered): WorkflowRunStartResponse => ({
      workflowRunId: mintedRunId("start", answered("workflow.run.start").length),
      sessionId: WORKFLOW_OWN_SESSION,
      status: "new",
    }),
    noticesFor: (_request, answer) => runChanged(answer),
  },
  {
    call: "workflow.run.retry",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerRetry(request, { answered, readStamp }),
    noticesFor: (_request, answer) => runChanged(answer),
  },
  {
    call: "workflow.run.rerun",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerRerun(request, { answered, readStamp }),
    // The change pushed is the new run's; the run re-run is left as it was.
    noticesFor: (_request, answer) => runChanged(answer),
  },
  {
    call: "workflow.run.keep.update",
    resultFor: (request): WorkflowRunKeepSet => ({
      workflowRunId: readString(request, "workflowRunId") as WorkflowRunKeepSet["workflowRunId"],
      keep: readMember(request, "keep") === true,
    }),
    noticesFor: runChanged,
  },
  {
    call: "workflow.run.delete",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerRunDelete(request, { answered, readStamp }),
    noticesFor: (request) => runsRemoved(readString(request, "workflowRunId") as WorkflowRunId),
  },
  {
    call: "workflow.run.purge.preview",
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerDeletePreview(request, { answered, readStamp }),
  },
  {
    call: "workflow.run.purge",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp): WorkflowRunPurgeResponse => ({
      deletedCount: runsOlderThan(request, { answered, readStamp }).length,
    }),
    noticesFor: (request, answer) =>
      readMember(answer, "deletedCount") === 0 ? [] : bulkRunsRemoved(request),
  },
  {
    call: "workflow.newRunHold.update",
    resultFor: (request): WorkflowNewRunHoldState => holdState(readMember(request, "held")),
    noticesFor: (_request, answer) => [
      { stream: WORKFLOW_STREAM, afterMs: 0, payloadAtDelivery: () => newRunHoldFrame(answer) },
    ],
  },
  {
    call: "workflow.fixSession.create",
    afterMs: 200,
    resultFor: (request, _at, _ordinal, answered, readStamp) =>
      answerFixSession(request, { answered, readStamp }),
    noticesFor: runChanged,
  },
  {
    call: "question.resolve",
    afterMs: 200,
    resultFor: (request): QuestionResolveResponse => ({
      questionId: readString(request, "questionId") as QuestionId,
      state: "answered",
    }),
    noticesFor: questionAnswered,
  },
  {
    call: "workflow.pinData.update",
    resultFor: (request): WorkflowPinDataUpdateResponse => ({
      definitionId: readString(
        request,
        "definitionId",
      ) as WorkflowPinDataUpdateResponse["definitionId"],
      nodeId: readString(request, "nodeId") as WorkflowNodeId,
      pinned: Array.isArray(readMember(request, "items")),
    }),
  },
];

/** The frame `workflow.subscribe` opens with: the start hold as the last answered write left it. */
export const WORKFLOW_OPENING_NOTICES: readonly ScenarioOpeningNotice[] = [
  {
    stream: WORKFLOW_STREAM,
    payloadAtOpen: (answered) => {
      const lastHold = answered("workflow.newRunHold.update").at(-1);
      return newRunHoldFrame(holdState(readMember(lastHold, "held")));
    },
  },
];

function definitionList(playback: WorkflowPlayback): WorkflowDefinitionListResponse {
  const runs = currentRuns(playback);
  const definitions = SAVED_WORKFLOWS.map(({ summary }) => {
    const history = runs
      .filter(({ read }) => read.definitionId === summary.id)
      .map(({ read }) => read)
      .sort(
        (a, b) =>
          compareInstants(parseInstant(a.startedAt), parseInstant(b.startedAt), "newest-first") ||
          b.workflowRunId.localeCompare(a.workflowRunId),
      );
    const latest = history[0];
    // Stable sorting keeps the most recent start first when two runs finished together.
    const finished = history
      .filter((run) => run.finishedAt !== undefined)
      .sort((a, b) =>
        compareInstants(
          parseInstant(a.finishedAt ?? ""),
          parseInstant(b.finishedAt ?? ""),
          "newest-first",
        ),
      )[0];
    return {
      ...summary,
      runCount: history.length,
      lastTerminalRunFailed: finished?.status === "failed",
      ...(latest === undefined
        ? {}
        : {
            lastRun: {
              workflowRunId: latest.workflowRunId,
              status: latest.status,
              startedAt: latest.startedAt,
            },
          }),
    };
  });
  return { definitions };
}

function answerVersionChain(request: unknown): WorkflowVersionListResponse | undefined {
  const versionId = readString(request, "workflowVersionId");
  const definition = SAVED_WORKFLOWS.find((candidate) =>
    candidate.versions.some((version) => version.versionId === versionId),
  );
  if (definition === undefined) {
    return undefined;
  }
  const [first, ...rest] = definition.versions.map(
    (version, index): WorkflowVersionListEntry => ({
      workflowVersionId: version.versionId,
      versionNumber: index + 1,
      contentHash: `b3:${String(index + 1).padStart(8, "0")}`,
      createdAt: minutesAgo(60 * 24 * (definition.versions.length - index)),
      savedBy: { kind: "user" },
      ...(index === 0
        ? {}
        : {
            changesFromPrevious: {
              nodesAdded: 0,
              nodesRemoved: 0,
              nodesChanged: 1,
              edgesAdded: 0,
              edgesRemoved: 0,
            },
          }),
    }),
  );
  if (first === undefined) {
    throw new RangeError(`${definition.summary.name} holds no saved version`);
  }
  return { definitionId: definition.summary.id, versions: [first, ...rest] };
}

function answerVersionRead(request: unknown): WorkflowVersionReadResponse | undefined {
  const definition = SAVED_WORKFLOWS.find(
    (candidate) => candidate.summary.id === readString(request, "definitionId"),
  );
  const versionNumber = readMember(request, "versionNumber");
  const version =
    typeof versionNumber === "number" ? definition?.versions[versionNumber - 1] : undefined;
  if (definition === undefined || version === undefined || typeof versionNumber !== "number") {
    return undefined;
  }
  return {
    definitionId: definition.summary.id,
    versionNumber,
    workflowVersionId: version.versionId,
    contentHash: `b3:${String(versionNumber).padStart(8, "0")}`,
    document: version.document,
    packageWarnings: [],
    createdAt: minutesAgo(60 * 24),
  };
}

function answerRunList(request: unknown, playback: WorkflowPlayback): WorkflowRunListResponse {
  const statuses = readMember(request, "status");
  const triggerKinds = readMember(request, "triggerKind");
  const definitionId = readMember(request, "definitionId");
  const versionId = readMember(request, "workflowVersionId");
  const after = readMember(request, "startedAfter");
  const runs = currentRuns(playback)
    .filter(
      (run) =>
        (!Array.isArray(statuses) || statuses.includes(run.read.status)) &&
        (!Array.isArray(triggerKinds) || triggerKinds.includes(run.read.triggerKind)) &&
        (definitionId === undefined || run.read.definitionId === definitionId) &&
        (versionId === undefined || run.read.workflowVersionId === versionId) &&
        (typeof after !== "string" || startedAtMs(run) >= playback.readStamp(after)),
    )
    // Newest first, as the daemon lists them.
    .toSorted((left, right) => left.startedMinutesAgo - right.startedMinutesAgo)
    .map(summaryOfRun);
  // The cursor names the last run of the page before, opaque to the screen as the daemon's is, so
  // a run that starts while the screen pages through shifts no page.
  const cursor = readMember(request, "cursor");
  const limit = readMember(request, "limit");
  const start =
    typeof cursor === "string"
      ? runs.findIndex((run) => runListCursorAfter(run.workflowRunId) === cursor) + 1
      : 0;
  const end = typeof limit === "number" ? start + limit : runs.length;
  const page = runs.slice(start, end);
  const last = page.at(-1);
  return {
    runs: page,
    ...(end < runs.length && last !== undefined
      ? { nextCursor: runListCursorAfter(last.workflowRunId) }
      : {}),
    totalCount: runs.length,
  };
}

/** The cursor of the page that starts after `workflowRunId`, in the fixture daemon's own format. */
function runListCursorAfter(workflowRunId: WorkflowRunId): WorkflowRunListCursor {
  return `after:${workflowRunId}` as WorkflowRunListCursor;
}

function answerRunRead(request: unknown, playback: WorkflowPlayback): WorkflowRunReadResponse {
  return requireRun(request, playback).read;
}

function answerAttention(playback: WorkflowPlayback): WorkflowRunAttentionListResponse {
  const waiting = currentRuns(playback)
    .filter(isGoing)
    .flatMap((run) => {
      const step = run.read.steps.find((candidate) => candidate.status === "waiting");
      return step?.waitCause === undefined ? [] : [{ run, step, cause: step.waitCause }];
    })
    .sort((left, right) => right.run.startedMinutesAgo - left.run.startedMinutesAgo);
  const accountWaits = waiting.filter((entry) => entry.cause === "account");
  const accountLines: WorkflowRunAttentionEntry[] =
    accountWaits.length === 0
      ? []
      : [
          {
            kind: "account",
            account: WORKFLOW_SPENT_ACCOUNT,
            affectedRunCount: accountWaits.length,
            waitingSince: accountWaits[0]?.step.startedAt ?? NOW,
            ...(accountWaits[0]?.step.resumeAt === undefined
              ? {}
              : { resumeAt: accountWaits[0].step.resumeAt }),
          },
        ];
  const runLines = waiting.flatMap((entry): WorkflowRunAttentionEntry[] =>
    entry.cause === "account" || entry.cause === "timer"
      ? []
      : [
          {
            kind: "run",
            workflowRunId: entry.run.read.workflowRunId,
            workflowName: entry.run.definitionName,
            waitCause: entry.cause,
            waitingStepName: nodeNameOf(entry.run, entry.step.nodeId),
            waitingSince: entry.step.startedAt,
          },
        ],
  );
  return { entries: [...accountLines, ...runLines], waitingOnPersonCount: runLines.length };
}

/** The name the run's pinned version gives a node; a node it lacks is a broken fixture. */
function nodeNameOf(run: WorkflowRunRecord, nodeId: string): string {
  const document = SAVED_WORKFLOWS.find(
    (definition) => definition.summary.id === run.read.definitionId,
  )?.versions.find((version) => version.versionId === run.read.workflowVersionId)?.document;
  const node = [document?.trigger, ...(document?.nodes ?? [])].find(
    (candidate) => candidate?.id === nodeId,
  );
  if (node === undefined) {
    throw new Error(`${run.read.workflowVersionId} has no node ${nodeId}`);
  }
  return node.name;
}

function answerStepRead(request: unknown, playback: WorkflowPlayback): WorkflowStepReadResponse {
  const step = requireStep(request, playback);
  const which = readString(request, "which") as WorkflowStepReadResponse["which"];
  const payload =
    which === "input" ? step.inputRef : which === "output" ? step.outputRef : step.logRef;
  return { nodeId: step.nodeId, executionIndex: step.executionIndex, which, payload };
}

function formDrafts(request: unknown, playback: WorkflowPlayback): readonly unknown[] {
  const step = requireWaitingStep(request, playback, "form");
  return playback
    .answered("workflow.humanForm.draft.update")
    .filter(
      (draft) =>
        readMember(draft, "workflowRunId") === step.workflowRunId &&
        readMember(draft, "executionIndex") === step.executionIndex,
    );
}

function answerFormRead(
  request: unknown,
  playback: WorkflowPlayback,
): WorkflowHumanFormReadResponse {
  const drafts = formDrafts(request, playback);
  const lastDraft = drafts.at(-1);
  const formState = readMember(lastDraft, "formState");
  const paths = readMember(lastDraft, "paths");
  return {
    prompt: WORKFLOW_FORM_PROMPT,
    fields: [
      { id: "version", label: "Version", type: "string", required: true },
      {
        id: "channel",
        label: "Channel",
        type: "select",
        required: true,
        options: [
          { value: "stable", label: "Stable" },
          { value: "beta", label: "Beta" },
        ],
      },
      { id: "notes", label: "Notes", type: "text", required: true },
      {
        id: "highlights",
        label: "Highlight",
        type: "collection",
        multiple: true,
        fields: [{ id: "summary", label: "Summary", type: "string", required: true }],
      },
      { id: "rollout", label: "Rollout percent", type: "number", help: "From 1 to 100." },
      { id: "announce", label: "Announce in chat", type: "boolean", default: false },
      {
        id: "announcement",
        label: "Announcement",
        type: "text",
        showWhen: { announce: [true] },
      },
    ],
    formRevision: 0,
    ...(typeof formState === "object" && formState !== null
      ? {
          draft: {
            formState: formState as Record<string, unknown>,
            ...(Array.isArray(paths) ? { paths: paths as WorkflowHumanFormPathAnswer[] } : {}),
            revision: drafts.length,
            savedAt: NOW,
          },
        }
      : {}),
  };
}

function answerFormSubmit(
  request: unknown,
  playback: WorkflowPlayback,
): WorkflowHumanFormSubmitResponse {
  requireWaitingStep(request, playback, "form");
  if (readMember(request, "expectedRevision") !== 0) {
    throw refusal(
      WORKFLOW_HUMAN_FORM_REVISION_STALE_CODE,
      "This form was answered from somewhere else first.",
    );
  }
  return { submittedAt: NOW };
}

function answerGate(request: unknown, playback: WorkflowPlayback): WorkflowGateResolveResponse {
  if (readMember(request, "executionIndex") === undefined) {
    if (requireRun(request, playback).read.chainQuestion?.state !== "open") {
      throw refusal(WORKFLOW_STEP_NOT_WAITING_CODE, "This chain's question is already answered.");
    }
  } else {
    requireWaitingStep(request, playback, "approval");
  }
  return {
    gateResolutionId: gateResolutionIdOf(playback.answered("workflow.gate.resolve").length),
    decidedAt: NOW,
  };
}

/** The id the fixture daemon gives the gate answer at `index`, by its order: a UUID. */
function gateResolutionIdOf(index: number): WorkflowGateResolutionId {
  return `019b7a30-0280-75e5-8510-ada11a5a9${String(index).padStart(3, "0")}` as WorkflowGateResolutionId;
}

function answerCancel(request: unknown, playback: WorkflowPlayback): WorkflowRunCancelResponse {
  const run = requireRun(request, playback);
  const status = run.read.status;
  if (status !== "canceled" && run.read.finishedAt !== undefined) {
    throw refusal(WORKFLOW_RUN_NOT_CANCELABLE_CODE, "This run has already ended.");
  }
  return {
    workflowRunId: run.read.workflowRunId,
    status: "canceled",
    canceledEventId: `cancel-${run.read.workflowRunId}`,
    alreadyCanceled: status === "canceled",
  };
}

function answerResume(request: unknown, playback: WorkflowPlayback): WorkflowRunResumeResponse {
  const run = requireRun(request, playback);
  if (!isParked(run)) {
    throw refusal(WORKFLOW_RUN_RESUME_NOT_PARKED_CODE, "This run is not waiting on anything.");
  }
  return { workflowRunId: run.read.workflowRunId, status: "running" };
}

function answerRetry(request: unknown, playback: WorkflowPlayback): WorkflowRunRetryResponse {
  const run = requireRun(request, playback);
  const fromNodeId = readString(request, "fromNodeId");
  if (isGoing(run)) {
    const details = { reason: "sourceRunning" } satisfies WorkflowRunStillRunningDetails;
    throw refusal(WORKFLOW_RUN_STILL_RUNNING_CODE, "This run is still going.", details);
  }
  const latest = run.read.steps.findLast((step) => step.nodeId === fromNodeId);
  if (latest === undefined) {
    throw refusal(WORKFLOW_STEP_NOT_FOUND_CODE, "No step of that node ran.");
  }
  if (latest.status !== "failed" && latest.status !== "stopped") {
    throw refusal(WORKFLOW_INVALID_TRANSITION_CODE, "The latest step did not fail or stop.");
  }
  return {
    workflowRunId: mintedRunId("retry", playback.answered("workflow.run.retry").length),
    sourceWorkflowRunId: run.read.workflowRunId,
    status: "new",
  };
}

function answerRerun(request: unknown, playback: WorkflowPlayback): WorkflowRunStartResponse {
  const run = requireRun(request, playback);
  return {
    workflowRunId: mintedRunId("rerun", playback.answered("workflow.run.rerun").length),
    sessionId: run.read.sessionId,
    status: "new",
  };
}

function answerRunDelete(request: unknown, playback: WorkflowPlayback): WorkflowRunDeleteResponse {
  const run = requireRun(request, playback);
  if (isDeleteRefused(run, currentRuns(playback))) {
    throw refusal(WORKFLOW_RUN_NOT_DELETABLE_CODE, "Cancel it first.");
  }
  return { workflowRunId: run.read.workflowRunId, deleted: true };
}

function answerDeletePreview(
  request: unknown,
  playback: WorkflowPlayback,
): WorkflowRunPurgePreviewResponse {
  const cutoffMs = playback.readStamp(readString(request, "olderThan"));
  const runs = currentRuns(playback);
  const older = runs.filter((run) => startedAtMs(run) < cutoffMs);
  return {
    deleteCount: runsOlderThan(request, playback).length,
    keptCount: older.filter((run) => run.read.keep && !isDeleteRefused(run, runs)).length,
    waitingCount: older.filter(isParked).length,
  };
}

function answerFixSession(
  request: unknown,
  playback: WorkflowPlayback,
): WorkflowFixSessionCreateResponse {
  const step = requireStep(request, playback);
  if (step.status !== "failed") {
    throw refusal(WORKFLOW_INVALID_TRANSITION_CODE, "Only a step that failed can be fixed.");
  }
  return { sessionId: WORKFLOW_FIX_SESSION };
}

function runsOlderThan(request: unknown, playback: WorkflowPlayback): readonly WorkflowRunRecord[] {
  const cutoffMs = playback.readStamp(readString(request, "olderThan"));
  const runs = currentRuns(playback);
  return runs.filter((run) => isBulkDeletable(run, cutoffMs, runs));
}

function requireRun(request: unknown, playback: WorkflowPlayback): WorkflowRunRecord {
  const run = currentRuns(playback).find(
    (candidate) => candidate.read.workflowRunId === readMember(request, "workflowRunId"),
  );
  if (run === undefined) {
    throw refusal(WORKFLOW_RUN_NOT_FOUND_CODE, "No run has that id.");
  }
  return run;
}

function requireStep(request: unknown, playback: WorkflowPlayback, isGate = false): WorkflowStep {
  const step = requireRun(request, playback).read.steps.find(
    (candidate) =>
      candidate.executionIndex === readMember(request, "executionIndex") &&
      (isGate ||
        (candidate.nodeId === readMember(request, "nodeId") &&
          candidate.attempt === readMember(request, "attempt"))),
  );
  if (step === undefined) {
    throw refusal(WORKFLOW_STEP_NOT_FOUND_CODE, "No step has that address in this run.");
  }
  return step;
}

function requireWaitingStep(
  request: unknown,
  playback: WorkflowPlayback,
  cause: "approval" | "form",
): WorkflowStep {
  const step = requireStep(request, playback, cause === "approval");
  if (step.waitCause !== cause) {
    throw refusal(WORKFLOW_STEP_NOT_WAITING_CODE, "This step is no longer waiting.");
  }
  return step;
}

function runChanged(request: unknown): readonly ScenarioNotice[] {
  const runId = readMember(request, "workflowRunId");
  return [
    {
      stream: WORKFLOW_STREAM,
      afterMs: 0,
      payloadAtDelivery: (answered, readStamp): WorkflowSubscribeNotification | undefined => {
        const run = currentRuns({ answered, readStamp }).find(
          (candidate) => candidate.read.workflowRunId === runId,
        );
        return run === undefined ? undefined : { kind: "run", run: summaryOfRun(run) };
      },
    },
  ];
}

/** The run change a `question.resolve` pushes, for the run whose wait held that question. */
function questionAnswered(request: unknown): readonly ScenarioNotice[] {
  const questionId = readMember(request, "questionId");
  for (const run of WORKFLOW_RUN_RECORDS) {
    const holder = run.read.steps.find((step) => step.question?.questionId === questionId);
    if (holder !== undefined) return stepAnswered(holder);
  }
  return [];
}

/**
 * What an answer pushes, as the daemon's stream does: the answered step, carrying when it was
 * answered, then the run it moved.
 */
function stepAnswered(request: unknown): readonly ScenarioNotice[] {
  const runId = readMember(request, "workflowRunId");
  const executionIndex = readMember(request, "executionIndex");
  if (executionIndex === undefined) return runChanged(request);
  return [
    {
      stream: WORKFLOW_STREAM,
      afterMs: 0,
      payloadAtDelivery: (answered, readStamp): WorkflowSubscribeNotification | undefined => {
        const run = currentRuns({ answered, readStamp }).find(
          (candidate) => candidate.read.workflowRunId === runId,
        );
        const step = run?.read.steps.find(
          (candidate) => candidate.executionIndex === executionIndex,
        );
        return run === undefined || step === undefined
          ? undefined
          : { kind: "step", workflowRunId: run.read.workflowRunId, step };
      },
    },
    ...runChanged(request),
  ];
}

function runsRemoved(workflowRunId: WorkflowRunId): readonly ScenarioNotice[] {
  return [
    {
      stream: WORKFLOW_STREAM,
      afterMs: 0,
      payloadAtDelivery: (): WorkflowSubscribeNotification => ({
        kind: "runsRemoved",
        workflowRunIds: [workflowRunId],
      }),
    },
  ];
}

/**
 * The removal a bulk delete pushes, naming each run it took: the runs older than its cutoff that
 * were neither kept nor refused a delete once every other write had landed.
 */
function bulkRunsRemoved(request: unknown): readonly ScenarioNotice[] {
  return [
    {
      stream: WORKFLOW_STREAM,
      afterMs: 0,
      payloadAtDelivery: (answered, readStamp): WorkflowSubscribeNotification | undefined => {
        const cutoffMs = readStamp(readString(request, "olderThan"));
        const runs = runsBeforeBulkDeletes(answered);
        const [first, ...rest] = runs
          .filter((run) => isBulkDeletable(run, cutoffMs, runs))
          .map((run) => run.read.workflowRunId);
        return first === undefined
          ? undefined
          : { kind: "runsRemoved", workflowRunIds: [first, ...rest] };
      },
    },
  ];
}

function holdState(held: unknown): WorkflowNewRunHoldState {
  const isHeld = held === true;
  return { held: isHeld, waitingStartCount: isHeld ? STARTS_WAITING_WHILE_HELD : 0 };
}

function newRunHoldFrame(state: unknown): WorkflowSubscribeNotification {
  return { kind: "newRunHold", ...holdState(readMember(state, "held")) };
}

function refusal(
  code: string,
  message: string,
  details?: ScenarioRefusalEnvelope["details"],
): ScenarioRefusalEnvelope {
  return details === undefined ? { code, message } : { code, message, details };
}
