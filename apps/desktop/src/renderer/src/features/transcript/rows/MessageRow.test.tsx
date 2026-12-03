import type { TranscriptRowContent } from "@ai-sidekicks/contracts/transcript/row";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, onTestFinished, vi } from "vitest";

import { type InlineCardProps } from "#renderer/registries/inline-cards/registry.js";
import {
  createFixtureBridge,
  type FixtureBridge,
} from "#renderer/services/platform/bridge.fixture.js";
import type { ClipboardContent } from "#shared/preload-api.js";
import { FixtureBridgeProvider } from "#test/helpers/app/frame-fixtures.js";
import { TEXT_PIECE_LENGTH } from "#renderer/lib/text/pieces.js";
import { giveEverySliceTime } from "#test/helpers/slice-clock.js";
import { TASKS_AT_ONCE } from "#test/helpers/tasks-at-once.js";
import { MessageRow } from "./MessageRow.js";
import { PreparedBodiesContext } from "./prepared-bodies.js";
import { classifyTranscriptRow } from "./kind.js";
import { FootnoteRegistry } from "./markdown/footnotes/registry.js";
import { prepareRowBodiesForTest } from "./preparation.test-support.js";
import { sampleRunRow, sampleUserMessageRow } from "#test/helpers/transcript/event-row-samples.js";
import { FIRST_RUN_SCENARIO } from "#fixtures/scenarios/first-run.js";
import {
  RowRevealContext,
  type RowRevealContextValue,
} from "../reveal/components/RowRevealProvider.js";
import { replyRowIdsByFootRowId } from "../window/reply-rows.js";
import { publishedTextOf } from "#renderer/lib/text/published.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { markdownWorker } from "#renderer/components/Markdown/worker/connection.js";
import { appMarkdownWorkers } from "#test/helpers/markdown-worker.js";

function renderMessageCard(
  overrides: {
    readonly id?: string;
    readonly type?: string;
    /** A person's message: the card is then a `user.message.sent` row whose payload carries it. */
    readonly message?: string;
    readonly payload?: Readonly<Record<string, unknown>>;
    readonly content?: TranscriptRowContent;
    readonly liveText?: string;
    readonly inlineCards?: readonly InlineCardProps[];
    readonly replyRowIds?: readonly string[] | undefined;
    readonly revealChannel?: RowRevealContextValue;
    readonly fixture?: FixtureBridge;
  } = {},
): HTMLElement {
  const row =
    overrides.message === undefined
      ? sampleRunRow({
          ...(overrides.id === undefined ? {} : { id: overrides.id }),
          type: overrides.type ?? "agent.message.sent",
          ...(overrides.payload === undefined ? {} : { payload: overrides.payload }),
          ...(overrides.content === undefined ? {} : { content: overrides.content }),
        })
      : sampleUserMessageRow({
          ...(overrides.id === undefined ? {} : { id: overrides.id }),
          message: overrides.message,
        });
  const rowKind = classifyTranscriptRow(row);
  if (rowKind === undefined) {
    throw new Error(`${row.type} is not a message kind`);
  }
  const liveText =
    overrides.liveText === undefined ? undefined : publishedTextOf(overrides.liveText);
  const preparedBodies = prepareRowBodiesForTest(
    [row],
    new Map(liveText === undefined ? [] : [[row.id, liveText]]),
  ).bodies;
  const { container } = render(
    <FixtureBridgeProvider
      fixture={overrides.fixture ?? createFixtureBridge({ scenario: FIRST_RUN_SCENARIO })}
    >
      <RowRevealContext value={overrides.revealChannel}>
        <PreparedBodiesContext value={preparedBodies}>
          <MessageRow
            row={row}
            rowKind={rowKind}
            agentHue={undefined}
            isSuperseded={false}
            density="expanded"
            footnotes={new FootnoteRegistry()}
            thinkingRow={undefined}
            {...(liveText === undefined ? {} : { liveText })}
            {...(overrides.inlineCards === undefined ? {} : { inlineCards: overrides.inlineCards })}
            {...(overrides.replyRowIds === undefined ? {} : { replyRowIds: overrides.replyRowIds })}
            editControl={undefined}
          />
        </PreparedBodiesContext>
      </RowRevealContext>
    </FixtureBridgeProvider>,
    { wrapper: LiveAnnouncerProvider },
  );
  return container;
}

