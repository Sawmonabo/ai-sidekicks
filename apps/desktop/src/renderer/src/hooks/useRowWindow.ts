// A scrolled list's window: which rows a scroll position needs, at what offset, under what total
// height. Only the rows in view, plus the overscan, are drawn; every caller places its own rows.
// The window never writes its box's offset itself: each write goes through the scroll chokepoint,
// named for the opening, the reveal or the measurement compensation that made it.

import { useCallback, useImperativeHandle, useLayoutEffect, useMemo, useRef } from "react";
import { useVirtualizer, type Virtualizer } from "@tanstack/react-virtual";

import { useStopObservingRemovedItems } from "./useStopObservingRemovedItems.js";
import { type Clock } from "#renderer/lib/clock.js";
import { ScrollController } from "#renderer/lib/scroll/chokepoint.js";
import { type ScrollCaller } from "#renderer/lib/scroll/callers.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";

/** One list's window over its rows, and the one way a caller scrolls it to a row. */
export interface RowWindow {
  /** The library's window, scrolled by a `<div>` and measuring whatever element each row draws. */
  readonly virtualizer: Virtualizer<HTMLDivElement, HTMLElement>;
  /** Scroll the least distance that brings a row into view, as a row reveal. */
  readonly revealRow: (rowIndex: number, align?: "start" | "auto") => void;
}

/** What one list's window is built over. */
export interface RowWindowOptions {
  readonly rowCount: number;
  readonly getScrollElement: () => HTMLDivElement | null;
  /** The window's clock, from `useBridgeClock()`; the box's scroll controller runs on it. */
  readonly clock: Clock;
  /** A row's height before it is measured, in CSS pixels. */
  readonly estimateRowHeightPx: (rowIndex: number) => number;
  /** Rows drawn past each edge, so a quick flick or arrow press does not meet an undrawn band. */
  readonly overscanRows: number;
  /** Keep rows that own a live interaction mounted beyond the overscan. */
  readonly rangeExtractor?: Virtualizer<HTMLDivElement, HTMLElement>["options"]["rangeExtractor"];
  /**
   * The viewport height the window is computed against before layout runs, in CSS pixels; the
   * observed size replaces it on the next tick. Absent, it is zero until the list is measured.
   */
  readonly initialViewportHeightPx?: number;
  /**
   * Where the window opens, in CSS pixels, before anything has scrolled. Without it a list whose
   * selection is far down opens at the top; absent opens at the top.
   */
  readonly initialOffsetPx?: number;
  /**
   * A key that stays with its row when rows before it are added or removed, so a measured height
   * stays with its row; the row's index when absent.
   */
  readonly rowKey?: (rowIndex: number) => number | string;
  /** Keep the first visible key in place while a sliding window shifts its two edges. */
  readonly preserveVisibleRow?: boolean;
  /** Receives the window, for a caller outside the list that scrolls it to a row. */
  readonly rowWindowRef?: React.Ref<RowWindow | null>;
}

/** Builds one list's window over its box, and hands it to `rowWindowRef` where one is given. */
export function useRowWindow(options: RowWindowOptions): RowWindow {
  const { clock, getScrollElement, initialViewportHeightPx, initialOffsetPx } = options;
  const controllerRef = useRef<ScrollController | undefined>(undefined);
  const attachedContainerRef = useRef<HTMLDivElement | undefined>(undefined);
  // Whom the library's next write is made for, while the window takes a box.
  const writeCallerRef = useRef<ScrollCaller | undefined>(undefined);

  // Layout effects, so the box is held before the library's own layout effect writes to it.
  useLayoutEffect(() => {
    const controller = new ScrollController({ clock });
    controllerRef.current = controller;
    return () => {
      controllerRef.current = undefined;
      attachedContainerRef.current = undefined;
      controller.dispose();
    };
  }, [clock]);
  // Every commit, because the box can appear after mount: an empty diff draws no scroller.
  useLayoutEffect(() => {
    const controller = controllerRef.current;
    const scrollContainer = getScrollElement() ?? undefined;
    if (controller === undefined || scrollContainer === attachedContainerRef.current) {
      return;
    }
    attachedContainerRef.current = scrollContainer;
    if (scrollContainer === undefined) {
      controller.detach();
      return;
    }
    controller.attach(scrollContainer);
    // The library puts a box it takes at the offset it holds, the opening one before any scroll.
    writeCallerRef.current = "window-opening";
  });

  const scrollToFn = useCallback(
    (
      offset: number,
      writeOptions: { adjustments?: number | undefined; behavior?: ScrollBehavior | undefined },
    ) => {
      // The library names a write's behavior, with no adjustment, only on a write it was told to
      // make: `scrollToIndex` and each frame that re-aims it while rows above the target measure.
      // Only `revealRow` tells it to here, so such a write is the reveal's to its end; any other
      // write outside an opening is the library compensating for a row measured above the fold.
      const isCommanded =
        writeOptions.behavior !== undefined && writeOptions.adjustments === undefined;
      // Rows attach and measure before this hook's layout effects run, so a first-commit write
      // can arrive with no controller, when the library holds no box either.
      controllerRef.current?.glideTo(
        writeCallerRef.current ?? (isCommanded ? "row-reveal" : "measurement-compensation"),
        offset + (writeOptions.adjustments ?? 0),
      );
    },
    [],
  );
  const virtualizer = useVirtualizer<HTMLDivElement, HTMLElement>({
    count: options.rowCount,
    getScrollElement,
    estimateSize: options.estimateRowHeightPx,
    ...(options.rowKey === undefined ? {} : { getItemKey: options.rowKey }),
    anchorTo: options.preserveVisibleRow ? "end" : "start",
    overscan: options.overscanRows,
    ...(options.rangeExtractor === undefined ? {} : { rangeExtractor: options.rangeExtractor }),
    indexAttribute: WINDOWED_ROW_INDEX_ATTRIBUTE,
    // React 19 warns when a virtualizer flushes synchronously from a lifecycle method, and no
    // scroll tick here must land in the same commit as its event.
    useFlushSync: false,
    scrollToFn,
    ...(initialViewportHeightPx === undefined
      ? {}
      : { initialRect: { width: 0, height: initialViewportHeightPx } }),
    ...(initialOffsetPx === undefined ? {} : { initialOffset: initialOffsetPx }),
  });
  // After the library's layout effect: an opening write it made has landed by now.
  useLayoutEffect(() => {
    writeCallerRef.current = undefined;
  });
  useStopObservingRemovedItems(virtualizer);

  const revealRow = useCallback(
    (rowIndex: number, align: "start" | "auto" = "auto") => {
      virtualizer.scrollToIndex(rowIndex, { align });
    },
    [virtualizer],
  );
  const rowWindow = useMemo(() => ({ virtualizer, revealRow }), [virtualizer, revealRow]);
  useImperativeHandle(options.rowWindowRef, () => rowWindow, [rowWindow]);
  return rowWindow;
}
