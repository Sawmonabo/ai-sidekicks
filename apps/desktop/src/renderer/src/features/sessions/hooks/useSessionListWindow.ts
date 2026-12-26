import { defaultRangeExtractor, type Range } from "@tanstack/react-virtual";
import { useCallback, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { movedRowIndex, WINDOWED_ROW_MOVE_BY_KEY } from "#renderer/hooks/useWindowedRovingIndex.js";
import { watchElementsResize } from "#renderer/lib/element-resize.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import {
  focusTargetWithin,
  rowElementAt,
  WINDOWED_ROW_INDEX_ATTRIBUTE,
} from "#renderer/lib/windowed-row-markers.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { scaleStep, SPACE_SCALE_REM, TOUCH_TARGET_REM } from "#renderer/styles/palette.js";
import {
  sessionListOrder,
  sessionRowKey,
  type SessionListItem,
  type SessionListOrder,
  type SessionListReading,
} from "../rows/session-list-order.js";
import { useSessionActions } from "./useSessionActions.js";
import { settleSessionRow, useSessionListMotion } from "./useSessionListMotion.js";
import { OpenSessionListContext } from "./useSessionNavigation.js";

const WINDOW_AT_SESSIONS = 200;
const OVERSCAN_ROWS = 6;

/**
 * Keep one keyboard cursor across sections. A pending move names a stable key, so scrolling
 * or receiving new directory rows cannot turn a press into a press on another session.
 */
