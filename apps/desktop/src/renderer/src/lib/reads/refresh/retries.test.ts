// A failed read's own retries, through the refresh scheduler on frozen time, wired as a reading
// wires them: each timed retry is a scheduler read, the retries stop after the last wait, and only
// an event reads again after that.

import { describe, expect, it } from "vitest";

import { ManualClock } from "../../clock.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { REFRESH_DEBOUNCE_MS } from "./caps.js";
import { RETRY_WAITS_MS, ReadRetries, TIMED_RETRY_COUNT, type RetryStanding } from "./retries.js";
import { RefreshScheduler, type RefreshReason } from "./scheduler.js";

describe("ReadRetries — a read that keeps failing", () => {
  it("retries on the waits, then reads only on an event, and a success starts over", async () => {
    const clock = new ManualClock(0);
    const retries = new ReadRetries(clock);
    let isFailing = true;
    const standingAfterEachRead: (RetryStanding | undefined)[] = [];
    const scheduler = new RefreshScheduler({
      clock,
      perform: () => {
        if (isFailing) {
          retries.noteFailed(() => {
            scheduler.request("timed-retry");
          });
        } else {
          retries.noteRead();
        }
        standingAfterEachRead.push(retries.standing);
        return Promise.resolve();
      },
    });
    const readOn = async (reason: RefreshReason): Promise<void> => {
      scheduler.request(reason);
      clock.advance(REFRESH_DEBOUNCE_MS);
      await crossMacrotaskBoundary();
    };

    await readOn("subscribe");
    for (const waitMs of RETRY_WAITS_MS.slice(1)) {
      clock.advance(waitMs);
      clock.advance(REFRESH_DEBOUNCE_MS);
      await crossMacrotaskBoundary();
    }

    // The first read and one timed retry per wait after the first, retrying until the last.
    expect(scheduler.performCount).toBe(1 + TIMED_RETRY_COUNT);
    expect(standingAfterEachRead).toStrictEqual([
      ...Array.from({ length: TIMED_RETRY_COUNT }, () => "retrying"),
      "spent",
    ]);

    // Spent: nothing stays armed, and no read is made however long nothing happens.
    expect(clock.pendingCount).toBe(0);
    clock.advance(RETRY_WAITS_MS.at(-1)! * 10);
    await crossMacrotaskBoundary();
    expect(scheduler.performCount).toBe(1 + TIMED_RETRY_COUNT);

    // A reconnect and the window's return each read once and stay spent, arming nothing.
    await readOn("reconnect");
    await readOn("window-focus");
    expect(scheduler.performCount).toBe(3 + TIMED_RETRY_COUNT);
    expect(retries.standing).toBe("spent");
    expect(clock.pendingCount).toBe(0);

    // A press whose read works clears it, and the next failure takes every retry again.
    isFailing = false;
    await readOn("user-request");
    expect(retries.standing).toBeUndefined();
    isFailing = true;
    await readOn("terminal-event");
    expect(retries.standing).toBe("retrying");
    expect(clock.pendingCount).toBe(1);
  });
});
