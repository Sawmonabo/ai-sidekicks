// What a selection across the conversation copies from the rows its ends sit in, read from the
// rows as they are drawn: each end row's part from the end's character offset, a large body read
// in full in its control's place, and a long table's undrawn rows read in their spacer's place, by
// the markdown worker for a long part.

import { act, fireEvent, render, within } from "@testing-library/react";
import type { TextClipboardContent } from "#shared/preload-api.js";
import { renderToString } from "katex";
import type { Nodes, Table } from "mdast";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { CodeSpanReader } from "#renderer/components/Markdown/highlight/code-span-reader.js";
import { MarkdownNodes } from "#renderer/components/Markdown/MarkdownNodes.js";
import { parseMarkdownTree } from "#renderer/components/Markdown/parse/serialized-tree.js";
import { type CopyFlavor } from "#renderer/components/Markdown/drawn-text.js";
import { inThreadMarkdownWorker } from "#renderer/components/Markdown/worker/connection.test-support.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import { FixtureBridgeProvider } from "#test/helpers/app/frame-fixtures.js";
import { EMPTY_SESSION_SCENARIO } from "#fixtures/scenarios/empty-session.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { sampleRunRow, sampleUserMessageRow } from "#test/helpers/transcript/event-row-samples.js";
import { PreparedBodiesContext } from "../rows/prepared-bodies.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import { prepareRowBodiesForTest } from "../rows/preparation.test-support.js";
import { MessageRow } from "../rows/MessageRow.js";
import { ToolRow } from "../rows/ToolRow.js";
import { DrawnWindowSources } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { FullBodyReads, FullBodyReadsContext } from "../rows/full-body-reads.js";
import {
  MARKDOWN_FIRST_UNDRAWN_ROW_ATTRIBUTE,
  MARKDOWN_LAST_UNDRAWN_ROW_ATTRIBUTE,
  MARKDOWN_TABLE_KEY_ATTRIBUTE,
} from "../rows/markdown/block-window/markers.js";
import { FootnoteRegistry } from "../rows/markdown/footnotes/registry.js";
import { characterOffsetWithin } from "../viewport/selection/preservation.js";
import { ConversationCopyBuild, type ConversationCopyRows } from "./conversation-copy.js";
import { giveEverySliceTime } from "#test/helpers/slice-clock.js";
import { TASKS_AT_ONCE } from "#test/helpers/tasks-at-once.js";
import { piecesJoinedOf, windowCuttingEveryPart } from "./conversation-copy.test-support.js";
import { COPY_FLAVOR_ATTRIBUTE } from "./conversation-selection.js";

/** A call's output size, too large to travel with its row. */
const LARGE_OUTPUT_BYTES = 2_000_000;

/** A formula whose drawing spells none of its source: KaTeX draws `\frac` as a fraction. */
const FORMULA_SOURCE = String.raw`\frac{a}{b} = x^2`;

/**
 * A conversation of one row whose body copies as `flavor` and holds only a display formula as
 * KaTeX draws it, inside a span carrying `formulaAttributes`.
 */
function conversationWithFormula(flavor: CopyFlavor, formulaAttributes: string): HTMLElement {
  const formulaMarkup = renderToString(FORMULA_SOURCE, {
    displayMode: true,
    output: "htmlAndMathml",
  });
  const conversation = document.createElement("div");
  conversation.innerHTML =
    `<div ${WINDOWED_ROW_INDEX_ATTRIBUTE}="0"><div ${COPY_FLAVOR_ATTRIBUTE}="${flavor}">` +
    `<span ${formulaAttributes}>${formulaMarkup}</span></div></div>`;
  return conversation;
}

/** Row text readers for rows that are all end rows, drawing no long table and no large body. */
const END_ROWS_ONLY: Pick<ConversationCopyRows, "rowText" | "rowBodyText" | "drawnSourceOf"> = {
  rowText: () => expect.fail("every row here is an end row"),
  rowBodyText: () => expect.fail("no row here draws a large body"),
  drawnSourceOf: () => expect.fail("no row here draws a window"),
};

afterEach(() => {
  vi.unstubAllGlobals();
});

/**
 * What a selection copies from the first drawn row in `conversation`, at `startOffset` characters,
 * to the end of the last, each row an end row, its text read through `readers` and every reply
 * part's HTML made by a stand-in markdown worker.
 */
