import { useEffect } from "react";
import { draftLineIn } from "../caret.js";

/**
 * Send on Enter in the region's line; Shift+Enter, a key an input method composes and an Enter a
 * listener before this one already handled (the command list picking its row) do not.
 */
export function useSendOnEnter(
  region: React.RefObject<HTMLElement | null>,
  send: () => Promise<void>,
): void {
  useEffect(() => {
    const element = region.current;
    if (element === null) {
      return undefined;
    }
    const onKeyDown = (event: KeyboardEvent): void => {
      if (
        event.key !== "Enter" ||
        event.defaultPrevented ||
        event.shiftKey ||
        event.isComposing ||
        event.target !== draftLineIn(element)
      ) {
        return;
      }
      event.preventDefault();
      void send();
    };
    element.addEventListener("keydown", onKeyDown);
    return () => {
      element.removeEventListener("keydown", onKeyDown);
    };
  }, [region, send]);
}
