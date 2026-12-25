import { useEffect, useState } from "react";

import { selectedPlanBody } from "#renderer/components/PlanDocument/selection.js";
import type { SelectionEnd } from "#renderer/components/SendToDraft/SendToDraft.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { ViewportSelectionTracker } from "../../viewport/selection/tracker.js";

/** Follow the end of a feed selection, leaving a quote within one plan to that plan. */
export function useConversationSelection(
  tracker: ViewportSelectionTracker,
): SelectionEnd | undefined {
  const ownerWindow = useOwnerWindow();
  const [end, setEnd] = useState<SelectionEnd>();
  useEffect(() => {
    const place = (): void => {
      const selection = tracker.selection ? ownerWindow.getSelection() : null;
      if (!selection?.rangeCount || selection.isCollapsed) {
        setEnd(undefined);
        return;
      }
      const range = selection.getRangeAt(0);
      if (selectedPlanBody(range)) {
        setEnd(undefined);
        return;
      }
      const rects = range.getClientRects();
      const rect = rects[rects.length - 1];
      setEnd(rect ? { x: rect.right, y: rect.bottom } : undefined);
    };
    place();
    const release = tracker.subscribeToShownSelection(place);
    ownerWindow.addEventListener("scroll", place, true);
    ownerWindow.addEventListener("resize", place);
    return () => {
      release();
      ownerWindow.removeEventListener("scroll", place, true);
      ownerWindow.removeEventListener("resize", place);
    };
  }, [ownerWindow, tracker]);
  return end;
}
