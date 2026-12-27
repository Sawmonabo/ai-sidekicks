import { useState } from "react";

import type { MarkdownRenderContext } from "#renderer/components/Markdown/MarkdownNodes.js";
import type { PublishedText } from "#renderer/lib/text/published.js";
import {
  RevealTextRope,
  type WordArrival,
  type WordArrivals,
} from "#renderer/features/transcript/reveal/text-rope.js";
import {
  blockSourceStartOf,
  type MarkdownBodyBlocksSnapshot,
} from "../../markdown/body-blocks/snapshot.js";
import type { MarkdownRenderContexts } from "./useMarkdownRenderContexts.js";

/**
 * Retain the live lane's offsets alone across the last publication, when the stored reply
 * replaces the rope. A replaced body and a reader coming back to a finished one start settled.
 * Blocks outside the arriving suffix retain their memoized rendering context.
 */
export function useArrivingProse(
  blocks: MarkdownBodyBlocksSnapshot,
  text: PublishedText,
  isComplete: boolean,
  contexts: MarkdownRenderContexts,
): (index: number) => MarkdownRenderContext {
  const live: WordArrivals | undefined = text instanceof RevealTextRope ? text.arrivals : undefined;
  const [last, setLast] = useState({ records: blocks.records, arrivals: live });
  const arrivals =
    live ?? (isComplete && last.records === blocks.records ? last.arrivals : undefined);
  if (last.arrivals !== arrivals || last.records !== blocks.records) {
    setLast({ records: blocks.records, arrivals });
  }
  const active = arrivals?.active() ?? [];
  const first = active[0];
  const newest = active.at(-1);
  return (index) => {
    const settled = index < blocks.settledCount;
    const context = settled ? contexts.settled : contexts.volatile;
    if (!first || !newest) return context;
    const start = blockSourceStartOf(blocks, text.length, index);
    const end = settled ? blocks.records.endOf(index) : start + blocks.volatileTail.length;
    if (newest.end <= start || first.start >= end) return context;
    const base = start - blocks.readDefinitionPreamble(index).length;
    return {
      ...context,
      renderArrival: (value, offset) => arrivingText(value, base + offset, active),
    };
  };
}

/** Only wrap newly released text. Leave the paragraph, links and surrounding runs in place. */
function arrivingText(
  text: string,
  start: number,
  active: readonly WordArrival[],
): React.ReactNode {
  const parts: React.ReactNode[] = [];
  let cursor = 0;
  for (const arrival of active) {
    if (arrival.end <= start) continue;
    if (arrival.start >= start + text.length) break;
    const from = Math.max(0, arrival.start - start);
    if (from > cursor) parts.push(text.slice(cursor, from));
    cursor = Math.min(text.length, arrival.end - start);
    parts.push(
      <span key={arrival.start} className="meridian-markdown__arriving">
        {text.slice(from, cursor)}
      </span>,
    );
  }
  if (!parts.length) return text;
  if (cursor < text.length) parts.push(text.slice(cursor));
  return parts;
}
