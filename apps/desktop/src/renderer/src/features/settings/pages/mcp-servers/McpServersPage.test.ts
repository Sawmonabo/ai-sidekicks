// The MCP servers page, driven with the daemon verbs handed in as arguments. The three
// servers are the arms the page must draw: a connected binding, one needing authorization while a
// leg is fine, and one whose binding store could not be read; a plugin's server and a project's
// unused copy of a name join them where a case reads where each binding applies. Every status and
// outcome is drawn as the daemon reported it, and a server's readings and controls are drawn only
// while it is selected: the first server when the page opens, or the one picked from the list.

import { act, cleanup, fireEvent, render, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  McpServerInventoryEntry,
  McpServerMutationResponse,
} from "@ai-sidekicks/contracts/mcp/server";
import type { DistroName } from "@ai-sidekicks/contracts/place";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { LOADING_NOTICE_DELAY_MS } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { RETRY_WAITS_MS } from "#renderer/lib/reads/refresh/retries.js";
import { frozenClockOf, settleScheduledRead } from "#test/helpers/scheduled-read.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { drawnText } from "#test/helpers/live-region.js";
import {
  type McpServerOperations,
  bindingIdFor,
  CLAUDE,
  FILESYSTEM,
  fixtureBridge,
  LEG_A,
  LEG_B,
  mcpPageTree,
  operationsServing,
  PARTIAL_APPLICATION,
  renderSettledMcpPage,
  SESSION_A,
  SESSION_B,
  TOOL_SWITCHED_OFF,
} from "./McpServersPage.test-support.js";

afterEach(() => {
  cleanup();
});

const CODEX = "codex" as ProviderId;

const ISSUE_TRACKER: McpServerInventoryEntry = {
  provider: CODEX,
  scope: "project",
  scopeRef: "/work/repo",
  serverName: "issue-tracker",
  keptOutBy: [],
  hasSecretArgs: false,
  proofOfPossessionRequired: false,
  signInByProvider: false,
  canSignIn: true,
  canSignOut: false,
  isSignedIn: false,
  serverBindingId: bindingIdFor("issue-tracker"),
  config: {
    transport: "http",
    url: "https://issues.example.test/mcp",
    headerNames: ["X-Workspace"],
    bearerTokenEnvVar: "ISSUES_TOKEN",
  },
  status: "needsAuth",
  legs: [
    { sessionId: SESSION_A, bindingId: LEG_A, status: "needsAuth" },
    { sessionId: SESSION_B, bindingId: LEG_B, status: "connected" },
  ],
  enabled: true,
  tools: [],
};

const SCRATCHPAD: McpServerInventoryEntry = {
  provider: CLAUDE,
  scope: "local",
  scopeRef: "/work/repo",
  place: { distro: "Ubuntu" as DistroName },
  serverName: "scratchpad",
  keptOutBy: [],
  hasSecretArgs: false,
  proofOfPossessionRequired: false,
  signInByProvider: false,
  canSignIn: false,
  canSignOut: false,
  isSignedIn: false,
  serverBindingId: bindingIdFor("local-scratchpad"),
  config: { transport: "stdio", command: "./scripts/scratchpad-mcp" },
  status: "unknown",
  bindingStoreUnavailable: true,
};

// The project's shared copy of the scratchpad name, which its own copy outside the repo replaces.
const SHARED_SCRATCHPAD: McpServerInventoryEntry = {
  provider: CLAUDE,
  scope: "project",
  scopeRef: "/work/repo",
  serverName: "scratchpad",
  keptOutBy: [],
  hasSecretArgs: false,
  proofOfPossessionRequired: false,
  signInByProvider: false,
  canSignIn: false,
  canSignOut: false,
  isSignedIn: false,
  serverBindingId: bindingIdFor("scratchpad"),
  config: { transport: "stdio", command: "scratchpad-mcp" },
  status: "unknown",
  supersededIn: [{ path: "/work/repo" }],
  enabled: true,
  tools: [],
};

// A claude.ai connector, whose switch applies one project at a time.
const LINEAR: McpServerInventoryEntry = {
  provider: CLAUDE,
  scope: "connector",
  scopeRef: "account-work" as ProviderAccountId,
  serverName: "linear",
  keptOutBy: [],
  hasSecretArgs: false,
  proofOfPossessionRequired: false,
  signInByProvider: false,
  canSignIn: true,
  canSignOut: false,
  isSignedIn: false,
  serverBindingId: bindingIdFor("linear"),
  config: { transport: "http", url: "https://mcp.linear.example/" },
  status: "connected",
  enabled: true,
  tools: [],
};

/**
 * The first row's `On for runs` switch, the press most mutation cases make. Throws so a case that
 * never reached a settled inventory fails at the press.
 */
