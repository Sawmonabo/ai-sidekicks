import { useLayoutEffect, useState } from "react";
import { getWindow } from "@floating-ui/utils/dom";
import { watchElementsResize } from "#renderer/lib/element-resize.js";
import {
  diffFlowCutRowCount,
  diffFlowDrawnFileCount,
  type DiffBlockOverhead,
  type DiffFlowRowsByFile,
} from "../rows/flow.js";

/**
 * Count the blocks that fit with their own footers. First draw the most that could fit without
 * controls, then measure that bounded prefix before paint. Keep the measurements of blocks that
 * fold out, so a wrapped footer at the boundary does not keep mounting and folding itself.
 */
export function useDiffBlockOverhead(
  cardElement: HTMLElement | null,
  blocks: DiffFlowRowsByFile,
  flowHeightPx: number,
  rowHeightPx: number,
  openFileIndexes: ReadonlySet<number>,
): number {
  const [measured, setMeasured] = useState<Measurement>();
  const current =
    measured?.blocks === blocks &&
    measured.flowHeightPx === flowHeightPx &&
    measured.rowHeightPx === rowHeightPx
      ? measured
      : undefined;
  const count = diffFlowDrawnFileCount(
    blocks,
    flowHeightPx,
    current ?? { collapsedPx: [], gapPx: 0 },
    rowHeightPx,
  );

  useLayoutEffect(() => {
    if (!cardElement) return;
    const view = getWindow(cardElement);
    const cutPx = diffFlowCutRowCount(flowHeightPx, rowHeightPx) * rowHeightPx;
    const boxes = Array.from(
      cardElement.querySelectorAll(":scope > .meridian-diff-block"),
      (block) => ({
        block,
        rows: block.querySelector(".meridian-diff-block__rows"),
        note: block.querySelector(".meridian-diff-block__note"),
        raw: block.querySelector(".meridian-diff-block__raw"),
        footer: block.querySelector(".meridian-diff-block__footer"),
      }),
    );
    const measure = (): void => {
      const widthPx = cardElement.getBoundingClientRect().width;
      const gapPx = Number.parseFloat(view.getComputedStyle(cardElement).rowGap) || 0;
      // The fold counts collapsed bodies, including wrapped notes and controls. Neither
      // expanding a file nor a temporary refusal should push its siblings out of the flow.
      const heights = boxes.map(({ rows, note, raw, footer }, index) => {
        const rowsPx = rows?.getBoundingClientRect().height ?? 0;
        const bodyPx = blocks.rowsOf(index).lineCount > 0 ? Math.min(rowsPx, cutPx) : rowsPx;
        return (
          bodyPx +
          (note?.getBoundingClientRect().height ?? 0) +
          Math.min(raw?.getBoundingClientRect().height ?? 0, cutPx) +
          (footer?.getBoundingClientRect().height ?? 0)
        );
      });
      setMeasured((previous) => {
        const retained =
          previous?.blocks === blocks &&
          previous.flowHeightPx === flowHeightPx &&
          previous.rowHeightPx === rowHeightPx &&
          previous.widthPx === widthPx
            ? previous
            : undefined;
        const collapsedPx = [...(retained?.collapsedPx ?? [])];
        let changed = retained?.gapPx !== gapPx;
        heights.forEach((height, index) => {
          if (openFileIndexes.has(index) && collapsedPx[index] !== undefined) return;
          if (height === collapsedPx[index]) return;
          collapsedPx[index] = height;
          changed = true;
        });
        return changed
          ? { blocks, widthPx, flowHeightPx, rowHeightPx, gapPx, collapsedPx }
          : previous;
      });
    };
    measure();
    const watch = watchElementsResize(view, measure);
    watch.observe(cardElement);
    for (const { block } of boxes) watch.observe(block);
    return () => watch.disconnect();
  }, [cardElement, blocks, count, flowHeightPx, rowHeightPx, openFileIndexes]);

  return count;
}

interface Measurement extends DiffBlockOverhead {
  readonly blocks: DiffFlowRowsByFile;
  readonly widthPx: number;
  readonly flowHeightPx: number;
  readonly rowHeightPx: number;
}
