// What the updates block's controls do: a found update downloads on a press, the restart is not
// offered before the download finishes and needs no confirmation, a call main does not answer and
// a failure the updater reports are drawn in the block's own words, and the automatic-check
// switch, which a refused write leaves where it was. The doubles are in
// `UpdatesBlock.test-support.tsx`.
import { act } from "@testing-library/react";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { describe, expect, it, vi } from "vitest";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import {
  machineSettingsRefusing,
  noHandlerFor,
  pressControl,
  renderOnMachineSettings,
  renderSettled,
  updaterReporting,
} from "./UpdatesBlock.test-support.js";
import { HOVER_LABEL_TEXT_ATTRIBUTE } from "#renderer/components/HoverLabel/HoverLabel.js";

describe("the updates block — nothing restarts without a press", () => {
  it("restarts on a press, with no confirmation in between", async () => {
    const requestRestart = vi.fn(() => Promise.resolve());
    const { block: container } = await renderSettled(
      updaterReporting({ status: "ready", version: "1.4.0" }, { requestRestart }),
    );
    expect(requestRestart).not.toHaveBeenCalled();
    await pressControl(container, "Restart to finish");
    expect(requestRestart).toHaveBeenCalledTimes(1);
  });
});

describe("the updates block — a call main does not answer is drawn in the block's words", () => {
  it("draws a refused check under the controls, never the message that crossed IPC", async () => {
    const requestCheck = vi.fn(() => Promise.reject(noHandlerFor("update.requestCheck")));
    const { block } = await renderSettled(updaterReporting({ status: "idle" }, { requestCheck }));
    expect(block.querySelector("[data-refusal-code]")).toBeNull();

    await pressControl(block, "Check for updates");

    expect(requestCheck).toHaveBeenCalledTimes(1);
    const refusal = block.querySelector("[data-refusal-code]");
    expect(refusal?.getAttribute("data-refusal-code")).toBe("updater-control-failed");
    expect(refusal?.textContent).toBe("Couldn't check for updates");
    expect(block.textContent).not.toContain("update.requestCheck");
    const labels = [...block.querySelectorAll("button")].map((button) => button.textContent);
    expect(labels).toContain("Check for updates");
  });
});

describe("the updates block — a refused write puts the switch back", () => {
  it("keeps the value it had, says why with Try again, and sends the same change again", async () => {
    // As Electron rejects a call main's answer threw on: the channel's name rides the message.
    const machineSettings = machineSettingsRefusing(
      1,
      "Error invoking remote method 'machineSettings.write': Error: read-only",
    );
    const { block } = await renderOnMachineSettings(
      updaterReporting({ status: "idle" }),
      machineSettings,
    );
    const control = (): HTMLElement | null => block.querySelector('[role="switch"]');

    await act(async () => {
      control()?.click();
      await crossMacrotaskBoundary();
    });

    expect(machineSettings.writes).toStrictEqual([{ updatesAutomatic: false }]);
    expect(control()?.getAttribute("aria-checked")).toBe("true");
    const strip = block.querySelector("[data-refusal-code]");
    expect(strip?.querySelector(".meridian-refusal__message")?.textContent).toBe(
      NOT_ANSWERING_MESSAGE,
    );
    expect(block.textContent).not.toContain("machineSettings.write");
    // At its default the switch carries no changed mark.
    expect(block.querySelector('[aria-label="Changed from the default"]')).toBeNull();

    await pressControl(block, "Try again");

    expect(machineSettings.writes).toStrictEqual([
      { updatesAutomatic: false },
      { updatesAutomatic: false },
    ]);
    expect(control()?.getAttribute("aria-checked")).toBe("false");
    expect(block.querySelector("[data-refusal-code]")).toBeNull();
    expect(
      block
        .querySelector('[aria-label="Changed from the default"]')
        ?.getAttribute(HOVER_LABEL_TEXT_ATTRIBUTE),
    ).toBe("On by default");
  });
});
