// The "N new" pill: the way back to the tail the reading anchor shows a person.

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ViewportSnapshot } from "../snapshot.js";

/** Props for `JumpToLatest`. */
export interface JumpToLatestProps {
  readonly snapshot: ViewportSnapshot;
  readonly onJumpToTail: () => void;
}

/** Offer a return as soon as the reader leaves the tail, counting only new messages. */
export function JumpToLatest(props: JumpToLatestProps): React.JSX.Element | null {
  const { reading } = props.snapshot;
  if (reading.mode === "following") {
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
