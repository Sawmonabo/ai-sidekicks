// The move that waits for the run's end is the session's: a window opening on a session whose read
// serves a pending move draws it on the chip and on its tree's row, and the change event that
// carries no move takes both away, whichever window asked for it. A move the service drops because
// its tree was removed leaves the chip too, and its tree's row says why once the popover opens.

import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionReadResponse } from "@ai-sidekicks/contracts/session/methods";
import type {
  WorktreeId,
  WorktreeStatusReadResponse,
} from "@ai-sidekicks/contracts/worktree/lifecycle";

import { TRANSCRIPT_STATES_SCENARIO } from "#fixtures/scenarios/transcript-states.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import type { Clock } from "#renderer/lib/clock.js";
import { sessionReadThroughDaemon } from "#renderer/services/daemon/session/read/base-state.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { SessionStore } from "#renderer/store/session/store.js";
import {
  bridgeAnswering,
  lastScriptedBeatMs,
  type RecordedDaemonCall,
} from "#test/helpers/fixture/bridge.js";
import { settleScheduledRead } from "#test/helpers/scheduled-read.js";
import { eventOfKind } from "#test/helpers/session/events.js";
import { settle } from "#test/helpers/settle.js";
import { WorktreeSwitcher } from "./WorktreeSwitcher.js";

const SESSION_ID = TRANSCRIPT_STATES_SCENARIO.sessionId as SessionId;
const MOUNT_ID = "019b7892-1a00-7c31-8110-cca0117a07fc" as RepoMountId;
const WORKTREE_ID = "019b7892-1a00-7c31-8110-cca0117a07fd" as WorktreeId;
// The folder's own name differs from the tree's, so a line naming the tree shows which it read.
const TREE_PATH = "/work/atlas-trees/feature-folder";

const PROJECT: ProjectListEntry = {
  projectId: "019b7892-1a00-7c31-8110-cca0117a07ff" as ProjectId,
  repoMountId: MOUNT_ID,
  vcsType: "git",
  name: "atlas",
  folderPath: "/work/atlas",
  state: "active",
  sessionCount: 1,
  runningSessionId: SESSION_ID,
  activeRunsDigest: "a".repeat(64),
  sessionTally: { running: 1, waiting: 0, done: 0 },
  setup: { filesToCopy: [], commands: [] },
  environmentRows: [],
  branchPattern: null,
};

const STATUS: WorktreeStatusReadResponse = {
  repoRoot: { path: "/work/atlas", branchName: "main", hasUncommittedWork: false },
  worktrees: [
    {
      madeBy: "app",
      worktreeId: WORKTREE_ID,
      repoMountId: MOUNT_ID,
      state: "ready",
      createdBySessionId: SESSION_ID,
      createdAt: "2026-01-01T09:00:00.000Z",
      updatedAt: "2026-01-01T09:04:00.000Z",
      baseBranchName: "main",
      path: TREE_PATH,
      name: "feature",
      branchName: "feature",
      risks: {
        uncommittedFileCount: 0,
        ignoredFileCount: 1,
        hasSubmoduleData: false,
        unpushedCommitCount: 0,
        occupyingSessionIds: [],
      },
      runningSessionId: null,
    },
  ],
};

const CHIP_WITH_MOVE = "main → feature when this run ends";
const ROW_NOTE = "switching when this run ends";

