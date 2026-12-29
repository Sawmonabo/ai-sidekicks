// The run group fold, held to what `groups.ts` must never do. Each rule fails silently (a header
// standing over another run's rows, or a live run read as ended, still renders).

import type { TranscriptRunFactsFold } from "@ai-sidekicks/contracts/transcript/run-facts";
import { describe, expect, it } from "vitest";

import { runEntityOfFacts } from "#renderer/store/session/events/run/facts.js";
import { RunGroupIndex, groupRowsByRun, type RunEntitiesByRunId } from "./groups.js";
import { findRunGroup, mixedWindow } from "./groups.test-support.js";
import { runGroupHeadingOf, runGroupHeadingText } from "./heading.js";
import { longRunEvents, onlyRunGroupOf } from "./call-window.test-support.js";
import { TranscriptWindowDerivation } from "../window/transcript-window.js";
import { generalRow, runRow } from "../event-rows.test-support.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { fixtureMessageContext } from "../system-messages/kinds.test-support.js";

/** Two calls with the second one still running. */
function twoCalls(runId: string, sequence: number): readonly ProjectedTranscriptRow[] {
  return [
    runRow({
      id: `${runId}-call-${String(sequence)}`,
      sequence,
      type: "agent.toolCall.completed",
      payload: { toolWord: "Read" },
      runId,
      position: sequence,
    }),
    runRow({
      id: `${runId}-command-${String(sequence + 1)}`,
      sequence: sequence + 1,
      type: "agent.toolCall.invoked",
      payload: { toolWord: "Command", toolArgumentSummary: ["pnpm", "test"] },
      runId,
      position: sequence + 1,
    }),
  ];
}

/** A store that holds no run facts. */
const NO_RUN_ENTITIES: RunEntitiesByRunId = {};

/** Run entities holding each run's facts, as the session store's run partition holds them. */
function runEntitiesHolding(
  factsByRunId: Readonly<Record<string, Partial<TranscriptRunFactsFold>>>,
): RunEntitiesByRunId {
  return Object.fromEntries(
    Object.entries(factsByRunId).map(([runId, facts]) => [
      runId,
      runEntityOfFacts(runId, { isRewound: false, foldedThroughSequence: 0, ...facts }),
    ]),
  );
}

/** An index over `rows`, its run groups reading `runEntities`. */
function indexOf(
  rows: readonly ProjectedTranscriptRow[],
  runEntities: RunEntitiesByRunId,
): RunGroupIndex {
  const runGroupIndex = new RunGroupIndex(runEntities);
  for (const row of rows) {
    runGroupIndex.admit(row, false);
  }
  return runGroupIndex;
}

describe("run groups — rows join a run group by runId and by nothing else", () => {
  it("groups each run's rows and leaves an unattributed row out of every run group", () => {
    // The session row draws no card and run b calls a tool after run a's last card, so no run is
    // broken.
    const runGroups = groupRowsByRun(mixedWindow(), NO_RUN_ENTITIES, fixtureMessageContext);
    expect(runGroups.map((runGroup) => runGroup.runId)).toStrictEqual(["run-a", "run-b"]);
    expect(findRunGroup(runGroups, "run-a").rowIds).toStrictEqual(["a1", "a2", "a3"]);
  });

  it("keeps each run group's rows in the order the log delivered them", () => {
    const runGroups = groupRowsByRun(
      [
        runRow({
          id: "a2",
          sequence: 9,
          type: "agent.toolCall.invoked",
          runId: "run-a",
          position: 2,
        }),
        runRow({ id: "a1", sequence: 4, type: "agent.run.queued", runId: "run-a", position: 1 }),
      ],
      NO_RUN_ENTITIES,
      fixtureMessageContext,
    );
    // Delivery order, not sequence order: the fold partitions and leaves the ordering to
    // whatever handed it the window.
    expect(findRunGroup(runGroups, "run-a").rowIds).toStrictEqual(["a2", "a1"]);
  });
});

