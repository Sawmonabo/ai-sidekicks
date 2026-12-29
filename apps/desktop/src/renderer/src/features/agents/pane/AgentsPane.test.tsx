// The Sidekicks pane's list view over one scripted tree: a lead's run child with a Codex helper
// under it and a helper under that. A helper's row starts with the kind its provider wrote, its
// nickname only in the name's hover; `Stop all running` asks the daemon to stop the whole tree.

import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";
import type {
  AgentChildRunLinkListResponse,
  ChildRunHead,
  ChildRunLink,
} from "@ai-sidekicks/contracts/orchestration";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { AgentChildRunStopAllRequest } from "@ai-sidekicks/contracts/run/children";

import { HOVER_LABEL_TEXT_ATTRIBUTE } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { ManualClock } from "#renderer/lib/clock.js";
import { REFRESH_MAX_WAIT_MS } from "#renderer/lib/reads/refresh/caps.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { ServedProviderSections } from "#renderer/store/providers/ServedProviderSections.test-support.js";
import { initializedStore } from "#test/helpers/session/store/fixtures.js";
import type { AgentsPaneCalls } from "../reads.js";
import { bridgeAnswering, unscriptedScenario } from "#test/helpers/fixture/bridge.js";
import { AgentsPane } from "./AgentsPane.js";

const LEAD_AGENT_ID = "019b7b30-0280-7c3d-8110-cca0117a0161" as AgentId;
const DOCS_AGENT_ID = "019b7b30-0280-7c3d-8110-cca0117a0163" as AgentId;
const LEAD_RUN_ID = "019b7b30-0280-7c3d-8110-cca0117a0170" as RunId;
const DOCS_RUN_ID = "019b7b30-0280-7c3d-8110-cca0117a0171" as RunId;
const WORKER_HANDLE = "worker-1" as ChildHandle;
const EXPLORER_HANDLE = "explorer-1" as ChildHandle;

describe("the Sidekicks pane's list view", () => {
  it("names a Codex helper by its kind with its nickname only on the name's hover", async () => {
    const { container, requests } = await renderPane(recordingCalls().calls);

    const workerName = screen.getByText("worker");
    expect(workerName.getAttribute(HOVER_LABEL_TEXT_ATTRIBUTE)).toBe("Euler");
    expect(container.textContent).not.toContain("Euler");
    expect(container.textContent).toContain("Fix parser");

    await act(async () => {
      fireEvent.click(workerName);
      await crossMacrotaskBoundary();
    });
    fireEvent.click(screen.getByRole("button", { name: "All" }));
    expect(screen.getByText("worker").getAttribute(HOVER_LABEL_TEXT_ATTRIBUTE)).toBe("Euler");
    fireEvent.click(screen.getByText("worker"));
    expect(requests).toEqual([
      { method: "agent.definition.list", params: { subscriptionId: expect.any(String) } },
      { method: "transcript.childRun.expand", params: { runId: WORKER_HELPER.childRunId } },
    ]);
  });

  it("asks the daemon once to stop the session's whole tree", async () => {
    const recorded = recordingCalls();
    await renderPane(recorded.calls);

    fireEvent.click(screen.getByRole("button", { name: "Stop all running" }));
    expect(recorded.stops).toStrictEqual([]);
    expect(screen.getByText("Stop 3 running sidekicks?")).toBeDefined();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Stop" }));
      await crossMacrotaskBoundary();
    });

    expect(recorded.stops).toStrictEqual([
      {
        sessionId: "session-sidekicks-pane",
        interruptEverything: false,
        confirmedRuns: [DOCS_RUN.childRunId, WORKER_HELPER.childRunId, EXPLORER_HELPER.childRunId],
      },
    ]);
  });
});

