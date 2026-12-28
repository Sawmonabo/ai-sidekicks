// The transcript-states scenario: three lanes ending in three different conditions.
//
// The session the transcript frame, the run groups and the seams are measured against. The
// three endings a reader must tell apart in one frame:
//
//   - The implementer's run runs, blocks on an approval, unblocks, is rewound past a boundary,
//     re-executes and finishes, so its run group is terminal and folds to a one-line
//     past-tense receipt with superseded turns inside it.
//   - The reviewer's run runs, fails a tool call and is paused, so its run group carries the
//     pause system message and stays parked at the pinned frame.
//   - The architect's run is still live at the last beat, waiting for an answer mid-turn.
//
// A single-lane script cannot show several of these true at once in different hues. The
// empty session is the one composition no script reaches, and it lives in `empty-session.ts`.
//
// `fixtures/data/script-entries.ts` carries the shared payload builders.
//
// The approval is already settled when the question arrives. Only the question needs a card.

import type { AgentSubscribeResponse } from "@ai-sidekicks/contracts/agent/methods";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { QuestionAskedPayload, QuestionId } from "@ai-sidekicks/contracts/question";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { RepoMountId, WorkspaceId } from "@ai-sidekicks/contracts/repo/mount";
import type { AgentTurnStartedPayload } from "@ai-sidekicks/contracts/run/events";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionSubscribeResponse } from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";
import type { ProviderTurnId } from "@ai-sidekicks/contracts/turn";
import {
  composeScenarioInstant,
  composeScriptBeats,
  createRunEntryBuilders,
  newestBeatInstant,
  type ScriptEntry,
} from "../data/script-entries.js";
import { defineScenario, type Scenario, type ScenarioBeat } from "../scenario.js";
import {
  BODY_BLOCKS,
  COMMAND_OUTPUT,
  PROSE_BLOCKS,
  blockAt,
  bodyOf,
} from "../data/transcript-bodies.js";
import {
  type ScenarioAgent,
  composeLeadAgent,
  composeOpeningEntry,
  composeResolvedAgent,
  findScenarioMember,
} from "../data/opening-entries.js";
import { attachedProject } from "../data/project-list.js";
import { readMember } from "../data/requests.js";
import { sessionReadReply } from "../data/session-record.js";
import { PROVIDER_LIST_REPLY } from "../data/provider-list.js";
import { NO_CHILD_RUN_LINKS_REPLY } from "../data/child-run-links.js";
import { WORK_ACCOUNT } from "../data/settings/providers.js";

// The cast and its clock: every identifier in one place. Ids are UUID v7 values whose leading
// bytes are this scenario's start instant.

/** The scenario's session id. */
export const SESSION_ID = "019b793b-7b60-75e5-8510-ada11a5a44a5" as SessionId;

/**
 * The stem this scenario's row ids are minted from. It differs from `SESSION_ID` on purpose,
 * so a row id cannot be rebuilt from the session and the sequence.
 */
export const EVENT_ID_STEM = "019b793b-7b60-7ea1-8110-e5e0d115";

const CHECKOUT: ReviewCheckout = {
  workspaceId: "019b793b-7b60-7061-8510-ada11a5a2405" as WorkspaceId,
  version: "1".repeat(64) as ReviewCheckout["version"],
};