describe("run groups — one unbroken stretch of a run under each header", () => {
  it("keeps replies outside activity and counts reasoning alongside the calls it precedes", () => {
    const runGroups = groupRowsByRun(
      [
        runRow({
          id: "a-running",
          sequence: 1,
          type: "agent.run.running",
          runId: "run-a",
          position: 1,
        }),
        ...twoCalls("run-a", 2),
        runRow({
          id: "b-reply",
          sequence: 4,
          type: "agent.message.sent",
          runId: "run-b",
          position: 1,
        }),
        runRow({
          id: "a-thought",
          sequence: 5,
          type: "agent.thinking.updated",
          runId: "run-a",
          position: 5,
        }),
        ...twoCalls("run-a", 6),
        ...twoCalls("run-a", 8),
      ],
      runEntitiesHolding({ "run-a": { stateEventType: "agent.run.running" } }),
      fixtureMessageContext,
    );

    expect(
      runGroups.map((group) => [group.key, runGroupHeadingText(runGroupHeadingOf(group))]),
    ).toStrictEqual([
      ["run-a:a-running", "Read 1 · Command 1"],
      ["run-a:a-thought", "Read 2 · Command 2 · Thinking 1 · running pnpm test"],
    ]);
  });

  it("counts a late failure once, excluding declines and reviewer blocks", () => {
    const derivation = new TranscriptWindowDerivation();
    const events = longRunEvents(9).map((event, index) => ({
      ...event,
      payload: { ...event.payload, toolName: "read", toolWord: "Read", toolCallId: String(index) },
    }));
    const openings = events.slice(0, 3);
    const heading = (rows: typeof events) =>
      runGroupHeadingText(
        runGroupHeadingOf(
          onlyRunGroupOf(derivation.derive(rows, NO_RUN_ENTITIES, fixtureMessageContext)),
        ),
      );
    expect(heading(openings)).toBe("Read 3 · running Read");
    const result = events.slice(3, 6).map((event, index) => ({
      ...event,
      kind: "agent.toolCall.failed",
      payload: { ...event.payload, toolCallId: String(index) },
    }));
    const request = {
      ...events[6]!,
      kind: "approval.requested",
      payload: { ...events[6]!.payload, toolCallId: "1", approvalRequestId: "ask" },
    };
    const decline = {
      ...events[7]!,
      kind: "approval.rejected",
      payload: { ...events[7]!.payload, approvalRequestId: "ask", declineReason: "Skip this" },
    };
    const block = {
      ...events[8]!,
      kind: "approval.reviewer.denied",
      payload: { ...events[8]!.payload, eventId: openings[2]!.id },
    };
    const failed = [...openings, ...result];
    expect(heading(failed)).toBe("Read 3 · 3 failed");
    expect(heading([...failed, request, decline, block])).toBe(
      "Read 3 · 1 failed · 1 declined · 1 blocked",
    );
  });

  it("ends the stretch at a person's message, even one stamped with the run it steers", () => {
    const steer = runRow({
      id: "steer",
      sequence: 3,
      type: "user.message.sent",
      runId: "run-a",
      position: 3,
    });
    const rows = [...twoCalls("run-a", 1), steer, ...twoCalls("run-a", 4)];
    const runGroupIndex = indexOf(rows, NO_RUN_ENTITIES);

    expect(runGroupIndex.runGroups().map((runGroup) => runGroup.rowIds)).toStrictEqual([
      ["run-a-call-1", "run-a-command-2"],
      ["run-a-call-4", "run-a-command-5"],
    ]);
    expect(runGroupIndex.runGroupKeyByRowId().has("steer")).toBe(false);
  });

  it("lets a notification join the stretch it lands in, and one with no call before it stand alone", () => {
    const runGroups = groupRowsByRun(
      [
        // Before the run has a call, so it stands on its own.
        generalRow({ id: "early-notice", sequence: 1, type: "session.context.compacted" }),
        ...twoCalls("run-a", 2),
        generalRow({ id: "session-notice", sequence: 4, type: "session.context.compacted" }),
        // Another run's notification is not run a's, so it neither joins nor breaks run a.
        runRow({
          id: "b-notice",
          sequence: 5,
          type: "session.context.compacted",
          runId: "run-b",
          position: 1,
        }),
        ...twoCalls("run-a", 6),
      ],
      NO_RUN_ENTITIES,
      fixtureMessageContext,
    );

    expect(runGroups.map((runGroup) => runGroup.rowIds)).toStrictEqual([
      ["run-a-call-2", "run-a-command-3", "session-notice", "run-a-call-6", "run-a-command-7"],
    ]);
  });

  it("draws no header for a run with no card, and stands one at the card that arrives", () => {
    // Two runs start together: a header above run b's first row would stand over run a's call.
    const rows = [
      runRow({
        id: "a-queued",
        sequence: 1,
        type: "agent.run.queued",
        runId: "run-a",
        position: 1,
      }),
      runRow({
        id: "b-queued",
        sequence: 2,
        type: "agent.run.queued",
        runId: "run-b",
        position: 1,
      }),
      ...twoCalls("run-a", 3),
    ];
    expect(
      groupRowsByRun(rows, NO_RUN_ENTITIES, fixtureMessageContext).map(
        (runGroup) => runGroup.runId,
      ),
    ).toStrictEqual(["run-a"]);

    const runGroups = groupRowsByRun(
      [...rows, ...twoCalls("run-b", 5)],
      NO_RUN_ENTITIES,
      fixtureMessageContext,
    );
    expect(runGroups.map((runGroup) => [runGroup.key, runGroup.headerRowId])).toStrictEqual([
      ["run-a:a-queued", "run-a-call-3"],
      ["run-b:b-queued", "run-b-call-5"],
    ]);
  });
});

