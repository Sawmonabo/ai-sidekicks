import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import { formatElapsedClock } from "#renderer/lib/wire/figures.js";
import type { Clock } from "#renderer/lib/clock.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";

/** Subscribe only the live figure to the window's second tick. */
export function LiveElapsed({
  clock,
  locale,
  startedAt,
}: {
  readonly clock: Clock;
  readonly locale: string;
  readonly startedAt: string;
}): React.JSX.Element | null {
  const started = parseInstant(startedAt).epochMilliseconds;
  const now = useDrawnInstant(clock, [started], (instant) =>
    started === undefined ? Infinity : nextSecondMark(instant),
  );
  return started === undefined ? null : (
    <WireFigure value={formatElapsedClock(Math.max(0, now - started), locale, "live")} />
  );
}