// The row the reasoning read's entries belong to: an id past every beat's, since no beat here
// writes those entries.
const REASONING_ROW_ID = `${EVENT_ID_STEM}0900`;
const USER_YOU = "019b793b-7b60-79a4-8110-cca0117a0410";
const AGENT_ARCHITECT = "019b793b-7b60-7a6e-8110-d1a4c1150101";
const AGENT_IMPLEMENTER = "019b793b-7b60-7a6e-8120-d1a4c1150102";
const AGENT_REVIEWER = "019b793b-7b60-7a6e-8130-d1a4c1150103";
/** The implementer's run, the lane that finishes behind a rewind boundary. */
export const RUN_IMPLEMENTER = "019b793b-7b60-740e-8110-d1a4c1150111";
const RUN_REVIEWER = "019b793b-7b60-740e-8120-d1a4c1150112";
const RUN_ARCHITECT = "019b793b-7b60-740e-8130-d1a4c1150113" as RunId;
const ARCHITECT_TURN = "turn_architect_1" as ProviderTurnId;
const WINDOW_TOKENS = 200_000;
const CONTEXT: SessionContextReading = {
  sessionId: SESSION_ID,
  provider: WORK_ACCOUNT.provider,
  windowTokens: WINDOW_TOKENS,
  compaction: {
    modelWindowTokens: WINDOW_TOKENS,
    boundPercent: 80,
    topStopPercent: 95,
    bottomStopPercent: 14,
    sessionOverride: false,
  },
  usage: {
    usedTokens: 34_000,
    usedPercent: 17,
    breakdown: {
      kind: "buckets",
      categories: [
        { name: "System prompt", kind: "used", tokens: 8_000 },
        { name: "Messages", kind: "used", tokens: 26_000 },
        { name: "Free space", kind: "free", tokens: 166_000 },
      ],
    },
  },
  isCompacting: false,
};

/**
 * The child run the architect's turn opens, the only run here with a parent. It is not a
 * fourth lane: the transcript summarizes it onto the row naming it and its parent.
 */
export const RUN_ARCHITECT_CHILD = "019b793b-7b60-740e-8140-d1a4c1150114";

/**
 * The provider-native subagent the reviewer's run opens, in the provider's own shape. It is
 * not a UUID and is unique only within that provider's run scope, so the app keys a
 * subagent by `(runId, provider, subagentId)`.
 */
export const SUBAGENT_REVIEWER = "sub_01k9wq4m2h";

/**
 * The base instant in epoch milliseconds, built with `Date.UTC` rather than by parsing a
 * string (`Date.parse` reads a timezone-less stamp in the host's zone), so the ISO spelling
 * below cannot disagree.
 */
export const startedAtMs: number = Date.UTC(2026, 0, 1, 11, 5);

const STARTED_AT_ISO: string = new Date(startedAtMs).toISOString();

/** The active project whose checkout supplies this session's review. */
export const PROJECT: ProjectListEntry & { readonly repoMountId: RepoMountId } = {
  ...attachedProject(
    "019b793b-7b60-7061-8510-ada11a5a2401",
    "sidekicks",
    "/work/sidekicks",
    "active",
  ),
  repoMountId: "019b793b-7b60-7061-8510-ada11a5a2402" as RepoMountId,
  vcsType: "git",
  sessionCount: 1,
  runningSessionId: SESSION_ID,
  sessionTally: { running: 1, waiting: 0, done: 0 },
};
const BRANCH = "feat/session-store";

/** The session as it appears alone or alongside the other projects. */
export function transcriptListing(): SessionSubscribeResponse {
  return {
    subscriptionId: "019b793b-7b60-7061-8510-ada11a5a2403" as SubscriptionId,
    sessions: [
      {
        shape: "project",
        sessionId: SESSION_ID,
        projectId: PROJECT.projectId,
        name: "Split the session store",
        branch: BRANCH,
        state: "active",
        activity: "running",
        activityRenewedAt: STARTED_AT_ISO,
        muted: false,
        lastActivityAt: STARTED_AT_ISO,
        workStartedAt: STARTED_AT_ISO,
      },
    ],
    chatCount: 0,
    isComplete: true,
  };
}

const EDIT_CALL_ID = "call-implementer-1";
const STORE_PATH = "src/session/store.ts";
const STORE_WINDOW = [
  "  const rows = store.readWindow(cursor);",
  "  return rows.filter((row) => row.visible);",
];
const EDIT = {
  path: STORE_PATH,
  additions: STORE_WINDOW.length,
  deletions: 1,
  patch: [
    `--- a/${STORE_PATH}`,
    `+++ b/${STORE_PATH}`,
    "@@ -42 +42,2 @@",
    "-  return store.rows;",
    ...STORE_WINDOW.map((line) => "+" + line),
    "",
  ].join("\n"),
};
const TEST_COMMAND = "pnpm --filter @ai-sidekicks/desktop test transcript";

