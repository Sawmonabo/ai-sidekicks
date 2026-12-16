import { describe, expect, it } from "vitest";

import { MountedPaneLayouts } from "./mounted.js";
import { createSpyingPaneLayoutActs } from "./acts.test-support.js";

describe("which pane layout a command acts on", () => {
  it("performs on the newest pane layout mounted in the window the act runs in", () => {
    const mountedLayouts = new MountedPaneLayouts();
    const first = createSpyingPaneLayoutActs();
    const second = createSpyingPaneLayoutActs();
    const inAnotherWindow = createSpyingPaneLayoutActs();
    mountedLayouts.adopt(first, document);
    mountedLayouts.adopt(second, document);
    // Mounted last, but in another window: an act run here never reaches it.
    mountedLayouts.adopt(inAnotherWindow, document.implementation.createHTMLDocument());

    mountedLayouts.perform("focusNextPane", document);
    expect(second.focusNextPane).toHaveBeenCalledTimes(1);
    expect(first.focusNextPane).not.toHaveBeenCalled();
    expect(inAnotherWindow.focusNextPane).not.toHaveBeenCalled();
  });

  it("releases by identity, so an earlier unmount does not drop the newest", () => {
    const mountedLayouts = new MountedPaneLayouts();
    const first = createSpyingPaneLayoutActs();
    const second = createSpyingPaneLayoutActs();
    const releaseFirst = mountedLayouts.adopt(first, document);
    mountedLayouts.adopt(second, document);
    releaseFirst();

    mountedLayouts.perform("closeFocusedPane", document);
    expect(second.closeFocusedPane).toHaveBeenCalledTimes(1);
  });
});