async function copyOfDrawnRows(
  conversation: Element,
  startOffset = 0,
  readers = END_ROWS_ONLY,
): Promise<TextClipboardContent | undefined> {
  // Each slice of a part's text runs at once.
  vi.stubGlobal("scheduler", TASKS_AT_ONCE.scheduler);
  const build = buildOfDrawnRows(
    conversation,
    startOffset,
    readers,
    inThreadMarkdownWorker(window),
  );
  const firstSlice = build.buildWhile(() => true);
  return piecesJoinedOf(
    firstSlice.isBuilt
      ? firstSlice.content
      : await build.finish(
          windowCuttingEveryPart(),
          () => true,
          () => undefined,
        ),
  );
}

/**
 * The build of a copy as `copyOfDrawnRows` reads it, a reply part's HTML made and a long part read
 * into its text by `worker`.
 */
function buildOfDrawnRows(
  conversation: Element,
  startOffset: number,
  readers: Pick<ConversationCopyRows, "rowText" | "rowBodyText" | "drawnSourceOf">,
  worker: ConversationCopyRows["markdownWorker"],
): ConversationCopyBuild {
  const rows = [...conversation.querySelectorAll(`[${WINDOWED_ROW_INDEX_ATTRIBUTE}]`)];
  const rowKeys = rows.map((_, index) => `row-${String(index)}`);
  const lastRow = rows.at(-1) ?? expect.fail("the conversation draws a row");
  return new ConversationCopyBuild({
    selection: {
      start: {
        at: "row",
        rowKey: rowKeys[0] ?? "",
        position: { path: [], characterOffset: startOffset },
      },
      end: {
        at: "row",
        rowKey: rowKeys.at(-1) ?? "",
        position: { path: [], characterOffset: lastRow.textContent.length },
      },
    },
    rowKeys,
    endRowElement: (rowKey) => rows[rowKeys.indexOf(rowKey)],
    ...readers,
    largeBodyRowIdOf: () => undefined,
    fullBodyReads: undefined,
    markdownWorker: worker,
  });
}

/** A reply drawn as a table of `rowCount` rows, each row's markdown its own line. */
function tableReply(rowCount: number): { readonly text: string; readonly rowLines: string[] } {
  const rowLines = Array.from({ length: rowCount }, (_, index) => {
    const lane = String(index);
    return `| lane-${lane} | **${lane}** rows |`;
  });
  return { text: ["| Lane | Rows |", "| --- | --- |", ...rowLines].join("\n"), rowLines };
}

/** Reads no code colors: no table here holds a code block. */
const NO_CODE_SPANS: CodeSpanReader = {
  heldSpans: () => expect.fail("a table asked for code colors"),
  readSpans: () => expect.fail("a table asked for code colors"),
};

/** A one-row conversation whose body copies as `flavor` and draws `markdown` as the screen does. */
function conversationDrawing(markdown: string, flavor: CopyFlavor): HTMLElement {
  const { container } = render(
    <div {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: "0" }}>
      <div {...{ [COPY_FLAVOR_ATTRIBUTE]: flavor }}>
        <MarkdownNodes
          nodes={parseMarkdownTree(markdown).children}
          context={{
            isSettled: true,
            definedFootnoteIdentifiers: new Set(),
            codeSpanReader: NO_CODE_SPANS,
            renderCopy: undefined,
            renderTable: undefined,
          }}
        />
      </div>
    </div>,
  );
  return container;
}