function firstEnableButton(container: HTMLElement): HTMLElement {
  const label = [...container.querySelectorAll(".meridian-switch__label")].find(
    (candidate) => candidate.textContent === "On for runs",
  );
  const control = label?.querySelector('[role="switch"]');
  if (!(control instanceof HTMLElement)) {
    throw new Error("the settled inventory rendered no enablement control to press");
  }
  return control;
}

function entryNamed(container: HTMLElement, serverName: string, nth = 0): Element | undefined {
  return [...container.querySelectorAll(".meridian-mcp__entry")].filter(
    (entry) =>
      entry.querySelector(".meridian-mcp__entry-identity")?.firstChild?.textContent === serverName,
  )[nth];
}

/** The selected server's `Sign in to this server` button. */
function signInButton(container: HTMLElement): HTMLElement {
  const button = [...container.querySelectorAll(".meridian-mcp__detail button")].find(
    (candidate) => candidate.textContent === "Sign in to this server",
  );
  if (!(button instanceof HTMLElement)) {
    throw new Error("the selected server drew no sign-in control");
  }
  return button;
}

/** Picks the named server from the list and answers the selected server's pane. */
function selectServer(container: HTMLElement, serverName: string, nth = 0): Element {
  const entry = entryNamed(container, serverName, nth);
  if (entry === undefined) {
    throw new Error(`the list drew no server named ${serverName}`);
  }
  fireEvent.click(entry);
  const detail = container.querySelector(".meridian-mcp__detail");
  if (detail === null) {
    throw new Error("the page drew no selected server's pane");
  }
  return detail;
}

describe("McpServersPage", () => {
  it("checks connections only on request and keeps later status notices authoritative", async () => {
    let changed = (): void => undefined;
    let server: McpServerInventoryEntry = { ...FILESYSTEM, status: "unknown" };
    const listInventory = vi.fn<McpServerOperations["listInventory"]>(async (signal, probe) => {
      if (probe) server = { ...server, observedAt: "2026-01-01T08:55:00.000Z" };
      return await operationsServing([server]).listInventory(signal);
    });
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([], {
        listInventory,
        sendReconnect: async () =>
          await Promise.resolve({
            legs: [
              { sessionId: SESSION_A, bindingId: LEG_A, status: "connected" as const },
              { sessionId: SESSION_B, bindingId: LEG_B, status: "failed" as const },
            ],
          }),
        subscribeInventoryChanges: (onChange) => {
          changed = onChange;
          return () => undefined;
        },
      }),
    );
    const detail = within(container).getByRole("region", { name: "Selected server" });
    expect(drawnText(detail)).toContain("No status yet");
    const check = within(container).getByRole("button", { name: "Check all servers" });
    fireEvent.click(check);
    expect(check).toHaveProperty("disabled", true);
    await settleScheduledRead(clock);
    expect(check).toHaveProperty("disabled", false);
    expect(drawnText(detail)).toContain("Status unavailable");
    expect(drawnText(detail)).not.toContain("Connected");

    server = { ...FILESYSTEM, status: "failed", failureReason: "The server did not start" };
    act(() => changed());
    await settleScheduledRead(clock);
    expect(drawnText(detail)).toContain("The server did not start");
    expect(drawnText(detail)).not.toContain("Status unavailable");
    server = FILESYSTEM;
    fireEvent.click(within(detail).getByRole("button", { name: "Reconnect" }));
    await act(crossMacrotaskBoundary);
    await settleScheduledRead(clock);
    expect(drawnText(detail)).toContain("Connected");
    expect(drawnText(detail)).toContain("Couldn't reconnect in Tidy the docs");
    expect(drawnText(detail)).not.toContain("Couldn't reconnect in Fix login");
    expect(listInventory.mock.calls.map(([, probe]) => probe)).toEqual([
      undefined,
      true,
      undefined,
      undefined,
    ]);
  });

  it("removes only the confirmed binding when two scopes share the same server name", async () => {
    const sendDelete = vi.fn(async () => ({ applied: "userConfigWrite" as const }));
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([SCRATCHPAD, SHARED_SCRATCHPAD], { sendDelete }),
      () => "delete-press",
    );
    const selected = within(selectServer(container, "scratchpad", 0) as HTMLElement);
    const remove = (): void => {
      fireEvent.click(selected.getByRole("button", { name: "Remove" }));
    };
    remove();
    expect(sendDelete).not.toHaveBeenCalled();
    fireEvent.click(selected.getByRole("button", { name: "Cancel" }));
    expect(sendDelete).not.toHaveBeenCalled();
    remove();
    fireEvent.click(selected.getByRole("button", { name: "Remove" }));
    await settleScheduledRead(clock);

    expect(sendDelete.mock.calls).toStrictEqual([
      [
        {
          provider: CLAUDE,
          scope: "local",
          scopeRef: "/work/repo",
          place: { distro: "Ubuntu" },
          serverName: "scratchpad",
          clientIdempotencyKey: "delete-press",
        },
      ],
    ]);
  });

  it("settles a partial application in place: saved, and one session still on the old setting", async () => {
    const { container, clock } = await renderSettledMcpPage(operationsServing([FILESYSTEM]));
    selectServer(container, "filesystem");
    fireEvent.click(firstEnableButton(container));
    await settleScheduledRead(clock);
    const lines = [...container.querySelectorAll(".meridian-mcp__outcome p")].map(
      (line) => line.textContent,
    );
    expect(lines).toStrictEqual([
      "Applies to new sessions",
      "Tidy the docs is still running with the old setting",
    ]);
  });

  it("clears only the facet chosen back to the server's own value, and settles under it", async () => {
    const sendToolOverride = vi.fn(async () => await Promise.resolve(TOOL_SWITCHED_OFF));
    const sendClearToolOverride = vi.fn(async () => await Promise.resolve(TOOL_SWITCHED_OFF));
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([FILESYSTEM], { sendToolOverride, sendClearToolOverride }),
      () => "clear-press",
    );
    selectServer(container, "filesystem");
    const [approval] = container.querySelectorAll(".meridian-mcp__tool select");
    if (approval === undefined) {
      throw new Error("the settled inventory rendered no approval choice to make");
    }
    fireEvent.change(approval, { target: { value: "auto" } });
    await settleScheduledRead(clock);
    expect(sendToolOverride).not.toHaveBeenCalled();
    expect(sendClearToolOverride).toHaveBeenCalledWith({
      provider: CLAUDE,
      scope: "user",
      serverName: "filesystem",
      toolName: "write_file",
      facet: "approvalMode",
      clientIdempotencyKey: "clear-press",
    });
    expect(
      [...container.querySelectorAll(".meridian-mcp__tool .meridian-mcp__outcome")].map(
        (line) => line.textContent,
      ),
    ).toStrictEqual(["In force now"]);
  });

  it("switches one tool by sending only that facet, and settles under that tool", async () => {
    const sendToolOverride = vi.fn(async () => await Promise.resolve(TOOL_SWITCHED_OFF));
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([FILESYSTEM], { sendToolOverride }),
      () => "tool-press",
    );
    selectServer(container, "filesystem");
    const toolRow = container.querySelector(".meridian-mcp__tool");
    const toolSwitch = toolRow?.querySelector('[role="switch"]');
    if (!(toolSwitch instanceof HTMLElement)) {
      throw new Error("the settled inventory rendered no tool switch to press");
    }
    fireEvent.click(toolSwitch);
    await settleScheduledRead(clock);
    expect(sendToolOverride).toHaveBeenCalledWith({
      provider: CLAUDE,
      scope: "user",
      serverName: "filesystem",
      override: { toolName: "write_file", enabled: false },
      clientIdempotencyKey: "tool-press",
    });
    expect(toolRow?.querySelector(".meridian-mcp__outcome")?.textContent).toBe("In force now");
    expect(toolRow?.querySelectorAll(".meridian-mcp__outcome")).toHaveLength(1);
  });
});

