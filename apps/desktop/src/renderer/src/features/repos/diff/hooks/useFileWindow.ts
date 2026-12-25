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

/** Both working and saved files provide indexed rows. */
export interface FileSource {
  readonly current: FilePages;
  readonly comparison?: VersionComparison;
  readonly line?: number | undefined;
  readonly reload?: () => void;
  /** Each successful refresh can recover a failed viewport, even with unchanged bytes. */
  readonly refreshed?: object;
}

/** Only the rows beside the viewport own decoded text. Scroll and line numbers are absolute. */
export function useFileWindow(
  source: FileSource,
  scroller: React.RefObject<HTMLDivElement | null>,
) {
  const { current, comparison, line } = source;
  const indexed = comparison ?? current;
  const total = indexed.rowCount;
  const requested =
    comparison?.openingRow ?? (line && line <= current.lineCount ? current.rowOf(line) : 0);
  const [band, setBand] = useState(() => ({
    current,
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
  // After a band shift even a previously measured height starts as an estimate.
  // Compensate rows wholly above the fold. The reader keeps their offset inside
  // the top line, clamped to its new height once the replacement text is drawn.
  virtualizer.shouldAdjustScrollPositionOnItemSizeChange = (item, _delta, instance) =>
    item.end <= (instance.scrollElement?.scrollTop ?? instance.scrollOffset ?? 0);
  const landing = useRef<Landing | undefined>(undefined);
  const remeasure = useRef<(Landing & { offset: number }) | undefined>(undefined);
  const position = useRef<Position | undefined>(undefined);

  function remember(): void {
    if (!source.reload || landing.current) return;
    const offset = scroller.current?.scrollTop;
    if (offset === undefined) return;
    const first = virtualizer.getVirtualItemForOffset(offset);
    if (!first) return;
    position.current = {
      file: current,
      row: start + first.index,
      within: Math.max(0, offset - first.start),
      size: first.size,
    };
  }

  function move(destination: Landing, restoredSize?: number): void {
    remeasure.current = undefined;
    const base = centered(destination.row, total);
    if (base === start) {
      if (restoredSize !== undefined) {
        // Mounted rows whose height stays unchanged keep their measurements. Only
        // an actual resize will notify the observer again.
        landing.current = destination;
        setBand((previous) => ({ ...previous, current, base }));
      } else if (destination.end) {
        virtualizer.scrollToIndex(count - 1, { align: "end" });
      } else {
        revealRow(destination.row - start, "start");
      }
      return;
    }
    // Preserve the visible heights while discarding old measurements. Otherwise the
    // absolute keys in the virtualizer's size cache retain every row ever visited.
    const measured = new Map<number, number>();
    for (const item of virtualizer.getVirtualItems()) {
      const row = start + item.index;
      if (row >= base && row < base + count) measured.set(row, item.size);
    }
    // Reserve the top row's old height before remeasuring an offscreen replacement.
    if (restoredSize !== undefined && !measured.has(destination.row)) {
      measured.set(destination.row, restoredSize);
    }
    landing.current = destination;
    virtualizer.measure();
    setBand({ current, base, measured });
  }

  useLayoutEffect(() => {
    const before = position.current;
    if (source.reload && before && before.file !== current) {
      const row = current.correspondingRow(before.file, before.row);
      position.current = undefined;
      move({ row, within: before.within, restoring: true }, before.size);
    } else if (requested > 0 || start > 0) {
      move({ row: requested, within: 0 });
    }
    // A band shift is a continuation of this visit, never another opening.
  }, [current, comparison, requested, total]);

  useLayoutEffect(() => {
    const pending = landing.current;
    if (pending) {
      if (band.current !== current || start !== centered(pending.row, total)) return;
      landing.current = undefined;
      if (!total) return;
      if (pending.end) {
        virtualizer.scrollToIndex(count - 1, { align: "end" });
      } else {
        const location = virtualizer.getOffsetForIndex(pending.row - start, "start");
        if (location) {
          virtualizer.scrollToOffset(location[0] + pending.within);
          if (pending.restoring && pending.within > 0 && scroller.current) {
            remeasure.current = { ...pending, offset: scroller.current.scrollTop };
          }
        }
      }
      remember();
      return;
    }
    remember();
    if (total <= count) return;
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
  const revision = useMemo(
    () => ({ indexed, from, until, refreshed: source.refreshed }),
    [indexed, from, until, source.refreshed],
  );
  const { value: read } = useSubjectRead<Reading, Reading | undefined>(
    source.reload ? scroller : indexed,
    String(attempt),
    (_key, signal): Promise<Reading> | undefined => {
      if (
        read?.source === indexed &&
        read.first === from &&
        read.end === until &&
        read.reply.status === "served"
      ) {
        return undefined;
      }
      return readRows(indexed, from, until, signal);
    },
    { unsettled: () => undefined, settled: (result) => result },
    revision,
  );
  const held =
    read?.reply.status === "served" && (total === 0 || (end > read.first && first < read.end))
      ? read.reply.value
      : undefined;
  useLayoutEffect(() => {
    const pending = remeasure.current;
    if (!pending) return;
    if (scroller.current?.scrollTop !== pending.offset) {
      remeasure.current = undefined;
      return;
    }
    if (!held || read?.source !== current) return;
    const element = virtualizer.elementsCache.get(pending.row);
    if (!element?.isConnected) return;
    // The old line can still be drawn until the new page lands. Clamp once against
    // the replacement's actual height before the resize observer runs.
    remeasure.current = undefined;
    const size = element.getBoundingClientRect().height;
    if (size <= 0 || pending.within < size) return;
    const location = virtualizer.getOffsetForIndex(pending.row - start, "start");
    if (location) virtualizer.scrollToOffset(location[0] + Math.max(0, size - height));
    remember();
  });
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
    widestNumber: comparison?.widestNumber ?? current.lineCount,
    start,
    virtualizer,
    height,
    held,
    jump,
    remember,
    failure:
      read?.source === indexed &&
      read.first === from &&
      read.end === until &&
      read.reply.status === "refused"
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
  readonly restoring?: boolean;
}

interface Position extends Landing {
  readonly file: FilePages;
  readonly size: number;
}

interface Reading {
  readonly source: FilePages | VersionComparison;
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
    return { source, first, end, reply: { status: "served", value: { first, rows } } };
  } catch (error) {
    return {
      source,
      first,
      end,
      reply: { status: "refused", refusal: coerceToRefusal(error, "artifacts") },
    };
  }
}