// The three lanes, as the `agents` projection carries them. Drivers are mixed so a view sees a
// two-provider session.
const TRANSCRIPT_STATES_AGENTS: readonly ScenarioAgent[] = [
  {
    agentId: AGENT_ARCHITECT,
    name: "Architect",
    providerName: "claude",
    modelId: "claude-opus-5-5",
  },
  {
    agentId: AGENT_IMPLEMENTER,
    name: "Implementer",
    providerName: "claude",
    modelId: "claude-sonnet-5",
    definitionId: "019b793b-7b60-7de1-8120-d1a4c1150122",
  },
  {
    agentId: AGENT_REVIEWER,
    name: "Reviewer",
    providerName: "codex",
    modelId: "gpt-5.6-sol",
    definitionId: "019b793b-7b60-7de1-8130-d1a4c1150123",
  },
];

// What the three lanes do, beat by beat. The script also plays a child run under the architect
// and a provider-native subagent under the reviewer, which the transcript folds into a lane
// rather than drawing beside one.

// The rewind anchor the implementer's run landed at. The boundary beat declares it and the
// superseded turns are every row of that run and epoch past it, so both read one value.
const IMPLEMENTER_REWIND_TARGET_POSITION = 4;

// The tool call the reviewer's subagent opens under, read by the invocation, its settlement and
// both halves of the subagent pair.
const REVIEWER_TOOL_CALL_ID = "call-reviewer-1";

// The reviewer's provider, read off the cast: a subagent is keyed by
// `(runId, provider, subagentId)`, so it must match the reviewer's own runs.
const REVIEWER_PROVIDER = findScenarioMember(TRANSCRIPT_STATES_AGENTS, AGENT_REVIEWER).providerName;
const LEAD = findScenarioMember(TRANSCRIPT_STATES_AGENTS, AGENT_ARCHITECT);
const IMPLEMENTER = composeResolvedAgent({
  agent: findScenarioMember(TRANSCRIPT_STATES_AGENTS, AGENT_IMPLEMENTER),
  lead: LEAD,
  resolvedAt: composeScenarioInstant(startedAtMs, 320),
});
const REVIEWER = composeResolvedAgent({
  agent: findScenarioMember(TRANSCRIPT_STATES_AGENTS, AGENT_REVIEWER),
  lead: LEAD,
  resolvedAt: composeScenarioInstant(startedAtMs, 960),
});

const ARCHITECT_QUESTION = {
  atMs: 3_140,
  kind: "question.asked",
  actorId: AGENT_ARCHITECT,
  payload: {
    questionId: "019b793b-7b60-7a21-9f14-6b0c2a7d0e11" as QuestionId,
    sessionId: SESSION_ID,
    runId: RUN_ARCHITECT,
    state: "open",
    isAgentWaiting: true,
    questions: [
      {
        text: "Keep the old session store behind a flag while the lanes move over?",
        kind: "choice",
        options: [{ label: "Keep it" }, { label: "Remove it" }],
        severalAnswers: false,
        secret: false,
      },
    ],
  } satisfies QuestionAskedPayload,
} satisfies ScriptEntry;

const lane = createRunEntryBuilders(SESSION_ID);

