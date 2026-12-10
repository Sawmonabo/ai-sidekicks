// The inventory composes two calls, reading each distinct mount once.

import { describe, expect, it } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { createMountInventoryRead, type MountInventoryCalls } from "./read.js";
import {
  MOUNT_A,
  MOUNT_B,
  SESSION_ID,
  mountReadFor,
  workspaceListWith,
} from "../MountedFolderList.test-support.js";
import { PAST_REFRESH_DEBOUNCE_MS } from "#test/helpers/settle.js";
import { eventOfKind } from "#test/helpers/session/events.js";
import { initializedStore } from "#test/helpers/session/store/fixtures.js";
import { countStoreListeners } from "#test/helpers/session/store/listeners.js";

/**
 * Let the scheduler's in-flight read settle without advancing the clock.
 *
 * One macrotask turn, not a counted run of microtask flushes: the read awaits a list, then
 * the mount reads, so the tick count depends on the fixture and a counted flush would
 * under-settle.
 */
async function settle(): Promise<void> {
  await new Promise((resolve) => {
    setTimeout(resolve, 0);
  });
}

/**
 * Plain stubs for the two calls, and the record of what was asked.
 *
 * The calls are stubbed and the inventory is real, since the composition is what is asserted.
 */
function callsAnswering(options: { readonly mountIds: readonly string[] }): {
  calls: MountInventoryCalls;
  asked: string[];
} {
  const asked: string[] = [];
  const calls: MountInventoryCalls = {
    workspaceList: () => {
      asked.push("workspaceList");
      return Promise.resolve(workspaceListWith(options.mountIds));
    },
    mountRead: (request) => {
      asked.push("mountRead");
      return Promise.resolve(mountReadFor(request.repoMountId));
    },
  };
  return { calls, asked };
}

describe("mount inventory read", () => {
  it("reads each distinct mount once, after listing the session's workspaces", async () => {
    const clock = new ManualClock();
    const { calls, asked } = callsAnswering({ mountIds: [MOUNT_A, MOUNT_B, MOUNT_A] });
    const read = createMountInventoryRead({
      calls,
      sessionId: SESSION_ID,
      clock,
      sessionStore: undefined,
    });
    read.start();
    clock.advance(PAST_REFRESH_DEBOUNCE_MS);
    await settle();
    expect(asked[0]).toBe("workspaceList");
    expect(asked.filter((call) => call === "mountRead")).toHaveLength(2);
    expect(read.state.kind).toBe("loaded");
    read.dispose();
    expect(clock.pendingCount).toBe(0);
  });
});

/**
 * The refresh signals, bound to the stream the console already has open.
 *
 * Every case drives the real store and signal filter, so a re-read counted here is one a
 * window would perform.
 */
describe("what refreshes the inventory", () => {
  /** A started read over one mount, already settled on its first reading. */
  async function startedRead(sessionStore: SessionStore | undefined): Promise<{
    readonly clock: ManualClock;
    readonly read: ReturnType<typeof createMountInventoryRead>;
    readonly listCallCount: () => number;
  }> {
    const clock = new ManualClock();
    const { calls, asked } = callsAnswering({ mountIds: [MOUNT_A] });
    const read = createMountInventoryRead({ calls, sessionId: SESSION_ID, clock, sessionStore });
    read.start();
    clock.advance(PAST_REFRESH_DEBOUNCE_MS);
    await settle();
    return {
      clock,
      read,
      listCallCount: () => asked.filter((call) => call === "workspaceList").length,
    };
  }

  it("costs one re-read for a burst, never one per event", async () => {
    // Counted, not assumed: three mount-affecting events inside one window are one
    // inventory read after it.
    const sessionStore = initializedStore(SESSION_ID);
    const { clock, read, listCallCount } = await startedRead(sessionStore);

    sessionStore.applyBatch([
      eventOfKind(sessionStore.sessionId, "agent.run.completed", 1),
      eventOfKind(sessionStore.sessionId, "workspace.archived", 2),
      eventOfKind(sessionStore.sessionId, "workspace.prepared", 3),
    ]);
    clock.advance(PAST_REFRESH_DEBOUNCE_MS);
    await settle();

    expect(listCallCount()).toBe(2);
    read.dispose();
  });

  it("holds no listener on the session's store once disposed", async () => {
    const sessionStore = initializedStore(SESSION_ID);
    const liveListeners = countStoreListeners(sessionStore);
    const { read } = await startedRead(sessionStore);
    expect(liveListeners()).toBe(1);

    read.dispose();

    expect(liveListeners()).toBe(0);
  });
});
