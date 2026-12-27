// The span cache is shared by every block, so each case draws a source of its own.

import { render, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { bridgeAnswering, type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { CodeBlock, type CodeBlockProps } from "./CodeBlock.js";

/** A code block colored by the window's own reader, as the transcript mounts one. */
function WindowCodeBlock(
  props: Omit<CodeBlockProps, "codeSpanReader" | "renderCopy">,
): React.JSX.Element {
  return <CodeBlock {...props} codeSpanReader={useCodeSpanReader()} renderCopy={undefined} />;
}

function answeringSpans(spans: readonly number[]): ReturnType<typeof bridgeAnswering> {
  return bridgeAnswering(async (call, passThrough) =>
    call.method === "highlight.read" ? { spans } : passThrough(),
  );
}

function highlightReads(calls: readonly RecordedDaemonCall[]): readonly RecordedDaemonCall[] {
  return calls.filter((call) => call.method === "highlight.read");
}

function paintedSpans(container: HTMLElement): readonly (readonly [string, string])[] {
  return [...container.querySelectorAll("code span")].map((span) => [
    span.className,
    span.textContent ?? "",
  ]);
}

describe("a settled code block", () => {
  it("cuts the source in UTF-16 code units, as the daemon counts them", async () => {
    // The face takes two code units; a cut by characters would paint `a';` as the string.
    const source = "x = '😀'; y = 'a';";
    const { bridge } = answeringSpans([4, 4, 2, 14, 3, 2]);
    const { container } = render(<WindowCodeBlock source={source} infoString="js" isSettled />, {
      wrapper: bridgeWrapper(bridge),
    });
    await waitFor(() => {
      expect(paintedSpans(container)).toStrictEqual([
        ["meridian-code__string", "'😀'"],
        ["meridian-code__string", "'a'"],
      ]);
    });
    expect(container.textContent).toBe(source);
  });
});

describe("a block that asks nothing", () => {
  it("a streaming block with only an unfinished line asks for no colors", async () => {
    // Its text changes every frame, and the colors of an unfinished line would ripple
    // as the grammar's reading of it changed under the reader.
    const { bridge, calls } = answeringSpans([0, 5, 0]);
    const { container } = render(
      <WindowCodeBlock source="const streaming = 4;" infoString="ts" isSettled={false} />,
      { wrapper: bridgeWrapper(bridge) },
    );
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(highlightReads(calls)).toStrictEqual([]);
    expect(container.textContent).toBe("const streaming = 4;");
  });
});
