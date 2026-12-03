// The wiring driven end to end: rows in, and the reader held in place. The scroll container is a
// real detached element and `happy-dom` geometry reads answer zero, so no case asserts a pixel;
// the claims are about which objects were called and with what. Pixel claims live in
// `chokepoint.test.ts` and `row-measurement-table.test.ts`; what the cap prunes is
// `controller.pruning.test.ts`'s; a follower's position, which the virtualizer keeps, and the
// keyboard's jumps are `hooks/useTranscriptViewport.position.test.ts`'s.

import { afterEach, describe, expect, it, vi } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import { installFakeResizeObserver } from "#test/helpers/element/resize.js";
import { ViewportController } from "./controller.js";
import {
  CALM,
  NO_LINK,
  attachReaderAt,
  attachedController,
  syntheticRows,
} from "./controller.test-support.js";

/** A controller over a box whose reader starts well above the tail, so they read. */
function readingController(): ViewportController {
  const controller = new ViewportController({ clock: new ManualClock() });
  attachReaderAt(controller, { offsetPx: 400, clientHeight: 100, scrollHeight: 4000 });
  return controller;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("the viewport controller — holding the reading position", () => {
  it("holds the anchored row while reading", () => {
    const controller = readingController();
    controller.reconcile({ rows: syntheticRows(20), ...CALM }, NO_LINK);
    expect(controller.anchor.state.mode).toBe("reading");

    controller.anchor.capture({ rowKey: "row-5", offsetWithinViewportPx: -12 });
    controller.holdReadingPosition();
    expect(controller.scroll.writeCount("hold-reading-position")).toBe(1);
  });
});

describe("the viewport controller — a pane that changed size", () => {
  it("a reader who had scrolled away is not dragged to the tail", () => {
    const resizeObserver = installFakeResizeObserver();
    const clock = new ManualClock();
    const controller = new ViewportController({ clock });
    const scrollContainer = attachReaderAt(controller, {
      offsetPx: 500,
      clientHeight: 300,
      scrollHeight: 4000,
    });
    controller.reconcile({ rows: syntheticRows(20), ...CALM }, NO_LINK);
    controller.anchor.capture({ rowKey: "row-5", offsetWithinViewportPx: -8 });

    scrollContainer.resizeTo(150, 4000);
    resizeObserver.deliverFor(scrollContainer, 150);
    clock.runFrame();

    expect(controller.anchor.state.mode).toBe("reading");
    expect(controller.scroll.writeCount("follow-tail")).toBe(0);
    expect(controller.scroll.writeCount("hold-reading-position")).toBe(1);
  });
});

describe("the viewport controller — where a reconcile holds a reader", () => {
  it("follows a link once, however many renders name it", () => {
    // A render run again must not end following again or pull the reader back to the row.
    const { controller } = attachedController();
    const rows = syntheticRows(12);
    const stopFollowing = vi.spyOn(controller.anchor, "stopFollowing");
    const landOnRow = vi.spyOn(controller.landing, "landOnRow");
    const readingBack = { landingRowKey: undefined, readBack: "reading-back" } as const;
    const landed = { landingRowKey: "row-3", readBack: undefined } as const;

    controller.reconcile({ rows, ...CALM }, readingBack);
    controller.reconcile({ rows, ...CALM }, { ...readingBack });
    expect(stopFollowing).toHaveBeenCalledTimes(1);

    controller.reconcile({ rows, ...CALM }, landed);
    controller.reconcile({ rows, ...CALM }, { ...landed });
    expect(landOnRow).toHaveBeenCalledTimes(1);
    expect(landOnRow).toHaveBeenCalledWith("row-3", "message-anchor");
  });
});

describe("the viewport controller — teardown", () => {
  it("disposes terminally, and arms nothing afterwards", () => {
    const { controller, clock } = attachedController();
    // An attach owes an overflow pass of its own (`chokepoint.ts` `attach`) and the drawn band
    // its first widening step, so dispose has a frame and a task to clear.
    expect(clock.pendingCount).toBe(2);
    controller.dispose();
    expect(controller.isDisposed).toBe(true);
    expect(clock.pendingCount).toBe(0);
  });
});