describe("a selection across the conversation", () => {
  it("copies each row's lines as drawn, and no control's label", async () => {
    // Every slice has time, so each body's landed cut is recorded before the rows mount.
    giveEverySliceTime();
    const asked = sampleUserMessageRow({ id: "asks", message: "line one\n\nline two" });
    const askedKind = classifyTranscriptRow(asked);
    if (askedKind === undefined) {
      throw new Error("a user message is a message kind");
    }
    const ran = sampleRunRow({
      id: "ran",
      type: "agent.toolCall.completed",
      actor: "Claude",
      payload: {
        toolName: "bash",
        toolWord: "Command",
        contentLength: "first line\n  second line".length,
      },
      content: { status: "available", body: "first line\n  second line" },
    });
    const { container } = render(
      <FixtureBridgeProvider fixture={createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO })}>
        <PreparedBodiesContext value={prepareRowBodiesForTest([asked, ran]).bodies}>
          <div {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: "0" }}>
            <MessageRow
              row={asked}
              rowKind={askedKind}
              density="expanded"
              footnotes={new FootnoteRegistry()}
              thinkingRow={undefined}
              editControl={undefined}
            />
          </div>
          <div {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: "1" }}>
            <ToolRow
              row={ran}
              density="expanded"
              footnotes={new FootnoteRegistry()}
              onDensityToggle={() => undefined}
            />
          </div>
        </PreparedBodiesContext>
      </FixtureBridgeProvider>,
    );
    expect(await copyOfDrawnRows(container)).toStrictEqual({
      text: ["line one\n\nline two", "Command\nfirst line\n  second line"].join("\n\n"),
    });
  });

  it("copies large output from a selection and reads large input separately on demand", async () => {
    const output = "first line\n  second line";
    const opening = sampleRunRow({
      id: "request",
      type: "agent.toolCall.invoked",
      actor: "Claude",
      payload: { toolName: "bash", toolWord: "Command", contentLength: LARGE_OUTPUT_BYTES },
      content: { status: "large", contentLength: LARGE_OUTPUT_BYTES },
    });
    const store = new SessionStore({ sessionId: opening.sessionId });
    store.initialize({ shape: "project", cursor: opening.sequence - 1, entities: [] });
    store.apply({
      ...opening,
      kind: opening.type,
      occurredAt: opening.timestamp,
      payload: { ...opening.payload },
    });
    // Opening a large input updates its own event, independently of the result.
    function PairedTool(): React.JSX.Element {
      const input = useSessionStore(store, (state) => state.transcript[0]?.content);
      return (
        <ToolRow
          row={{
            ...opening,
            toolResult: { id: "result", arguments: input, payload: undefined, failed: false },
          }}
          density="expanded"
          footnotes={new FootnoteRegistry()}
          onDensityToggle={() => undefined}
        />
      );
    }
    const reads: string[] = [];
    const fullBodyReads = new FullBodyReads(store, async ({ source }) => {
      if (source.kind !== "stored") return expect.fail("the selection reads a stored tool call");
      const { rowId } = source;
      reads.push(rowId);
      return {
        status: "served",
        value: {
          status: "available",
          offset: 0,
          nextOffset: null,
          body: rowId === "request" ? "complete input" : output,
        },
      };
    });
    const fixture = createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO });
    const copiedOutput = vi.spyOn(fixture.bridge.native, "copyToClipboard");
    const { container } = render(
      <FixtureBridgeProvider fixture={fixture}>
        <FullBodyReadsContext value={fullBodyReads}>
          <div {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: "0" }}>
            <PairedTool />
          </div>
        </FullBodyReadsContext>
      </FixtureBridgeProvider>,
    );
    const row = container.firstElementChild ?? expect.fail("the call is drawn");
    const heading = document
      .createTreeWalker(row, NodeFilter.SHOW_TEXT, (node) =>
        node.textContent === "Command" ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP,
      )
      .nextNode();
    expect(row.textContent).toContain("Show full output");

    // Begun inside the heading, past its first two letters.
    const copied = await copyOfDrawnRows(
      container,
      characterOffsetWithin(row, heading ?? expect.fail("the heading is drawn"), 2),
      {
        ...END_ROWS_ONLY,
        rowText: () => ({ flavor: "text", text: `Claude\nCommand\n${output}` }),
        rowBodyText: () => output,
      },
    );
    expect(copied).toStrictEqual({ text: `mmand\n${output}` });
    expect(reads).toEqual([]);
    fireEvent.click(within(container).getByRole("button", { name: /^Show full input \(/ }));
    expect(await within(container).findByText("complete input")).toBeDefined();
    await act(async () => {
      fireEvent.click(within(container).getByRole("button", { name: "Copy output" }));
    });
    expect(reads).toEqual(["request", "result"]);
    expect(copiedOutput.mock.calls[0]?.[0]).toEqual({ text: output });
  });

  it("rebuilds a reply's code block as its fence, with no word from the block's corner", async () => {
    // Every slice has time, so the reply's landed cut is recorded before it mounts.
    giveEverySliceTime();
    const reply = sampleRunRow({
      id: "replies",
      type: "agent.message.sent",
      content: { status: "available", body: "Run it:\n\n```ts\nconst a = 1;\n```\n" },
    });
    const replyKind = classifyTranscriptRow(reply);
    if (replyKind === undefined) {
      throw new Error("an agent message is a message kind");
    }
    const { container } = render(
      <FixtureBridgeProvider fixture={createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO })}>
        <PreparedBodiesContext value={prepareRowBodiesForTest([reply]).bodies}>
          <div {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: "0" }}>
            <MessageRow
              row={reply}
              rowKind={replyKind}
              density="expanded"
              footnotes={new FootnoteRegistry()}
              thinkingRow={undefined}
              editControl={undefined}
              replyRowIds={["replies"]}
            />
          </div>
        </PreparedBodiesContext>
      </FixtureBridgeProvider>,
    );
    const copied = await copyOfDrawnRows(container);
    expect(copied?.text).toBe("Run it:\n\n```ts\nconst a = 1;\n```");
    expect(copied?.html).not.toContain("Copy");
  });
});

