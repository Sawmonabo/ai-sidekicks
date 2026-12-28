import { defaultRangeExtractor, type Range } from "@tanstack/react-virtual";
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";

import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { scaleStep, SPACE_SCALE_REM } from "#renderer/styles/palette.js";

/** Retain an interaction's row until that interaction ends, even outside the viewport. */
export type HoldDefinition = (id: string) => () => void;

/** Measure the native table, including its header, and wake only for the dates being drawn. */
export function useDefinitionWindow(
  shown: readonly WorkflowDefinitionSummary[],
  clock: Clock,
): {
  readonly scrollbar: React.RefCallback<HTMLDivElement>;
  readonly rows: readonly {
    readonly definition: WorkflowDefinitionSummary;
    readonly index: number;
    readonly gap: number;
  }[];
  readonly now: number;
  readonly hold: HoldDefinition;
  readonly measure: React.RefCallback<HTMLTableRowElement>;
} {
  const scroller = useRef<HTMLDivElement>(null);
  const scrollbar = useDrawOverlayScrollbar(scroller);
  const rootPx = useRootFontSizePx();
  const headerHeight = rootPx * scaleStep(SPACE_SCALE_REM, "space-8");
  const rowHeight = headerHeight + rootPx * scaleStep(SPACE_SCALE_REM, "space-5");
  const [held, setHeld] = useState<readonly { readonly id: string }[]>([]);
  const hold = useCallback<HoldDefinition>((id) => {
    // A switch and a panel on the same row can settle independently.
    const owner = { id };
    setHeld((current) => [...current, owner]);
    return () => {
      setHeld((current) => current.filter((entry) => entry !== owner));
    };
  }, []);
  const indexes = useMemo(
    () => new Map<string, number>(shown.map(({ id }, i) => [id, i + 1])),
    [shown],
  );
  const rowKey = useCallback((index: number) => shown[index - 1]?.id ?? 0, [shown]);
  const rangeExtractor = useCallback(
    (range: Range) => {
      const draw = new Set(defaultRangeExtractor(range));
      // The heading is row zero. Keep both Tab entrances and the neighbors of a held row so
      // keyboard navigation never jumps a gap, even after scrolling away from the focused control.
      draw.add(0);
      draw.add(1);
      draw.add(range.count - 1);
      for (const { id } of held) {
        const index = indexes.get(id);
        if (index === undefined) continue;
        draw.add(index - 1);
        draw.add(index);
        if (index + 1 < range.count) draw.add(index + 1);
      }
      return [...draw].sort((a, b) => a - b);
    },
    [held, indexes],
  );
  const { virtualizer } = useRowWindow({
    clock,
    getScrollElement: () => scroller.current,
    rowCount: shown.length === 0 ? 0 : shown.length + 1,
    rowKey,
    estimateRowHeightPx: (i) => (i === 0 ? headerHeight : rowHeight),
    initialViewportHeightPx: rowHeight,
    overscanRows: 5,
    rangeExtractor,
  });
  const items = virtualizer.getVirtualItems();
  const stamps: string[] = [];
  const rows = items.flatMap(({ index, start }, position) => {
    if (index === 0) return [];
    const definition = shown[index - 1]!;
    stamps.push(definition.updatedAt);
    if (definition.lastRun) stamps.push(definition.lastRun.startedAt);
    const previous = items[position - 1]!;
    const gap = index > previous.index + 1 ? start - previous.end : 0;
    return [{ definition, index, gap }];
  });
  const now = useRelativeTimesNow(clock, stamps);
  return { scrollbar, rows, now, hold, measure: virtualizer.measureElement };
}

/** A row that owns a control or a write stays mounted when the list moves. */
export function useHeldDefinition(
  hold: HoldDefinition | undefined,
  id: string,
  active: boolean,
): void {
  useLayoutEffect(() => (active ? hold?.(id) : undefined), [hold, id, active]);
}
