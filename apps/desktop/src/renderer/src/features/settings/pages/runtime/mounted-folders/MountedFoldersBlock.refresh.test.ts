// What makes the mounted-folders list read again, and what it offers when a read refused.
//
// These cases are about behavior over time (which signals reach the refresh chokepoint, and
// whether a refusal ends the conversation) and drive the block through the harness in
// `MountedFoldersBlock.test-support.tsx`.

import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import { act, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { type ManualClock } from "#renderer/lib/clock.js";
import { RETRY_WAITS_MS, TIMED_RETRY_COUNT } from "#renderer/lib/reads/refresh/retries.js";

import { MOUNT_A } from "./MountedFolderList.test-support.js";
import { contextReading, renderSettledBlock } from "./MountedFoldersBlock.test-support.js";

describe("the page's refresh signals", () => {
  it("re-reads the inventory when the transport comes back", async () => {
    // The third refresh signal, and a different fact from the other two: this window never
    // lost focus and the session never went degraded, but the mount health on screen was
    // read before a gap in the wire.
    const listMethods: string[] = [];
    const reading = contextReading({
      mountIds: [MOUNT_A],
      onCall: (method) => {
        listMethods.push(method);
      },
    });
    const { settle } = await renderSettledBlock(reading);
    expect(listMethods.filter((method) => method === "workspaceList")).toHaveLength(1);

    await act(async () => {
      // Through the signal's own edge detection, not a direct refresh call: the signal is
      // the one place allowed to decide that a wire went away and came back.
      reading.context.bridge.transportReconnect.observe("unreachable");
      reading.context.bridge.transportReconnect.observe("reachable");
      await settle();
    });

    expect(listMethods.filter((method) => method === "workspaceList")).toHaveLength(2);
  });
});

describe("the mounts list — a refused read is not the end of it", () => {
  it("reads again by itself, then offers `Try again` once its retries are spent", async () => {
    // The first read and every timed retry refuse; the read after the press answers.
    const reading = contextReading({
      mountIds: [MOUNT_A],
      rejectWith: "that folder is not attached",
      rejectionCount: TIMED_RETRY_COUNT + 1,
    });
    const { page, settle } = await renderSettledBlock(reading);
    expect(page.textContent ?? "").toContain("Couldn't load folders");
    expect(page.querySelector(".meridian-refusal--quiet")).not.toBeNull();
    expect(within(page).queryByRole("button", { name: "Try again" })).toBeNull();

    await runRetryWaits(reading.clock, settle, RETRY_WAITS_MS.slice(1, -1));
    expect(within(page).queryByRole("button", { name: "Try again" })).toBeNull();
    await runRetryWaits(reading.clock, settle, RETRY_WAITS_MS.slice(-1));
    await act(async () => {
      within(page).getByRole("button", { name: "Try again" }).click();
      await crossMacrotaskBoundary();
    });
    await settle();

    expect(page.querySelectorAll(".meridian-mount-list__item")).toHaveLength(1);
    expect(page.textContent ?? "").not.toContain("Couldn't load folders");
  });

  it("negative control: a refusal that has not cleared refuses the re-read too", async () => {
    // Without this the first case would hold for a control that cleared the refused arm on
    // press whatever the daemon then said, reporting a recovery that did not happen.
    const reading = contextReading({
      mountIds: [MOUNT_A],
      rejectWith: "that folder is not attached",
    });
    const { page, settle } = await renderSettledBlock(reading);

    await runRetryWaits(reading.clock, settle, RETRY_WAITS_MS.slice(1));
    await act(async () => {
      within(page).getByRole("button", { name: "Try again" }).click();
      await crossMacrotaskBoundary();
    });
    await settle();

    expect(page.textContent ?? "").toContain("Couldn't load folders");
  });
});

// Each timed retry's wait in turn, its re-read settled before the next.
async function runRetryWaits(
  clock: ManualClock,
  settle: () => Promise<void>,
  waitsMs: readonly number[],
): Promise<void> {
  for (const waitMs of waitsMs) {
    await act(async () => {
      clock.advance(waitMs);
      await crossMacrotaskBoundary();
    });
    await settle();
  }
}
