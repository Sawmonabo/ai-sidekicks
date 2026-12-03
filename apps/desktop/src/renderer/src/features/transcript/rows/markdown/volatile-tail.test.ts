import { beforeEach, describe, expect, it, vi } from "vitest";

import { parseTree } from "#renderer/components/Markdown/parse/trees.test-support.js";
import { definitionPreambleOf } from "#renderer/components/Markdown/parse/definition-preamble.js";
import { appPageParser } from "#renderer/components/Markdown/parse/page-parser.js";
import { MarkdownTrees } from "#renderer/components/Markdown/parse/trees.js";
import { InThreadMarkdownWorkers } from "#renderer/components/Markdown/worker/connection.test-support.js";
import {
  MARKDOWN_WORKER_IDLE_STOP_MS,
  MarkdownWorkerConnection,
} from "#renderer/components/Markdown/worker/connection.js";
import { appTextCompression } from "#renderer/lib/text/compression.js";
import { giveEverySliceTime } from "#test/helpers/slice-clock.js";
import { mendVolatileTail, VolatileTailParser, type VolatileTailView } from "./volatile-tail.js";
import {
  appFuzzyMatcherLoad,
  appWorkflowChecks,
} from "#renderer/components/Markdown/worker/page-module-load.js";

/** A tail parser on its own trees, and the stand-in workers those trees parse with. */
function tailParser(): {
  readonly parser: VolatileTailParser;
  readonly workers: InThreadMarkdownWorkers;
} {
  const { trees, workers } = standInTrees();
  return { parser: new VolatileTailParser(trees), workers };
}

/** Trees of their own, parsed by stand-in workers. */
function standInTrees(): {
  readonly trees: MarkdownTrees;
  readonly workers: InThreadMarkdownWorkers;
} {
  const workers = new InThreadMarkdownWorkers();
  return {
    trees: new MarkdownTrees(
      new MarkdownWorkerConnection(
        workers.start,
        window,
        appPageParser,
        appTextCompression,
        appFuzzyMatcherLoad,
        appWorkflowChecks,
      ),
    ),
    workers,
  };
}

/** The tree the tail shows after `prefix` arrives, and the tail it says that tree answers. */
function shownAfter(
  parser: VolatileTailParser,
  prefix: string,
  preamble: string,
): Extract<VolatileTailView, { readonly status: "parsed" }> | undefined {
  parser.update(prefix, preamble);
  const view = parser.read();
  return view?.status === "parsed" ? view : undefined;
}

/** Every prefix a stream publishing `tail` in `chunkSize` steps shows, in order. */
function streamedPrefixes(tail: string, chunkSize: number): readonly string[] {
  const prefixes: string[] = [];
  for (let end = chunkSize; end < tail.length + chunkSize; end += chunkSize) {
    prefixes.push(tail.slice(0, Math.min(end, tail.length)));
  }
  return prefixes;
}

// Every slice has time, so the trees the stand-in workers answer with are handed over in the task
// they land in, and a tail reads its tree right after it is asked, on any machine.
beforeEach(giveEverySliceTime);

describe("a streaming tail parsed frame after frame", () => {
  it("settles blocks where their lines start, after a byte order mark or a lone carriage return", () => {
    const opensOnMark = "\uFEFF# Title\n\nPara.\n\nAfter.\n";
    const loneCarriageReturns = "a\r\rb\r\rc\r\rd\r";
    for (const [tail, settledBlockEnds] of [
      [opensOnMark, [opensOnMark.indexOf("Para.")]],
      [loneCarriageReturns, [loneCarriageReturns.indexOf("b"), loneCarriageReturns.indexOf("c")]],
    ] as const) {
      const { parser } = tailParser();
      expect(shownAfter(parser, tail, "")?.settledBlockEnds, JSON.stringify(tail)).toStrictEqual(
        settledBlockEnds,
      );
    }
  });

  it("keeps the newest tail's tree when an older ask lands after it", async () => {
    // The definitions change and change back: the ask for the middle ones lands last.
    const { parser, workers } = tailParser();
    const text = "The tail cites[^1] a note";
    const preamble = definitionPreambleOf(new Set(["1"]), []);
    parser.update(text, preamble);
    workers.latest().hold();
    parser.update(text, "");
    parser.update(text, preamble);
    workers.latest().release([0]);
    expect(parser.read()).toStrictEqual({
      status: "parsed",
      root: await parseTree(mendVolatileTail(text), preamble),
      tailSource: text,
      definitionPreamble: preamble,
      settledBlockEnds: [],
    });
  });

  it("parses most frames of prose, open emphasis, an open fence and a task item without a whole parse", () => {
    // The point of the parser: a frame that appends words or code lines costs its append.
    const prose =
      "The daemon holds one control lease per shell, so a second client sees the lease and " +
      "waits for it; retry is bounded by the cap, and the reader keeps their place as it grows.";
    const fence = "```ts\n" + "const value = compute(input, { cap: 4096 });\n".repeat(12);
    const openStrong = `Note: **${prose}`;
    // The task item's paragraph starts after its checkbox, on the emphasis, not on a bracket.
    const taskItem = `- [x] *Done:* ${prose}`;
    // A fence whose opening line ends in a carriage return alone grows the same way.
    const fenceOpenedByReturn = fence.replace("\n", "\r");
    for (const tail of [prose, fence, fenceOpenedByReturn, openStrong, taskItem]) {
      const { parser, workers } = tailParser();
      const frames = streamedPrefixes(tail, 7);
      for (const prefix of frames) {
        parser.update(prefix, "");
      }
      expect(workers.latest().requests.length).toBeLessThan(frames.length / 4);
    }
  });

  it("keeps the tree on screen until the whole parse lands, and drops one a newer frame passed", async () => {
    const { parser, workers } = tailParser();
    const first = shownAfter(parser, "Some words", "");
    workers.latest().hold();
    // A closing star could pair with an earlier one, so this frame needs a whole parse.
    parser.update("Some words *with emphasis", "");
    expect(parser.read()).toStrictEqual(first);

    // One parse in flight at a time: the newest tail waits for it, never a second request.
    parser.update("Some words *with emphasis* done", "");
    expect(workers.latest().requests).toHaveLength(2);
    workers.latest().release([0]);
    expect(parser.read()).toStrictEqual({
      status: "parsed",
      root: await parseTree(mendVolatileTail("Some words *with emphasis* done")),
      tailSource: "Some words *with emphasis* done",
      definitionPreamble: "",
      settledBlockEnds: [],
    });
  });
});

describe("a tail parsed after the parser's idle stop", () => {
  it("keeps the tree on screen while a new worker loads, then shows the tail's parse", async () => {
    vi.useFakeTimers();
    try {
      const { parser, workers } = tailParser();
      const first = shownAfter(parser, "Some words", "");
      vi.advanceTimersByTime(MARKDOWN_WORKER_IDLE_STOP_MS);
      expect(workers.latest().isTerminated).toBe(true);

      // The next worker keeps the text in its queue until it has loaded the parser.
      workers.loadSlowly();
      parser.update("Some words *with emphasis", "");
      expect(parser.read()).toStrictEqual(first);
      expect(workers.started).toHaveLength(2);
      workers.latest().release([0]);
      expect(parser.read()).toStrictEqual({
        status: "parsed",
        root: await parseTree(mendVolatileTail("Some words *with emphasis")),
        tailSource: "Some words *with emphasis",
        definitionPreamble: "",
        settledBlockEnds: [],
      });
    } finally {
      vi.useRealTimers();
    }
  });
});