describe("run groups — which calls can still be running", () => {
  it("reads the ending from the store's facts even when its event is outside the window", () => {
    const runGroupIndex = indexOf(
      mixedWindow(),
      runEntitiesHolding({
        "run-a": { stateEventType: "agent.run.running" },
        "run-b": { stateEventType: "agent.run.completed" },
      }),
    );
    expect(findRunGroup(runGroupIndex.runGroups(), "run-b").running).toBeUndefined();
    expect([...runGroupIndex.liveRunIds()]).toStrictEqual(["run-a"]);
    // A run the store holds no facts for has not been seen to end, and neither has a completion
    // a rewind came after.
    expect([...indexOf(mixedWindow(), NO_RUN_ENTITIES).liveRunIds()]).toStrictEqual([
      "run-a",
      "run-b",
    ]);
    const rewound = runEntitiesHolding({
      "run-b": { stateEventType: "agent.run.completed", isRewound: true },
    });
    expect([...indexOf(mixedWindow(), rewound).liveRunIds()]).toContain("run-b");
  });

  it("seals again only the headers newer facts move, and moves a run that ended", () => {
    const rows = [
      ...twoCalls("run-a", 1),
      runRow({
        id: "b-reply",
        sequence: 3,
        type: "agent.message.sent",
        runId: "run-b",
        position: 1,
      }),
      ...twoCalls("run-a", 4),
    ];
    const running = runEntitiesHolding({
      "run-a": { actor: "agent-one", stateEventType: "agent.run.running" },
    });
    const runGroupIndex = indexOf(rows, running);
    runGroupIndex.sealTouched();
    const keysOf = (runGroups: readonly { readonly key: string }[]): readonly string[] =>
      runGroups.map((runGroup) => runGroup.key);

    // The same entities, or new ones holding the same facts objects, move nothing.
    expect(runGroupIndex.admitRunEntities(running)).toBe(false);
    expect(runGroupIndex.admitRunEntities({ ...running })).toBe(false);

    // A new state moves only the newest header, and an ending takes the run out of the live set.
    const completed = runEntitiesHolding({
      "run-a": { actor: "agent-one", stateEventType: "agent.run.completed" },
    });
    expect(runGroupIndex.admitRunEntities(completed)).toBe(true);
    const resealed = runGroupIndex.sealTouched();
    expect(keysOf(resealed)).toStrictEqual(["run-a:run-a-call-4"]);
    expect(resealed[0]?.running).toBeUndefined();
    expect([...runGroupIndex.liveRunIds()]).toStrictEqual(["run-b"]);

    // A change in attribution doesn't change the calls.
    const renamed = runEntitiesHolding({
      "run-a": { actor: "agent-two", stateEventType: "agent.run.completed" },
    });
    expect(runGroupIndex.admitRunEntities(renamed)).toBe(false);
    expect(runGroupIndex.sealTouched()).toStrictEqual([]);
  });
});
