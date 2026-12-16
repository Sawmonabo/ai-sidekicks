// The arrangement the session screen restores and the session it is filed under, through the
// mounted screen. When navigation replaces the active screen, a queued write can still flush.

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { createElement, Fragment } from "react";
import { afterEach, describe, expect, it } from "vitest";

import { collectSentDiagnostics, type SentDiagnostics } from "#test/helpers/sent-diagnostics.js";
import { PersistenceAdapterError } from "#renderer/store/persistence/adapter.js";
import { refusePersistence } from "#renderer/store/persistence/refusals.js";
import { MemoryPersistenceAdapter } from "#renderer/store/persistence/memory-adapter.js";
import { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { openStoreOver } from "#renderer/store/persistence/ui-state-store.test-support.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { ReadFailurePersistenceAdapter } from "#test/helpers/read-failure-persistence-adapter.js";
import { PANE_LAYOUT_RECORD_KEY } from "./pane-layout/persistence.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import {
  GatedPersistenceAdapter,
  SESSION_B_ID,
  SESSION_ID,
  memoryStore,
  otherSession,
  renderSessionScreen,
  saveLayout,
  sessionStore,
  workspaceFor,
  type SessionWithStore,
} from "./SessionScreen.test-support.js";

type WriteMode = "accept" | "throw" | "full" | "gone";

class ScriptedWriteAdapter extends MemoryPersistenceAdapter {
  public mode: WriteMode = "accept";

  public override async write(record: Parameters<MemoryPersistenceAdapter["write"]>[0]) {
    switch (this.mode) {
      case "throw":
        throw new Error("the store is closed");
      case "full":
        throw new PersistenceAdapterError(
          refusePersistence("quota-exceeded", "The store has no room left."),
        );
      case "gone":
        throw new PersistenceAdapterError(
          refusePersistence("adapter-unavailable", "The store went away."),
        );
      case "accept":
        await super.write(record);
    }
  }
}

/** Cycle pane layout focus, which commits an arrangement without opening or closing a pane. */
function cyclePaneFocus(container: HTMLElement): void {
  const paneLayoutElement = container.querySelector(".meridian-pane-layout__block");
  expect(paneLayoutElement).not.toBeNull();
  if (paneLayoutElement !== null) {
    fireEvent.keyDown(paneLayoutElement, { key: "ArrowRight", altKey: true });
  }
}

/** How many panes a saved pane layout record holds. Its one non-pane key is `$paneLayout`. */
function panesInRecord(value: unknown): number {
  return Object.keys(value as Record<string, unknown>).length - 1;
}

let diagnostics: SentDiagnostics | undefined;

afterEach(() => {
  diagnostics?.stop();
  diagnostics = undefined;
});

describe("SessionScreen — the saved arrangement", () => {
  it("records every refused save while keeping the arrangement on screen", async () => {
    const adapter = new ScriptedWriteAdapter();
    const store = new UiStateStore({ adapter });
    await saveLayout(store, SESSION_ID, ["browser", "terminal"]);
    const { container } = renderSessionScreen(store);
    await waitFor(() => {
      expect(container.querySelectorAll(".meridian-pane-layout__pane")).toHaveLength(2);
    });
    const sent = await collectSentDiagnostics();
    diagnostics = sent;
    for (const mode of ["throw", "full", "gone"] as const) {
      adapter.mode = mode;
      cyclePaneFocus(container);
      await crossMacrotaskBoundary();
      await crossMacrotaskBoundary();
    }
    expect(container.querySelectorAll(".meridian-pane-layout__pane")).toHaveLength(2);
    const failures = (await sent.records())
      .filter((record) => record.kind === "pane-layout-not-saved")
      .map((record) => record.detail);
    expect(failures).toStrictEqual([
      `session ${SESSION_ID}: adapter-unavailable`,
      `session ${SESSION_ID}: quota-exceeded`,
      `session ${SESSION_ID}: adapter-unavailable`,
    ]);
  });

  it("records what a restore refused in the diagnostics and draws none of it", async () => {
    const sent = await collectSentDiagnostics();
    diagnostics = sent;
    const store = memoryStore();
    await store.write(SESSION_ID, PANE_LAYOUT_RECORD_KEY, "layout", {
      $paneLayout: { version: 99, side: "right", terminalPlace: "below" },
      "pane-1": { position: 0, kind: "terminal" },
    });
    const { container } = renderSessionScreen(store);
    await waitFor(async () => {
      const restoreRecords = (await sent.records())
        .filter((record) => record.kind === "pane-layout-not-restored")
        .map((record) => record.detail);
      expect(restoreRecords).toStrictEqual([`session ${SESSION_ID}: snapshot-version-unknown`]);
    });
    // Discarded whole: the pane the unknown record named is not opened, and nothing is drawn.
    expect(container.querySelectorAll(".meridian-pane-layout__pane")).toHaveLength(0);
    expect(container.textContent).not.toContain("written by a different version");
  });
});

