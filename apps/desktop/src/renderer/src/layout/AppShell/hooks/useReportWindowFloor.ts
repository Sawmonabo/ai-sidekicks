import { useCallback } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import type { WindowSize } from "#shared/window/size.js";

/** Report the native window minimum whenever text size or the title bar changes it. */
export function useReportWindowFloor(
  onWindowFloorChange: (floor: WindowSize) => void,
): React.RefCallback<Element> {
  const onWindowFloorChangeRef = useLatestRef(onWindowFloorChange);
  return useCallback(
    (element: Element | null) => {
      if (element === null) return undefined;
      return observeElementResize(element, () => {
        const { width, height } = element.getBoundingClientRect();
        onWindowFloorChangeRef.current({ width, height });
      });
    },
    [onWindowFloorChangeRef],
  );
}
