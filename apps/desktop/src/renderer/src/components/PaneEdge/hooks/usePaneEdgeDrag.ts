import { useCallback, useContext, useMemo, useState } from "react";

import { PaneEdgeDragContext, type PaneEdgeDrag } from "../drag-context.js";

/** Hold this layout until its last pointer and every containing layout have finished resizing. */
export function usePaneEdgeDrag(inert = false): PaneEdgeDrag {
  const enclosing = useContext(PaneEdgeDragContext);
  const [held, setHeld] = useState(0);
  const onResizingChange = useCallback((active: boolean) => {
    setHeld((count) => count + (active ? 1 : -1));
  }, []);
  const isInert = inert || enclosing?.isInert === true;
  const isResizing = held > 0 || enclosing?.isResizing === true;
  return useMemo(
    () => ({ isInert, isResizing, onResizingChange }),
    [isInert, isResizing, onResizingChange],
  );
}
