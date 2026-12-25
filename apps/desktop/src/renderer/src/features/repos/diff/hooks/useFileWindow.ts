// Keep the virtualizer's own measurements bounded, even when a file has more rows than
// a browser can represent in one scroll box. Shift the measured band around the visible row.

import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { FilePages } from "../components/StoredFile/pages.js";
import type { ComparedRow, VersionComparison } from "../components/StoredFile/version-reader.js";
import { DIFF_WINDOW_OVERSCAN_ROWS, DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../measures.js";
import { SYNTAX_WINDOW_LINES } from "../syntax.js";
import { useDiffRowHeightPx } from "./useDiffRowHeightPx.js";

/** A working file already read as lines, or one of the stored version's indexed sources. */
export interface FileSource {
  readonly current: readonly string[] | FilePages;
  readonly comparison?: VersionComparison;
  readonly line?: number | undefined;
}

/** Only the rows beside the viewport own decoded text. Scroll and line numbers are absolute. */
export function useFileWindow(
  source: FileSource,
  scroller: React.RefObject<HTMLDivElement | null>,
) {
  const { current, comparison, line } = source;
  const pages = current instanceof FilePages ? current : undefined;
  const total =
    comparison?.rowCount ?? (current instanceof FilePages ? current.rowCount : current.length);
  const requested =
    comparison?.openingRow ??
    (line && line <= (pages?.lineCount ?? total) ? (pages?.rowOf(line) ?? line - 1) : 0);
  const [band, setBand] = useState(() => ({
    base: centered(requested, total),
    measured: new Map<number, number>(),
  }));
  const start = Math.min(band.base, Math.max(0, total - BAND_ROWS));
  const count = Math.min(total, BAND_ROWS);
  const rowKey = useCallback((index: number) => start + index, [start]);
  const clock = useClock();
  const height = useDiffRowHeightPx();
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: count,
    getScrollElement: () => scroller.current,
    clock,
    estimateRowHeightPx: (index) => band.measured.get(start + index) ?? height,
    overscanRows: DIFF_WINDOW_OVERSCAN_ROWS,
    initialViewportHeightPx: DIFF_VIEWPORT_FALLBACK_HEIGHT_PX,
    initialOffsetPx: Math.max(0, requested - start) * height,
    rowKey,
  });
  const landing = useRef<Landing | undefined>(undefined);

  function move(destination: Landing): void {
    const base = centered(destination.row, total);
    if (base === start) {
      if (destination.end) virtualizer.scrollToIndex(count - 1, { align: "end" });
      else revealRow(destination.row - start, "start");
      return;
    }
    // Preserve the visible heights while discarding old measurements. Otherwise the
    // absolute keys in the virtualizer's size cache retain every row ever visited.
    const measured = new Map<number, number>();
    for (const item of virtualizer.getVirtualItems()) {
      const row = start + item.index;
      if (row >= base && row < base + count) measured.set(row, item.size);
    }
    landing.current = destination;
    virtualizer.measure();
    setBand({ base, measured });
  }

  useLayoutEffect(() => {
    if (requested > 0 || start > 0) move({ row: requested, within: 0 });
    // A band shift is a continuation of this visit, never another opening.
  }, [current, comparison, requested, total]);

  useLayoutEffect(() => {
    if (total <= count) return;
    const pending = landing.current;
    if (pending) {
      if (start !== centered(pending.row, total)) return;
      landing.current = undefined;
      if (pending.end) {
        virtualizer.scrollToIndex(count - 1, { align: "end" });
      } else {
        const location = virtualizer.getOffsetForIndex(pending.row - start, "start");
        if (location) virtualizer.scrollToOffset(location[0] + pending.within);
      }
      return;
    }
    // A commanded scroll has already moved the element when a fast read settles before
    // its scroll event. The virtualizer's last notified offset can still be in the old band.
    const offset = scroller.current?.scrollTop;
    if (offset === undefined) return;
    const anchor = virtualizer.getVirtualItemForOffset(offset);
    if (!anchor) return;
    const nearStart = start > 0 && anchor.index < BAND_MARGIN;
    const nearEnd =
      start + count < total &&
      (anchor.index >= count - BAND_MARGIN ||
        (anchor.index > count / 2 && virtualizer.range?.endIndex === count - 1));
    if (!nearStart && !nearEnd) return;
    move({ row: start + anchor.index, within: offset - anchor.start });
  });

  function jump(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (event.defaultPrevented || event.altKey || event.shiftKey || !total) return;
    if (event.key !== "Home" && event.key !== "End") return;
    event.preventDefault();
    const end = event.key === "End";
    move({ row: end ? total - 1 : 0, within: 0, end });
  }

  const items = virtualizer.getVirtualItems();
  const first = start + (items[0]?.index ?? 0);
  const end = start + (items.at(-1)?.index ?? -1) + 1;
  const from = first - (first % READ_ROWS);
  const until = Math.min(total, Math.ceil(end / READ_ROWS) * READ_ROWS);
  const [attempt, setAttempt] = useState(0);
  const indexed = comparison ?? pages;
  const { value: read } = useSubjectRead<Reading, Reading | undefined>(
    indexed ?? current,
    String(attempt),
    (_key, signal) => indexed && readRows(indexed, from, until, signal),
    { unsettled: () => undefined, settled: (result) => result },
    from * (BAND_ROWS + READ_ROWS * 2) + until - from,
  );
  const held = useMemo((): Band | undefined => {
    if (!(current instanceof FilePages)) {
      return {
        first: from,
        rows: current.slice(from, until).map((text, index) => ({
          number: from + index + 1,
          raw: from + index + 1 === total ? text : text + "\n",
          continuation: false,
          continues: false,
          change: "kept",
        })),
      };
    }
    if (!read || read.reply.status !== "served") return undefined;
    if (total > 0 && (end <= read.first || first >= read.end)) return undefined;
    return read.reply.value;
  }, [current, from, until, read, total, first, end]);
  const visible = virtualizer.range;
  // The old band may still cover the overscan. It must not suppress the delayed loading
  // notice when the reader has already scrolled beyond the rows it contains.
  const loading =
    total > 0 &&
    (!held ||
      (visible !== null &&
        (start + visible.startIndex < held.first ||
          start + visible.endIndex >= held.first + held.rows.length)));
  return {
    items,
    loading,
    widestNumber: comparison?.widestNumber ?? pages?.lineCount ?? total,
    start,
    virtualizer,
    height,
    held,
    jump,
    failure:
      read?.first === from && read.end === until && read.reply.status === "refused"
        ? read.reply.refusal
        : undefined,
    retry: () => setAttempt((n) => n + 1),
  };
}

