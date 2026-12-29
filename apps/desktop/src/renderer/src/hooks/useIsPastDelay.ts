import { useContext, useEffect, useState } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";

/**
 * Whether `delayMs` has run out on `clock` since the clock was handed in: one timer, armed while a
 * clock is given and canceled when it is taken back or changes, so several lines can read one
 * delay. A hidden pane or absent clock cancels the delay. Showing the pane starts it over.
 */
export function useIsPastDelay(clock: Clock | undefined, delayMs: number): boolean {
  const visible = useContext(ReadVisibilityContext);
  const [isPastDelay, setIsPastDelay] = useState(false);
  useEffect(() => {
    if (!visible || clock === undefined) {
      return undefined;
    }
    const handle = clock.scheduleTimeout(() => {
      setIsPastDelay(true);
    }, delayMs);
    return () => {
      clock.cancel(handle);
      setIsPastDelay(false);
    };
  }, [clock, delayMs, visible]);
  return visible && clock !== undefined && isPastDelay;
}
