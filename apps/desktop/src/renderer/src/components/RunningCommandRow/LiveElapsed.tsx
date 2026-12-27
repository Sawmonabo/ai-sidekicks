import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import { formatElapsedClock } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { WireFigure } from "../WireFigure/WireFigure.js";

/** Subscribe only the live figure to the window's second tick. */
export function LiveElapsed({
  startedAt,
}: {
  readonly startedAt: string;
}): React.JSX.Element | null {
  const clock = useClock();
  const locale = useClockLocale();
  const started = parseInstant(startedAt).epochMilliseconds;
  const now = useDrawnInstant(clock, [started], (instant) =>
    started === undefined ? Infinity : nextSecondMark(instant),
  );
  return started === undefined ? null : (
    <WireFigure value={formatElapsedClock(Math.max(0, now - started), locale, "live")} />
  );
}
