// What folds in the mounted feed and where a fold leaves the reader: nothing folds itself, a folded
// call stays folded while it is scrolled away, and the palette's two rows fold and open every
// group around the row nearest the middle of the view, find counts a match a fold hides and
// opens the fold when a step reaches it, and a compaction's row opens to its summary on a press.
// Where a press on one header leaves that header needs real layout, so it is proven in the
// browser tier.

import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { fireEvent } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { publishCommandWindow } from "#renderer/registries/commands/command-window.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import { EMPTY_SESSION_SCENARIO } from "#fixtures/scenarios/empty-session.js";
import { ViewportController } from "../../viewport/controller.js";
import { withLaidOutViewport } from "../../viewport/controller.test-support.js";
import {
  LIVE_RUN_ID,
  SESSION_ID,
  openSessionStoreWithGeneralLog,
  transcriptFixtureEventId,
  transcriptFixtureStampAt,
  transcriptFixtureStreamCursor,
} from "../../logs.test-support.js";
import { openSessionStoreWithSystemMessage } from "../../runs/groups.logs.test-support.js";
import {
  CallFoldingRowBody,
  RowIdBody,
  boundController,
  contributeTranscriptCommands,
  dispatchCommand,
  renderFeed,
  scrollContainerOf,
  settleFirstDraw,
  withdrawTranscriptCommands,
} from "./TranscriptFeed.test-support.js";
import { readerScrollsTo } from "#test/helpers/transcript/reader-scroll.js";

beforeEach(() => {
  // A command acts in the window used last; the test's document stands in for it.
  publishCommandWindow(() => document);
  contributeTranscriptCommands();
});

afterEach(() => {
  withdrawTranscriptCommands();
  vi.restoreAllMocks();
});

const RUN_GROUP_HEADER_BUTTON = ".meridian-run-group-header__disclosure";

/** A log of messages long enough that its newest rows leave the drawn range at its top. */
const MESSAGE_LOG_EVENT_COUNT = 40;

/** Every run group header button the feed drew. */
function headerButtons(feed: HTMLElement): HTMLButtonElement[] {
  return [...feed.querySelectorAll<HTMLButtonElement>(RUN_GROUP_HEADER_BUTTON)];
}

describe("the transcript feed — find reaches a match a fold hides", () => {
  it("counts it with the rest, and a step opens its group and lands on it", () => {
    withLaidOutViewport();
    const bindings = vi.spyOn(ViewportController.prototype, "bindVirtualizer");
    const sessionStore = openSessionStoreWithSystemMessage();
    // After the run's first card, so this compaction joins the run's group; the first, before any
    // card, stands on its own.
    sessionStore.applyBatch([
      {
        id: transcriptFixtureEventId(3),
        sessionId: SESSION_ID,
        sequence: 3,
        cursor: transcriptFixtureStreamCursor(3),
        kind: "session.context.compacted",
        occurredAt: transcriptFixtureStampAt(3),
        payload: { sessionId: SESSION_ID, runId: LIVE_RUN_ID },
        runStamp: { runId: LIVE_RUN_ID as RunId, position: 3, epoch: 0 },
      },
    ]);
    const feed = renderFeed(sessionStore, undefined, RowIdBody);
    const landings = vi.spyOn(boundController(bindings).landing, "landOnRow");
    const header = (): HTMLButtonElement =>
      headerButtons(feed)[0] ?? expect.fail("the feed drew no run group header");
    expect(header().textContent).toContain("Read 1 · 1 notification");
    const drawnSystemMessageCount = (): number =>
      feed.querySelectorAll(".meridian-system-message").length;
    fireEvent.click(header());
    expect(header().getAttribute("aria-expanded")).toBe("false");
    expect(drawnSystemMessageCount()).toBe(1);

    dispatchCommand("transcript.find");
    const findField =
      feed.querySelector<HTMLInputElement>(".meridian-find__input") ??
      expect.fail("the find field opened");
    fireEvent.change(findField, { target: { value: "compacted" } });
    const countText = (): string | null | undefined =>
      feed.querySelector(".meridian-find__count")?.textContent;
    expect(countText()).toBe("1 of 2");

    // The first match is drawn, so the field's step opens nothing; the palette's next step reaches
    // the folded one and opens its group.
    fireEvent.keyDown(findField, { key: "Enter" });
    expect(header().getAttribute("aria-expanded")).toBe("false");
    dispatchCommand("transcript.findNext");

    expect(countText()).toBe("2 of 2");
    expect(header().getAttribute("aria-expanded")).toBe("true");
    expect(drawnSystemMessageCount()).toBe(2);
    // Landed once the open drew the row: a land asked in the same press finds no row to land on.
    expect(landings.mock.calls.filter(([, caller]) => caller === "find-match")).toStrictEqual([
      [transcriptFixtureEventId(1), "find-match"],
      [transcriptFixtureEventId(3), "find-match"],
    ]);
  });
});

