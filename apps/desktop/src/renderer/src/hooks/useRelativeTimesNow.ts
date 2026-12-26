import { useDrawnInstant } from "./useDrawnInstant.js";
import type { Clock } from "#renderer/lib/clock.js";
import { wholeSecondAtOrAfter } from "#renderer/lib/instant.js";
import { relativeTimeChangesAt } from "#renderer/lib/wire/figures.js";

/**
 * The instant a view draws its relative times against, woken only when one of `stamps` would read
 * differently through `formatRelativeTime`, on the first shared second after that change.
 */
export function useRelativeTimesNow(clock: Clock, stamps: readonly string[]): number {
  return useDrawnInstant(clock, stamps, (instant) =>
    wholeSecondAtOrAfter(
      stamps.reduce(
        (earliest, stamp) => Math.min(earliest, relativeTimeChangesAt(stamp, instant)),
        Number.POSITIVE_INFINITY,
      ),
    ),
  );
}
