// The restore and the save are one story, and the story is about order. The store lives
// behind a process boundary, so its read takes real time while the pane layout is live. Both
// directions fail quietly and look like success: a write during the read replaces the record
// being read, and a restore landing after the person arranged the layout takes the
// arrangement away with no error. Every case drives the real hook against a real
// `PaneLayoutStore` and store, because the failure is in how the two effects interleave.
// `features/sessions/pane-layout/coalescing-writer.test.ts` holds the writer's claims and
// `usePaneLayoutPersistence.read-failure.test.ts` the read that never landed; all mount
// through `usePaneLayoutPersistence.test-support.tsx`.

import { act } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { memoryStore } from "../../SessionScreen.test-support.js";
import { PaneLayoutStore } from "../store.js";
import {
  drain,
  mountPersistence,
  paneKinds,
  savePaneLayout,
  savedPaneCount,
} from "./usePaneLayoutPersistence.test-support.js";

/** Moves the block left of the conversation and the terminal above the row. */
function blockLeftTerminalAbove(layout: PaneLayoutStore): void {
  const first = layout.snapshot().panes[0];
  layout.movePane(first?.paneId ?? "", -1);
  layout.placeTerminal("above");
}

describe("usePaneLayoutPersistence — an arrangement made while the record was being read", () => {
  it("keeps the saved panes and the one opened during the read, and files the merge", async () => {
    const store = memoryStore();
    await savePaneLayout(store, ["browser", "terminal"]);
    const layout = new PaneLayoutStore();

    mountPersistence(layout, store);
    act(() => {
      layout.open({ kind: "agents" });
      // Already in the record: kept once, under the live pane's id.
      layout.open({ kind: "terminal" });
    });
    await drain();

    // The record's panes were open first, so they stand in front; the terminal stays last.
    expect(paneKinds(layout)).toStrictEqual(["browser", "agents", "terminal"]);
    expect(await savedPaneCount(store)).toBe(3);
  });

  it("leaves a pane the person closed during the read closed", async () => {
    // A close made during the read leaves no trace in the snapshot, so a reconciliation that
    // diffs the layout cannot see it and the record would put the pane straight back.
    const store = memoryStore();
    await savePaneLayout(store, ["browser", "terminal"]);
    const layout = new PaneLayoutStore();

    mountPersistence(layout, store);
    act(() => {
      const paneId = layout.open({ kind: "terminal" });
      layout.close(paneId);
    });
    await drain();

    expect(paneKinds(layout)).toStrictEqual(["browser"]);
    expect(await savedPaneCount(store)).toBe(1);
  });

  it("keeps the person's order from during the read, and the record's side and place", async () => {
    // The record holds the same panes in the other order; a wholesale restore would undo the
    // order the person just set, and a merge that ignored the record would lose its side and
    // terminal place.
    const store = memoryStore();
    await savePaneLayout(store, ["agents", "browser", "terminal"], blockLeftTerminalAbove);
    const layout = new PaneLayoutStore();

    mountPersistence(layout, store);
    act(() => {
      layout.open({ kind: "browser" });
      layout.open({ kind: "agents" });
      layout.open({ kind: "terminal" });
    });
    await drain();

    expect(paneKinds(layout)).toStrictEqual(["browser", "agents", "terminal"]);
    // The person moved neither, so the record's side and place are taken.
    expect(layout.snapshot().side).toBe("left");
    expect(layout.snapshot().terminalPlace).toBe("above");
  });

  it("keeps a side and place the person set during the read, even set back where they began", async () => {
    const store = memoryStore();
    await savePaneLayout(store, ["agents", "browser", "terminal"], blockLeftTerminalAbove);
    const layout = new PaneLayoutStore();

    mountPersistence(layout, store);
    act(() => {
      const browser = layout.open({ kind: "browser" });
      layout.open({ kind: "terminal" });
      // Across the conversation and back, and above the row and back.
      layout.movePane(browser, -1);
      layout.movePane(browser, 1);
      layout.placeTerminal("above");
      layout.placeTerminal("below");
    });
    await drain();

    expect(layout.snapshot().side).toBe("right");
    expect(layout.snapshot().terminalPlace).toBe("below");
  });
});

describe("usePaneLayoutPersistence — the writer across a double-mount", () => {
  it("keeps saving after the mount that closed its writer re-committed it", async () => {
    // `flushAndClose` is one-way and `request` then drops every arrangement silently, so a
    // holder that re-committed the retired writer left the person rearranging with nothing
    // kept. React's double-mount is the trigger.
    const store = memoryStore();
    await savePaneLayout(store, ["browser"]);
    const layout = new PaneLayoutStore();

    mountPersistence(layout, store, { underStrictMode: true });
    await drain();
    act(() => {
      layout.open({ kind: "terminal" });
    });
    await drain();

    expect(await savedPaneCount(store)).toBe(2);
  });
});
