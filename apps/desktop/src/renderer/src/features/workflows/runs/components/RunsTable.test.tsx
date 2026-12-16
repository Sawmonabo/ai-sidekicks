// `Delete run` on a run still going or parked on a failed or stopped step is refused with
// `Cancel it first.`, and pressing it asks nothing: no confirm opens and nothing is sent, so a
// run's steps and their data are not deleted from under it. The same press on a finished run opens
// the confirm, and a delete the daemon served reads the list again, so the confirm never waits on a
// stream that may be down.

import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import {
  WORKFLOW_RUN_IDS,
  WORKFLOW_RUN_RECORDS,
  summaryOfRun,
} from "#fixtures/data/workflow/run/records.js";
import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { bridgeAnswering } from "#test/helpers/fixture/bridge.js";
import { RunsTable } from "./RunsTable.js";

function playbackRun(workflowRunId: string): ReturnType<typeof summaryOfRun> {
  const run = WORKFLOW_RUN_RECORDS.find((record) => record.read.workflowRunId === workflowRunId);
  if (run === undefined) {
    throw new Error(`the playback has no run ${workflowRunId}`);
  }
  return summaryOfRun(run);
}

describe("the runs table's `Delete run`", () => {
  it("refuses a waiting or parked run in place, asks for a finished one and reads again once deleted", async () => {
    const waiting = playbackRun(WORKFLOW_RUN_IDS.waitingApproval);
    const parked = playbackRun(WORKFLOW_RUN_IDS.failed);
    const stopped = playbackRun(WORKFLOW_RUN_IDS.stopped);
    const finished = playbackRun(WORKFLOW_RUN_IDS.succeeded);
    const { bridge, calls } = bridgeAnswering(async (call, passThrough) =>
      call.method === "workflow.run.delete"
        ? { workflowRunId: finished.workflowRunId, deleted: true }
        : passThrough(),
    );
    const onRunDeleted = vi.fn();
    render(
      <RunsTable
        runs={[waiting, parked, stopped, finished]}
        payerOf={() => ({ kind: "unread" })}
        bridge={bridge}
        onOpenRun={() => undefined}
        onRunDeleted={onRunDeleted}
        nowMs={0}
      />,
      { wrapper: bridgeWrapper(bridge) },
    );
    const rows = screen.getAllByRole("row").slice(1);
    const finishedRow = rows.pop();
    if (finishedRow === undefined || rows.length !== 3) {
      throw new Error("the table did not draw every run");
    }
    expect(screen.getByText("Stopped").closest(".meridian-chip--neutral")).not.toBeNull();

    for (const refusedRow of rows) {
      fireEvent.click(within(refusedRow).getByRole("button", { name: "Delete run" }));
      expect(
        within(refusedRow).getByRole("button", {
          name: "Delete run",
          description: "Cancel it first.",
        }),
      ).toBeTruthy();
      expect(within(refusedRow).queryByRole("group", { name: "Delete this run?" })).toBeNull();
    }

    fireEvent.click(within(finishedRow).getByRole("button", { name: "Delete run" }));
    const confirm = within(finishedRow).getByRole("group", { name: "Delete this run?" });
    expect(calls.filter((call) => call.method === "workflow.run.delete")).toStrictEqual([]);

    fireEvent.click(within(confirm).getByRole("button", { name: "Delete run" }));
    await waitFor(() => {
      expect(onRunDeleted).toHaveBeenCalledOnce();
    });
    expect(calls.filter((call) => call.method === "workflow.run.delete")).toHaveLength(1);
  });
});