describe("SessionScreen — navigating between two sessions the window already has open", () => {
  it("files a queued arrangement under the session that made it, not the one shown", async () => {
    // The route keys each session screen by subject. The queued arrangement can outlive the
    // first screen, so its write still needs to carry the first session's partition.
    const adapter = new GatedPersistenceAdapter();
    const store = new UiStateStore({ adapter });
    await saveLayout(store, SESSION_ID, ["browser", "terminal"]);
    await saveLayout(store, SESSION_B_ID, ["browser"]);

    const first: SessionWithStore = { sessionId: SESSION_ID, store: sessionStore() };
    const subject = (session: SessionWithStore): React.ReactElement =>
      createElement(Fragment, { key: session.sessionId }, workspaceFor(session, store));
    const { container, rerender } = render(subject(first));
    await waitFor(() => {
      expect(container.querySelectorAll(".meridian-pane-layout__pane")).toHaveLength(2);
    });

    // One write in flight against a closed gate and a second waiting behind it, as in a drag.
    adapter.holdWrites();
    adapter.holdReads();
    // Twice: the first commit goes in flight, the second lands in the writer's single pending
    // request, which is what outlives the navigation below.
    cyclePaneFocus(container);
    cyclePaneFocus(container);
    await crossMacrotaskBoundary();
    const askedBeforeNavigation = adapter.asked.length;

    rerender(subject(otherSession()));
    // The arriving session's restore is held open, so the queued arrangement flushes while the
    // screen shows the second session; the ordering is decided here.
    adapter.releaseWrites();
    await waitFor(() => {
      expect(adapter.asked.length).toBeGreaterThan(askedBeforeNavigation);
    });
    adapter.releaseReads();
    await waitFor(() => {
      expect(container.querySelectorAll(".meridian-pane-layout__pane")).toHaveLength(1);
    });

    const flushed = adapter.asked.slice(askedBeforeNavigation);
    expect(flushed.map((write) => [write.partition, panesInRecord(write.value)])).toStrictEqual([
      [SESSION_ID, 2],
    ]);
  });
});

describe("SessionScreen — the pane sizes kept for this install", () => {
  /** Preview's slot and the width it is drawn at, as its style sets it. */
  function previewWidth(container: HTMLElement): string | undefined {
    return (
      container
        .querySelector<HTMLElement>('.meridian-pane-layout__pane:has([data-body="browser"])')
        ?.style.getPropertyValue("--meridian-pane-width") ?? undefined
    );
  }

  it("opens a pane at the width set in another session, and after a reload", async () => {
    const adapter = new MemoryPersistenceAdapter();
    const store = openStoreOver(adapter);
    await saveLayout(store, SESSION_ID, ["browser"]);
    await saveLayout(store, SESSION_B_ID, ["browser"]);
    const first: SessionWithStore = { sessionId: SESSION_ID, store: sessionStore() };
    const { container, rerender } = render(workspaceFor(first, store));
    await waitFor(() => {
      expect(previewWidth(container)).toMatch(/rem$/u);
    });
    const openingWidth = previewWidth(container);

    // A nudge sets the width, as a drag's release does.
    fireEvent.keyDown(
      container.querySelector(".meridian-pane-edge") ?? expect.fail("Preview draws its edge"),
      { key: "ArrowLeft" },
    );
    const setWidth = previewWidth(container);
    expect(setWidth).toMatch(/px$/u);

    rerender(workspaceFor(otherSession(), store));
    await waitFor(() => {
      expect(container.querySelector('[data-body="browser"]')).not.toBeNull();
    });
    expect(previewWidth(container)).toBe(setWidth);

    // A reload: the window's store opened again over what the first one wrote.
    cleanup();
    const reopened = render(workspaceFor(first, openStoreOver(adapter)));
    await waitFor(() => {
      expect(previewWidth(reopened.container)).toBe(setWidth);
    });
    expect(setWidth).not.toBe(openingWidth);
  });

  it("restores the opening widths and records a failed read in diagnostics", async () => {
    const sent = await collectSentDiagnostics();
    diagnostics = sent;
    const store = new UiStateStore({ adapter: new ReadFailurePersistenceAdapter() });
    const frameStore = new WindowStore({
      initialRoute: { kind: "session", sessionId: SESSION_ID },
    });
    const first: SessionWithStore = { sessionId: SESSION_ID, store: sessionStore() };
    const { container } = render(workspaceFor(first, store, undefined, frameStore));
    frameStore.paneOpenRequests.request({ sessionId: SESSION_ID, address: { kind: "browser" } });
    await waitFor(async () => {
      expect(previewWidth(container)).toMatch(/rem$/u);
      expect(await sent.records()).toContainEqual(
        expect.objectContaining({
          kind: "pane-sizes-not-read",
          detail: "pane sizes: adapter-unavailable",
        }),
      );
    });
    expect(container.textContent).not.toContain("Couldn't read what you last set here");
  });
});
