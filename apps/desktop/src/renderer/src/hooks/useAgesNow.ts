import { useDrawnInstant } from "./useDrawnInstant.js";
import type { Clock } from "#renderer/lib/clock.js";
import { wholeSecondAtOrAfter } from "#renderer/lib/instant.js";
import { ageChangesAt } from "#renderer/lib/wire/figures.js";

/**
 * The instant a list draws its rows' ages against, woken only when one of `stamps` would read
 * differently through `formatAge`, on the first shared second after that change.
 */
export function useAgesNow(clock: Clock, stamps: readonly string[]): number {
  return useDrawnInstant(clock, stamps, (instant) =>
    wholeSecondAtOrAfter(
      stamps.reduce(
        (earliest, stamp) => Math.min(earliest, ageChangesAt(stamp, instant)),
        Number.POSITIVE_INFINITY,
      ),
    ),
  );
}
