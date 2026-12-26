import type { Clock } from "#renderer/lib/clock.js";
import { earliestFutureDeadline, latestPassedDeadline } from "#renderer/lib/deadlines.js";
import { useDrawnInstant } from "./useDrawnInstant.js";

/**
 * Start at the clock's reading, then advance to the last crossed deadline in the list.
 * Rebuilding the list never advances the reading by itself.
 */
export function useDeadlineWake(clock: Clock, deadlines: readonly number[]): number {
  return useDrawnInstant(
    clock,
    [],
    (instant) => earliestFutureDeadline(deadlines, instant) ?? Infinity,
    (now) => latestPassedDeadline(deadlines, now) ?? now,
  );
}
