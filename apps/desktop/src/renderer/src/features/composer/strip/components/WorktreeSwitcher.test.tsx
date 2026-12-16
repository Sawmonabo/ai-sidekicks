// The move that waits for the run's end is the session's: a window opening on a session whose read
// serves a pending move draws it on the chip and on its tree's row, and the change event that
// carries no move takes both away, whichever window asked for it. A move the service drops because
// its tree was removed leaves the chip too, and its tree's row says why once the popover opens.

import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionReadResponse } from "@ai-sidekicks/contracts/session/methods";
import type { WorktreeStatusReadResponse } from "@ai-sidekicks/contracts/worktree/lifecycle";

import { TRANSCRIPT_STATES_SCENARIO } from "#fixtures/scenarios/transcript-states.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { sessionReadThroughDaemon } from "#renderer/services/daemon/session/read/base-state.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { bridgeAnswering, lastScriptedBeatMs } from "#test/helpers/fixture/bridge.js";
import { eventOfKind } from "#test/helpers/session/events.js";
import { WorktreeSwitcher } from "./WorktreeSwitcher.js";

const SESSION_ID = TRANSCRIPT_STATES_SCENARIO.sessionId as SessionId;
// The folder's own name differs from the tree's, so a line naming the tree shows which it read.
const TREE_PATH = "/work/atlas-trees/feature-folder";

const PROJECT: ProjectListEntry = {
  projectId: "019b7892-1a00-7c31-8110-cca0117a07ff" as ProjectId,
  repoMountId: null,
  name: "atlas",
  folderPath: "/work/atlas",
  state: "active",
  sessionCount: 1,
  runningSessionId: SESSION_ID,
  sessionTally: { running: 1, waiting: 0, done: 0 },
  setup: { filesToCopy: [], commands: [] },
  environmentRows: [],
  branchPattern: null,
};

const STATUS: WorktreeStatusReadResponse = {
  repoRoot: { path: "/work/atlas", branchName: "main" },
  worktrees: [
    {
      madeBy: "person",
      path: TREE_PATH,
      name: "feature",
      branchName: "feature",
      uncommittedFileCount: 0,
      unpushedCommitCount: 0,
      occupyingSessionIds: [],
      runningSessionId: null,
    },
  ],
};

const CHIP_WITH_MOVE = "main → feature when this run ends";
const ROW_NOTE = "switching when this run ends";

describe("the worktree chip's pending move", () => {
  it("draws the move the read served and drops it on the event that carries none", async () => {
    const { sessionStore, nextSequence } = await openSessionWithPendingMove();

    // The chip names the move the read served, with the popover still closed.
    const chip = await screen.findByText(CHIP_WITH_MOVE);
    fireEvent.click(chip);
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
  });

  it("says on its tree's row that a move dropped for a removed tree could not happen", async () => {
    const { sessionStore, nextSequence, removeTree } = await openSessionWithPendingMove();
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
  readonly nextSequence: number;
  readonly removeTree: () => void;
}> {
  let isTreeRemoved = false;
  const { bridge, engine } = bridgeAnswering(async (call, passThrough) => {
    if (call.method === "worktree.status.read") {
      return isTreeRemoved ? { ...STATUS, worktrees: [] } : STATUS;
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
  render(
    <PlatformBridgeProvider bridge={bridge} clock={engine.clock}>
      <LiveAnnouncerProvider clock={engine.clock}>
        <WorktreeSwitcher
          bridge={bridge}
          sessionId={SESSION_ID}
          sessionStore={sessionStore}
          project={PROJECT}
          currentName="main"
          sessionNameOf={(sessionId) => sessionId}
          openDetails={() => undefined}
        />
      </LiveAnnouncerProvider>
    </PlatformBridgeProvider>,
  );
  return {
    sessionStore,
    nextSequence: (baseState.cursor ?? 0) + 1,
    removeTree: () => {
      isTreeRemoved = true;
    },
  };
}
