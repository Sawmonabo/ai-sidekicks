import "./FileLines.css";

import { useCallback, useLayoutEffect, useMemo, useRef } from "react";
import { HighlightedRange } from "#renderer/components/Markdown/highlight/HighlightedSource.js";
import { useCodeSpans } from "#renderer/components/Markdown/highlight/hooks/useCodeSpans.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useDiffRowHeightPx } from "../../hooks/useDiffRowHeightPx.js";
import { DIFF_WINDOW_OVERSCAN_ROWS, DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../../measures.js";
import { DIFF_LINE_KIND_LABELS } from "../../rows/row-text.js";
import { fileLanguage, SyntaxSelection, syntaxSource } from "../../syntax.js";
import type { LineComparison } from "./comparison.js";

/** A removed line indexes the previous text, whose language can differ after a rename. */
export interface FileComparison extends LineComparison {
  readonly previous: string;
  readonly previousName: string | undefined;
}

/** A window over one whole file, or its comparison with the previous saved version. */
export function FileLines({ current, comparison, name, line }: FileLinesProps): React.JSX.Element {
  const lines = useMemo(
    () => (typeof current === "string" ? splitLines(current) : current),
    [current],
  );
  const reader = useCodeSpanReader();
  const scroller = useRef<HTMLDivElement>(null);
  const selection = useMemo(() => new SyntaxSelection(), []);
  const whenUnselected = useCallback(
    (paint: () => void) => selection.whenFree(scroller.current, paint),
    [selection],
  );
  const language = fileLanguage(name);
  const currentInput = useMemo(() => language && syntaxSource(lines), [language, lines]);
  const currentSpans = useCodeSpans(currentInput?.source, language, reader, whenUnselected);
  const previous = useMemo(() => comparison && splitLines(comparison.previous), [comparison]);
  const previousLanguage = fileLanguage(comparison?.previousName);
  const previousInput = useMemo(
    () => previousLanguage && previous && syntaxSource(previous),
    [previousLanguage, previous],
  );
  const previousSpans = useCodeSpans(
    previousInput?.source,
    previousLanguage,
    reader,
    whenUnselected,
  );

  const clock = useClock();
  const height = useDiffRowHeightPx();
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
          const kind = change < 0 ? "delete" : change > 0 ? "insert" : "context";
          const source = change < 0 ? previousInput : currentInput;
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
              <span>
                {comparison && (
                  <span className="meridian-visually-hidden">{DIFF_LINE_KIND_LABELS[kind]}</span>
                )}
                <span aria-hidden="true">{formatCount(index + 1)}</span>
              </span>
              <code>
                <HighlightedRange
                  text={(change < 0 ? previous?.[index] : lines[index]) ?? ""}
                  spans={change < 0 ? previousSpans : currentSpans}
                  start={source?.starts[index] ?? 0}
                />
              </code>
            </div>
          );
        })}
      </div>
    </div>
  );
}

interface FileLinesProps {
  readonly current: string | readonly string[];
  readonly comparison?: FileComparison;
  readonly name?: string | undefined;
  readonly line?: number | undefined;
}

function splitLines(text: string): string[] {
  const lines = text.split(/\r?\n/u);
  if (lines.at(-1) === "") lines.pop();
  return lines;
}
