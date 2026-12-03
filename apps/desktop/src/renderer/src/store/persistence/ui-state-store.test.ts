// The write chokepoint keeps prose and paths out of the unencrypted durable store: a value, an
// object key, a record key or a partition that is not identifier-shaped is refused, nothing is
// written, and the tripwire fires without quoting what it refused. A failed read is a third
// answer, not a second nothing, so a caller that writes back a value derived from an absence does
// not overwrite what the adapter still holds. An adapter that fails outside the persistence
// vocabulary still answers a refusal, never a rejection.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ManualClock } from "#renderer/lib/clock.js";
import { isRefusal } from "#renderer/lib/refusal/contract.js";
import { windowTripwires } from "#renderer/lib/tripwires/registry.js";
import { ReadFailurePersistenceAdapter } from "#test/helpers/read-failure-persistence-adapter.js";
import { MemoryPersistenceAdapter } from "./memory-adapter.js";
import { PERSISTENCE_REFUSAL_ORIGIN } from "./refusals.js";
import { UiStateStore } from "./ui-state-store.js";

// Tripwires throw in development; here they are recorded, because these cases assert the
// breach was detected and described.
beforeEach(() => {
  windowTripwires.setThrowOnReport(false);
  windowTripwires.reset();
});

afterEach(() => {
  windowTripwires.reset();
});

it("refuses and redacts authored content at the durable write boundary", async () => {
  const store = new UiStateStore({
    adapter: new MemoryPersistenceAdapter(),
    clock: new ManualClock(1_000),
  });
  const partition = "session-1";
  const key = "Rerun the migration and tell me what the row counts look like";
  const path = "/Users/someone/repos/service/notes.md";
  const prose = "note to self: fix this later";

  for (const [badPartition, badKey, word, rejected] of [
    [partition, key, "record key", key],
    [path, "expansion", "record partition", path],
  ] as const) {
    const result = await store.write(badPartition, badKey, "expansion", ["run-01"]);
    expect(result.outcome).toBe("refused");
    if (result.outcome === "refused") {
      expect(isRefusal(result.refusal)).toBe(true);
      expect(result.refusal).toMatchObject({
        origin: PERSISTENCE_REFUSAL_ORIGIN,
        code: "address-not-identifier-shaped",
      });
      expect(result.refusal.detail).toContain(word);
      expect(result.refusal.detail).toContain(String(rejected.length));
      expect(result.refusal.detail).not.toContain(rejected);
    }
    expect(windowTripwires.reports().at(-1)?.site).not.toContain(rejected);
  }

  expect(await store.write(partition, "selection", "selection", { note: prose })).toMatchObject({
    outcome: "refused",
    refusal: { code: "value-not-identifier-shaped" },
  });
  expect(await store.write(partition, "scroll", "scroll-position", { [prose]: 12 })).toMatchObject({
    outcome: "refused",
    refusal: { code: "value-not-identifier-shaped" },
  });
  expect(windowTripwires.firingCount("persistence-value-class")).toBe(4);
  expect(JSON.stringify(windowTripwires.reports())).not.toContain(prose);
  expect(await store.readPartition(partition)).toStrictEqual([]);
  expect(await store.readPartition(path)).toStrictEqual([]);
  expect((await store.health()).refusalCounts["address-not-identifier-shaped"]).toBe(2);

  expect(await store.write(partition, "expansion", "expansion", ["run-01"])).toEqual({
    outcome: "written",
  });
  expect(await store.write(partition, "selection", "selection", { note: "run-01" })).toEqual({
    outcome: "written",
  });
  expect(await store.write(partition, "scroll", "scroll-position", { "run-01": 12 })).toEqual({
    outcome: "written",
  });
  expect(await store.readPartition(partition)).toHaveLength(3);
  await store.close();
});

describe("a read that failed is not a record that was never written", () => {
  it("answers `failed` for an unreachable record and `absent` for a missing one", async () => {
    const adapter = new ReadFailurePersistenceAdapter();
    const store = new UiStateStore({ adapter, clock: new ManualClock(1_000) });
    expect((await store.write("session-1", "expansion", "expansion", ["run-01"])).outcome).toBe(
      "written",
    );

    // The record is there and the adapter cannot say so: one answer for "unreachable",
    // another for "not there".
    expect((await store.readOutcome("session-1", "expansion")).outcome).toBe("failed");
    adapter.stopFailingReads();
    expect((await store.readOutcome("session-1", "expansion")).outcome).toBe("present");
    expect((await store.readOutcome("session-1", "never-written")).outcome).toBe("absent");
  });
});

describe("an adapter failure the store does not recognize", () => {
  it("is refused with its message, not rejected past a caller that reads only the result", async () => {
    const store = new UiStateStore({ adapter: new PlainErrorWriteAdapter() });

    const result = await store.write("session-1", "expansion", "expansion", ["run-01"]);

    expect(result.outcome).toBe("refused");
    if (result.outcome === "refused") {
      expect(result.refusal.code).toBe("adapter-unavailable");
      expect(result.refusal.detail).toContain("Error: the disk went away");
    }
    expect((await store.health()).refusalCounts["adapter-unavailable"]).toBe(1);
    // A storage failure is nobody's defect, so the caller-fault tripwire stays quiet.
    expect(windowTripwires.firingCount("persistence-value-class")).toBe(0);
  });
});

/** An adapter whose writes reject with a plain error rather than a persistence refusal. */
class PlainErrorWriteAdapter extends MemoryPersistenceAdapter {
  public override write(): Promise<void> {
    return Promise.reject(new Error("the disk went away"));
  }
}
