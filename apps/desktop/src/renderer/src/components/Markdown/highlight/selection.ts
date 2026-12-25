import { selectionChanges } from "#renderer/lib/selection-change.js";

/** Keep selected text nodes intact while late syntax colors and word marks become available. */
export function paintWhenUnselected(
  element: HTMLElement | null,
  paint: () => void,
): (() => void) | undefined {
  if (!element || !selected(element)) {
    paint();
    return;
  }
  const stop = selectionChanges.subscribe(element.ownerDocument, () => {
    if (selected(element)) return;
    stop();
    paint();
  });
  return stop;
}

function selected(element: HTMLElement): boolean {
  const selection = element.ownerDocument.getSelection();
  if (!selection || selection.isCollapsed) return false;
  for (let index = 0; index < selection.rangeCount; index += 1) {
    if (selection.getRangeAt(index).intersectsNode(element)) return true;
  }
  return false;
}
