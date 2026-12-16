// A pending move to a folder no read has named yet keeps the tree read going: closing the popover
// lets the read finish instead of abandoning it, so the chip names the folder.

import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorktreeStatusReadResponse } from "@ai-sidekicks/contracts/worktree/lifecycle";

import { bridgeOnClock, withDaemonCall } from "#test/helpers/fixture/bridge.js";
import { handAnsweredCall } from "#test/helpers/held-calls.js";
import { settleScheduledRead } from "#test/helpers/scheduled-read.js";
import { useWorktreeStatus, type WorktreeStatusAsk } from "./useWorktreeStatus.js";

const PROJECT = {
  projectId: "019b7892-1a00-7c31-8110-cca0117a07ff" as ProjectId,
  folderPath: "/work/atlas",
};
const SESSION_ID = "019b7a33-3300-75e5-8510-ada11a5a55a5" as SessionId;

const STATUS: WorktreeStatusReadResponse = {
  repoRoot: { path: "/work/atlas", branchName: "main", hasUncommittedWork: false },
  worktrees: [],
};

describe("the worktree read", () => {
  it("finishes a read a pending move's folder waits on after the popover closes", async () => {
    const statusRead = handAnsweredCall<WorktreeStatusReadResponse>();
    const fixture = bridgeOnClock("worktree-status");
    const { clock } = fixture;
    const { bridge, calls } = withDaemonCall(fixture.bridge, async (call, passThrough) =>
      call.method === "worktree.status.read" ? await statusRead.invoke() : await passThrough(),
    );
    const initialProps: WorktreeStatusAsk = {
      isOpen: true,
      openingCount: 1,
      pendingPath: undefined,
    };
    const { result, rerender } = renderHook(
      (ask: WorktreeStatusAsk) => useWorktreeStatus(bridge, PROJECT, SESSION_ID, clock, ask),
      { initialProps },
    );
    await settleScheduledRead(clock);
    await vi.waitFor(() => {
      expect(calls).toHaveLength(1);
    });

    rerender({ isOpen: true, openingCount: 1, pendingPath: "/work/atlas" });
    rerender({ isOpen: false, openingCount: 1, pendingPath: "/work/atlas" });
    await act(async () => {
      statusRead.open(STATUS);
      await Promise.resolve();
    });

    await vi.waitFor(() => {
      expect(result.current.reading).toStrictEqual({ kind: "loaded", status: STATUS });
    });
    // The read out at the close is the one that landed; none was sent again.
    expect(calls).toHaveLength(1);
  });
});