describe("a message's Copy", () => {
  it("gives each code block in a reply its own Copy, which copies that block alone", async () => {
    // Every slice has time, so the reply's landed cut is recorded before it mounts.
    giveEverySliceTime();
    const fixture = createFixtureBridge({ scenario: FIRST_RUN_SCENARIO });
    const copied: ClipboardContent[] = [];
    vi.spyOn(fixture.bridge.native, "copyToClipboard").mockImplementation(async (content) => {
      copied.push(content);
    });
    const reply = renderMessageCard({
      content: { status: "available", body: "Run it:\n\n```ts\nconst a = 1;\n```\n" },
      replyRowIds: ["event-01"],
      fixture,
    });
    const codeBlock = reply.querySelector(".meridian-code-block");
    const blockCopy = codeBlock?.querySelector("button");
    expect(codeBlock?.querySelector("[data-language]")?.getAttribute("data-language")).toBe("ts");
    expect(blockCopy?.textContent).toBe("Copy");
    await act(async () => {
      fireEvent.click(blockCopy ?? reply);
      await Promise.resolve();
    });
    expect(copied).toStrictEqual([{ text: "const a = 1;" }]);
    expect(blockCopy?.textContent).toBe("Copied");

    // A person's own message draws its code with no Copy of its own.
    const asked = renderMessageCard({
      message: "Why does this fail?\n\n```ts\nconst a = 1;\n```\n",
    });
    expect(asked.querySelector(".meridian-code-block")).not.toBeNull();
    expect(asked.querySelector(".meridian-code-block button")).toBeNull();
  });

  it("sends a plain-text reply longer than one piece to main in pieces, and writes it whole", async () => {
    // happy-dom schedules no tasks; the pieces are sent in slices.
    vi.stubGlobal("scheduler", TASKS_AT_ONCE.scheduler);
    onTestFinished(() => {
      vi.unstubAllGlobals();
    });
    const reply = `Opening ${"a line of output\n".repeat(TEXT_PIECE_LENGTH / 8)}done`;
    const fixture = createFixtureBridge({ scenario: FIRST_RUN_SCENARIO });
    const copied: ClipboardContent[] = [];
    vi.spyOn(fixture.bridge.native, "copyToClipboard").mockImplementation(async (content) => {
      copied.push(content);
    });
    const pieceLengths: number[] = [];
    const sendPiece = fixture.bridge.native.sendClipboardPiece.bind(fixture.bridge.native);
    vi.spyOn(fixture.bridge.native, "sendClipboardPiece").mockImplementation(async (piece) => {
      pieceLengths.push(piece.piece.length);
      await sendPiece(piece);
    });
    renderMessageCard({
      id: "reply-long",
      payload: { contentType: "text/plain" },
      content: { status: "available", body: reply },
      replyRowIds: ["reply-long"],
      fixture,
    });

    fireEvent.click(screen.getByRole("button", { name: "Copy" }));

    await vi.waitFor(() => {
      expect(copied).toHaveLength(1);
    });
    expect(copied).toStrictEqual([{ text: reply }]);
    expect(pieceLengths.length).toBeGreaterThan(1);
    expect(pieceLengths.filter((length) => length > TEXT_PIECE_LENGTH)).toStrictEqual([]);
  });
});

describe("a reply's foot", () => {
  it("waits for the reply's first tree, so it never stands over an empty body", () => {
    markdownWorker.wake();
    const worker = appMarkdownWorkers.latest();
    worker.hold();
    const replying = renderMessageCard({
      id: "reply-waiting",
      liveText: "First *words* in.",
      replyRowIds: replyRowIdsByFootRowId([
        sampleRunRow({ id: "reply-waiting", type: "agent.message.sent" }),
      ]).get("reply-waiting"),
    });
    expect(replying.querySelector(".meridian-markdown")?.textContent).toBe("");
    expect(replying.querySelector(".meridian-transcript-row-layout__footer")).toBeNull();

    act(() => {
      worker.release([0]);
    });

    expect(replying.querySelector("em")?.textContent).toBe("words");
    expect(replying.querySelector(".meridian-transcript-row-layout__footer")).not.toBeNull();
  });
});
