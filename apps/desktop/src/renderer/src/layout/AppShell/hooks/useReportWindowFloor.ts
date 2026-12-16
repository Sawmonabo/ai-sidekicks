import { getWindow } from "@floating-ui/utils/dom";
import { useCallback, useState } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { watchElementsResize } from "#renderer/lib/element-resize.js";
import type { WindowSize } from "#shared/window/size.js";

/**
 * Report the frame's measured minimum to the window and follow whether the available width
 * still fits it. Zoom and a small work area can leave less room than the window requested.
 */
export function useReportWindowFloor(onWindowFloorChange: (floor: WindowSize) => void): {
  floorRef: React.RefCallback<Element>;
  isBelowFloor: boolean;
} {
  const onWindowFloorChangeRef = useLatestRef(onWindowFloorChange);
  const [isBelowFloor, setBelowFloor] = useState(false);
  const floorRef = useCallback(
    (element: Element | null) => {
      if (element === null) {
        return undefined;
      }
      const frame = element.parentElement;
      if (frame === null) {
        return undefined;
      }
      const watch = watchElementsResize(getWindow(element), (entries) => {
        const floor = element.getBoundingClientRect();
        setBelowFloor(frame.getBoundingClientRect().width < floor.width);
        if (entries.some((entry) => entry.target === element)) {
          onWindowFloorChangeRef.current({ width: floor.width, height: floor.height });
        }
      });
      watch.observe(element);
      watch.observe(frame);
      return () => watch.disconnect();
    },
    [onWindowFloorChangeRef],
  );
  return { floorRef, isBelowFloor };
}
