// What the popover draws and what a press on it does: a closed console command is not drawn, a
// provider row writes its word into the line and runs nothing, a console row runs, a row the
// provider declared disabled takes neither the cursor nor a press, the list is open only while a
// row matches what is typed, the skills the service lists are offered and picked into the line, on
// `/` or `$`, and `/compact` is the console's row alone, under its own description, which a press
// sends as the line.
// Driven through the whole composer, because that is where an open popover exists.

import { act, fireEvent } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import {
  type MountedComposer,
  TEST_COMMAND_ID,
  activeRow,
  mountComposer,
  optionNames,
  pressOnList,
  registeredIds,
  stepIntoList,
  typeIntoLine,
} from "./CommandListPopover.test-support.js";
import { bridgeAnswering, type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { WAITING_FOR_INPUT_SCENARIO } from "#fixtures/scenarios/waiting-for-input.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { recordingBridge } from "../provider/enumeration.test-support.js";

describe("CommandList — the service's skills", () => {
  it("picks the active row on Enter in the line and sends nothing", async () => {
    // Mutation: a Send that ignores the handled Enter also queues `/codem` in the same keystroke.
    const sentMethods: string[] = [];
    const { bridge } = bridgeAnswering(async (call, passThrough) => {
      sentMethods.push(call.method);
      return call.method === "skill.list" ? { skills: [CODEMOD_SKILL] } : await passThrough();
    });
    const mounted = await mountComposer({ bridge });
    await typeIntoLine(mounted.line, "/codem");
    expect(optionNames(mounted.container)).toContain("codemod");

    await pressEnterInLine(mounted.line);

    expect(mounted.line.value).toMatch(/^[/$]codemod $/u);
    expect(sentMethods).not.toContain("agent.queueItem.create");

    // Negative control: with more after the word the line's Enter is Send's, and it queues.
    await typeIntoLine(mounted.line, "/codem the tree");
    await pressEnterInLine(mounted.line);
    expect(sentMethods).toContain("agent.queueItem.create");
  });
});

describe("CommandList — `/compact`", () => {
  it("lists the console's row once over the provider's word, and a press compacts", async () => {
    // The provider also publishes `compact`; typed, the word runs the console's act, so the list
    // offers that act alone.
    const answering = bridgeAnswering(
      async (call, forward) =>
        call.method === "session.context.compact" ? { status: "applied" } : await forward(),
      WAITING_FOR_INPUT_SCENARIO,
    );
    const mounted = await mountComposer({ bridge: answering.bridge });
    await typeIntoLine(mounted.line, "/comp");

    const compactRows = [
      ...mounted.container.querySelectorAll<HTMLElement>('[role="option"]'),
    ].filter(
      (row) => row.querySelector(".meridian-command-discovery__name")?.textContent === "compact",
    );
    expect(
      compactRows.map((row) => ({
        description: row.querySelector(".meridian-command-discovery__description")?.textContent,
        isProviderRow: row.querySelector(".meridian-command-discovery__origin") !== null,
      })),
    ).toStrictEqual([{ description: "Summarize and free up context", isProviderRow: false }]);

    // Sent as the line is: the compaction is asked and the line clears.
    await act(async () => {
      fireEvent.click(compactRows[0] as HTMLElement);
      await crossMacrotaskBoundary();
    });
    expect(
      answering.calls.filter((call) => call.method === "session.context.compact"),
    ).toHaveLength(1);
    expect(mounted.line.value).toBe("");
  });
});

/** Press Enter on the message line itself, where both the list and Send listen. */
async function pressEnterInLine(line: HTMLTextAreaElement): Promise<void> {
  await act(async () => {
    fireEvent.keyDown(line, { key: "Enter" });
    await crossMacrotaskBoundary();
  });
}

/** One skill of ours, available on both providers, as `skill.list` serves it. */
const CODEMOD_SKILL = {
  skillId: "0193a6c0-0000-7000-8000-00000000d001",
  name: "codemod",
  description: "Rewrite call sites across the tree.",
  icon: null,
  origin: "ours",
  // Global, so the record carries no project id, which a project skill must.
  scope: "global",
  folderPath: "/repo/.ai-sidekicks/skills/codemod",
  files: [{ path: "SKILL.md", size: 512, readable: true }],
  availability: [
    { provider: "claude", available: true },
    { provider: "codex", available: true },
  ],
  callForms: [
    { provider: "claude", callForm: "/codemod" },
    { provider: "codex", callForm: "$codemod" },
  ],
  orphaned: false,
  disabledInProvider: [],
  loadError: null,
};

describe("CommandList — the list activates its active row", () => {
  function registerCountedConsoleCommand(): { runCount: () => number } {
    let ranCount = 0;
    commandRegistry.register({
      id: TEST_COMMAND_ID,
      title: "A console act",
      group: "Test",
      run: () => {
        ranCount += 1;
      },
    });
    registeredIds.push(TEST_COMMAND_ID);
    return { runCount: () => ranCount };
  }

  it("writes a provider row's word into the line instead of running anything", async () => {
    const counted = registerCountedConsoleCommand();
    const recorded: RecordedDaemonCall[] = [];
    const mounted = await mountComposer({ bridge: recordingBridge(recorded) });
    await typeIntoLine(mounted.line, "/");
    const list = await stepIntoList(mounted);
    // Console entries lead the catalog and their number grows with the palette, so step until the
    // active row is a provider's rather than counting.
    await stepToFirstProviderRow(mounted, list);
    const providerWord = activeRow(mounted.container, list)?.querySelector(
      ".meridian-command-discovery__name",
    )?.textContent;

    await pressOnList(list, "Enter");

    expect(counted.runCount()).toBe(0);
    expect(recorded.map((entry) => entry.method)).not.toContain("agent.queueItem.create");
    expect(mounted.line.value).toBe(`/${providerWord ?? ""} `);
  });

  it("negative control: the same key on the same list runs the console row beside it", async () => {
    const counted = registerCountedConsoleCommand();
    const mounted = await mountComposer({ bridge: recordingBridge([]) });
    await typeIntoLine(mounted.line, "/");
    const list = await stepIntoList(mounted);
    // The palette's other console acts may lead the list, so step until this case's row is active.
    await stepToRowNamed(mounted, list, TEST_COMMAND_ID);

    await pressOnList(list, "Enter");

    expect(counted.runCount()).toBe(1);
  });
});

/** Step the active row down until it is the row named `name`. */
async function stepToRowNamed(
  mounted: MountedComposer,
  list: HTMLElement,
  name: string,
): Promise<void> {
  const optionCount = optionNames(mounted.container).length;
  for (let step = 0; step < optionCount; step += 1) {
    const row = activeRow(mounted.container, list);
    if (row?.querySelector(".meridian-command-discovery__name")?.textContent === name) {
      return;
    }
    await pressOnList(list, "ArrowDown");
  }
  throw new Error(`the list holds no ${name} row`);
}

/**
 * Steps the active row to the first provider entry, the one kind of row that carries an origin
 * mark. Bounded by the option count so a list of only console rows fails instead of looping.
 */
async function stepToFirstProviderRow(mounted: MountedComposer, list: HTMLElement): Promise<void> {
  const optionCount = optionNames(mounted.container).length;
  for (let step = 0; step < optionCount; step += 1) {
    const row = activeRow(mounted.container, list);
    if (row !== null && row.querySelector(".meridian-command-discovery__origin") !== null) {
      return;
    }
    await pressOnList(list, "ArrowDown");
  }
  throw new Error("every row in this list is a console row, so no provider row was reached");
}
