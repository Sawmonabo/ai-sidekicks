import { isElement } from "@floating-ui/utils/dom";
import {
  clampedRowIndex,
  movedRowIndex,
  WINDOWED_ROW_MOVE_BY_KEY,
} from "#renderer/hooks/useWindowedRovingIndex.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";

/** Restore focus to the opener, leaving other controls in a row alone. */
export function catalogOpener(
  list: HTMLUListElement | null,
  index: number,
): HTMLButtonElement | null {
  return list?.children[index]?.querySelector<HTMLButtonElement>("[data-catalog-open]") ?? null;
}

/** Only Up and Down leave the search field. A grid also moves sideways and by whole rows. */
export function handleCatalogKey(
  event: KeyboardEvent,
  search: HTMLInputElement | null,
  list: HTMLUListElement | null,
  gridIndex?: number,
): void {
  if (event.ctrlKey || event.metaKey || event.shiftKey) return;
  if (event.key === "/" && !isEditableTarget(event.target)) {
    event.preventDefault();
    search?.select();
    return;
  }
  const rows = list?.children;
  if (!rows?.length) return;
  const vertical = event.key === "ArrowDown" || event.key === "ArrowUp";
  const fromSearch = event.target === search;
  if (fromSearch && !vertical) return;
  let move = WINDOWED_ROW_MOVE_BY_KEY[event.key];
  if (gridIndex !== undefined) {
    if (event.key === "ArrowLeft") move = "previous";
    if (event.key === "ArrowRight") move = "next";
  }
  if (!move) return;
  let next: number;
  if (fromSearch) {
    next = event.key === "ArrowUp" ? rows.length - 1 : 0;
  } else {
    if (!isElement(event.target)) return;
    const row = event.target.closest("li");
    if (!row || row.parentElement !== list) return;
    const index = gridIndex ?? [...rows].indexOf(row);
    if (index < 0 || event.target !== catalogOpener(list, index)) return;
    if (gridIndex !== undefined && vertical) {
      const top = rows[0]?.getBoundingClientRect().top;
      let columns = 1;
      while (columns < rows.length && rows[columns]?.getBoundingClientRect().top === top) columns++;
      next = clampedRowIndex(index + (move === "previous" ? -columns : columns), rows.length);
    } else {
      next = movedRowIndex(move, index, rows.length, false);
    }
  }
  event.preventDefault();
  catalogOpener(list, next)?.focus();
}
