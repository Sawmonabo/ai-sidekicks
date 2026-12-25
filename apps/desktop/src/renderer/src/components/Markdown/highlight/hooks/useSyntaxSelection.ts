import { useCallback, type RefObject } from "react";
import { paintWhenUnselected } from "../selection.js";

/** Offer a repaint against this view's live text, returning a cancellation if it has to wait. */
export function useSyntaxSelection(
  text: RefObject<HTMLElement | null>,
): (paint: () => void) => (() => void) | undefined {
  return useCallback((paint: () => void) => paintWhenUnselected(text.current, paint), [text]);
}
