import { useLayoutEffect, useRef, useState } from "react";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { paneWindowSizesPx } from "#renderer/features/sessions/index.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/**
 * Measure the console's own floor before opening any windows. Main answers synchronously.
 * Wait for the first delivery across the bridge, including a refusal, then leave the windows
 * open as subsequent text-size changes update the measurements for the next one.
 */
export function useSendWindowSizes(bridge: PlatformBridge): {
  readonly floorRef: React.RefObject<HTMLDivElement | null>;
  readonly ready: boolean;
} {
  const floorRef = useRef<HTMLDivElement>(null);
  const rootPx = useRootFontSizePx();
  const [settledFor, setSettledFor] = useState<PlatformBridge>();
  useLayoutEffect(() => {
    let current = true;
    const send = async (): Promise<void> => {
      try {
        if (!bridge.window.setDefaultSizes) return;
        const floor = floorRef.current?.getBoundingClientRect();
        if (!floor || floor.width <= 0 || floor.height <= 0) {
          throw new Error("The console could not measure the window floor.");
        }
        await bridge.window.setDefaultSizes({
          consoleFloor: { width: floor.width, height: floor.height },
          panes: paneWindowSizesPx(rootPx),
        });
      } catch (failure) {
        recordRejectedRequest("app/useSendWindowSizes", "default-sizes-not-set", failure);
      } finally {
        if (current) setSettledFor(bridge);
      }
    };
    void send();
    return () => {
      current = false;
    };
  }, [bridge, rootPx]);
  return { floorRef, ready: settledFor === bridge };
}
