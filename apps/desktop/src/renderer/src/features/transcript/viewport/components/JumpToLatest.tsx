// The "N new" pill: the way back to the tail the reading anchor shows a person.

import { useDeferredValue } from "react";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ViewportSnapshot } from "../snapshot.js";

/** Props for `JumpToLatest`. */
export interface JumpToLatestProps {
  readonly snapshot: ViewportSnapshot;
  readonly hasLaterContent: (() => boolean) | undefined;
  readonly onJumpToTail: () => void;
}

/** Offer a return when it can reveal more or resume following counted arrivals. */
export function JumpToLatest(props: JumpToLatestProps): React.JSX.Element | null {
  const { reading } = props.snapshot;
  // Measuring a row can change how far the reader can scroll. Let that render finish before
  // the pill takes or releases space in the same viewport. Following and counts stay current.
  const hasLaterRows = useDeferredValue(props.snapshot.hasLaterRows);
  if (
    reading.mode === "following" ||
    (!hasLaterRows && reading.newRowCount === 0 && !props.hasLaterContent?.())
  ) {
    return null;
  }
  return (
    <div className="meridian-transcript-viewport__tail">
      <button
        type="button"
        className="meridian-transcript-viewport__pill"
        onClick={props.onJumpToTail}
      >
        <Glyph name="chevron-down" />
        <span>Jump to latest</span>
        {reading.newRowCount === 0 ? null : (
          <span>
            ·{" "}
            <DerivedFigure
              text={reading.newRowCount > 99 ? "99+" : formatCount(reading.newRowCount)}
            />{" "}
            new
          </span>
        )}
      </button>
    </div>
  );
}
