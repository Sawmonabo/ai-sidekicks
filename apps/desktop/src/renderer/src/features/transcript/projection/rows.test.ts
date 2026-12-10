import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { describe, expect, it } from "vitest";

// The row-id namespace comes from the transcript scenario that declares it: a stem
// restated here would be a second namespace the day the scenario's own moved.
import { EVENT_ID_STEM } from "#fixtures/scenarios/transcript-states.js";
import { isContractTranscriptReadRow } from "./rows.test-support.js";
import { projectedContentOf } from "#renderer/store/session/entities/projected-content.js";
import type {
  ProjectedSessionEvent,
  ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import { TranscriptRowProjector } from "./rows.js";

const SESSION_ID = "019b793b-7b60-75e5-8510-ada11a5a44a5";
const RUN_ONE = "019b793b-7b60-740e-8110-d1a4c1150111";
const RUN_TWO = "019b793b-7b60-740e-8120-d1a4c1150112";
const AGENT_TWO = "019b793b-7b60-7a6e-8120-d1a4c1150102";
const USER = "019b793b-7b60-79a4-8110-cca0117a0410";

/** A whole log read as rows in one stretch. */
function rowsOf(events: readonly ProjectedSessionEvent[]): readonly ProjectedTranscriptRow[] {
  return new TranscriptRowProjector().project(events).rows;
}

function event(
  overrides: Partial<ProjectedSessionEvent> & { readonly sequence: number },
): ProjectedSessionEvent {
  return {
    id: `${EVENT_ID_STEM}${String(overrides.sequence).padStart(4, "0")}`,
    sessionId: SESSION_ID,
    cursor: `cursor-at-${String(overrides.sequence)}`,
    kind: "agent.run.running",
    occurredAt: `2026-01-01T11:0${String(overrides.sequence % 10)}:00.000Z`,
    ...overrides,
  };
}

/** An event of a run, stamped by the daemon at the turn position its sequence names. */
function runEvent(
  sequence: number,
  runId: string,
  kind = "agent.run.running",
): ProjectedSessionEvent {
  return event({
    sequence,
    kind,
    payload: { sessionId: SESSION_ID, runId },
    runStamp: { runId: runId as RunId, position: sequence, epoch: 0 },
  });
}

describe("the log-derived row projection", () => {
  it("produces rows the contract's own validator accepts, an admitted body read back exactly", () => {
    // Read from history, so each event carries the body its row does; a streamed event has none.
    // The reply's body, under the inline cap, crosses a packed chunk edge.
    const wireBody = "Café — 漢字とかな 🙂 a line\n".repeat(800);
    const rows = rowsOf([
      event({
        sequence: 1,
        kind: "session.created",
        payload: { sessionId: SESSION_ID },
        content: { status: "unavailable", reason: "absent" },
      }),
      { ...runEvent(2, RUN_ONE), content: { status: "large", contentLength: 40_000 } },
      {
        ...runEvent(3, RUN_ONE, "agent.message.sent"),
        content: projectedContentOf({ status: "available", body: wireBody, contentLength: 9 }),
      },
    ]);

    expect(rows).toHaveLength(3);
    for (const row of rows) {
      // The real contract validator, not a local shape check: a row it refuses is unusable
      // downstream.
      expect(isContractTranscriptReadRow(row)).toBe(true);
    }
    const content = rows[2]?.content;
    expect(content?.status === "available" ? content.body.slice(0) : undefined).toBe(wireBody);
    expect(content?.status === "available" ? content.contentLength : undefined).toBe(9);
  });

  it("files a run-attributed event on the run arm and an unattributed one on general", () => {
    const rows = rowsOf([
      event({ sequence: 1, kind: "session.created", payload: { sessionId: SESSION_ID } }),
      runEvent(2, RUN_ONE),
    ]);

    const [sessionRow, runRow] = rows;
    expect(sessionRow?.kind).toBe("general");
    expect(runRow?.kind).toBe("run");
    expect(runRow?.kind === "run" ? runRow.runId : undefined).toBe(RUN_ONE);
  });

  it("draws nothing for an event type with no registered category", () => {
    const rows = rowsOf([
      runEvent(1, RUN_ONE),
      event({ sequence: 2, kind: "agent.run.definitelyNotRegistered" }),
    ]);

    expect(rows).toHaveLength(1);
  });

  it("keys rows by the event's own canonical id, wire-verbatim", () => {
    // The id is carried, not composed: the hydrated-event read is keyed `{sessionId, eventId}`
    // and a row jump finds a row by `ProjectedTranscriptRow.id`, so a `session:sequence` key would
    // resolve for no caller.
    const events = [runEvent(7, RUN_ONE), runEvent(8, RUN_ONE)];
    const rows = rowsOf(events);

    const ids = rows.map((row) => row.id);
    expect(ids).toStrictEqual(events.map((admitted) => admitted.id));
    expect(new Set(ids).size).toBe(ids.length);
  });
});

describe("which payload member names a row's run", () => {
  /** An intervention as the wire spells it: the run is `targetRunId`, never `runId`. */
  function interventionEvent(sequence: number, targetRunId: string): ProjectedSessionEvent {
    return event({
      sequence,
      kind: "agent.intervention.applied",
      actorId: USER,
      payload: {
        sessionId: SESSION_ID,
        type: "interrupt",
        targetRunId,
        expectedRunVersion: 1,
        clientIdempotencyKey: `${EVENT_ID_STEM}0001`,
      },
      runStamp: { runId: targetRunId as RunId, position: sequence, epoch: 0 },
    });
  }

  it("files an intervention under the run it names, beside that run's own rows", () => {
    // `intervention.*` spells the affected run `targetRunId`; it must not project as a
    // session-level row outside its run group.
    const rows = rowsOf([
      runEvent(1, RUN_ONE),
      interventionEvent(2, RUN_ONE),
      runEvent(3, RUN_ONE, "agent.run.completed"),
    ]);

    expect(rows.map((row) => row.kind)).toStrictEqual(["run", "run", "run"]);
    expect(rows.map((row) => (row.kind === "run" ? row.runId : undefined))).toStrictEqual([
      RUN_ONE,
      RUN_ONE,
      RUN_ONE,
    ]);
  });

  it("attributes a child run to itself and never to the parent it names", () => {
    // `agent.run.queued` carries `parentRunId` beside its own `runId`; reading any run-naming member
    // would file the child's rows in the parent's group. The contract's attributing list, which
    // omits that spelling, is what keeps it out at runtime.
    const rows = rowsOf([
      event({
        sequence: 1,
        kind: "agent.run.queued",
        payload: {
          sessionId: SESSION_ID,
          runId: RUN_TWO,
          parentRunId: RUN_ONE,
          agentId: AGENT_TWO,
        },
        runStamp: { runId: RUN_TWO as RunId, position: 0, epoch: 0 },
      }),
    ]);

    const [row] = rows;
    expect(row?.kind).toBe("run");
    expect(row?.kind === "run" ? row.runId : undefined).toBe(RUN_TWO);
  });

  it("files a message moved while it waited under the run that took it, its payload kept", () => {
    // The payload keeps the run the message was sent toward; the stamp names the run that took
    // it. Reading the payload would draw the message in the old run's group, and a contract that
    // held the two to agree would refuse the row.
    const payload = {
      sessionId: SESSION_ID,
      queueItemId: `${EVENT_ID_STEM}0009`,
      runId: RUN_ONE,
      actor: USER,
      message: "carry on",
      firstWords: "carry on",
    };
    const [row] = rowsOf([
      event({
        sequence: 1,
        kind: "user.message.sent",
        payload,
        runStamp: { runId: RUN_TWO as RunId, position: 1, epoch: 0 },
        content: { status: "unavailable", reason: "absent" },
      }),
    ]);

    expect(row?.kind === "run" ? row.runId : undefined).toBe(RUN_TWO);
    expect(row?.payload).toStrictEqual(payload);
    expect(row === undefined ? false : isContractTranscriptReadRow(row)).toBe(true);
  });
});
