// What a message row waits on before the feed lists it, against stand-in diagram workers: a
// diagram that cannot be drawn still lets the row go, into the failure its body draws; a row in
// view has its diagram drawn ahead of one outside the drawn band; a new palette withdraws the
// asks made under the old one and the row waits on the new ones alone; a
// listed reply whose live text settles a diagram has the picture asked for before anything mounts
// it; a reply's stored body takes over from its retired lane, settling its last block; a row out
// of view reads its blocks in its turn, waiting on them, and a row in view reads them at once; a
// streaming formula or diagram fence starts its typesetter or worker once it names its language,
// while a fence of code starts neither; and a row whose body cannot draw yet, its landed cut still
// recorded in turn or its block's tree still out with the worker, is not parsed until it can, or
// until the worker fails and the body draws its failure. Each case but the first of those gives
// every slice time.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { RESOLVED_SCHEME_ATTRIBUTE } from "#shared/appearance.js";
import { DiagramPictures } from "#renderer/components/Markdown/diagram/pictures.js";
import { PAGE_PARSE_MAX_CHARACTERS } from "#renderer/components/Markdown/parse/trees.js";
import { markdownWorker } from "#renderer/components/Markdown/worker/connection.js";
import { FakeDiagramWorkers } from "#renderer/components/Markdown/diagram/worker/connection.test-support.js";
import { typesetterLoadFor } from "#renderer/components/Markdown/typesetter/load.js";
import { appMarkdownWorkers } from "#test/helpers/markdown-worker.js";
import { giveEverySliceTime } from "#test/helpers/slice-clock.js";
import { SteppedTasks } from "#test/helpers/stepped-tasks.js";
import { userMessageRow } from "../event-rows.test-support.js";
import { transcriptReadRowAt } from "../logs.test-support.js";
import { RevealTextRope } from "../reveal/text-rope.js";
import { type OutputReach } from "./ansi/preparation.js";
import { PreparedBodies } from "./prepared-bodies.js";
import { prepareTranscriptRow } from "./preparation.js";
import { OffListTables } from "./markdown/table-window/off-list.js";
import { type TranscriptRowSources } from "./renderer.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { projectedContentOf } from "#renderer/store/session/entities/projected-content.js";

/** A share far larger than these cases draw. */
const CACHE_BYTE_CAP = 16 * 1024 * 1024;

function sourcesWith(
  pictures: DiagramPictures,
  publishedTextFor: TranscriptRowSources["publishedTextFor"] = () => undefined,
  reachOf: (rowId: string) => OutputReach = () => "view",
): TranscriptRowSources {
  return {
    publishedTextFor,
    ownerWindow: window,
    diagramPictures: pictures,
    offListTables: new OffListTables(document, () => undefined),
    preparedBodies: new PreparedBodies(),
    reachOf,
    isCallFolded: () => false,
  };
}

/** A person's message holding one settled diagram fence per source. */
function diagramMessageRow(
  id: string,
  sequence: number,
  sources: readonly string[],
): ProjectedTranscriptRow {
  return userMessageRow({
    id,
    sequence,
    message: sources.map((source) => `\`\`\`mermaid\n${source}\n\`\`\`\n`).join("\n"),
  });
}

afterEach(() => {
  document.documentElement.removeAttribute(RESOLVED_SCHEME_ATTRIBUTE);
});

/** Publish `text` on the lane whole, as one drained frame does. */
function revealInto(laneText: RevealTextRope, text: string): void {
  laneText.append(text);
  laneText.advance(text.length);
}

function sentSources(workers: FakeDiagramWorkers): string[] {
  return workers.started.flatMap((worker) => worker.requests.map((request) => request.source));
}

/** A reply row, with the stored body `content` when given. */
function replyRow(content?: ProjectedTranscriptRow["content"]): ProjectedTranscriptRow {
  const message = transcriptReadRowAt(0);
  return message.kind === "general"
    ? {
        ...message,
        type: "agent.message.sent",
        content: content ?? projectedContentOf(message.content),
      }
    : expect.fail("a message row is a general row");
}

/** A window of its own, whose document no typesetter load has started in. */
function freshWindow(): Window {
  return (
    document.body.appendChild(document.createElement("iframe")).contentWindow ??
    expect.fail("an attached frame has a window")
  );
}

