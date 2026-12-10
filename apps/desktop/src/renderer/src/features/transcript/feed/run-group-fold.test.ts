// The run group fold, driven with no store and no React: the headers it stands, the folds a
// person holds, and the window of a long run it lets through.

import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { describe, expect, it } from "vitest";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { RunGroupFold } from "./run-group-fold.js";
import { wholeRunWindowInputs } from "./run-group-fold.test-support.js";
import { transcriptFixtureStampAt, transcriptFixtureStreamCursor } from "../logs.test-support.js";
import {
  TranscriptWindowDerivation,
  type TranscriptWindowModel,
} from "../window/transcript-window.js";
import { runEntitiesOf } from "#test/helpers/transcript/run-facts.js";
import { fixtureProviderNameOf } from "#renderer/features/transcript/system-messages/provider-names.test-support.js";

const SESSION_ID = "session-run-group-cap";
const RUN_ID = "019b793b-7b60-740e-8110-d1a4c1150111";
const OTHER_RUN_ID = "019b793b-7b60-740e-8110-d1a4c1150222";

// One finished run of `memberCount` rows, alone, so every figure below is that run's.
function oneRunLog(memberCount: number): readonly ProjectedSessionEvent[] {
  return runLog(
    Array.from({ length: memberCount }, (_unused, index) =>
      index === memberCount - 1 ? "agent.run.completed" : "agent.message.sent",
    ),
  );
}

/** One run's events of `kinds`, in order. */
function runLog(kinds: readonly string[]): readonly ProjectedSessionEvent[] {
  return eventsOf(
    kinds.map((kind, index) => ({ id: `event-${String(index)}`, kind, runId: RUN_ID })),
  );
}

/** The events of `rows`, in order, each of its own kind and run. */
function eventsOf(
  rows: readonly { readonly id: string; readonly kind: string; readonly runId: string }[],
): readonly ProjectedSessionEvent[] {
  return rows.map((row, index) => ({
    id: row.id,
    sessionId: SESSION_ID,
    sequence: index,
    cursor: transcriptFixtureStreamCursor(index),
    kind: row.kind,
    occurredAt: transcriptFixtureStampAt(index),
    payload: { sessionId: SESSION_ID, runId: row.runId },
    runStamp: { runId: row.runId as RunId, position: index, epoch: 0 },
  }));
}

/** The key of the one run group a window of one unbroken run holds. */
function onlyRunGroupKey(model: TranscriptWindowModel): string {
  const [runGroupKey, ...others] = model.runGroupByHeaderKey.keys();
  if (runGroupKey === undefined || others.length > 0) {
    throw new Error("the window does not hold exactly one run group");
  }
  return runGroupKey;
}

