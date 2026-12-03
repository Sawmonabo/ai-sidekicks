// Axe inspects a real open command list. A planted row with a nested action must fail.

import { beforeEach, describe, expect, it, onTestFinished } from "vitest";
import { userEvent } from "vitest/browser";

import { mountComposerOnRunningLead } from "./feature-mounts/composer.js";
import { describeViolations, runTierAxe } from "./axe-run.js";
import { untilInsideAct } from "../helpers/settle.js";

import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";

/** A console command registered for the open list, so it holds a row that runs here. */
const LISTED_COMMAND_ID = "composer-accessibility.act";

beforeEach(() => {
  document.location.hash = "";
  installMeridianTokens(document);
});

describe("accessibility — the composer's command list", () => {
  it("has no axe violation with the list open, its rows holding no control", async () => {
    commandRegistry.register({
      id: LISTED_COMMAND_ID,
      title: "A console act",
      group: "Test",
      run: () => undefined,
    });
    onTestFinished(() => {
      commandRegistry.unregister(LISTED_COMMAND_ID);
    });
    const mounted = await mountComposerOnRunningLead();
    const line = mounted.element.querySelector("textarea");
    if (line === null) {
      throw new Error("the composer drew no message line");
    }
    const findConsoleRow = (): Element | undefined =>
      Array.from(mounted.element.querySelectorAll('[role="option"]')).find((option) =>
        option.textContent?.includes(LISTED_COMMAND_ID),
      );
    // Inside `act`, so the list's own reads as it opens are flushed by React rather than reported.
    await untilInsideAct(async () => {
      await userEvent.type(line, "/");
      await expect.poll(findConsoleRow).toBeDefined();
    });

    expect(describeViolations(await runTierAxe(mounted.element))).toStrictEqual([]);

    // Negative control: a control put back inside a row is the violation this case guards. It is
    // sized past the smallest target, so the one rule it breaks is the nesting.
    const planted = document.createElement("button");
    planted.type = "button";
    planted.textContent = "Run";
    planted.style.cssText = "min-inline-size: 2rem; min-block-size: 2rem";
    findConsoleRow()?.append(planted);
    const violations = await runTierAxe(mounted.element);
    planted.remove();
    expect(violations.map((violation) => violation.id)).toStrictEqual(["nested-interactive"]);
  });
});
