// Source text with the daemon's color spans painted over it. Spans paint as classes that
// read theme tokens, so a scheme switch repaints in place; text between spans stays text, so
// nothing moves when the colors arrive.

import "./HighlightedSource.css";
import { useMemo, useRef } from "react";
import {
  HIGHLIGHT_SOURCE_MAX_BYTES,
  HIGHLIGHT_SPAN_CLASSES,
  HIGHLIGHT_SPAN_WIDTH,
  type HighlightLanguage,
} from "@ai-sidekicks/contracts/highlight";

import type { CodeSpanReader } from "./code-span-reader.js";
import { useCodeSpans } from "./hooks/useCodeSpans.js";
import { useSyntaxSelection } from "./hooks/useSyntaxSelection.js";

/** What one colored source is drawn from. */
export interface HighlightedSourceProps {
  readonly source: string;
  readonly isSettled: boolean;
  readonly language: HighlightLanguage | undefined;
  readonly codeSpanReader: CodeSpanReader;
}

/** The source with its color spans painted, or plain until the spans arrive. */
export function HighlightedSource(props: HighlightedSourceProps): React.JSX.Element {
  const code = useRef<HTMLElement>(null);
  const whenUnselected = useSyntaxSelection(code);
  const source = useMemo(() => {
    if (!props.language) return undefined;
    const end = props.isSettled ? props.source.length : props.source.lastIndexOf("\n") + 1;
    if (end === 0) return undefined;
    // An oversized block can still redisplay cached lines. Never hold the rest for a lookup.
    return props.source.slice(0, Math.min(end, HIGHLIGHT_SOURCE_MAX_BYTES));
  }, [props.language, props.source, props.isSettled]);
  const spans = useCodeSpans(source, props.language, props.codeSpanReader, whenUnselected, "fence");
  return (
    <code ref={code}>
      <HighlightedRange text={props.source} spans={spans} start={0} />
    </code>
  );
}

/**
 * The source cut at its spans' edges, each span wrapped in its class.
 *
 * Offsets and lengths count UTF-16 code units, the unit `slice` cuts in, so a character
 * outside the basic plane before a span moves nothing after it.
 */
export function HighlightedRange({
  text,
  spans,
  start,
}: {
  readonly text: string;
  readonly spans: Uint32Array | undefined;
  readonly start: number;
}): React.JSX.Element {
  if (spans === undefined) return <>{text}</>;
  const painted: React.ReactNode[] = [];
  let cursor = 0;
  // A virtualized file draws only its visible lines. A multiline token can start above one.
  let low = 0;
  let high = spans.length / HIGHLIGHT_SPAN_WIDTH;
  while (low < high) {
    const middle = Math.floor((low + high) / 2);
    const index = middle * HIGHLIGHT_SPAN_WIDTH;
    if ((spans[index] ?? 0) + (spans[index + 1] ?? 0) <= start) low = middle + 1;
    else high = middle;
  }
  for (
    let index = low * HIGHLIGHT_SPAN_WIDTH;
    index < spans.length;
    index += HIGHLIGHT_SPAN_WIDTH
  ) {
    const offset = (spans[index] ?? 0) - start;
    if (offset >= text.length) break;
    const end = offset + (spans[index + 1] ?? 0);
    const token = HIGHLIGHT_SPAN_CLASSES[spans[index + 2] ?? 0];
    const spanClass = token === "inlineCode" ? "inline-code" : token;
    if (offset > cursor) painted.push(text.slice(cursor, offset));
    painted.push(
      <span key={index} className={`meridian-code__${String(spanClass)}`}>
        {text.slice(Math.max(0, offset), end)}
      </span>,
    );
    cursor = end;
  }
  if (cursor < text.length) painted.push(text.slice(cursor));
  return <>{painted}</>;
}
