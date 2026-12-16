import { describe, expect, it } from "vitest";

import { FIND_MATCH_CAP, FindMatchList, findInTranscript, type FindResult } from "./matcher.js";
import { generalRow, runRow, userMessageRow } from "../event-rows.test-support.js";
import { type SystemMessageReading } from "../system-messages/classifier.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** A window with no system message in it. */
const NO_SYSTEM_MESSAGES: ReadonlyMap<string, SystemMessageReading> = new Map();

/** No summary opened, held as one set so a held search reads its rows as unchanged. */
const NO_OPENED_SUMMARIES: ReadonlySet<string> = new Set();

/** The system message a restore row draws, keyed by its row. */
function restoreLine(): ReadonlyMap<string, SystemMessageReading> {
  return new Map([
    ["s1", { kind: "restore", label: "Restored to the deploy", rowId: "s1", timestamp: "" }],
  ]);
}

function searchWindow(): readonly ProjectedTranscriptRow[] {
  return [
    userMessageRow({ id: "u1", sequence: 1, message: "Rewrite the DEPLOY plan" }),
    runRow({
      id: "t1",
      sequence: 2,
      type: "agent.toolCall.invoked",
      runId: "run-a",
      position: 2,
      payload: { toolName: "run_checks" },
    }),
    generalRow({ id: "s1", sequence: 3, type: "session.restore.completed" }),
    generalRow({
      id: "g1",
      sequence: 4,
      type: "session.renamed",
      category: "sessionLifecycle",
      payload: { newName: "deploy war room" },
    }),
  ];
}

/** The ids of the rows `query` matches in the search window. */
function matchedRowIds(query: string): readonly string[] {
  return findInTranscript(searchWindow(), query, restoreLine(), new Set()).matches.map(
    (match) => match.rowId,
  );
}

describe("find — what a query matches", () => {
  it("matches no wire type, and no payload a row does not draw", () => {
    for (const query of ["user.message.sent", "invoked", "session.restore.completed", "war room"]) {
      expect(matchedRowIds(query)).toStrictEqual([]);
    }
  });
});

describe("find — the cap bounds what is held and never the count", () => {
  function oversizedWindow(): readonly ProjectedTranscriptRow[] {
    return Array.from({ length: FIND_MATCH_CAP + 5 }, (_unused, index) =>
      userMessageRow({
        id: `row-${String(index)}`,
        sequence: index + 1,
        message: "recurring line",
      }),
    );
  }

  it("holds at most the cap and reports the true total", () => {
    const result = findInTranscript(oversizedWindow(), "recurring", new Map(), new Set());
    expect(result.matches).toHaveLength(FIND_MATCH_CAP);
    expect(result.totalMatchCount).toBe(FIND_MATCH_CAP + 5);
  });

  it("reads, held across a list growing past the cap, what a whole search reads", () => {
    // Every third row says nothing the query finds, so the held list must skip rows, and the
    // matches run past the cap, so it must stop holding there and keep counting.
    const grown = Array.from({ length: FIND_MATCH_CAP * 2 }, (_unused, index) =>
      userMessageRow({
        id: `row-${String(index)}`,
        sequence: index + 1,
        message: index % 3 === 2 ? "quiet line" : "recurring line",
      }),
    );
    const held = new FindMatchList();
    const published: { readonly result: FindResult; readonly text: string }[] = [];
    let rows: readonly ProjectedTranscriptRow[] = [];
    for (const row of grown) {
      rows = [...rows, row];
      const result = held.resultOf(rows, " Recurring ", NO_SYSTEM_MESSAGES, NO_OPENED_SUMMARIES);
      const text = JSON.stringify(result);
      expect(text).toBe(
        JSON.stringify(
          findInTranscript(rows, " Recurring ", NO_SYSTEM_MESSAGES, NO_OPENED_SUMMARIES),
        ),
      );
      published.push({ result, text });
    }
    expect(published.at(-1)?.result.matches).toHaveLength(FIND_MATCH_CAP);
    // A row projected again with new words stops matching, so the held list gives it up.
    const reworded = rows.map((row) =>
      row.id === "row-0"
        ? userMessageRow({ id: row.id, sequence: row.sequence, message: "quiet" })
        : row,
    );
    expect(
      held.resultOf(reworded, " Recurring ", NO_SYSTEM_MESSAGES, NO_OPENED_SUMMARIES),
    ).toStrictEqual(
      findInTranscript(reworded, " Recurring ", NO_SYSTEM_MESSAGES, NO_OPENED_SUMMARIES),
    );
    // Nothing a step published changed under a later one.
    expect(published.filter(({ result, text }) => JSON.stringify(result) !== text)).toStrictEqual(
      [],
    );
  });
});

describe("find — a held search over a growing log", () => {
  it("reads only the rows an append added", () => {
    let labelReads = 0;
    /** A restore's line that counts each time Find reads it. */
    function countedLine(rowId: string): SystemMessageReading {
      return {
        kind: "restore",
        get label() {
          labelReads += 1;
          return "Restored";
        },
        rowId,
        timestamp: "",
      };
    }
    const rowsAt = (count: number): readonly ProjectedTranscriptRow[] =>
      Array.from({ length: count }, (_unused, index) =>
        generalRow({
          id: `s${String(index)}`,
          sequence: index + 1,
          type: "session.restore.completed",
        }),
      );
    const linesAt = (rows: readonly ProjectedTranscriptRow[]) =>
      new Map(rows.map((row) => [row.id, countedLine(row.id)]));
    const held = new FindMatchList();
    const first = rowsAt(20);
    held.resultOf(first, "restored", linesAt(first), NO_OPENED_SUMMARIES);
    labelReads = 0;

    const grown = [...first, ...rowsAt(21).slice(20)];
    const result = held.resultOf(grown, "restored", linesAt(grown), NO_OPENED_SUMMARIES);

    expect(result.totalMatchCount).toBe(21);
    expect(labelReads).toBe(1);
  });
});
