import { beforeEach, describe, expect, test } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import { developmentPerformanceMeters } from "#renderer/lib/performance-meters/registry.js";
import {
  AnimationFrameScheduler,
  type AnimationFrameDiagnostic,
} from "./animation-frame-scheduler.js";

const constructScheduler = (): { clock: ManualClock; scheduler: AnimationFrameScheduler } => {
  const clock = new ManualClock();
  return { clock, scheduler: new AnimationFrameScheduler({ clock }) };
};

describe("AnimationFrameScheduler", () => {
  beforeEach(() => {
    developmentPerformanceMeters?.reset();
  });

  test("runs scroll writes before reveal work, whatever order they were submitted in", () => {
    const { clock, scheduler } = constructScheduler();
    const order: string[] = [];

    // Submitted in the wrong order on purpose.
    scheduler.scheduleRevealWork(scheduler.claimTaskKey("reveal"), () => {
      order.push("reveal");
    });
    scheduler.scheduleScrollWrite(scheduler.claimTaskKey("scroll"), () => {
      order.push("scroll");
    });

    clock.runFrame();

    expect(order).toEqual(["scroll", "reveal"]);
  });

  test("coalesces by task key, so repeated submissions cost one run", () => {
    const { clock, scheduler } = constructScheduler();
    const taskKey = scheduler.claimTaskKey("reveal");
    let runCount = 0;

    for (let submission = 0; submission < 10; submission += 1) {
      scheduler.scheduleRevealWork(taskKey, () => {
        runCount += 1;
      });
    }

    expect(scheduler.pendingTaskCount).toBe(1);
    clock.runFrame();
    expect(runCount).toBe(1);
  });

  test("a scroll write submitted from phase two is held for the next frame", () => {
    const { clock, scheduler } = constructScheduler();
    const order: string[] = [];

    scheduler.scheduleRevealWork(scheduler.claimTaskKey("reveal"), () => {
      order.push("reveal");
      scheduler.scheduleScrollWrite(scheduler.claimTaskKey("scroll"), () => {
        order.push("scroll");
      });
    });

    clock.runFrame();
    // Negative control: draining the deferred write inside this frame would put `scroll`
    // after `reveal`.
    expect(order).toEqual(["reveal"]);
    expect(scheduler.pendingTaskCount).toBe(1);

    clock.runFrame();
    expect(order).toEqual(["reveal", "scroll"]);
  });

  test("quarantines a throwing task, finishes the phase, and reports it", () => {
    const { clock, scheduler } = constructScheduler();
    const diagnostics: AnimationFrameDiagnostic[] = [];
    scheduler.subscribeToDiagnostics((diagnostic) => {
      diagnostics.push(diagnostic);
    });
    const throwingKey = scheduler.claimTaskKey("throwing");
    let survivorRan = false;

    scheduler.scheduleRevealWork(throwingKey, () => {
      throw new Error("lane transition failed");
    });
    scheduler.scheduleRevealWork(scheduler.claimTaskKey("survivor"), () => {
      survivorRan = true;
    });

    expect(() => {
      clock.runFrame();
    }).not.toThrow();
    expect(survivorRan).toBe(true);
    expect(diagnostics).toHaveLength(1);
    expect(diagnostics[0]?.phase).toBe("reveal-work");
    expect(diagnostics[0]?.taskKey).toBe(throwingKey);
    expect(diagnostics[0]?.detail).toContain("lane transition failed");
  });

  test("a disposed scheduler accepts nothing and leaves no timer armed", () => {
    const { clock, scheduler } = constructScheduler();
    let ran = false;

    scheduler.scheduleRevealWork(scheduler.claimTaskKey("reveal"), () => {
      ran = true;
    });
    scheduler.dispose();

    expect(clock.pendingCount).toBe(0);
    expect(scheduler.isDisposed).toBe(true);

    scheduler.scheduleScrollWrite(scheduler.claimTaskKey("scroll"), () => {
      ran = true;
    });
    expect(scheduler.pendingTaskCount).toBe(0);
    clock.runFrame();
    expect(ran).toBe(false);
  });
});
