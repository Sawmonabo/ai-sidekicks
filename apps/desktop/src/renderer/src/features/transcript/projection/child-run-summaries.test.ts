import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { describe, expect, it } from "vitest";

import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { EVENT_ID_STEM } from "#fixtures/scenarios/transcript-states.js";
import { TranscriptRowProjector } from "./rows.js";
import { ChildRunSummaries } from "./child-run-summaries.js";

const SESSION_ID = "019b793b-7b60-75e5-8510-ada11a5a44a5";
const PARENT_RUN = "019b793b-7b60-740e-8110-d1a4c1150111";
const CHILD_RUN = "019b793b-7b60-740e-8140-d1a4c1150114";
const OTHER_RUN = "019b793b-7b60-740e-8120-d1a4c1150112";
const CHILD_AGENT = "019b793b-7b60-7a6e-8140-d1a4c1150104";

/** An event of a run, stamped by the daemon at the turn position its sequence names. */
function event(
  sequence: number,
  kind: string,
  payload: Readonly<Record<string, unknown>>,
): ProjectedSessionEvent {
  return {
    id: `${EVENT_ID_STEM}${String(sequence).padStart(4, "0")}`,
    sessionId: SESSION_ID,
    sequence,
    cursor: `cursor-at-${String(sequence)}`,
    kind,
    occurredAt: `2026-01-01T11:0${String(sequence % 10)}:00.000Z`,
    payload,
    runStamp: { runId: payload["runId"] as RunId, position: sequence, epoch: 0 },
  };
}

function childBirth(
  sequence: number,
  linkage: Readonly<Record<string, unknown>>,
): ProjectedSessionEvent {
  return event(sequence, "agent.run.queued", {
    sessionId: SESSION_ID,
    runId: CHILD_RUN,
    runVersion: 1,
    newState: "queued",
    agentId: CHILD_AGENT,
    ...linkage,
  });
}

function childTransition(sequence: number, newState: string): ProjectedSessionEvent {
  return event(sequence, `agent.run.${newState}`, {
    sessionId: SESSION_ID,
    runId: CHILD_RUN,
    runVersion: sequence,
    newState,
  });
}

/** The child runs `events` name, folded in log order. */
function summariesOf(events: readonly ProjectedSessionEvent[]): ChildRunSummaries {
  const summaries = new ChildRunSummaries();
  for (const admitted of events) {
    summaries.admit(admitted);
  }
  return summaries;
}

describe("the row projection's child-run summaries", () => {
  it("summarizes a child run onto the one row that names it and its parent", () => {
    const birth = childBirth(1, { parentRunId: PARENT_RUN });
    const transitions = [childTransition(2, "starting"), childTransition(3, "running")];
    const summaries = summariesOf([birth, ...transitions]);

    expect(transitions.map((transition) => summaries.summaryOf(transition.id))).toStrictEqual([
      undefined,
      undefined,
    ]);
    expect(summaries.summaryOf(birth.id)).toStrictEqual({
      runId: CHILD_RUN,
      parentRunId: PARENT_RUN,
      // The newest state the log announced, not the one the creation row carried.
      state: "running",
      failureCause: null,
      // The birth beat and the two transitions after it.
      eventCount: 3,
      completeness: { state: "complete" },
    });
  });

  it("summarizes no run whose creation row names no parent", () => {
    // Negative control: a run is a child because the daemon said so on its birth beat; without
    // the parent member it is a plain run.
    const birth = childBirth(1, {});
    const summaries = summariesOf([birth, childTransition(2, "running")]);

    expect(summaries.summaryOf(birth.id)).toBeUndefined();
  });

  it("counts only the rows attributed to the child, and not its parent's", () => {
    const birth = childBirth(1, { parentRunId: PARENT_RUN });
    const summaries = summariesOf([
      birth,
      childTransition(2, "running"),
      event(3, "agent.run.running", { sessionId: SESSION_ID, runId: PARENT_RUN }),
      event(4, "agent.run.running", { sessionId: SESSION_ID, runId: OTHER_RUN }),
    ]);

    expect(summaries.summaryOf(birth.id)?.eventCount).toBe(2);
  });

  it("summarizes no run that named itself as its own parent", () => {
    // A self-parenting summary makes the lineage graph cyclic and every walk of it
    // non-terminating, so a malformed creation row produces no summary at all rather
    // than one whose first walk does not return.
    const birth = childBirth(1, { parentRunId: CHILD_RUN });

    expect(summariesOf([birth]).summaryOf(birth.id)).toBeUndefined();
  });

  it("keeps the first creation row when a child's birth is delivered twice", () => {
    const birth = childBirth(1, { parentRunId: PARENT_RUN });
    const redelivered = childBirth(2, { parentRunId: OTHER_RUN });
    const summaries = summariesOf([birth, redelivered]);

    // First wins: a redelivered birth would walk the card down the log and re-parent the child.
    expect(summaries.summaryOf(redelivered.id)).toBeUndefined();
    expect(summaries.summaryOf(birth.id)?.parentRunId).toBe(PARENT_RUN);
  });
});

describe("the row projection carrying a child-run summary", () => {
  it("stamps the member on the creation row and on no other row", () => {
    const birth = childBirth(2, { parentRunId: PARENT_RUN });
    const { rows } = new TranscriptRowProjector().project([
      event(1, "agent.run.running", { sessionId: SESSION_ID, runId: PARENT_RUN }),
      birth,
      childTransition(3, "running"),
    ]);

    const carrying = rows.filter((row) => row.childRunSummary !== undefined);
    expect(carrying).toHaveLength(1);
    expect(carrying[0]?.id).toBe(birth.id);
    expect(carrying[0]?.childRunSummary?.parentRunId).toBe(PARENT_RUN);
  });

  it("leaves the member absent rather than present-and-undefined elsewhere", () => {
    // The retention table compares own keys with `Object.is`, so `childRunSummary: undefined`
    // differs from no key, and every such row would lose its place on each pass.
    const { rows } = new TranscriptRowProjector().project([
      event(1, "agent.run.running", { sessionId: SESSION_ID, runId: PARENT_RUN }),
      childBirth(2, { parentRunId: PARENT_RUN }),
    ]);

    expect(rows[0]).not.toHaveProperty("childRunSummary");
  });
});