/**
 * Tables whose rows copy unlike plain text: a reference link, a footnote marker by its label,
 * inline code, escapes and entities, a link, an image and raw HTML, wide characters, an empty cell
 * and rows of fewer and more cells than the head; a table in a quote whose marks vary by line and
 * one in a list item, each copied with its quote or list; and the shortest whose drawn text
 * reaches `PAGE_DRAWN_TEXT_CHARACTER_LIMIT`, so its whole part is read by the markdown worker, its
 * undrawn rows take several reads of `ROWS_PER_READ` as text and several asks as markdown, and its
 * widest cells are among its last rows.
 */
const IDENTITY_TABLES: readonly string[] = [
  [
    "| Lane | Note |",
    "| :-- | --: |",
    "| head | first |",
    "| ref | [the run][run] and [run] |",
    "| note | cited[^lane-note] |",
    "| code | `a \\| b` and `` c`d `` |",
    "| escapes | \\| \\* &amp; &copy; &#65; |",
    "| link | [site](https://example.com) ![alt](i.png) <b>raw</b> <http://a.b> |",
    "| wide | 読者 😀 ｱｲ |",
    "| empty |  |",
    "|   spaced    out   | trailing  |",
    "| one cell |",
    "| three | cells | here |",
    "| last | row |",
    "",
    "[run]: https://example.com/run",
    "",
    "[^lane-note]: The lane's note.",
  ].join("\n"),
  [
    "Before the quote.",
    "",
    "> | q | r |",
    "> | - | - |",
    "> | 1 | 2 |",
    ">| 3 | **4** |",
    ">   | 5 | 6 |",
    ">  | 7 | `8` |",
    "> | 9 | 10 |",
  ].join("\n"),
  [
    "Before the list.",
    "",
    "- item",
    "",
    "  | q | r |",
    "  | - | - |",
    "  | 1 | 2 |",
    "  | 3 | `4` |",
    "  | 5 | 6 |",
  ].join("\n"),
  tableReply(74).text,
];

/** The key the long table drawn in `IDENTITY_TABLES`' cases is held under. */
const TABLE_KEY = "drawn-table";

/**
 * `drawn` drawn as a long table's window over its first table, its first and last body rows drawn
 * and a spacer standing for the rows between, the table held in `drawnSources` from `markdown`'s
 * parse, as the feed holds it.
 */
function windowOverFirstTable(
  drawn: HTMLElement,
  markdown: string,
  drawnSources: DrawnWindowSources,
): HTMLElement {
  const windowed = drawn.cloneNode(true) as HTMLElement;
  const bodyRows = [...windowed.querySelectorAll("tbody > tr")];
  const spacer = windowed.ownerDocument.createElement("tr");
  spacer.setAttribute(MARKDOWN_TABLE_KEY_ATTRIBUTE, TABLE_KEY);
  spacer.setAttribute(MARKDOWN_FIRST_UNDRAWN_ROW_ATTRIBUTE, "1");
  spacer.setAttribute(MARKDOWN_LAST_UNDRAWN_ROW_ATTRIBUTE, String(bodyRows.length - 2));
  bodyRows[1]?.before(spacer);
  for (const undrawn of bodyRows.slice(1, -1)) {
    undrawn.remove();
  }
  const table =
    tablesIn(parseMarkdownTree(markdown))[0] ?? expect.fail("the markdown makes a table");
  drawnSources.hold(TABLE_KEY, { kind: "table", table });
  return windowed;
}

