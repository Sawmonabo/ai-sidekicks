import { act } from "@testing-library/react";
import { expect, it, onTestFinished } from "vitest";
import { userEvent } from "vitest/browser";

import { WORKFLOW_RUN_IDS } from "#fixtures/data/workflow/run/records.js";
import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { mountWorkflowsScreen } from "#renderer/features/workflows/WorkflowsScreen.test-support.js";
import { workflowRunsRoute } from "#renderer/routing/readers.js";
import { awaitRunGraphSettled } from "#test/helpers/run-graph-settled.js";
import { advanceScenarioUntil } from "#test/helpers/scenario/manual-clock.js";

it("lets keyboard users reach a workflow node and leave the run graph", async () => {
  installMeridianTokens(document);
  const mounted = await mountWorkflowsScreen({
    route: workflowRunsRoute(WORKFLOW_RUN_IDS.waitingApproval),
  });
  onTestFinished(mounted.unmount);
  await advanceScenarioUntil(mounted.engine, () => {
    expect(document.querySelector(".meridian-run-graph")).not.toBeNull();
  });
  const graph = document.querySelector(".meridian-run-graph") ?? expect.fail("no run graph");
  await awaitRunGraphSettled(document.body);

  const before = document.createElement("button");
  const after = document.createElement("button");
  graph.before(before);
  graph.after(after);
  onTestFinished(() => {
    before.remove();
    after.remove();
  });

  act(() => before.focus());
  let reachedNode = false;
  for (let press = 0; press < 20 && document.activeElement !== after; press += 1) {
    await act(() => userEvent.tab());
    const focused = document.activeElement;
    if (graph.contains(focused) && focused?.matches(".react-flow__node")) {
      reachedNode = true;
    }
  }
  expect(reachedNode).toBe(true);
  expect(document.activeElement).toBe(after);
});