describe("the transcript feed — a compaction's summary", () => {
  it("opens on a press to the provider's words in a panel of its own, one row at a time", () => {
    // Mutations: a row drawn open at rest shows the summary unasked; a row with no summary drawn
    // as a press offers nothing to open; an opened set shared by every row opens the short one
    // with the long; a summary reformatted on the way loses the provider's own line breaks.
    withLaidOutViewport();
    const sessionStore = openSessionStoreWithSystemMessage();
    const longSummary = Array.from(
      { length: 40 },
      (_, line) => `${String(line + 1)}. Kept the plan for the release branch.`,
    ).join("\n");
    sessionStore.applyBatch(
      [longSummary, "Kept the open question."].map((summary, offset) => ({
        id: transcriptFixtureEventId(3 + offset),
        sessionId: SESSION_ID,
        sequence: 3 + offset,
        cursor: transcriptFixtureStreamCursor(3 + offset),
        kind: "session.context.compacted",
        occurredAt: transcriptFixtureStampAt(3 + offset),
        payload: { sessionId: SESSION_ID, runId: LIVE_RUN_ID, summary },
        runStamp: { runId: LIVE_RUN_ID as RunId, position: 3 + offset, epoch: 0 },
      })),
    );
    const feed = renderFeed(sessionStore, undefined, RowIdBody);
    const systemMessages = (): HTMLElement[] => [
      ...feed.querySelectorAll<HTMLElement>(".meridian-system-message"),
    ];
    const pressOf = (index: number): HTMLButtonElement | null =>
      systemMessages()[index]?.querySelector("button") ?? null;
    const panels = (): HTMLElement[] => [
      ...feed.querySelectorAll<HTMLElement>(".meridian-system-message__summary"),
    ];
    expect(
      systemMessages().map(
        (line) => line.querySelector(".meridian-system-message__label")?.textContent,
      ),
    ).toStrictEqual(["Context compacted", "Context compacted", "Context compacted"]);
    // The first compaction carries no summary: a plain line with nothing to press.
    expect(pressOf(0)).toBeNull();
    expect(pressOf(1)?.getAttribute("aria-expanded")).toBe("false");
    expect(pressOf(2)?.getAttribute("aria-expanded")).toBe("false");
    expect(panels()).toStrictEqual([]);

    fireEvent.click(pressOf(1) as Element);
    expect(pressOf(1)?.getAttribute("aria-expanded")).toBe("true");
    expect(pressOf(2)?.getAttribute("aria-expanded")).toBe("false");
    const [panel] = panels();
    expect(panels()).toHaveLength(1);
    expect(panel?.textContent).toBe(longSummary);
    // A tab stop named by the row's label, so a keyboard alone scrolls it.
    expect(panel?.tabIndex).toBe(0);
    const labelId = panel?.getAttribute("aria-labelledby") ?? "";
    expect(feed.ownerDocument.getElementById(labelId)?.textContent).toBe("Context compacted");

    fireEvent.click(pressOf(1) as Element);
    expect(pressOf(1)?.getAttribute("aria-expanded")).toBe("false");
    expect(panels()).toStrictEqual([]);
  });
});

describe("the transcript feed — a folded call", () => {
  it("stays folded after it scrolls out of the drawn rows and back", () => {
    withLaidOutViewport({ content: "laid-out" });
    const newestIndex = MESSAGE_LOG_EVENT_COUNT - 1;
    const fixture = createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO });
    const feed = renderFeed(
      openSessionStoreWithGeneralLog(MESSAGE_LOG_EVENT_COUNT),
      undefined,
      CallFoldingRowBody,
      { fixture },
    );
    settleFirstDraw(fixture);
    const scrollContainer = scrollContainerOf(feed);
    const newestRow = (): HTMLElement | null =>
      feed.querySelector<HTMLElement>(`[data-row-id="${transcriptFixtureEventId(newestIndex)}"]`);
    expect(newestRow()?.dataset["density"]).toBe("expanded");

    fireEvent.click(newestRow() as Element);
    expect(newestRow()?.dataset["density"]).toBe("collapsed");

    readerScrollsTo(scrollContainer, 0);
    expect(newestRow()).toBeNull();
    readerScrollsTo(scrollContainer, scrollContainer.scrollHeight - scrollContainer.clientHeight);

    expect(newestRow()?.dataset["density"]).toBe("collapsed");
  });
});