const TRANSCRIPT_STATES_SCRIPT: readonly ScriptEntry[] = [
  composeOpeningEntry({
    sessionId: SESSION_ID,
    shape: "project",
    openedBy: USER_YOU,
    lead: LEAD,
    createdAt: STARTED_AT_ISO,
  }),
  {
    atMs: 280,
    kind: "user.message.sent",
    // The payload's actor repeats the envelope's.
    actorId: USER_YOU,
    payload: {
      sessionId: SESSION_ID,
      actor: USER_YOU,
      message: "Split the session store and keep each lane's run moving.",
      firstWords: "Split the session store and keep each",
    },
  },

  // Lane one — the implementer. Born, blocked, unblocked, rewound, finished.
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 320,
    runVersion: 1,
    newState: "queued",
    resolvedAgent: IMPLEMENTER,
    actorId: USER_YOU,
  }),
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 400,
    runVersion: 2,
    previousState: "queued",
    newState: "starting",
  }),
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 480,
    runVersion: 3,
    previousState: "starting",
    newState: "running",
  }),
  lane.output(RUN_IMPLEMENTER, {
    atMs: 520,
    kind: "agent.thinking.updated",
    providerMessageId: "msg_implementer_1",
    contentType: "text/plain",
    body: blockAt(PROSE_BLOCKS, 0),
  }),
  lane.output(RUN_IMPLEMENTER, {
    atMs: 640,
    kind: "agent.message.sent",
    providerMessageId: "msg_implementer_1",
    contentType: "text/markdown",
    body: bodyOf([blockAt(PROSE_BLOCKS, 1), blockAt(BODY_BLOCKS, 3)]),
  }),
  lane.tool(RUN_IMPLEMENTER, {
    atMs: 760,
    kind: "agent.toolCall.invoked",
    toolName: "edit_file",
    toolWord: "Edit",
    action: { kind: "fileChange", subject: STORE_PATH },
    toolCallId: EDIT_CALL_ID,
  }),
  lane.tool(RUN_IMPLEMENTER, {
    atMs: 900,
    kind: "agent.toolCall.completed",
    toolName: "edit_file",
    toolCallId: EDIT_CALL_ID,
    durationMs: 140,
    omittedPatches: [{ path: STORE_PATH, size: new TextEncoder().encode(EDIT.patch).byteLength }],
    body: JSON.stringify({ files: [EDIT] }),
  }),

  // Lane two — the reviewer.
  lane.transition(RUN_REVIEWER, {
    atMs: 960,
    runVersion: 1,
    newState: "queued",
    resolvedAgent: REVIEWER,
    actorId: USER_YOU,
  }),
  lane.transition(RUN_REVIEWER, {
    atMs: 1_040,
    runVersion: 2,
    previousState: "queued",
    newState: "starting",
  }),
  lane.transition(RUN_REVIEWER, {
    atMs: 1_120,
    runVersion: 3,
    previousState: "starting",
    newState: "running",
  }),
  lane.output(RUN_REVIEWER, {
    atMs: 1_180,
    kind: "agent.message.sent",
    providerMessageId: "item-reviewer-message-1",
    contentType: "text/markdown",
    body: bodyOf([blockAt(PROSE_BLOCKS, 3), blockAt(BODY_BLOCKS, 9)]),
  }),
  lane.tool(RUN_REVIEWER, {
    atMs: 1_240,
    kind: "agent.toolCall.invoked",
    toolName: "run_tests",
    toolWord: "Command",
    action: { kind: "command", subject: TEST_COMMAND },
    body: TEST_COMMAND,
    toolCallId: REVIEWER_TOOL_CALL_ID,
  }),

  // The handoff, observed twice: a subagent opens under the reviewer's tool call and finishes
  // inside it, both beats carrying the same identity. The transcript anchors a subagent at the
  // first row naming it and draws one handoff there; the completion draws nothing of its own,
  // so one beat could not show that.
  lane.subagent(RUN_REVIEWER, {
    atMs: 1_300,
    kind: "agent.subagent.started",
    provider: REVIEWER_PROVIDER,
    subagentId: SUBAGENT_REVIEWER,
    parentToolCallId: REVIEWER_TOOL_CALL_ID,
  }),
  lane.subagent(RUN_REVIEWER, {
    atMs: 1_380,
    kind: "agent.subagent.completed",
    provider: REVIEWER_PROVIDER,
    subagentId: SUBAGENT_REVIEWER,
    parentToolCallId: REVIEWER_TOOL_CALL_ID,
  }),
  lane.tool(RUN_REVIEWER, {
    atMs: 1_420,
    kind: "agent.toolCall.failed",
    toolName: "run_tests",
    toolCallId: REVIEWER_TOOL_CALL_ID,
    durationMs: 180,
    body: COMMAND_OUTPUT,
  }),

  // A wait for approval and its return: the run enters `waitingForApproval` and
  // comes back through `agent.run.running`, which is the transition the daemon emits.
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 1_620,
    runVersion: 4,
    previousState: "running",
    newState: "waitingForApproval",
  }),
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 1_960,
    runVersion: 5,
    previousState: "waitingForApproval",
    newState: "running",
  }),
  {
    atMs: 2_100,
    kind: "session.context.compacted",
    // The compaction seam, with no token counts or summary, so the seam draws its bare form.
    payload: { sessionId: SESSION_ID, runId: RUN_IMPLEMENTER, provider: "claude" },
  },
  // The pause seam; the lane stays parked at the last beat.
  lane.transition(RUN_REVIEWER, {
    atMs: 2_200,
    runVersion: 4,
    previousState: "running",
    newState: "paused",
    actorId: USER_YOU,
  }),

  // Lane three — the architect, which is still mid-turn when the script ends.
  lane.transition(RUN_ARCHITECT, {
    atMs: 2_320,
    runVersion: 1,
    newState: "queued",
    agentId: AGENT_ARCHITECT,
    actorId: USER_YOU,
  }),
  lane.transition(RUN_ARCHITECT, {
    atMs: 2_400,
    runVersion: 2,
    previousState: "queued",
    newState: "starting",
  }),
  lane.transition(RUN_ARCHITECT, {
    atMs: 2_480,
    runVersion: 3,
    previousState: "starting",
    newState: "running",
  }),
  {
    atMs: 2_500,
    kind: "agent.turn.started",
    payload: {
      sessionId: SESSION_ID,
      runId: RUN_ARCHITECT,
      runVersion: 3,
      turnNumber: 1,
      providerTurnId: ARCHITECT_TURN,
    } satisfies AgentTurnStartedPayload,
  },
  lane.output(RUN_ARCHITECT, {
    atMs: 2_540,
    kind: "agent.thinking.updated",
    providerMessageId: "msg_architect_1",
    contentType: "text/plain",
    body: blockAt(PROSE_BLOCKS, 5),
  }),

  // The child run is born here and nowhere else: this is the only beat naming both it and its
  // parent, and the transcript summarizes the child onto the row carrying it.
  lane.transition(RUN_ARCHITECT_CHILD, {
    atMs: 2_560,
    runVersion: 1,
    newState: "queued",
    agentId: AGENT_ARCHITECT,
    parentRunId: RUN_ARCHITECT,
  }),

  {
    atMs: 2_600,
    kind: "agent.run.rolledBack",
    // `AgentRunRolledBackEvent`'s members (`@ai-sidekicks/contracts/run/control`): the run version
    // after the rollback and the run position the run landed at, which the superseded turns above
    // it are measured against.
    actorId: USER_YOU,
    payload: {
      sessionId: SESSION_ID,
      runId: RUN_IMPLEMENTER,
      runVersion: 6,
      targetPosition: IMPLEMENTER_REWIND_TARGET_POSITION,
    },
  },
  lane.transition(RUN_ARCHITECT_CHILD, {
    atMs: 2_620,
    runVersion: 2,
    previousState: "queued",
    newState: "starting",
  }),
  lane.transition(RUN_ARCHITECT_CHILD, {
    atMs: 2_660,
    runVersion: 3,
    previousState: "starting",
    newState: "running",
  }),
  lane.output(RUN_IMPLEMENTER, {
    atMs: 2_700,
    kind: "agent.message.sent",
    providerMessageId: "msg_implementer_2",
    contentType: "text/markdown",
    body: bodyOf([blockAt(PROSE_BLOCKS, 6), blockAt(BODY_BLOCKS, 18)]),
  }),
  lane.output(RUN_ARCHITECT_CHILD, {
    atMs: 2_740,
    kind: "agent.thinking.updated",
    providerMessageId: "msg_architect_child_1",
    contentType: "text/plain",
    body: blockAt(PROSE_BLOCKS, 7),
  }),
  lane.tool(RUN_IMPLEMENTER, {
    atMs: 2_820,
    kind: "agent.toolCall.invoked",
    toolName: "read_file",
    toolWord: "Read",
    action: { kind: "fileRead", subject: STORE_PATH, line: 42 },
    toolCallId: "call-implementer-2",
  }),
  {
    atMs: 2_860,
    // The compaction inside the child folds the provider's context, not the session's log, so
    // the child's summary stays whole across it.
    kind: "session.context.compacted",
    payload: { sessionId: SESSION_ID, runId: RUN_ARCHITECT_CHILD, provider: "claude" },
  },
  lane.tool(RUN_IMPLEMENTER, {
    atMs: 2_900,
    kind: "agent.toolCall.completed",
    toolName: "read_file",
    toolCallId: "call-implementer-2",
    durationMs: 62,
    body: STORE_WINDOW.join("\n"),
  }),
  lane.transition(RUN_ARCHITECT_CHILD, {
    atMs: 2_940,
    runVersion: 4,
    previousState: "running",
    newState: "completed",
  }),
  lane.transition(RUN_IMPLEMENTER, {
    atMs: 2_980,
    runVersion: 7,
    previousState: "running",
    newState: "completed",
  }),
  lane.output(RUN_ARCHITECT, {
    atMs: 3_060,
    kind: "agent.message.sent",
    providerMessageId: "msg_architect_2",
    contentType: "text/markdown",
    body: bodyOf([blockAt(PROSE_BLOCKS, 9), blockAt(BODY_BLOCKS, 27)]),
  }),

  ARCHITECT_QUESTION,
  lane.transition(RUN_ARCHITECT, {
    atMs: ARCHITECT_QUESTION.atMs,
    runVersion: 4,
    previousState: "running",
    newState: "waitingForInput",
  }),
];

