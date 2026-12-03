// A restored pane must address the intended subject and keep authored content out of refusals.

import { describe, expect, it } from "vitest";

import { IDENTIFIER_MAX_LENGTH } from "#renderer/lib/identifier-grammar.js";
import { isRefusal } from "#renderer/lib/refusal/contract.js";
import { parsePaneAddress } from "./parse-address.js";

describe("a restored pane address", () => {
  it("refuses a missing or mismatched subject and admits the intended checkout", () => {
    const worktree = { kind: "worktree", id: "tree-1" };
    expect(parsePaneAddress("inspector", worktree)).toEqual({
      kind: "inspector",
      entity: worktree,
    });
    expect(parsePaneAddress("inspector", undefined)).toMatchObject({
      code: "pane-entity-required",
    });
    expect(parsePaneAddress("inspector", { kind: "session", id: "session-1" })).toMatchObject({
      code: "pane-entity-kind-mismatch",
    });
    expect(parsePaneAddress("terminal", undefined)).toEqual({ kind: "terminal" });
    expect(parsePaneAddress("terminal", worktree)).toMatchObject({
      code: "pane-entity-unexpected",
    });
  });

  it("restores the exact comparison of a workflow run only when both points are present", () => {
    const run = {
      kind: "workflow-run",
      id: "run-1",
      from: { epoch: 1, point: "start" },
      to: { epoch: 1, point: "pause", pauseNumber: 1 },
    };
    expect(parsePaneAddress("diff", run)).toEqual({ kind: "diff", entity: run });
    expect(parsePaneAddress("diff", { ...run, to: undefined })).toMatchObject({
      code: "pane-entity-malformed",
    });
    expect(parsePaneAddress("diff", { ...run, to: { epoch: 1, point: "pause" } })).toMatchObject({
      code: "pane-entity-malformed",
    });
  });

  it("refuses and redacts prose, paths, and oversized subjects", () => {
    for (const id of [
      "the run Priya started this morning",
      "runs/run-1",
      `run-${"9".repeat(IDENTIFIER_MAX_LENGTH)}`,
    ]) {
      const refusal = parsePaneAddress("inspector", { kind: "worktree", id });
      expect(isRefusal(refusal)).toBe(true);
      if (isRefusal(refusal)) {
        expect(refusal.code).toBe("pane-entity-malformed");
        expect(refusal.origin).toBe("pane-address");
        expect(refusal.detail).not.toContain(id);
      }
    }
  });
});