export function useSessionListWindow({
  groups,
  reading,
  search,
  query,
  clearFilter,
  isOpen,
  cancelOpen,
  ready,
}: {
  readonly groups: Parameters<typeof sessionListOrder>[0];
  readonly reading: SessionListReading;
  readonly search: React.RefObject<HTMLInputElement | null>;
  readonly query: string;
  readonly clearFilter: () => void;
  readonly isOpen: boolean;
  readonly cancelOpen: () => void;
  readonly ready: boolean;
}): SessionListWindow {
  const container = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const scroll = useDrawOverlayScrollbar(container);
  const commands = useContext(OpenSessionListContext);
  const { dragging, isDirectoryCurrent, frameStore } = useSessionActions();
  const canAct = isDirectoryCurrent();
  const [focused, setFocused] = useState<string>();
  const [drag, setDrag] = useState<string>();
  const [menu, holdMenu] = useState<string>();
  const [claim, setClaim] = useState<Claim>();
  const rootPx = useRootFontSizePx();
  const coarse = useContext(CoarsePointerContext);
  const estimate = rootPx * (coarse ? TOUCH_TARGET_REM : scaleStep(SPACE_SCALE_REM, "space-6"));
  const [height, setHeight] = useState(0);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set());
  const capacity = Math.max(1, Math.floor(height / estimate));
  const filtering = query.trim().length > 0;
  const order = useMemo(
    () =>
      sessionListOrder(
        groups,
        canAct,
        reading,
        filtering
          ? undefined
          : {
              capacity,
              expanded,
              held: [focused, drag, menu],
            },
      ),
    [groups, canAct, reading, filtering, capacity, expanded, focused, drag, menu],
  );
  const { items, actions, numbered, indexes, editingIndex } = order;
  const first = actions[0] === undefined ? undefined : items[actions[0]];
  const firstResult =
    first?.kind === "clone" ? first.key : numbered[0] && sessionRowKey(numbered[0].sessionId);
  const windowed = order.sessionCount >= WINDOW_AT_SESSIONS;
  const rowKey = useCallback((index: number) => items[index]!.key, [items]);
  const rangeExtractor = useCallback(
    (range: Range) => {
      // The picker owns a window shortcut even at the foot of the list. Keep the exact
      // elements that own focus, native drag capture, inline edits and open popups too.
      const drawn = new Set(defaultRangeExtractor(range));
      drawn.add(0);
      if (editingIndex !== undefined) drawn.add(editingIndex);
      for (const key of [focused, drag, menu, claim?.key]) {
        const index = key === undefined ? undefined : indexes.get(key);
        if (index !== undefined) drawn.add(index);
      }
      return [...drawn].sort((a, b) => a - b);
    },
    [editingIndex, indexes, focused, drag, menu, claim],
  );
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: windowed ? items.length : 0,
    // Keep following the same box while flat. Reattaching would replay a stale opening offset.
    getScrollElement: () => container.current,
    clock: useBridgeClock(),
    estimateRowHeightPx: () => estimate,
    initialViewportHeightPx: estimate,
    overscanRows: OVERSCAN_ROWS,
    rowKey,
    rangeExtractor,
  });
  const placements: readonly RowPlacement[] = windowed
    ? virtualizer.getVirtualItems()
    : items.map((_, index) => ({ index }));
  const focusedIndex = focused === undefined ? undefined : indexes.get(focused);
  const activeIndex =
    focusedIndex !== undefined && actions.includes(focusedIndex)
      ? focusedIndex
      : windowed
        ? placements.find(({ index }) => actions.includes(index))?.index
        : actions[0];
  const measuredAt = useRef(estimate);
  useLayoutEffect(() => {
    if (!windowed || measuredAt.current === estimate) return;
    measuredAt.current = estimate;
    virtualizer.measure();
    for (const row of virtualizer.elementsCache.values()) virtualizer.measureElement(row);
  }, [estimate, virtualizer, windowed]);

  // An inline editor or a whole row can leave without a blur event. Recover
  // only focus that belonged to the list and has no new destination.
  const focusedEditor = useRef<string | undefined>(undefined);
  useLayoutEffect(() => {
    const endedEdit = focusedEditor.current !== undefined && editingIndex === undefined;
    focusedEditor.current =
      editingIndex !== undefined && editingIndex === focusedIndex ? focused : undefined;
    // A damaged row can lose its only action while its element and key remain.
    const disabled =
      focusedIndex !== undefined &&
      editingIndex !== focusedIndex &&
      items[focusedIndex]?.kind === "session" &&
      !actions.includes(focusedIndex);
    if (!endedEdit && !disabled && (!focused || focusedIndex !== undefined)) return;
    const doc = list.current?.ownerDocument;
    const disabledRow = disabled ? rowElementAt(list.current, focusedIndex) : undefined;
    if (focusedIndex === undefined || disabled) setFocused(undefined);
    const moving = claim?.act === "focus" && actions.includes(indexes.get(claim.key) ?? -1);
    const { newSessionPicker, isModalDialogOpen } = frameStore.getState();
    if (
      !moving &&
      isOpen &&
      !newSessionPicker &&
      !isModalDialogOpen &&
      doc &&
      (doc.activeElement === doc.body ||
        (disabledRow?.contains(doc.activeElement) && doc.activeElement?.matches(":disabled")))
    ) {
      setFocused(undefined);
      search.current?.focus({ preventScroll: true });
    }
  }, [
    editingIndex,
    focused,
    focusedIndex,
    isOpen,
    search,
    claim,
    indexes,
    items,
    actions,
    frameStore,
  ]);

  useLayoutEffect(() => {
    const box = container.current;
    const content = list.current;
    const view = box?.ownerDocument.defaultView;
    if (!box || !content || !view) return;
    const fade = (): void => {
      const frame = box.getBoundingClientRect();
      const rows = content.getBoundingClientRect();
      box.toggleAttribute("data-more-above", rows.top < frame.top);
      box.toggleAttribute("data-more-below", rows.bottom > frame.bottom);
    };
    const measure = (): void => {
      setHeight(box.clientHeight);
      fade();
    };
    const watch = watchElementsResize(view, measure);
    watch.observe(box);
    watch.observe(content);
    box.addEventListener("scroll", fade, { passive: true });
    measure();
    return () => {
      box.removeEventListener("scroll", fade);
      watch.disconnect();
    };
  }, []);

  useSessionListMotion(list, order, capacity, isOpen && ready && height > 0);

  // Removing the source during a drag can leave the browser with no dragend target.
  useLayoutEffect(() => {
    if (drag && (!canAct || !isOpen || !indexes.has(drag))) {
      dragging.current = undefined;
      setDrag(undefined);
    }
  }, [drag, dragging, indexes, isOpen, canAct]);
  useLayoutEffect(
    () => () => {
      dragging.current = undefined;
    },
    [dragging],
  );

  // Expanding a folded section can cross the windowing threshold while the
  // fold button already owns focus deep in the flat list.
  const wasWindowed = useRef(windowed);
  const previousQuery = useRef(query);
  useLayoutEffect(() => {
    if (wasWindowed.current === windowed) return;
    wasWindowed.current = windowed;
    // Stop any re-aim at a virtual index before the flat list handles the next reveal.
    if (!windowed) virtualizer.cancelScroll();
    if (isOpen && focused && !claim && previousQuery.current === query) {
      setClaim({ key: focused, act: "reveal" });
    }
  }, [windowed, isOpen, focused, claim, query, virtualizer]);

  useLayoutEffect(() => {
    if (previousQuery.current === query) return;
    previousQuery.current = query;
    if (!claim) setClaim({ key: query && firstResult ? firstResult : "top", act: "reveal" });
  }, [query, claim, firstResult]);

  useLayoutEffect(() => {
    if (!claim) return;
    const index = indexes.get(claim.key);
    const box = container.current;
    if (!isOpen || index === undefined || !box) {
      setClaim(undefined);
      return;
    }
    const row = rowElementAt(list.current, index);
    setClaim(undefined);
    if (!row) return;
    if (windowed) revealRow(index);
    else {
      settleSessionRow(row);
      revealInColumn(box, row, "row-reveal");
    }
    const target = focusTargetWithin(row);
    if (claim.act === "focus") target?.focus({ preventScroll: true });
    if (claim.act === "press") target?.click();
  }, [claim, indexes, isOpen, revealRow, windowed]);

  function press(index: number): void {
    const row = numbered[index];
    if (row) setClaim({ key: sessionRowKey(row.sessionId), act: "press" });
  }

  function showMore(item: Extract<SessionListItem, { kind: "more" }>): void {
    cancelOpen();
    setExpanded((keys) => new Set(keys).add(item.key));
    if (item.firstAction) setClaim({ key: item.firstAction, act: "focus" });
  }

  useLayoutEffect(() => {
    if (!commands || !isOpen) return;
    commands.current = {
      cancelOpen,
      search: () => search.current?.focus({ preventScroll: true }),
      press,
      reveal: (sessionId) => {
        const key = sessionRowKey(sessionId);
        if (!indexes.has(key)) clearFilter();
        setClaim({ key, act: "reveal" });
      },
    };
    return () => {
      commands.current = undefined;
    };
  });

  function keyAt(target: EventTarget): string | undefined {
    const row = (target as HTMLElement).closest(`li[${WINDOWED_ROW_INDEX_ATTRIBUTE}]`);
    if (!row || row.parentElement !== list.current) return undefined;
    return items[Number(row.getAttribute(WINDOWED_ROW_INDEX_ATTRIBUTE))]?.key;
  }

  function onKeyDown(event: React.KeyboardEvent): void {
    const inSearch = event.target === search.current;
    if (inSearch && event.key === "Enter" && firstResult) {
      event.preventDefault();
      setClaim({ key: firstResult, act: "press" });
      return;
    }
    const direction = WINDOWED_ROW_MOVE_BY_KEY[event.key];
    if (!direction || !actions.length) return;
    const key = keyAt(event.target);
    const index = key === undefined ? undefined : indexes.get(key);
    const from = index === undefined ? -1 : actions.indexOf(index);
    if (!inSearch && (from < 0 || (event.target as HTMLElement).tagName !== "BUTTON")) return;
    event.preventDefault();
    if (from === 0 && direction === "previous") {
      search.current?.focus({ preventScroll: true });
      return;
    }
    if (inSearch && direction === "next" && firstResult) {
      setClaim({ key: firstResult, act: "focus" });
      return;
    }
    const next = inSearch
      ? direction === "previous" || direction === "last"
        ? actions.at(-1)
        : actions[0]
      : actions[movedRowIndex(direction, from, actions.length, false)];
    if (next !== undefined) setClaim({ key: items[next]!.key, act: "focus" });
  }

  return {
    order,
    showMore,
    placements: placements.length ? placements : [{ index: 0, start: 0 }],
    activeIndex,
    scroll,
    holdMenu,
    onKeyDown,
    measure: windowed ? virtualizer.measureElement : undefined,
    listProps: {
      ref: list,
      style: windowed ? { blockSize: virtualizer.getTotalSize() } : undefined,
      onFocusCapture: (event) => setFocused(keyAt(event.target)),
      onBlurCapture: (event) => {
        if (!event.relatedTarget && (event.target as HTMLElement).matches(":disabled")) return;
        setFocused(undefined);
      },
      onDragStartCapture: (event) => setDrag(keyAt(event.target)),
      onDragEndCapture: () => setDrag(undefined),
      onDropCapture: () => setDrag(undefined),
    },
  };
}

interface Claim {
  readonly key: string;
  readonly act: "focus" | "press" | "reveal";
}

interface RowPlacement {
  readonly index: number;
  readonly start?: number;
}

interface SessionListWindow {
  readonly order: SessionListOrder;
  readonly showMore: (item: Extract<SessionListItem, { kind: "more" }>) => void;
  readonly placements: readonly RowPlacement[];
  readonly activeIndex: number | undefined;
  readonly scroll: React.RefCallback<HTMLDivElement>;
  readonly listProps: React.HTMLAttributes<HTMLUListElement> &
    React.RefAttributes<HTMLUListElement>;
  readonly measure: ((element: HTMLElement | null) => void) | undefined;
  readonly holdMenu: (key: string | undefined) => void;
  readonly onKeyDown: (event: React.KeyboardEvent) => void;
}
