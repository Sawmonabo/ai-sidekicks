// A session's local state follows its subject. A workflow approval remains counted after
// navigating back from the run's page.

import { useState } from "react";

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";

import { WORKFLOW_RUN_IDS } from "#fixtures/data/workflow/run/records.js";
import { advanceScenarioUntil } from "#test/helpers/scenario/manual-clock.js";
import {
  createWorkflowCommandTargets,
  registerWorkflowScreens,
} from "#renderer/features/workflows/index.js";
import {
  attentionOf,
  mountWorkflowsScreen,
  navigate,
  nextWaitingControl,
  openRunId,
  press,
} from "#renderer/features/workflows/WorkflowsScreen.test-support.js";
import { sessionRoute, workflowRunsRoute } from "#renderer/routing/readers.js";
import { type AppRoute } from "#renderer/routing/routes.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { AppRouter } from "./AppRouter.js";
import { screenRegistry } from "#renderer/registries/screens/registry.js";
import { type ScreenContext } from "#renderer/registries/screens/context.js";

afterEach(cleanup);

/** Local state that would expose the previous session's words if its screen were reused. */
function SessionDraftProbe(): React.JSX.Element {
  const [draft, setDraft] = useState("");
  return (
    <input aria-label="Draft" value={draft} onChange={(event) => setDraft(event.target.value)} />
  );
}

function sessionScreenAt(route: AppRoute): React.JSX.Element {
  return (
    <AppRouter
      context={{ route, frameStore: new WindowStore({ initialRoute: route }) } as ScreenContext}
    />
  );
}

describe("AppRouter — session state follows its subject", () => {
  afterEach(() => {
    screenRegistry.unregister("session");
  });

  it("keeps the draft when a message opens in the same session and clears it in another", () => {
    screenRegistry.register({
      name: "session",
      owner: "session-draft-test",
      render: () => <SessionDraftProbe />,
    });
    const view = render(sessionScreenAt(sessionRoute("session-one", undefined)));
    fireEvent.change(screen.getByRole("textbox", { name: "Draft" }), {
      target: { value: "words belonging to session one" },
    });

    view.rerender(sessionScreenAt(sessionRoute("session-one", "message-1")));
    expect(screen.getByRole<HTMLInputElement>("textbox", { name: "Draft" }).value).toBe(
      "words belonging to session one",
    );

    view.rerender(sessionScreenAt(sessionRoute("session-two", undefined)));
    expect(screen.getByRole<HTMLInputElement>("textbox", { name: "Draft" }).value).toBe("");
  });
});

describe("AppRouter — the workflows screen across a run's page", () => {
  beforeAll(async () => {
    registerWorkflowScreens(screenRegistry, createWorkflowCommandTargets());
    await screenRegistry.preload("workflows");
  });

  afterAll(() => {
    screenRegistry.unregister("workflows");
  });

  it("opens the list with `That run is not here.` for a run the daemon does not have", async () => {
    const mounted = await mountWorkflowsScreen({
      route: workflowRunsRoute(UNKNOWN_RUN_ID),
      mount: routedThroughRouter,
    });

    await advanceScenarioUntil(mounted.engine, () => {
      expect(screen.getByText("That run is not here.")).toBeTruthy();
    });
    expect(openRunId(mounted)).toBeUndefined();
  });

  it("keeps the count of runs answered while a run's page opens and closes", async () => {
    let owed: readonly string[] = [WORKFLOW_RUN_IDS.waitingApproval];
    const mounted = await mountWorkflowsScreen({
      route: workflowRunsRoute(undefined),
      mount: routedThroughRouter,
      answer: async (call, passThrough) => {
        const reply = await passThrough();
        return call.method === "workflow.run.attention.list" ? attentionOf(reply, owed) : reply;
      },
    });
    await advanceScenarioUntil(mounted.engine, () => {
      expect(nextWaitingControl().textContent).toBe("Next waiting (1)");
    });

    await press(nextWaitingControl());
    await advanceScenarioUntil(mounted.engine, () => {
      expect(screen.getByRole("button", { name: "Approve" })).toBeTruthy();
    });
    owed = [];
    await press("Approve");
    await advanceScenarioUntil(mounted.engine, () => {
      expect(screen.getByText(/^Approved at/u)).toBeTruthy();
    });
    await navigate(mounted);

    await advanceScenarioUntil(mounted.engine, () => {
      expect(screen.getByText(/^Nothing waiting · you answered/u).textContent).toMatch(
        /^Nothing waiting · you answered 1 run this /u,
      );
    });
    expect(mounted.calls.filter((call) => call.method === "workflow.gate.resolve")).toMatchObject([
      { params: { workflowRunId: WORKFLOW_RUN_IDS.waitingApproval, decision: "approved" } },
    ]);
  });
});

/** A run id no run in the playback has. */
const UNKNOWN_RUN_ID = "019b7a10-0280-75e5-8510-ada11a5a4999";

/** The workflows screen as the window draws it: through the router. */
function routedThroughRouter(context: ScreenContext): React.JSX.Element {
  return <AppRouter context={context} />;
}