function composeTranscriptStatesBeats(): readonly ScenarioBeat[] {
  return composeScriptBeats({
    sessionId: SESSION_ID,
    eventIdStem: EVENT_ID_STEM,
    startedAtMs,
    entries: TRANSCRIPT_STATES_SCRIPT,
  });
}

function matchesSession(request: unknown): boolean {
  return readMember(request, "sessionId") === SESSION_ID;
}

/** The id of the transcript-states scenario. */
export const TRANSCRIPT_STATES_SCENARIO_ID = "transcript-states";

/** Three runs ending in three conditions at once: finished behind a rewind, parked, waiting. */
export const TRANSCRIPT_STATES_SCENARIO: Scenario = defineScenario(
  {
    id: TRANSCRIPT_STATES_SCENARIO_ID,
    label: "Three lanes",
    purpose:
      "A session whose three runs end in three different conditions at once — " +
      "one finished behind a rewind boundary, one parked, one waiting for an answer " +
      "— so the run groups and the seams all have something to render.",
    sessionId: SESSION_ID,
    startedAtIso: STARTED_AT_ISO,
    comparison: {
      select: () => ({
        base: BRANCH,
        head: "Working tree",
        checkout: CHECKOUT,
        files: [{ kind: "modified", firstLine: 42, ...EDIT }],
      }),
    },
    openingNotices: [
      { stream: "project.subscribe", payloadAtOpen: () => ({ projects: [PROJECT] }) },
      {
        stream: "session.subscribe",
        payloadAtOpen: transcriptListing,
      },
      {
        stream: "agent.subscribe",
        matches: matchesSession,
        payloadAtOpen: (): AgentSubscribeResponse => ({
          subscriptionId: "019b793b-7b60-7061-8510-ada11a5a2404" as SubscriptionId,
          agents: [composeLeadAgent(LEAD, STARTED_AT_ISO), IMPLEMENTER, REVIEWER],
        }),
      },
      {
        stream: "session.context.subscribe",
        matches: matchesSession,
        payloadAtOpen: () => ({ reading: CONTEXT }),
      },
      {
        stream: "agent.turn.usage.subscribe",
        matches: (request) =>
          matchesSession(request) && readMember(request, "runId") === RUN_ARCHITECT,
        payloadAtOpen: () => ({
          runId: RUN_ARCHITECT,
          turnId: ARCHITECT_TURN,
          tokensReceived: 1_284,
        }),
      },
    ],
  },
  () => {
    const beats = composeTranscriptStatesBeats();
    return {
      beats,
      replies: [
        PROVIDER_LIST_REPLY,
        NO_CHILD_RUN_LINKS_REPLY,
        { call: "agent.queueItem.list", result: { items: [] } },
        { call: "approval.list", result: { approvals: [] } },
        { call: "plan.pending", result: { isHandingOff: false, failures: [] } },
        { call: "cloud.task.availability.read", result: { state: "absent" } },
        {
          call: "transcript.patch.list",
          resultFor: (request) =>
            readMember(request, "toolCallId") === EDIT_CALL_ID
              ? { files: [EDIT], next: null }
              : undefined,
        },
        {
          call: "git.diff.summary",
          resultFor: (request) => {
            const { path, additions, deletions } = EDIT;
            return {
              additions,
              deletions,
              files: 1,
              ...(readMember(request, "includePaths") === true
                ? { checkout: CHECKOUT, paths: [{ path, additions, deletions }] }
                : {}),
            };
          },
        },
        {
          call: "question.list",
          resultFor: (_request, now) => ({
            questions:
              now >= startedAtMs + ARCHITECT_QUESTION.atMs ? [ARCHITECT_QUESTION.payload] : [],
          }),
        },
        {
          call: "workspace.list",
          result: {
            workspaces: [
              {
                id: CHECKOUT.workspaceId,
                repoMountId: PROJECT.repoMountId,
                executionMode: "boundRoot",
                state: "ready",
                fsRoot: PROJECT.folderPath,
              },
            ],
          },
        },
        {
          call: "worktree.status.read",
          result: {
            repoRoot: { path: PROJECT.folderPath, branchName: BRANCH, hasUncommittedWork: true },
            worktrees: [],
          },
        },
        {
          call: "provider.account.list",
          result: {
            accounts: [{ ...WORK_ACCOUNT, isDefault: true }],
            usageWindows: [],
            readiness: [
              {
                provider: WORK_ACCOUNT.provider,
                state: "authenticated",
                resolvedAccountId: WORK_ACCOUNT.accountId,
              },
            ],
          },
        },
        {
          call: "provider.model.list",
          result: {
            providers: [
              {
                providerName: WORK_ACCOUNT.provider,
                models: [
                  {
                    id: LEAD.modelId,
                    name: "Opus 5.5",
                    contextWindow: WINDOW_TOKENS,
                    capabilities: [],
                    effortLevels: ["low", "medium", "high"],
                    largerWindow: false,
                    isDefault: true,
                  },
                ],
              },
            ],
          },
        },
        {
          call: "provider.lead.read",
          result: {
            modelId: LEAD.modelId,
            effort: "high",
            permissionLevel: "ask",
            sessionMode: "build",
            modes: ["ask"],
            compaction: CONTEXT.compaction,
            additionalWritableFolders: [],
          },
        },
        // The run-scoped reasoning read, on its `available` arm with a bounded page. The empty arms
        // need no scripted entries (a run this reply does not name gets the fixture's refusal),
        // while the entries are what no beat in this session produces.
        {
          call: "transcript.reasoning.read",
          result: {
            availability: "available",
            hasMore: false,
            reasoningEntries: [
              {
                sequence: 12,
                rowId: REASONING_ROW_ID,
                content:
                  "The two storage backends differ in who owns the row, not in what it holds.",
                timestamp: composeScenarioInstant(startedAtMs, 2_500),
              },
              {
                sequence: 13,
                rowId: REASONING_ROW_ID,
                content: "An answer kept on this machine is reversible; a hosted answer is not.",
                timestamp: composeScenarioInstant(startedAtMs, 2_520),
              },
            ],
          },
        },
        sessionReadReply({
          sessionId: SESSION_ID,
          state: "active",
          shape: "project",
          createdAt: STARTED_AT_ISO,
          updatedAt: newestBeatInstant(beats),
          beats,
        }),
      ],
    };
  },
);
