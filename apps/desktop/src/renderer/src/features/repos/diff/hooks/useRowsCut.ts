import { useLayoutEffect, useState } from "react";

import { DIFF_VISIBLE_END_ATTRIBUTE } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import type { DiffFlowRows } from "../rows/flow.js";
import { isHighSurrogate } from "#renderer/lib/text/pieces.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";

/** Where a box of diff rows is cut, read off its drawn rows. */
export interface RowsCut {
  /** True while the rows run past the cut height and are clipped there. */
  readonly isCut: boolean;
  /** The line rows that start above the cut: the lines a person sees, some under the fade. */
  readonly drawnLineCount: number;
}

/**
 * Where a box of rows is cut at `cutHeightPx`, or that it is not cut where `cutHeightPx` is
 * `undefined`: cut when rows were left undrawn or the drawn ones run past the height. Read after
 * layout, and again whenever the box is resized, since a narrower box wraps more lines and holds
 * fewer of them.
 */
export function useRowsCut(
  rowsElement: HTMLElement | null,
  cutHeightPx: number | undefined,
  rows: DiffFlowRows,
  hasUndrawnRows: boolean,
): RowsCut {
  const { lineCount } = rows;
  const [cut, setCut] = useState<RowsCut>({ isCut: false, drawnLineCount: lineCount });

  useLayoutEffect(() => {
    if (rowsElement === null) {
      return undefined;
    }
    let clearCut: (() => void) | undefined;
    const readCut = (): void => {
      clearCut?.();
      clearCut = undefined;
      const next = cutOf(rowsElement, cutHeightPx, lineCount, hasUndrawnRows, (clear) => {
        clearCut = clear;
      });
      // Kept when unchanged, so a box that grows while its rows land re-renders nothing.
      setCut((previous) =>
        previous.isCut === next.isCut && previous.drawnLineCount === next.drawnLineCount
          ? previous
          : next,
      );
    };
    readCut();
    const stop = observeElementResize(rowsElement, readCut);
    return () => {
      stop();
      clearCut?.();
    };
  }, [rowsElement, rows, cutHeightPx, lineCount, hasUndrawnRows]);

  return cut;
}

function cutOf(
  rowsElement: HTMLElement,
  cutHeightPx: number | undefined,
  lineCount: number,
  hasUndrawnRows: boolean,
  onMarked: (clear: () => void) => void,
): RowsCut {
  if (
    cutHeightPx === undefined ||
    (!hasUndrawnRows && rowsElement.scrollHeight <= rowsElement.clientHeight)
  ) {
    return { isCut: false, drawnLineCount: lineCount };
  }
  // Read against the box's own top: each step of rows contains its layout, so a row's offset
  // parent is its step, not the box.
  const bottomPx = rowsElement.getBoundingClientRect().top + cutHeightPx;
  let drawnLineCount = 0;
  const hidden: Element[] = [];
  const clipped: Element[] = [];
  const keepThroughCut = (element: Element): void => {
    const bounds = element.getBoundingClientRect();
    if (bounds.top >= bottomPx) hidden.push(element);
    else if (bounds.bottom > bottomPx) clipped.push(element);
  };
  if (rowsElement.tagName === "PRE") {
    clipped.push(rowsElement);
  } else {
    for (const row of rowsElement.querySelectorAll(".meridian-diff__row")) {
      const bounds = row.getBoundingClientRect();
      if (bounds.top >= bottomPx) {
        hidden.push(row);
        continue;
      }
      if (row.classList.contains("meridian-diff__row--line")) drawnLineCount += 1;
      if (bounds.bottom <= bottomPx) continue;
      // A centered pair of counts may still fit beside a clipped path.
      for (const piece of row.querySelectorAll(
        "code, .meridian-diff__no-newline, .meridian-diff__flow-path, .meridian-repos-flow__counts",
      )) {
        keepThroughCut(piece);
      }
    }
  }
  // Mark the original elements before a selection is ever cloned. A retained end row is
  // detached and has no layout, but still carries exactly this cut.
  for (const piece of clipped) {
    const end = visibleTextEnd(piece, bottomPx);
    piece.setAttribute(DIFF_VISIBLE_END_ATTRIBUTE, String(end));
  }
  for (const element of hidden) element.setAttribute("data-copy-excluded", "");
  onMarked(() => {
    for (const piece of clipped) piece.removeAttribute(DIFF_VISIBLE_END_ATTRIBUTE);
    for (const element of hidden) element.removeAttribute("data-copy-excluded");
  });
  return { isCut: true, drawnLineCount };
}

/** Find the first character below the cut, never splitting a pair or changing the selection. */
function visibleTextEnd(element: Element, bottomPx: number): number {
  const document = element.ownerDocument;
  const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
  const range = document.createRange();
  let length = 0;
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node.parentElement?.closest("[data-copy-excluded]")) continue;
    const text = node.textContent ?? "";
    let low = 0;
    let high = text.length;
    let first = true;
    while (low < high) {
      const mid = first ? high - 1 : Math.floor((low + high) / 2);
      first = false;
      range.setStart(node, mid);
      range.setEnd(node, mid + 1);
      if (range.getBoundingClientRect().top < bottomPx) low = mid + 1;
      else high = mid;
    }
    if (low < text.length) {
      const end = low > 0 && isHighSurrogate(text.charCodeAt(low - 1)) ? low - 1 : low;
      return length + end;
    }
    length += text.length;
  }
  return length;
}
