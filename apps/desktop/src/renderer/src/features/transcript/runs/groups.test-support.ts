// The mixed window both run group suites fold, so their claims stay about the same run groups.

import { type RunGroup } from "./groups.js";
import { generalRow, runRow } from "../event-rows.test-support.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** Two interleaved runs that each call a tool, and a session row: run A is live, run B has completed. */
export function mixedWindow(): readonly ProjectedTranscriptRow[] {
  return [
    runRow({
      id: "a1",
      sequence: 1,
      type: "agent.run.queued",
      runId: "run-a",
      position: 1,
      actor: "agent-one",
    }),
    generalRow({ id: "s1", sequence: 2, type: "session.renamed", category: "sessionLifecycle" }),
    runRow({
      id: "b1",
      sequence: 3,
      type: "agent.run.queued",
      runId: "run-b",
      position: 1,
      actor: "agent-two",
    }),
    runRow({ id: "a2", sequence: 4, type: "agent.run.running", runId: "run-a", position: 2 }),
    runRow({ id: "a3", sequence: 5, type: "agent.toolCall.invoked", runId: "run-a", position: 3 }),
    runRow({ id: "b2", sequence: 6, type: "agent.toolCall.invoked", runId: "run-b", position: 2 }),
    runRow({ id: "b3", sequence: 7, type: "agent.run.completed", runId: "run-b", position: 3 }),
  ];
}

/** The run group for a run id in a fold, or throws when the window holds none. */
export function findRunGroup(runGroups: readonly RunGroup[], runId: string): RunGroup {
  const runGroup = runGroups.find((candidate) => candidate.runId === runId);
  if (runGroup === undefined) {
    throw new Error(`no run group for ${runId}`);
  }
  return runGroup;
}
