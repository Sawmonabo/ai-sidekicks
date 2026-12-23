import "./FileLines.css";

import { useLayoutEffect, useMemo, useRef } from "react";
import {
  HIGHLIGHT_SOURCE_MAX_BYTES,
  type HighlightLanguage,
} from "@ai-sidekicks/contracts/highlight";
import { jsonUtf8ByteLength } from "@ai-sidekicks/contracts/jsonrpc/byte-length";
import { HighlightedRange } from "#renderer/components/Markdown/highlight/HighlightedSource.js";
import { useCodeSpans } from "#renderer/components/Markdown/highlight/hooks/useCodeSpans.js";
import { resolveHighlightableLanguage } from "#renderer/components/Markdown/highlight/languages.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useDiffRowHeightPx } from "../../hooks/useDiffRowHeightPx.js";
import { DIFF_WINDOW_OVERSCAN_ROWS, DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../../measures.js";
import type { LineComparison } from "./comparison.js";

/** A window over one whole file, or its comparison with the previous saved version. */
export function FileLines({ current, comparison, name, line }: FileLinesProps): React.JSX.Element {
  const lines = useMemo(
    () => (typeof current === "string" ? splitLines(current) : current),
    [current],
  );
  const language = resolveHighlightableLanguage(name?.match(/\.([^./\\]+)$/u)?.[1]);
  const color = useMemo(() => {
    if (!language || comparison || lines.length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
    const starts = new Uint32Array(lines.length);
    let length = 0;
    for (const [index, text] of lines.entries()) {
      starts[index] = length;
      length += text.length + 1;
      if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
    }
    const source = lines.join("\n");
    if (!source || jsonUtf8ByteLength(source) > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
    return { source, starts, language };
  }, [lines, language, comparison]);
  return color ? (
    <ColoredLines lines={lines} line={line} {...color} />
  ) : (
    <LineWindow lines={lines} line={line} comparison={comparison} />
  );
}

interface FileLinesProps {
  readonly current: string | readonly string[];
  readonly comparison?: LineComparison & { readonly previous: string };
  readonly name?: string | undefined;
  readonly line?: number | undefined;
}

function splitLines(text: string): string[] {
  const lines = text.split(/\r?\n/u);
  if (lines.at(-1) === "") lines.pop();
  return lines;
}

interface LineWindowProps {
  readonly lines: readonly string[];
  readonly line: number | undefined;
  readonly comparison?: FileLinesProps["comparison"];
  readonly starts?: Uint32Array;
  readonly spans?: Uint32Array | undefined;
}

function ColoredLines({
  source,
  language,
  ...view
}: LineWindowProps & {
  readonly source: string;
  readonly language: HighlightLanguage;
}): React.JSX.Element {
  const reader = useCodeSpanReader();
  const spans = useCodeSpans(source, language, reader);
  return <LineWindow {...view} spans={spans} />;
}

function LineWindow({
  lines,
  line,
  comparison,
  starts,
  spans,
}: LineWindowProps): React.JSX.Element {
  const scroller = useRef<HTMLDivElement>(null);
  const clock = useClock();
  const height = useDiffRowHeightPx();
  const previous = useMemo(() => comparison && splitLines(comparison.previous), [comparison]);
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: comparison?.lines.length ?? lines.length,
    getScrollElement: () => scroller.current,
    clock,
    estimateRowHeightPx: () => height,
    overscanRows: DIFF_WINDOW_OVERSCAN_ROWS,
    initialViewportHeightPx: DIFF_VIEWPORT_FALLBACK_HEIGHT_PX,
  });
  useLayoutEffect(() => {
    if (line && !comparison && line <= lines.length) revealRow(line - 1, "start");
  }, [line, comparison, revealRow, lines]);
  return (
    <div
      ref={scroller}
      className="meridian-stored-file__body"
      tabIndex={0}
      role="group"
      aria-label="File contents"
    >
      <div style={{ blockSize: virtualizer.getTotalSize(), position: "relative" }}>
        {virtualizer.getVirtualItems().map((row) => {
          const index = comparison?.lines[row.index] ?? row.index;
          const change = comparison?.changes[row.index] ?? 0;
          return (
            <div
              className="meridian-stored-file__line"
              key={row.key}
              ref={virtualizer.measureElement}
              data-index={row.index}
              data-change={change}
              aria-current={line === index + 1 && change >= 0}
              style={{ transform: `translateY(${row.start}px)` }}
            >
              <span aria-hidden="true">{formatCount(index + 1)}</span>
              <code>
                {change < 0 ? (
                  previous?.[index]
                ) : (
                  <HighlightedRange
                    text={lines[index] ?? ""}
                    spans={spans}
                    start={starts?.[index] ?? 0}
                  />
                )}
              </code>
            </div>
          );
        })}
      </div>
    </div>
  );
}
