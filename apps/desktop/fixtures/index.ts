// The scenario catalog and the lookup by id.

import type { ProjectList, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type {
  SessionListEntry,
  SessionSubscribeResponse,
} from "@ai-sidekicks/contracts/session/directory";

import { ATLAS_PROJECT } from "./data/project-list.js";
import { APPROVAL_REQUEST_SCENARIO } from "./scenarios/approval-request.js";
import { WAITING_FOR_INPUT_SCENARIO } from "./scenarios/waiting-for-input.js";
import { FIRST_RUN_SCENARIO } from "./scenarios/first-run.js";
import {
  CONCURRENT_STREAMING_SCENARIO,
  concurrentScript,
} from "./scenarios/concurrent-streaming.js";
import { EMPTY_SESSION_SCENARIO } from "./scenarios/empty-session.js";
import {
  PROJECT as TRANSCRIPT_PROJECT,
  transcriptListing,
  TRANSCRIPT_STATES_SCENARIO,
} from "./scenarios/transcript-states.js";
import { TERMINAL_LEASE_SCENARIO } from "./scenarios/terminal-lease.js";
import { LONG_CONVERSATION_SCENARIO } from "./scenarios/long-conversation.js";
import { SUSTAINED_STREAMING_SCENARIO } from "./scenarios/sustained-streaming.js";
import { LONG_TABLE_HISTORY_SCENARIO } from "./scenarios/long-table-history.js";
import { defineScenario, type Scenario } from "./scenario.js";

export { sessionsOf } from "./scenario.js";

// Two earlier sessions sit beside the live one. Each keeps its own script and session id.
// Only the machine-wide directory changes, using the existing projects and session records.
const live = CONCURRENT_STREAMING_SCENARIO;
const multiSession = defineScenario(
  {
    id: "multi-session-streaming",
    label: "Sessions across projects",
    purpose: "A reply arriving word by word alongside earlier sessions in another project.",
    sessionId: live.sessionId,
    startedAtIso: live.startedAtIso,
    history: [APPROVAL_REQUEST_SCENARIO, TRANSCRIPT_STATES_SCENARIO],
    openingNotices: [
      ...(live.openingNotices ?? []).filter(
        ({ stream }) => stream !== "session.subscribe" && stream !== "project.subscribe",
      ),
      { stream: "session.subscribe", payloadAtOpen: groupedSessions },
      { stream: "project.subscribe", payloadAtOpen: groupedProjects },
    ],
  },
  () => concurrentScript("words"),
);

function groupedProjects(): ProjectList {
  const { sessions } = groupedSessions();
  const projects = [ATLAS_PROJECT, TRANSCRIPT_PROJECT].map((project) => {
    const rows = sessions.filter(
      (row) => row.shape === "project" && row.projectId === project.projectId,
    );
    return {
      ...project,
      sessionCount: rows.length,
      runningSessionId: rows.find((row) => row.activity === "running")?.sessionId ?? null,
      sessionTally: {
        running: rows.filter((row) => row.activity === "running").length,
        waiting: rows.filter((row) => row.activity === "waiting").length,
        done: rows.filter((row) => row.activity === "done").length,
      },
    };
  });
  return { projects };
}

function groupedSessions(): SessionSubscribeResponse {
  const listing = transcriptListing();
  return {
    ...listing,
    sessions: [
      projectRow(multiSession, ATLAS_PROJECT, "running", live.label),
      projectRow(APPROVAL_REQUEST_SCENARIO, TRANSCRIPT_PROJECT, "waiting"),
      ...listing.sessions,
    ],
  };
}

function projectRow(
  scenario: Scenario,
  project: ProjectListEntry,
  activity: "running" | "waiting",
  name = scenario.label,
): SessionListEntry {
  const record = scenario.replies.find((reply) => reply.call === "session.read")?.result?.session;
  if (!record || record.shape !== "project")
    throw new RangeError(`No project session for ${scenario.id}`);
  return {
    shape: record.shape,
    sessionId: record.id,
    projectId: project.projectId,
    name: record.name ?? name,
    state: record.state,
    muted: record.muted,
    activity,
    activityRenewedAt: record.createdAt,
    lastActivityAt: record.createdAt,
    workStartedAt: record.createdAt,
  };
}

/** Every public choice. Listing the ids builds none of the scripts. */
export const SCENARIOS: readonly Scenario[] = [
  FIRST_RUN_SCENARIO,
  CONCURRENT_STREAMING_SCENARIO,
  multiSession,
  TRANSCRIPT_STATES_SCENARIO,
  EMPTY_SESSION_SCENARIO,
  WAITING_FOR_INPUT_SCENARIO,
  APPROVAL_REQUEST_SCENARIO,
  TERMINAL_LEASE_SCENARIO,
];

/** Played directly by the endurance tier and excluded from --fixture. */
export const ENDURANCE_WORKLOADS: readonly Scenario[] = [
  LONG_CONVERSATION_SCENARIO,
  SUSTAINED_STREAMING_SCENARIO,
  LONG_TABLE_HISTORY_SCENARIO,
];

/** Scenario lookup by id. Throws rather than returning a silent default. */
export function findScenario(scenarioId: string, endurance = false): Scenario {
  const choices = endurance ? ENDURANCE_WORKLOADS : SCENARIOS;
  const scenario = choices.find((candidate) => candidate.id === scenarioId);
  if (scenario === undefined) {
    throw new RangeError(
      `no scenario named "${scenarioId}" (have: ` +
        `${choices.map((candidate) => candidate.id).join(", ")})`,
    );
  }
  return scenario;
}