// Two syntax windows put a bound on the scroll box, including a file made entirely
// of wrapped continuations. Only the windows that intersect the viewport are read.
const READ_ROWS = SYNTAX_WINDOW_LINES;
const BAND_ROWS = 2 * READ_ROWS;
const BAND_MARGIN = BAND_ROWS / 4;

interface Landing {
  readonly row: number;
  readonly within: number;
  readonly end?: boolean;
}

interface Reading {
  readonly first: number;
  readonly end: number;
  readonly reply: DaemonReply<Band>;
}

interface Band {
  readonly first: number;
  readonly rows: readonly ComparedRow[];
}

function centered(row: number, total: number): number {
  return Math.max(0, Math.min(row - BAND_ROWS / 2, total - BAND_ROWS));
}

async function readRows(
  source: FilePages | VersionComparison,
  first: number,
  end: number,
  signal: AbortSignal,
): Promise<Reading> {
  try {
    const rows =
      source instanceof FilePages
        ? (await source.rows(first, end, signal)).map((row) => ({
            ...row,
            change: "kept" as const,
          }))
        : await source.rows(first, end, signal);
    return { first, end, reply: { status: "served", value: { first, rows } } };
  } catch (error) {
    return {
      first,
      end,
      reply: { status: "refused", refusal: coerceToRefusal(error, "artifacts") },
    };
  }
}
