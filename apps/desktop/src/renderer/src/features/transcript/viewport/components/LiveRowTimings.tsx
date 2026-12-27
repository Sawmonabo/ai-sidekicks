import { Profiler, useId, useLayoutEffect } from "react";

import { PERFORMANCE_METER_BOUNDS } from "#renderer/lib/performance-meters/bounds.js";
import { developmentPerformanceMeters } from "#renderer/lib/performance-meters/registry.js";

// About a second of continuous commits at 60 Hz. Idle feeds arm nothing.
const COMMITS_PER_REPORT = 60;

/**
 * Measure the same row band a feed draws, including updates inside streaming children.
 * Keep the profiler mounted between turns so focus and selections survive. The meter's
 * key belongs to this mount only and never leaves the in-memory registry.
 */
export function LiveRowTimings({
  active,
  children,
}: {
  readonly active: boolean;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const id = useId();
  useLayoutEffect(() => {
    if (!active) return;
    return () => {
      report(id, true);
      developmentPerformanceMeters?.retire("live-row-render", id);
    };
  }, [active, id]);
  return (
    <Profiler
      id={id}
      onRender={(_id, _phase, duration) => {
        if (!active) return;
        const count = developmentPerformanceMeters?.record("live-row-render", id, duration);
        if (count && count % COMMITS_PER_REPORT === 0) report(id, false);
      }}
    >
      {children}
    </Profiler>
  );
}

function report(id: string, finishing: boolean): void {
  const reading = developmentPerformanceMeters?.reading("live-row-render", id);
  if (!reading || (finishing && reading.recordedCount % COMMITS_PER_REPORT === 0)) return;
  console.info("Transcript row render time (ms)", {
    samples: reading.sampleCount,
    median: reading.median,
    [`p${String(PERFORMANCE_METER_BOUNDS.reportedPercentile)}`]: reading.upperPercentile,
    slowest: reading.worst,
  });
}