describe("McpServersPage — a server switched per project", () => {
  it("sends each project's switch with that project's root and distribution", async () => {
    const sendEnabled = vi.fn(async () => await Promise.resolve(PARTIAL_APPLICATION));
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([LINEAR], { sendEnabled }),
      () => "project-press",
    );
    const switches = [...selectServer(container, "linear").querySelectorAll('[role="switch"]')];
    expect(switches).toHaveLength(2);
    for (const control of switches) {
      fireEvent.click(control);
    }
    await settleScheduledRead(clock);
    expect(sendEnabled.mock.calls.flat()).toStrictEqual([
      {
        provider: CLAUDE,
        scope: "connector",
        scopeRef: "account-work",
        serverName: "linear",
        enabled: false,
        projectRoot: "/work/atlas",
        clientIdempotencyKey: "project-press",
      },
      {
        provider: CLAUDE,
        scope: "connector",
        scopeRef: "account-work",
        serverName: "linear",
        enabled: false,
        projectRoot: "/home/me/beacon",
        place: { distro: "Ubuntu" },
        clientIdempotencyKey: "project-press",
      },
    ]);
  });
});

describe("McpServersPage — a project whose root was not read", () => {
  it("leaves its switch out, says nothing while the app reads again, then counts it", async () => {
    // A switch shown for a root that was not read would write a state the person never saw.
    const listInventory = vi.fn(
      async () =>
        await Promise.resolve({
          servers: [LINEAR],
          failedProviders: [],
          failedAccounts: [],
          providerPolicies: [],
          failedConfigFiles: [],
          failedRoots: [{ provider: CLAUDE, root: { path: "/work/atlas" } }],
        }),
    );
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([LINEAR], { listInventory }),
    );
    const detail = selectServer(container, "linear") as HTMLElement;
    expect(drawnText(detail)).toContain("On in each project");
    expect(detail.querySelectorAll('[role="switch"]')).toHaveLength(1);
    expect(drawnText(detail)).toContain("beacon");
    expect(drawnText(detail)).not.toContain("atlas");
    expect(within(detail).queryByRole("button", { name: "Try again" })).toBeNull();

    for (const waitMs of RETRY_WAITS_MS.slice(1)) {
      expect(drawnText(container)).not.toContain("Couldn't load");
      await act(async () => {
        frozenClockOf(clock).advance(waitMs);
        await settleScheduledRead(clock);
      });
    }

    expect(listInventory).toHaveBeenCalledTimes(RETRY_WAITS_MS.length);
    expect(drawnText(detail)).toContain("Couldn't load 1 project");
    expect(within(detail).getByRole("button", { name: "Try again" })).toBeDefined();
  });
});

