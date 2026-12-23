// What the keyboard page changes and refuses to change: recording a chord onto the frame's own
// seam, the collision it refuses by naming the holder, and the reset to the shipped chord.
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { act, fireEvent, waitFor, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { politeText } from "#test/helpers/live-region.js";
import {
  RECORDED_PRESS,
  recordChordOnto,
  recorderOf,
  renderKeyboardPage,
  rowOf,
} from "./KeyboardPage.test-support.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { registerNavigationKeybindings } from "#renderer/layout/NavigationRail/commands.js";

// The rail's shipped chords, contributed the way the window's composition contributes them,
// so the page reads the same shipped table a window has.
registerNavigationKeybindings(commandContributionRegistry);

describe("keyboard page — what it changes", () => {
  it("records a chord onto the frame's own seam and prints it back", async () => {
    const { container } = renderKeyboardPage();
    await recordChordOnto(container, "Workflows", RECORDED_PRESS);

    await waitFor(() => {
      expect(keybindingOverrides.overrides["frame.goToWorkflows"]).toBe("Shift+F8");
    });
    // The seam the frame installs from, not a copy the page keeps.
    expect(
      keybindingOverrides.snapshot.bindings.find(
        (binding) => binding.commandId === "frame.goToWorkflows",
      )?.chord,
    ).toBe("Shift+F8");
    expect(rowOf(container, "Workflows").textContent ?? "").toContain("Reset");
  });

  it("refuses a chord another command holds, naming that command on the row", async () => {
    const { container } = renderKeyboardPage();
    await recordChordOnto(container, "Workflows", RECORDED_PRESS);
    await waitFor(() => {
      expect(keybindingOverrides.overrides["frame.goToWorkflows"]).toBe("Shift+F8");
    });

    await recordChordOnto(container, "Sessions list", RECORDED_PRESS);

    await waitFor(() => {
      expect(rowOf(container, "Sessions list").textContent ?? "").toContain(
        "already opens Workflows",
      );
    });
    // Refused before anything moved.
    expect(keybindingOverrides.overrides["frame.toggleSessionsList"]).toBeUndefined();
  });

  it("resets a row back to the chord the app ships, and announces that once", async () => {
    // The override is put on the seam directly so the reset is the only act performed and the
    // only thing spoken; the announcer's standing-message queue is its own contract.
    await keybindingOverrides.bind("frame.toggleSessionsList", "Alt+F8");
    const { container } = renderKeyboardPage();
    expect(keybindingOverrides.overrides["frame.toggleSessionsList"]).toBe("Alt+F8");

    const reset = within(rowOf(container, "Sessions list")).getByRole("button", {
      name: (name) => name.startsWith("Reset Sessions list to "),
    });
    await act(async () => {
      reset.focus();
      fireEvent.click(reset);
      await crossMacrotaskBoundary();
    });

    await waitFor(() => {
      expect(keybindingOverrides.overrides["frame.toggleSessionsList"]).toBeUndefined();
    });
    expect(container.ownerDocument.activeElement).toBe(recorderOf(container, "Sessions list"));
    expect(politeText(container)).toContain("back to the chord the app ships");
  });

  it("negative control: a modifier held on its own does not complete a recording", async () => {
    const { container } = renderKeyboardPage();
    await recordChordOnto(container, "Workflows", {
      key: "Shift",
      code: "ShiftLeft",
      shiftKey: true,
    });

    expect(keybindingOverrides.overrides["frame.goToWorkflows"]).toBeUndefined();
    // Still armed, so the next press is the chord.
    const recorder = recorderOf(container, "Workflows");
    expect(container.ownerDocument.activeElement).toBe(recorder);
    expect(recorder.getAttribute("aria-pressed")).toBe("true");
    expect(keybindingOverrides.snapshot.recording).toBe(true);
    fireEvent.keyDown(recorder, { key: "Escape", code: "Escape" });
    expect(keybindingOverrides.snapshot.recording).toBe(false);
    expect(keybindingOverrides.overrides["frame.goToWorkflows"]).toBeUndefined();
    expect(politeText(container)).toBe("");
  });
});
