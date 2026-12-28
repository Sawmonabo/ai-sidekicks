import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { useRowWindow, type RowWindow } from "#renderer/hooks/useRowWindow.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { DIFF_WINDOW_OVERSCAN_ROWS, DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../measures.js";
import { SYNTAX_WINDOW_LINES } from "../syntax.js";
import { useDiffRowHeightPx } from "./useDiffRowHeightPx.js";

// Keep both the virtualizer's measurements and the browser's scroll box
// bounded, even when every line wraps or the source has millions of rows.
const BAND_ROWS = 2 * SYNTAX_WINDOW_LINES;
const BAND_MARGIN = BAND_ROWS / 4;

/** A sliding band shared by files and diffs. The owner asks for absolute
 * positions and calls advance in layout after applying any explicit move.
 * Only the virtualizer and measured DOM attributes use local offsets. */
export function useRowBand(
  current: object,
  total: number,
  requested: number,
  scroller: React.RefObject<HTMLDivElement | null>,
  identify?: (row: number) => number | string,
  fixedHeight?: number,
): {
  readonly virtualizer: RowWindow["virtualizer"];
  readonly start: number;
  readonly height: number;
  readonly move: (destination: Landing, restoredSize?: number) => void;
  readonly moving: () => boolean;
  readonly advance: (remember: () => void) => void;
  readonly jump: (event: React.KeyboardEvent<HTMLDivElement>) => void;
  readonly remeasure: React.RefObject<(Landing & { offset: number }) | undefined>;
} {
  const [band, setBand] = useState<Band>(() => ({ base: centered(requested, total) }));
  const start = Math.min(band.base, Math.max(0, total - BAND_ROWS));
  const count = Math.min(total, BAND_ROWS);
  const rowKey = useCallback(
    (index: number) => identify?.(start + index) ?? start + index,
    [start, identify],
  );
  const clock = useClock();
  const measured = useDiffRowHeightPx();
  const height = fixedHeight ?? measured;
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: count,
    getScrollElement: () => scroller.current,
    clock,
    estimateRowHeightPx: (index) =>
      band.restored && band.restored.key === rowKey(index) ? band.restored.size : height,
    preserveVisibleRow: band.shifting === true,
    overscanRows: DIFF_WINDOW_OVERSCAN_ROWS,
    initialViewportHeightPx: DIFF_VIEWPORT_FALLBACK_HEIGHT_PX,
    initialOffsetPx: Math.max(0, requested - start) * height,
    rowKey,
  });
  useLayoutEffect(() => {
    // TanStack reuses measured keys across layout changes but keeps retired ones too.
    // Drop only keys outside the new band, including on a reload at the same offset.
    const sizes = virtualizer.itemSizeCache;
    if (!sizes.size) return;
    const live = new Set<ReturnType<typeof virtualizer.options.getItemKey>>();
    for (let index = 0; index < count; index++) live.add(rowKey(index));
    for (const key of sizes.keys()) {
      if (!live.has(key)) sizes.delete(key);
    }
  }, [virtualizer, count, rowKey]);
  // Compensate rows wholly above the fold. The reader keeps their offset inside the top line.
  virtualizer.shouldAdjustScrollPositionOnItemSizeChange = (item, _delta, instance) =>
    item.end <= (instance.scrollElement?.scrollTop ?? instance.scrollOffset ?? 0);
  const landing = useRef<(Landing & { owner: object; band: Band }) | undefined>(undefined);
  const remeasure = useRef<(Landing & { offset: number }) | undefined>(undefined);
  const moving = useCallback(() => landing.current?.owner === current, [current]);
  const move = useCallback(
    (destination: Landing, restoredSize?: number): void => {
      remeasure.current = undefined;
      landing.current = undefined;
      const base = centered(destination.row, total);
      if (base === start && restoredSize === undefined) {
        if (destination.end) {
          virtualizer.scrollToIndex(count - 1, { align: "end" });
        } else {
          revealRow(destination.row - start, "start");
        }
        return;
      }
      const next: Band = {
        base,
        ...(restoredSize !== undefined && {
          restored: { key: identify?.(destination.row) ?? destination.row, size: restoredSize },
        }),
      };
      landing.current = { ...destination, owner: current, band: next };
      setBand(next);
    },
    [start, current, count, total, virtualizer, revealRow, identify],
  );

  function advance(remember: () => void): void {
    if (landing.current?.owner !== current) landing.current = undefined;
    const pending = landing.current;
    if (pending) {
      if (pending.band !== band) return;
      landing.current = undefined;
      if (!total) return;
      if (pending.end) {
        virtualizer.scrollToIndex(count - 1, { align: "end" });
      } else {
        const location = virtualizer.getOffsetForIndex(pending.row - start, "start");
        if (location) {
          virtualizer.scrollToOffset(location[0] + pending.within);
          if (pending.restoring && pending.within > 0 && scroller.current) {
            remeasure.current = {
              row: pending.row,
              within: pending.within,
              offset: scroller.current.scrollTop,
            };
          }
        }
      }
      remember();
      return;
    }
    remember();
    if (band.shifting) {
      setBand({ ...band, shifting: false });
      return;
    }
    if (total <= count) return;
    // A commanded scroll can land before its scroll event. Wait until the keyed
    // anchor and the box agree before asking TanStack to move both together.
    const offset = scroller.current?.scrollTop;
    if (offset === undefined || Math.abs(offset - (virtualizer.scrollOffset ?? 0)) > 1) return;
    const anchor = virtualizer.getVirtualItemForOffset(offset);
    if (!anchor) return;
    const nearStart = start > 0 && anchor.index < BAND_MARGIN;
    const nearEnd =
      start + count < total &&
      (anchor.index >= count - BAND_MARGIN ||
        (anchor.index > count / 2 && virtualizer.range?.endIndex === count - 1));
    if (!nearStart && !nearEnd) return;
    virtualizer.cancelScroll();
    setBand({ ...band, base: centered(start + anchor.index, total), shifting: true });
  }

  function jump(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (event.defaultPrevented || event.altKey || event.shiftKey || !total) return;
    if (event.key !== "Home" && event.key !== "End") return;
    event.preventDefault();
    const end = event.key === "End";
    move({ row: end ? total - 1 : 0, within: 0, end });
  }
  return { virtualizer, start, height, move, moving, advance, jump, remeasure };
}

interface Landing {
  readonly row: number;
  readonly within: number;
  readonly end?: boolean;
  readonly restoring?: boolean;
}

interface Band {
  readonly base: number;
  readonly shifting?: boolean;
  readonly restored?: { readonly key: number | string; readonly size: number };
}

function centered(row: number, total: number): number {
  return Math.max(0, Math.min(row - BAND_ROWS / 2, total - BAND_ROWS));
}