describe("McpServersPage — signing in to a server", () => {
  it("sends the binding with the press's key and settles once its page is handed to the browser", async () => {
    const sendSignIn = vi.fn(
      async () =>
        await Promise.resolve({ authorizationUrl: "https://issues.example.test/authorize" }),
    );
    const { container, clock } = await renderSettledMcpPage(
      operationsServing([ISSUE_TRACKER], { sendSignIn }),
      () => "sign-in-press",
    );
    selectServer(container, "issue-tracker");
    fireEvent.click(signInButton(container));
    await settleScheduledRead(clock);
    expect(sendSignIn).toHaveBeenCalledWith({
      provider: CODEX,
      scope: "project",
      scopeRef: "/work/repo",
      serverName: "issue-tracker",
      clientIdempotencyKey: "sign-in-press",
    });
    expect(
      container.querySelector(".meridian-mcp__detail .meridian-mcp__outcome")?.textContent,
    ).toBe("The sign-in for that server opened in the default browser");
  });
});

/** Operations whose enablement mutation answers only when the case says so. */
function operationsHoldingTheirMutation(): {
  readonly operations: McpServerOperations;
  readonly answerHeldMutation: () => void;
} {
  const waiting: ((result: McpServerMutationResponse) => void)[] = [];
  return {
    operations: operationsServing([FILESYSTEM], {
      sendEnabled: async () =>
        await new Promise<McpServerMutationResponse>((resolve) => {
          waiting.push(resolve);
        }),
    }),
    answerHeldMutation: () => {
      for (const resolve of waiting.splice(0)) {
        resolve(PARTIAL_APPLICATION);
      }
    },
  };
}

// What the held mutation's answer prints.
const HELD_MUTATION_OUTCOME_TEXT = "Applies to new sessions";

describe("McpServersPage — a bridge replaced under a mounted page", () => {
  it("shows no outcome from a bridge the mount no longer holds", async () => {
    const superseded = operationsHoldingTheirMutation();
    const supersededBridge = fixtureBridge();
    const { container, rerender } = render(mcpPageTree(supersededBridge, superseded.operations));
    await settleScheduledRead(supersededBridge.scenarioEngine.clock);
    selectServer(container, "filesystem");
    fireEvent.click(firstEnableButton(container));
    expect(drawnText(container)).not.toContain("Sending…");
    act(() => {
      supersededBridge.scenarioEngine.advance(LOADING_NOTICE_DELAY_MS);
    });
    expect(drawnText(container)).toContain("Sending…");

    const replacementBridge = fixtureBridge();
    rerender(mcpPageTree(replacementBridge, operationsServing([FILESYSTEM, ISSUE_TRACKER])));
    await settleScheduledRead(replacementBridge.scenarioEngine.clock);
    // The replacement answered its own inventory; the superseded press is not reported as in
    // flight against it.
    expect(container.querySelectorAll(".meridian-mcp__entry")).toHaveLength(2);
    expect(drawnText(container)).not.toContain("Sending…");

    await act(async () => {
      superseded.answerHeldMutation();
      await crossMacrotaskBoundary();
    });
    // Neither drawn nor said: the whole container, the announcer's regions included.
    expect(container.textContent).not.toContain(HELD_MUTATION_OUTCOME_TEXT);
  });

  // Negative control: the same held call and release with no replacement, so the clean reading
  // above is about whose settlement it was.
  it("negative control: the same settlement renders while its own bridge still holds", async () => {
    const held = operationsHoldingTheirMutation();
    const { container, clock } = await renderSettledMcpPage(held.operations);
    selectServer(container, "filesystem");
    fireEvent.click(firstEnableButton(container));
    await settleScheduledRead(clock);

    await act(async () => {
      held.answerHeldMutation();
      await crossMacrotaskBoundary();
    });
    expect(container.textContent).toContain(HELD_MUTATION_OUTCOME_TEXT);
  });
});