describe("the worktree chip's pending move", () => {
  it("drops a canceled move and confirms removal against the tree's latest risks", async () => {
    const { sessionStore, nextSequence, clock, calls, changeRuns } =
      await openSessionWithPendingMove();

    // The chip names the move the read served, with the popover still closed.
    const chip = await screen.findByText(CHIP_WITH_MOVE);
    fireEvent.click(chip);
    await settleScheduledRead(clock);
    expect(await screen.findByText(ROW_NOTE)).toBeTruthy();
    expect(screen.getAllByRole("button", { name: "Cancel" })).toHaveLength(1);

    // Applied, canceled or replaced from any window, the move reaches this one as the event.
    act(() => {
      sessionStore.apply(
        eventOfKind(SESSION_ID, "session.pendingWorkingFolder.changed", nextSequence, {
          sessionId: SESSION_ID,
          pendingWorkingFolder: null,
        }),
      );
    });

    expect(chip.textContent).toBe("main");
    expect(screen.queryByText(ROW_NOTE)).toBeNull();

    // Even an ignored file alone needs an explicit discard on the first confirmation.
    fireEvent.click(screen.getByRole("button", { name: "Remove feature" }));
    // Let the popover see focus enter the confirmation before Cancel removes that button.
    await settle();
    const warning = "1 ignored file · A copy is kept until you delete it";
    expect(screen.getByText(warning)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Discard and remove" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));

    // Two changes to runs in the project need one read, even with the same oldest session.
    changeRuns();
    await settleScheduledRead(clock);
    expect(calls.filter((call) => call.method === "worktree.status.read")).toHaveLength(3);
    fireEvent.click(screen.getByRole("button", { name: "Remove feature" }));
    await settle();
    expect(screen.getByText("Clean and unused")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    await settle();
    await settleScheduledRead(clock);
    // The file reappeared before removal. Only a second, explicit press may discard it.
    expect(screen.getByText(warning)).toBeTruthy();
    const removals = (): unknown[] =>
      calls.filter((call) => call.method === "worktree.retire").map((call) => call.params);
    expect(removals()).toStrictEqual([{ worktreeId: WORKTREE_ID, discard: false }]);
    fireEvent.click(screen.getByRole("button", { name: "Discard and remove" }));
    const putBack = await screen.findByRole("button", { name: "Put back" });
    expect(removals()).toStrictEqual([
      { worktreeId: WORKTREE_ID, discard: false },
      { worktreeId: WORKTREE_ID, discard: true },
    ]);
    fireEvent.click(putBack);
    await settle();
    const row = screen.getByRole("listitem");
    expect(
      within(row).getByText("Couldn't put back · The project is no longer attached"),
    ).toBeTruthy();
    expect(within(row).getByRole("button", { name: "Put back" })).toBeTruthy();
  });

  it("says on its tree's row that a move dropped for a removed tree could not happen", async () => {
    const { sessionStore, nextSequence, removeTree, clock } = await openSessionWithPendingMove();
    const chip = await screen.findByText(CHIP_WITH_MOVE);

    // The tree is removed outside the app while the popover is closed, and the run's end drops the
    // move to it; the read the popover makes on opening no longer lists it.
    removeTree();
    act(() => {
      sessionStore.apply(
        eventOfKind(SESSION_ID, "session.pendingWorkingFolder.changed", nextSequence, {
          sessionId: SESSION_ID,
          pendingWorkingFolder: null,
          removedTreeMove: { path: TREE_PATH },
        }),
      );
    });

    expect(chip.textContent).toBe("main");
    fireEvent.click(chip);
    await settleScheduledRead(clock);
    const row = await screen.findByRole("listitem");
    expect(within(row).getByText("Couldn't move · feature was removed")).toBeTruthy();
    expect(screen.queryByText(ROW_NOTE)).toBeNull();
  });
});

/**
 * Draws the switcher on a session whose read serves a pending move to the tree, as it does to a
 * window opened or reloaded mid-run; answers its store, the sequence the next event takes, and the
 * act after which a read of the trees no longer lists the tree.
 */
async function openSessionWithPendingMove(): Promise<{
  readonly sessionStore: SessionStore;
  readonly clock: Clock;
  readonly calls: readonly RecordedDaemonCall[];
  readonly changeRuns: () => void;
  readonly nextSequence: number;
  readonly removeTree: () => void;
}> {
  let status = STATUS;
  const { bridge, engine, calls } = bridgeAnswering(async (call, passThrough) => {
    if (call.method === "worktree.status.read") {
      return status;
    }
    if (call.method === "worktree.restore") {
      return { outcome: "refused", refusal: { reason: "projectNotAttached" } };
    }
    if (call.method === "worktree.retire") {
      if (status !== STATUS) {
        status = STATUS;
        throw Object.assign(new Error("Worktree changed"), {
          data: { type: "worktree.retireConflict", fields: { reason: "hasChanges" } },
        });
      }
      return {
        worktreeId: WORKTREE_ID,
        state: "retired",
        kept: { removedWorktreeId: "kept-tree" },
      };
    }
    const reply = await passThrough();
    if (call.method !== "session.read") {
      return reply;
    }
    const record = reply as SessionReadResponse;
    return {
      ...record,
      session: { ...record.session, pendingWorkingFolder: { path: TREE_PATH } },
    };
  }, TRANSCRIPT_STATES_SCENARIO);
  engine.advance(lastScriptedBeatMs(TRANSCRIPT_STATES_SCENARIO) + 1);
  const baseState = await sessionReadThroughDaemon(bridge)(SESSION_ID, [], {
    opensAt: "latest",
    refusedCursors: new Set(),
    pageLimit: 5,
  });
  if (baseState === undefined) {
    throw new Error("the session's read established nothing");
  }
  const sessionStore = new SessionStore({ sessionId: SESSION_ID });
  sessionStore.initialize(baseState);
  const draw = (project: ProjectListEntry): React.JSX.Element => (
    <PlatformBridgeProvider bridge={bridge} clock={engine.clock}>
      <LiveAnnouncerProvider clock={engine.clock}>
        <WorktreeSwitcher
          bridge={bridge}
          sessionId={SESSION_ID}
          sessionStore={sessionStore}
          project={project}
          currentName="main"
          sessionNameOf={(sessionId) => sessionId}
          openDetails={() => undefined}
        />
      </LiveAnnouncerProvider>
    </PlatformBridgeProvider>
  );
  const { rerender } = render(draw(PROJECT));
  await settleScheduledRead(engine.clock);
  return {
    sessionStore,
    clock: engine.clock,
    calls,
    nextSequence: (baseState.cursor ?? 0) + 1,
    changeRuns: () => {
      status = {
        ...STATUS,
        worktrees: STATUS.worktrees.map((tree) => ({
          ...tree,
          risks: { ...tree.risks, ignoredFileCount: 0 },
        })),
      };
      rerender(draw({ ...PROJECT, activeRunsDigest: "b".repeat(64) }));
      rerender(draw({ ...PROJECT, activeRunsDigest: "c".repeat(64) }));
    },
    removeTree: () => {
      status = { ...STATUS, worktrees: [] };
    },
  };
}