describe("a person's fold stays with its stretch as the window around it moves", () => {
  const STRETCH_ROW_COUNT = 10;
  const ROWS_OUTSIDE_THE_WINDOW = 4;

  /** Whether the fold under `foldedRunGroupKeys` shows the stretch as its header alone. */
  function isFoldedAway(
    model: TranscriptWindowModel,
    foldedRunGroupKeys: ReadonlySet<string>,
  ): boolean {
    const folded = new RunGroupFold().fold(model, foldedRunGroupKeys, wholeRunWindowInputs());
    return folded.rows.length === 0 && folded.viewportRows.length === 1;
  }

  it("stays folded when a page of the stretch's older rows lands before it", () => {
    const log = oneRunLog(STRETCH_ROW_COUNT);
    const derivation = new TranscriptWindowDerivation();
    const folded = new Set([
      onlyRunGroupKey(
        derivation.derive(
          log.slice(ROWS_OUTSIDE_THE_WINDOW),
          runEntitiesOf(log),
          fixtureProviderNameOf,
        ),
      ),
    ]);

    expect(
      isFoldedAway(derivation.derive(log, runEntitiesOf(log), fixtureProviderNameOf), folded),
    ).toBe(true);
  });

  // The run's reply, its running row that draws nothing, another agent's reply, then two more of
  // the run's replies: two stretches of the run, which the running row may sit in either of.
  const twoStretchLog = eventsOf([
    { id: "reply-1", kind: "agent.message.sent", runId: RUN_ID },
    { id: "running", kind: "agent.run.running", runId: RUN_ID },
    { id: "other-reply", kind: "agent.message.sent", runId: OTHER_RUN_ID },
    { id: "reply-2", kind: "agent.message.sent", runId: RUN_ID },
    { id: "reply-3", kind: "agent.message.sent", runId: RUN_ID },
  ]);

  /** The key of the stretch `rowId` sits in, or throws where it sits in none. */
  function stretchKeyOf(model: TranscriptWindowModel, rowId: string): string {
    const runGroupKey = model.runGroupKeyByRowId.get(rowId);
    if (runGroupKey === undefined) {
      throw new Error(`${rowId} sits in no run group`);
    }
    return runGroupKey;
  }

  /** The rows the fold under `foldedRunGroupKeys` hides, by id. */
  function foldedAwayRowIds(
    model: TranscriptWindowModel,
    foldedRunGroupKeys: ReadonlySet<string>,
  ): readonly string[] {
    const folded = new RunGroupFold().fold(model, foldedRunGroupKeys, wholeRunWindowInputs());
    return model.rows.filter((row) => !folded.rowsByKey.has(row.id)).map((row) => row.id);
  }

  it("keeps two stretches apart when pages land through a row that draws nothing", () => {
    const log = eventsOf([
      { id: "reply-1", kind: "agent.message.sent", runId: RUN_ID },
      { id: "other-reply", kind: "agent.message.sent", runId: OTHER_RUN_ID },
      { id: "running", kind: "agent.run.running", runId: RUN_ID },
      { id: "reply-2", kind: "agent.message.sent", runId: RUN_ID },
    ]);
    const derivation = new TranscriptWindowDerivation();
    const folded = new Set([
      stretchKeyOf(
        derivation.derive(log.slice(3), runEntitiesOf(log), fixtureProviderNameOf),
        "reply-2",
      ),
    ]);
    derivation.derive(log.slice(2), runEntitiesOf(log), fixtureProviderNameOf);
    const model = derivation.derive(log, runEntitiesOf(log), fixtureProviderNameOf);

    // Both of the run's stretches and the other agent's reply each stand under a header.
    expect(model.runGroupByHeaderKey.size).toBe(3);
    expect(foldedAwayRowIds(model, folded)).toStrictEqual(["reply-2"]);
  });

  it("keeps a fold on its stretch when an earlier stretch of the run is let go", () => {
    const derivation = new TranscriptWindowDerivation();
    const whole = derivation.derive(
      twoStretchLog,
      runEntitiesOf(twoStretchLog),
      fixtureProviderNameOf,
    );
    const foldedEarlier = new Set([stretchKeyOf(whole, "reply-1")]);
    const foldedLater = new Set([stretchKeyOf(whole, "reply-2")]);
    const released = derivation.derive(
      twoStretchLog.slice(1),
      runEntitiesOf(twoStretchLog),
      fixtureProviderNameOf,
    );

    expect(foldedAwayRowIds(released, foldedLater)).toStrictEqual([
      "running",
      "reply-2",
      "reply-3",
    ]);
    expect(foldedAwayRowIds(released, foldedEarlier)).toStrictEqual([]);
  });

  it("keeps a fold on its stretch when an earlier stretch of the run lands before it", () => {
    const derivation = new TranscriptWindowDerivation();
    const folded = new Set([
      stretchKeyOf(
        derivation.derive(
          twoStretchLog.slice(1),
          runEntitiesOf(twoStretchLog),
          fixtureProviderNameOf,
        ),
        "reply-2",
      ),
    ]);

    expect(
      foldedAwayRowIds(
        derivation.derive(twoStretchLog, runEntitiesOf(twoStretchLog), fixtureProviderNameOf),
        folded,
      ),
    ).toStrictEqual(["reply-2", "reply-3"]);
  });
});
