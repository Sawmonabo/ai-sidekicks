// A run's header over contract-shaped runs from the fixture daemon: a waiting run says what it
// waits on and when it resumes from its own step, or that no instant is armed, naming a spent
// account by its label and its window's reset only where one is armed; a stopped step is
// named by its node's kind; a going run reads its time so far, moving each second, and a finished
// one how long it took; a run that joined a chain keeps who started it beside the link to the
// chain's first run; a control the run's state does not allow stands refused with its reason and
// never reaches the daemon, a failed run parked on its step offers Resume and Cancel and one that
// ended refuses both; Re-run asks the daemon to re-run that very run and opens the run it
// starts; only a finished run opens Review, on its own start and end snapshots,
// `Open in Review` staying in place saying why when the end snapshot could not be taken; and a
// link into a session the background service deleted stays on the page and says so on itself.

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { WorkflowRunSnapshotPoint } from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { bridgeWrapper, withAnnouncer } from "#test/helpers/app/frame-fixtures.js";
import { bridgeAnswering, type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { WORKFLOW_FIXTURE_NOW_MS } from "#fixtures/data/workflow/clock.js";
import { WORKFLOW_RUN_IDS, WORKFLOW_RUN_RECORDS } from "#fixtures/data/workflow/run/records.js";
import { mintedRunId } from "#fixtures/data/workflow/run/writes.js";
import { ManualClock } from "#renderer/lib/clock.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import { workflowRunsRoute } from "#renderer/routing/readers.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import { followSessionPointer } from "#renderer/features/workflows/open-session.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { offScreenRowLimit, openingPageLimit } from "#test/helpers/session/store/fixtures.js";
import { RunHeader } from "./RunHeader.js";

const NODE_KINDS: Readonly<Record<string, string>> = {
  review: "agent.run",
  summary: "developer.run-tests",
  approve: "human.approval",
};

function fixtureRun(workflowRunId: string): WorkflowRunReadResponse {
  const record = WORKFLOW_RUN_RECORDS.find((run) => run.read.workflowRunId === workflowRunId);
  if (record === undefined) {
    throw new Error(`the fixture daemon holds no run ${workflowRunId}`);
  }
  return record.read;
}

/** The two snapshot points each `Open in Review` press asked for. */
type ReviewRequest = readonly [WorkflowRunSnapshotPoint, WorkflowRunSnapshotPoint];

/** What a rendered header hands its case: the daemon calls made, and the fixture daemon's clock. */
interface HeaderUnderTest {
  readonly calls: readonly RecordedDaemonCall[];
  /** Moves the fixture daemon on, so the replies it holds back arrive. */
  readonly advanceDaemon: (deltaMs: number) => Promise<void>;
}

/** The header over `run`, on a bridge that records every call and answers each as the fixture. */
function renderHeader(
  run: WorkflowRunReadResponse,
  reviews: ReviewRequest[] = [],
  openedRuns: string[] = [],
  nodeKind: (nodeId: string) => string | undefined = (nodeId) => NODE_KINDS[nodeId],
  clock: ManualClock = new ManualClock(WORKFLOW_FIXTURE_NOW_MS),
): HeaderUnderTest {
  const { bridge, calls, engine } = bridgeAnswering(async (_call, passThrough) => passThrough());
  render(
    <RunHeader
      run={run}
      workflowName="Nightly digest"
      versionNumber={2}
      nodeKind={nodeKind}
      nodeName={(nodeId) => nodeId}
      payerOf={() => ({ kind: "unread" })}
      bridge={bridge}
      onOpenRun={(workflowRunId) => {
        openedRuns.push(workflowRunId);
      }}
      onOpenSession={() => Promise.resolve("opened")}
      onOpenMessage={() => Promise.resolve("opened")}
      onOpenWorkflow={() => Promise.resolve("opened")}
      onOpenReview={(from, to) => {
        reviews.push([from, to]);
        return Promise.resolve("opened");
      }}
    />,
    { wrapper: bridgeWrapper(bridge, clock) },
  );
  return {
    calls,
    advanceDaemon: async (deltaMs) => {
      await act(async () => {
        engine.advance(deltaMs);
      });
    },
  };
}

function control(name: string): HTMLElement {
  return screen.getByRole("button", { name });
}

describe("a run's header", () => {
  it("refuses the controls a run's state does not allow, and only an allowed press is sent", () => {
    const endedCalls = renderHeader(fixtureRun(WORKFLOW_RUN_IDS.succeeded)).calls;
    const endedCancel = control("Cancel");
    const endedResume = control("Resume");
    expect(endedCancel.getAttribute("aria-disabled")).toBe("true");
    expect(endedCancel.getAttribute("aria-describedby")).not.toBeNull();
    expect(screen.getByText("Cancel · this run has already finished")).toBeDefined();
    expect(endedResume.getAttribute("aria-disabled")).toBe("true");
    expect(screen.getByText("Resume · this run is not parked")).toBeDefined();
    // A new run of the pinned version can start beside a run in any state.
    expect(control("Re-run").getAttribute("aria-disabled")).toBe("false");
    fireEvent.click(endedCancel);
    fireEvent.click(endedResume);
    expect(endedCalls.map((call) => call.method)).toStrictEqual([]);
    cleanup();

    const goingCalls = renderHeader(fixtureRun(WORKFLOW_RUN_IDS.running)).calls;
    expect(control("Resume").getAttribute("aria-disabled")).toBe("true");
    expect(screen.getByText("Resume · this run is not parked")).toBeDefined();
    fireEvent.click(control("Resume"));
    fireEvent.click(control("Cancel"));
    expect(goingCalls.map((call) => call.method)).toStrictEqual(["workflow.run.cancel"]);
    cleanup();

    // A failed run parked on its failed step has not ended: Resume picks it up, Cancel ends it.
    const parked = fixtureRun(WORKFLOW_RUN_IDS.failed);
    if (parked.status !== "failed") {
      throw new Error("the fixture's failed run is not failed");
    }
    const failedCalls = renderHeader(parked).calls;
    fireEvent.click(control("Resume"));
    fireEvent.click(control("Cancel"));
    expect(failedCalls.map((call) => call.method)).toStrictEqual([
      "workflow.run.resume",
      "workflow.run.cancel",
    ]);
    cleanup();

    // A failed run that ended refuses both, in words.
    const endedFailedCalls = renderHeader({ ...parked, finishedAt: parked.startedAt }).calls;
    expect(control("Resume").getAttribute("aria-disabled")).toBe("true");
    expect(control("Cancel").getAttribute("aria-disabled")).toBe("true");
    expect(screen.getByText("Resume · this run is not parked")).toBeDefined();
    expect(screen.getByText("Cancel · this run has already finished")).toBeDefined();
    fireEvent.click(control("Resume"));
    fireEvent.click(control("Cancel"));
    expect(endedFailedCalls.map((call) => call.method)).toStrictEqual([]);
  });

  it("asks the daemon to re-run this run and opens the new run it starts", async () => {
    const source = fixtureRun(WORKFLOW_RUN_IDS.failed);
    const openedRuns: string[] = [];
    const { calls, advanceDaemon } = renderHeader(source, [], openedRuns);
    fireEvent.click(control("Re-run"));
    await advanceDaemon(1_000);

    expect(calls).toStrictEqual([
      {
        method: "workflow.run.rerun",
        params: { workflowRunId: source.workflowRunId, clientIdempotencyKey: expect.any(String) },
      },
    ]);
    expect(openedRuns).toStrictEqual([mintedRunId("rerun", 0)]);
  });

  it("stays on the page and says Session not found on a link into a deleted session", async () => {
    const clock = new ManualClock(WORKFLOW_FIXTURE_NOW_MS);
    const goneSessionId = "019b7a00-0280-75e5-8510-ada11a5a3999" as SessionId;
    const run: WorkflowRunReadResponse = {
      ...fixtureRun(WORKFLOW_RUN_IDS.succeeded),
      startedBy: { kind: "chat", sessionId: goneSessionId },
    };
    const frameStore = new WindowStore({ initialRoute: workflowRunsRoute(run.workflowRunId) });
    const routeBefore = frameStore.getState().route;
    const registry = new SessionStoreRegistry({
      openingPageLimit,
      offScreenRowLimit,
      clock,
      refreshDebounceMs: 0,
      read: () =>
        Promise.reject(
          new RefusalError(refuse("daemon", "session.notFound", "That session is gone.")),
        ),
    });
    const { bridge } = bridgeAnswering(async (_call, passThrough) => passThrough());
    render(
      <RunHeader
        run={run}
        workflowName="Nightly digest"
        versionNumber={2}
        nodeKind={(nodeId) => NODE_KINDS[nodeId]}
        nodeName={(nodeId) => nodeId}
        payerOf={() => ({ kind: "unread" })}
        bridge={bridge}
        onOpenRun={() => undefined}
        onOpenSession={() => Promise.resolve("opened")}
        onOpenMessage={(sessionId, cursor, pressedControl) =>
          followSessionPointer(frameStore, registry, pressedControl, sessionId, {
            messageAnchorCursor: cursor,
          })
        }
        onOpenWorkflow={() => Promise.resolve("opened")}
        onOpenReview={() => Promise.resolve("opened")}
      />,
      { wrapper: withAnnouncer(bridgeWrapper(bridge, clock)) },
    );
    const goneLine = (): string | null | undefined =>
      document.querySelector(".meridian-missing-target-line")?.textContent;
    // The session's first read, which the window's event subscriber asks for on every open.
    const pressAndRead = async (): Promise<void> => {
      fireEvent.click(control("Open the message that started it"));
      await act(async () => {
        registry.requestRefresh(goneSessionId, "subscribe");
        clock.advance(0);
        await crossMacrotaskBoundary();
      });
    };

    await pressAndRead();
    expect(goneLine()).toBe("Session not found");
    expect(frameStore.getState().route).toBe(routeBefore);
    // Nothing keeps asking the background service for a session that is not there.
    expect(registry.has(goneSessionId)).toBe(false);

    // The next act puts it away, and the same link pressed again says it again.
    fireEvent.pointerDown(document.body);
    expect(goneLine()).toBeUndefined();
    await pressAndRead();
    expect(goneLine()).toBe("Session not found");
    expect(frameStore.getState().route).toBe(routeBefore);
    registry.disposeAll();
  });
});
