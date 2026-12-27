import type { Clock } from "#renderer/lib/clock.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { nextSecondMark, parseInstant, wholeSecondAtOrAfter } from "#renderer/lib/instant.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";

/** Milliseconds left on a visible code, stopping at expiry or absent without a usable stamp. */
export function useTimeLeft(expiresAt: string | undefined): number | undefined {
  return useTimeLeftOn(useBridgeClock(), expiresAt);
}

export function useTimeLeftOn(clock: Clock, expiresAt: string | undefined): number | undefined {
  const expiry = expiresAt === undefined ? undefined : parseInstant(expiresAt).epochMilliseconds;
  // Count down on the shared second, but expire at the exact instant even between ticks.
  const instant = useDrawnInstant(clock, [expiry], (now) => {
    if (expiry === undefined || expiry <= now) return Infinity;
    const change = expiry + nextSecondMark(now - expiry);
    return Math.min(expiry, wholeSecondAtOrAfter(change));
  });
  return expiry === undefined ? undefined : wholeSecondAtOrAfter(Math.max(0, expiry - instant));
}