describe("a message row's preparation", () => {
  beforeEach(giveEverySliceTime);

  it("withdraws its asks under an old palette and waits on the new palette's alone", async () => {
    const root = document.documentElement;
    root.setAttribute(RESOLVED_SCHEME_ATTRIBUTE, "light");
    const workers = new FakeDiagramWorkers();
    const pictures = new DiagramPictures(CACHE_BYTE_CAP, workers.start, () => undefined);
    const firstDiagram = "flowchart LR\n  first --> drawn";
    const secondDiagram = "flowchart LR\n  second --> waiting";
    const onReady = vi.fn();
    const preparation = prepareTranscriptRow(
      diagramMessageRow("message", 0, [firstDiagram, secondDiagram]),
      sourcesWith(pictures),
      onReady,
    );
    await vi.waitFor(() => {
      expect(sentSources(workers)).toEqual([firstDiagram]);
    });
    const worker = workers.latest();
    worker.load();

    // The second light drawing is still waiting when the scheme turns dark.
    root.setAttribute(RESOLVED_SCHEME_ATTRIBUTE, "dark");
    await Promise.resolve();
    preparation?.refresh();
    worker.answer({ kind: "failed", reason: "drawn in the old palette" });
    await vi.waitFor(() => {
      expect(worker.requests).toHaveLength(2);
    });
    expect(worker.requests.map((request) => request.palette.isDark)).toEqual([false, true]);
    expect(preparation?.isReady).toBe(false);

    worker.answer({ kind: "failed", reason: "drawn in the new palette" });
    await vi.waitFor(() => {
      expect(worker.requests).toHaveLength(3);
    });
    worker.answer({ kind: "failed", reason: "drawn in the new palette" });
    await vi.waitFor(() => {
      expect(onReady).toHaveBeenCalledOnce();
    });
    expect(worker.requests.map((request) => request.palette.isDark)).toEqual([false, true, true]);
    expect(preparation?.isReady).toBe(true);
  });

  it("reads its blocks in turn out of view, holding the row, and at once in view", async () => {
    const tasks = new SteppedTasks();
    const pictures = new DiagramPictures(CACHE_BYTE_CAP, new FakeDiagramWorkers().start, () => {
      return undefined;
    });
    const reaches = new Map<string, OutputReach>([
      ["in-turn", "band"],
      ["into-view", "band"],
    ]);
    const sources = {
      ...sourcesWith(pictures, undefined, (rowId) => reaches.get(rowId) ?? "outside"),
      ownerWindow: tasks.window,
    };
    // Each block holds a dollar, so each is parsed for a formula.
    const message = ["One costs $5.", "Two cost $6.", "Three cost $7."].join("\n\n");
    const [inTurn, intoView] = ["in-turn", "into-view"].map(
      (id, sequence) =>
        prepareTranscriptRow(userMessageRow({ id, sequence, message }), sources, () => {
          return undefined;
        }) ?? expect.fail("a message row is prepared"),
    );
    await new Promise((resolve) => setTimeout(resolve, 0));

    // Within the band, out of view: the blocks wait their turn, and each row waits on them.
    for (const preparation of [inTurn, intoView]) {
      expect(preparation?.isParsed).toBe(false);
      expect(preparation?.isReady).toBe(false);
    }
    // A refresh that reads a row in view reads its blocks in that task.
    reaches.set("into-view", "view");
    intoView?.refresh();
    expect(intoView?.isParsed).toBe(true);
    expect(intoView?.isReady).toBe(true);
    // The other's turn reads its blocks in the tasks after.
    while (inTurn?.isParsed === false) {
      expect(await tasks.runNext()).toBe(true);
    }
    expect(inTurn?.isReady).toBe(true);
  });

  it("starts neither for a streaming reply whose fences are code", () => {
    const workers = new FakeDiagramWorkers();
    const pictures = new DiagramPictures(CACHE_BYTE_CAP, workers.start, () => undefined);
    const ownerWindow = freshWindow();
    const laneText = new RevealTextRope("reply");
    revealInto(laneText, "The math and the mermaid:\n\n```ts\nconst mathematics = mermaid;\n");
    const preparation = prepareTranscriptRow(
      replyRow(),
      { ...sourcesWith(pictures, () => laneText), ownerWindow },
      () => undefined,
    );
    revealInto(laneText, "```\n\n```mathematica\nSum[i, {i, 1, n}]\n");
    preparation?.refresh();

    expect(typesetterLoadFor(ownerWindow.document).isStarted).toBe(false);
    expect(workers.started).toHaveLength(0);
  });
});

describe("a message row whose body cannot draw yet", () => {
  it("is not parsed while its block's tree is out, and is once the worker fails", async () => {
    giveEverySliceTime();
    markdownWorker.wake();
    const worker = appMarkdownWorkers.latest();
    worker.hold();
    const askedBefore = worker.requests.length;
    const pictures = new DiagramPictures(CACHE_BYTE_CAP, new FakeDiagramWorkers().start, () => {
      return undefined;
    });
    const onReady = vi.fn();
    // One block too long for the page, so the worker cuts the body and parses the block.
    const message = `${"word ".repeat(PAGE_PARSE_MAX_CHARACTERS / 4)}end.`;
    const preparation =
      prepareTranscriptRow(
        userMessageRow({ id: "message", sequence: 0, message }),
        sourcesWith(pictures),
        onReady,
      ) ?? expect.fail("a message row is prepared");

    expect(worker.requests.slice(askedBefore).map((request) => request.source)).toStrictEqual([
      message,
    ]);
    expect(preparation.isParsed).toBe(false);
    expect(preparation.isReady).toBe(false);
    // The failed parse is the body's failure, which it draws, so the row no longer waits.
    worker.failParser("the parser broke");
    await vi.waitFor(() => {
      expect(onReady).toHaveBeenCalledOnce();
    });
    expect(preparation.isParsed).toBe(true);
    expect(preparation.isReady).toBe(true);
  });
});
