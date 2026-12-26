import { getWindow } from "@floating-ui/utils/dom";
import { useCallback, useRef, useState } from "react";

import type { PaneEdgeLimits } from "#renderer/components/PaneEdge/PaneEdge.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { watchElementsResize } from "#renderer/lib/element-resize.js";
import type { WindowSize } from "#shared/window/size.js";

/** The native minimum and the list limits are independent of the preferred list width. */
export function useReportWindowFloor(
  onWindowFloorChange: (floor: WindowSize) => void,
  onFoldChange: ((isFolded: boolean) => void) | undefined,
): {
  readonly floorRef: React.RefCallback<Element>;
  readonly trackLimitsRef: React.RefObject<HTMLDivElement | null>;
  readonly trackLimits: PaneEdgeLimits | undefined;
} {
  const trackLimitsRef = useRef<HTMLDivElement>(null);
  const [trackLimits, setTrackLimits] = useState<PaneEdgeLimits>();
  const onWindowFloorChangeRef = useLatestRef(onWindowFloorChange);
  const onFoldChangeRef = useLatestRef(onFoldChange);
  const floorRef = useCallback(
    (element: Element | null) => {
      if (element === null) return undefined;
      const view = getWindow(element);
      const limits = trackLimitsRef.current;
      const watch = watchElementsResize(view, (entries) => {
        const floor = entries.find((entry) => entry.target === element);
        // CSS resolves the same breakpoint for zoom, font changes and window resizing.
        const layout = view.getComputedStyle(element).getPropertyValue("--meridian-frame-layout");
        const folded = layout.trim() === "single";
        onFoldChangeRef.current?.(folded);
        const bounds = entries.find((entry) => entry.target === limits);
        if (folded) setTrackLimits(undefined);
        else if (bounds) {
          setTrackLimits({
            minimumPx: bounds.contentRect.height,
            maximumPx: bounds.contentRect.width,
          });
        }
        if (floor) {
          const { width, height } = floor.contentRect;
          onWindowFloorChangeRef.current({ width, height });
        }
      });
      watch.observe(element);
      if (limits) watch.observe(limits);
      watch.observe(element.ownerDocument.documentElement);
      return () => watch.disconnect();
    },
    [onWindowFloorChangeRef, onFoldChangeRef],
  );
  return { floorRef, trackLimitsRef, trackLimits };
}
