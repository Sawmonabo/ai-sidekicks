import { getWindow } from "@floating-ui/utils/dom";
import { useEffect } from "react";

import { watchElementsResize } from "#renderer/lib/element-resize.js";

/** Reserve the whole card around the draft, including the working line and any open prompt. */
export function useCarryComposerChromeHeight(
  regionRef: React.RefObject<HTMLElement | null>,
  draftScrollerRef: React.RefObject<HTMLElement | null>,
): void {
  useEffect(() => {
    const region = regionRef.current;
    const draftScroller = draftScrollerRef.current;
    if (region === null || draftScroller === null) {
      throw new Error("The composer mounted without its region or its draft box.");
    }
    // Only the session screen shares its height with the draft. Elsewhere the row cap stands.
    const card = region.closest(".meridian-session-screen__composer");
    if (card === null) return;

    // A window resize can deliver the card and its deeper scroller in separate passes.
    // Read both content boxes from the same layout so the draft never counts as chrome.
    const view = getWindow(card);
    const watch = watchElementsResize(view, () => {
      const cardHeight = Number.parseFloat(view.getComputedStyle(card).height);
      const draftHeight = Number.parseFloat(view.getComputedStyle(draftScroller).height);
      region.style.setProperty(
        "--meridian-composer-chrome-height",
        `${String(cardHeight - draftHeight)}px`,
      );
    });
    watch.observe(card);
    watch.observe(draftScroller);
    return () => watch.disconnect();
  }, [regionRef, draftScrollerRef]);
}
