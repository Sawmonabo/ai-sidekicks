// The read: what it asks, the reasons it reads again, how a burst coalesces into one call, and
// that disposal leaves none able to fire. The real reader runs over scripted calls on a frozen
// clock.

import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { eventOfKind } from "#test/helpers/session/events.js";
import { initializedStore } from "#test/helpers/session/store/fixtures.js";
import {
  DRIFTED_MOUNT_ID,
  HEALTHY_MOUNT_ID,
  SESSION_ID,
  UNREACHABLE_MOUNT_ID,
  WORKSPACES,
  disposeTrackedReaders,
  openReader,
  sessionOperations,
  settle,
  workspaceRow,
} from "./repo-mounts.test-support.js";

afterEach(disposeTrackedReaders);

/**
 * One `workspace.rootLost` frame, payload-free because the trigger keys on the kind alone; the
 * envelope comes from the shared session-events helper.
 */
function rootLostFrame(sessionId: string, sequence: number): ProjectedSessionEvent {
  return eventOfKind(sessionId, "workspace.rootLost", sequence);
}

describe("RepoMountsReader — the read", () => {
  it("reads a mount two workspaces share once, and lists it once", async () => {
    const mountsRead: string[] = [];
    const operations = sessionOperations({
      listWorkspaces: () =>
        Promise.resolve({
          workspaces: [
            ...WORKSPACES,
            workspaceRow({ id: "workspace-second", repoMountId: HEALTHY_MOUNT_ID }),
          ],
        }),
    });
    const readMount = operations.readMount;
    const clock = new ManualClock();
    const reader = openReader(
      {
        ...operations,
        readMount: async (repoMountId, signal) => {
          mountsRead.push(repoMountId);
          return await readMount(repoMountId, signal);
        },
      },
      clock,
    );
    reader.start();
    await settle(clock, reader);

    expect(mountsRead.sort()).toStrictEqual(
      [DRIFTED_MOUNT_ID, HEALTHY_MOUNT_ID, UNREACHABLE_MOUNT_ID].sort(),
    );
    expect(reader.snapshot.mounts.map((mount) => mount.id).sort()).toStrictEqual(
      [DRIFTED_MOUNT_ID, HEALTHY_MOUNT_ID, UNREACHABLE_MOUNT_ID].sort(),
    );
  });
});

describe("RepoMountsReader — the reasons it reads again", () => {
  it("re-reads on a `workspace.rootLost` frame", async () => {
    // A path that went away while the window stayed focused would otherwise leave the mount
    // health, workspace states, roots and mode controls on the first read.
    const clock = new ManualClock();
    const sessionStore = initializedStore(SESSION_ID);
    const reader = openReader(sessionOperations(), clock, sessionStore);
    reader.start();
    await settle(clock, reader);
    expect(reader.performCount).toBe(1);

    sessionStore.applyBatch([rootLostFrame(SESSION_ID, 1)]);
    await settle(clock, reader);

    expect(reader.performCount).toBe(2);
  });

  it("coalesces a burst across the whole namespace into one read", async () => {
    // A workspace preparing again emits several frames in one breath: one burst, not four reads.
    const clock = new ManualClock();
    const sessionStore = initializedStore(SESSION_ID);
    const reader = openReader(sessionOperations(), clock, sessionStore);
    reader.start();
    await settle(clock, reader);

    sessionStore.applyBatch([
      eventOfKind(SESSION_ID, "workspace.preparing", 1),
      eventOfKind(SESSION_ID, "worktree.created", 2),
      eventOfKind(SESSION_ID, "worktree.bound", 3),
      eventOfKind(SESSION_ID, "workspace.prepared", 4),
    ]);
    await settle(clock, reader);

    expect(reader.performCount).toBe(2);
  });
});

describe("RepoMountsReader — teardown", () => {
  it("is terminal: a disposed reader arms nothing, reads no more, stops listening", async () => {
    const added = vi.spyOn(window, "addEventListener");
    const removed = vi.spyOn(window, "removeEventListener");
    onTestFinished(() => {
      added.mockRestore();
      removed.mockRestore();
    });
    const clock = new ManualClock();
    const reader = openReader(sessionOperations(), clock);
    reader.start();
    await settle(clock, reader);
    // A read armed and not yet fired when the section unmounts.
    reader.requestRead("window-focus");
    const performedBeforeDispose = reader.performCount;

    reader.dispose();
    window.dispatchEvent(new Event("focus"));
    clock.advance(REFRESH_DEBOUNCE_MS * 10);
    await Promise.resolve();

    expect(reader.performCount).toBe(performedBeforeDispose);
    // No timer outlives the section that armed it.
    expect(clock.pendingCount).toBe(0);
    // Nor a focus listener holding the reader alive.
    const focusListeners = (calls: readonly unknown[][]): unknown[] =>
      calls.filter(([type]) => type === "focus").map(([, listener]) => listener);
    expect(focusListeners(added.mock.calls)).toHaveLength(1);
    expect(focusListeners(removed.mock.calls)).toStrictEqual(focusListeners(added.mock.calls));
  });
});
