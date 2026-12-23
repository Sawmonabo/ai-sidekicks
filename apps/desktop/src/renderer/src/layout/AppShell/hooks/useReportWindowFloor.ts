import { getWindow } from "@floating-ui/utils/dom";
import { useCallback } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { watchElementsResize } from "#renderer/lib/element-resize.js";
import type { WindowSize } from "#shared/window/size.js";

/** Report the native window minimum whenever text size or the title bar changes it. */
export function useReportWindowFloor(
  onWindowFloorChange: (floor: WindowSize) => void,
  onFoldChange: ((isFolded: boolean) => void) | undefined,
): React.RefCallback<Element> {
  const onWindowFloorChangeRef = useLatestRef(onWindowFloorChange);
  const onFoldChangeRef = useLatestRef(onFoldChange);
  return useCallback(
    (element: Element | null) => {
      if (element === null) return undefined;
      const view = getWindow(element);
      const watch = watchElementsResize(view, (entries) => {
        const floor = entries.find((entry) => entry.target === element);
        // CSS resolves the same breakpoint for zoom, font changes and window resizing.
        const layout = view.getComputedStyle(element).getPropertyValue("--meridian-frame-layout");
        onFoldChangeRef.current?.(layout.trim() === "single");
        if (floor) {
          const { width, height } = floor.contentRect;
          onWindowFloorChangeRef.current({ width, height });
        }
      });
      watch.observe(element);
      watch.observe(element.ownerDocument.documentElement);
      return () => watch.disconnect();
    },
    [onWindowFloorChangeRef, onFoldChangeRef],
  );
}