/** The pane over a fresh session on frozen time, with its first read of the tree settled. */
async function renderPane(calls: AgentsPaneCalls) {
  const clock = new ManualClock(0);
  const sessionStore = initializedStore("session-sidekicks-pane");
  const { bridge, calls: requests } = bridgeAnswering((call, passThrough) => {
    if (call.method === "agent.definition.list")
      return Promise.resolve({
        ...(call.params as { subscriptionId: string }),
        sequence: 0,
        itemCount: 0,
        workflowUsage: false,
        lastUsedAt: false,
      });
    return call.method === "transcript.childRun.expand"
      ? Promise.resolve({
          runId: WORKER_HELPER.childRunId,
          earlierRunIds: [],
          parentRunId: DOCS_RUN_ID,
          state: WORKER_HELPER.state,
          entries: [],
          hasMore: false,
        })
      : passThrough();
  }, unscriptedScenario("sidekicks-pane"));
  const rendered = render(
    <PlatformBridgeProvider bridge={bridge} clock={clock}>
      <LiveAnnouncerProvider clock={clock}>
        <ServedProviderSections>
          <AgentsPane bridge={bridge} sessionStore={sessionStore} calls={calls} />
        </ServedProviderSections>
      </LiveAnnouncerProvider>
    </PlatformBridgeProvider>,
  );
  await act(async () => {
    clock.advance(REFRESH_MAX_WAIT_MS);
    for (let pass = 0; pass < 4; pass += 1) {
      await crossMacrotaskBoundary();
    }
  });
  return { container: rendered.container, requests };
}

/** Calls that answer the scripted tree and record each stop sent. */
function recordingCalls(): {
  readonly calls: AgentsPaneCalls;
  readonly stops: AgentChildRunStopAllRequest[];
} {
  const stops: AgentChildRunStopAllRequest[] = [];
  return {
    stops,
    calls: {
      readChildRunLinks: () => Promise.resolve(SCRIPTED_TREE),
      stopAllChildRuns: (_bridge, request) => {
        stops.push(request);
        return Promise.resolve({ children: [], sessions: [] });
      },
    },
  };
}

/** A live head with the given name, ask and nickname. */
function liveHead(
  agentName: string,
  ask: string,
  ancestry: ChildRunHead["ancestry"],
  nickname?: string,
): ChildRunHead {
  return {
    providerName: "codex" as ChildRunHead["providerName"],
    canSteer: true,
    agentName,
    ...(nickname === undefined ? {} : { nickname }),
    ask,
    task: ask,
    modelId: "gpt-6-luna",
    effort: "medium",
    toolCount: 3,
    tokens: 8400,
    spendUsdMicros: 39_100,
    startedAt: "2026-12-10T21:00:00Z",
    endedAt: null,
    activity: null,
    result: null,
    failureReason: null,
    ancestry,
  };
}

const DOCS_RUN: ChildRunLink = {
  kind: "run",
  commandProvider: "codex" as ChildRunHead["providerName"],
  bindingRevision: "a".repeat(64),
  runVersion: 1,
  childHandle: "docs" as ChildHandle,
  childRunId: DOCS_RUN_ID,
  parentRunId: LEAD_RUN_ID,
  agentId: DOCS_AGENT_ID,
  state: "running",
  head: liveHead("Docs", "Write the changelog line", [{ kind: "agent", agentId: LEAD_AGENT_ID }]),
};

const WORKER_HELPER: ChildRunLink = {
  kind: "providerChild",
  runVersion: 1,
  runId: DOCS_RUN_ID,
  childRunId: "019b7b30-0280-7c3d-8110-cca0117a0172" as RunId,
  childHandle: WORKER_HANDLE,
  state: "running",
  isInBackground: false,
  head: liveHead(
    "worker",
    "Fix parser",
    [
      { kind: "agent", agentId: LEAD_AGENT_ID },
      { kind: "agent", agentId: DOCS_AGENT_ID },
    ],
    "Euler",
  ),
};

const EXPLORER_HELPER: ChildRunLink = {
  kind: "providerChild",
  runVersion: 1,
  runId: DOCS_RUN_ID,
  childRunId: "019b7b30-0280-7c3d-8110-cca0117a0173" as RunId,
  childHandle: EXPLORER_HANDLE,
  parentChildHandle: WORKER_HANDLE,
  state: "running",
  isInBackground: false,
  head: liveHead("explorer", "Find the grammar", [
    { kind: "agent", agentId: LEAD_AGENT_ID },
    { kind: "agent", agentId: DOCS_AGENT_ID },
    { kind: "providerChild", runId: DOCS_RUN_ID, childHandle: WORKER_HANDLE },
  ]),
};

const SCRIPTED_TREE: AgentChildRunLinkListResponse = {
  children: [DOCS_RUN, WORKER_HELPER, EXPLORER_HELPER],
  stopTargets: [DOCS_RUN.childRunId, WORKER_HELPER.childRunId, EXPLORER_HELPER.childRunId],
  counts: { live: 3, total: 3, waiting: 0 },
  interruptedTurns: [],
  rejectedCreates: [],
};