/** The tables `node` holds, in document order. */
function tablesIn(node: Nodes): Table[] {
  if (node.type === "table") {
    return [node];
  }
  return "children" in node ? node.children.flatMap((child) => tablesIn(child)) : [];
}

describe("a long table's undrawn rows in a selection", () => {
  it.each(
    IDENTITY_TABLES.flatMap((markdown) => [
      { flavor: "markdown" as const, markdown },
      { flavor: "text" as const, markdown },
    ]),
  )("copy as $flavor exactly as the same rows drawn: $markdown", async ({ flavor, markdown }) => {
    const drawnSources = new DrawnWindowSources();
    const drawn = conversationDrawing(markdown, flavor);
    const windowed = windowOverFirstTable(drawn, markdown, drawnSources);
    const copyOf = (conversation: Element) =>
      copyOfDrawnRows(conversation, 0, {
        ...END_ROWS_ONLY,
        drawnSourceOf: (sourceKey) => drawnSources.sourceOf(sourceKey),
      });

    const whole = await copyOf(drawn);
    const copied = await copyOf(windowed);
    expect(copied).toStrictEqual(whole);
    expect(windowed.querySelectorAll("tbody > tr").length).toBe(3);
  });

  it("refuses a copy whose spacer names no table held", () => {
    const { text } = tableReply(4);
    const windowed = windowOverFirstTable(
      conversationDrawing(text, "text"),
      text,
      new DrawnWindowSources(),
    );
    expect(() =>
      buildOfDrawnRows(
        windowed,
        0,
        { ...END_ROWS_ONLY, drawnSourceOf: () => undefined },
        {
          html: () => expect.fail("no part is made into HTML"),
          drawnText: () => expect.fail("no part is read"),
        },
      ).buildWhile(() => true),
    ).toThrow("A copied window's undrawn items have no source to be read from.");
  });
});

describe("a formula in a selection", () => {
  it("copies as its TeX source once, as text and as a math block", async () => {
    const asText = conversationWithFormula("text", 'data-math=""');
    expect(await copyOfDrawnRows(asText)).toStrictEqual({
      text: FORMULA_SOURCE,
    });

    // Begun on the drawn glyphs, past the hidden MathML that holds the source.
    const asMarkdown = conversationWithFormula("markdown", 'data-math=""');
    const firstGlyph = asMarkdown.querySelector(".katex-html .mord");
    const drawnRow = asMarkdown.firstElementChild;
    if (firstGlyph === null || drawnRow === null) {
      throw new Error("KaTeX drew no glyph");
    }
    const glyphOffset = characterOffsetWithin(drawnRow, firstGlyph, 0);
    expect(glyphOffset).toBeGreaterThan(0);
    expect((await copyOfDrawnRows(asMarkdown, glyphOffset))?.text).toBe(
      ["```math", FORMULA_SOURCE, "```"].join("\n"),
    );
  });

  it("copies an inline formula as inline math inside its sentence's markdown", async () => {
    const formulaMarkup = renderToString(FORMULA_SOURCE, { output: "htmlAndMathml" });
    const conversation = document.createElement("div");
    conversation.innerHTML =
      `<div ${WINDOWED_ROW_INDEX_ATTRIBUTE}="0"><div ${COPY_FLAVOR_ATTRIBUTE}="markdown">` +
      `<p>So <span data-math="inline">${formulaMarkup}</span> holds.</p></div></div>`;

    expect((await copyOfDrawnRows(conversation))?.text).toBe(`So $${FORMULA_SOURCE}$ holds.`);
  });

  it("negative control: an unmarked drawing copies more than its source", async () => {
    const unmarked = conversationWithFormula("text", 'class="other"');
    const copied = (await copyOfDrawnRows(unmarked))?.text;

    expect(copied).toContain(FORMULA_SOURCE);
    expect(copied).not.toBe(FORMULA_SOURCE);
  });
});

describe("a frame drawn hidden inside a row", () => {
  it("copies none of the rows it draws to measure", async () => {
    const conversation = document.createElement("div");
    conversation.innerHTML =
      `<div ${WINDOWED_ROW_INDEX_ATTRIBUTE}="0"><div ${COPY_FLAVOR_ATTRIBUTE}="text">` +
      `<p>drawn row</p><div aria-hidden="true" inert><p>sample row</p></div></div></div>`;

    expect(await copyOfDrawnRows(conversation)).toStrictEqual({ text: "drawn row" });
  });
});
