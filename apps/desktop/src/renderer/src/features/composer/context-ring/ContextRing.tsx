// The context ring: how full the session's conversation is, as one figure and one meter, gray at
// every fullness and never a sentence. The figure is the provider's own used share, `0` while it
// has reported no usage, and a faint notch on the arc marks where the session compacts. It takes no
// press until the compaction popover it opens exists.

import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

import "./ContextRing.css";

/** What the ring draws. */
export interface ContextRingProps {
  /** The session's newest context reading, or `undefined` before its first one. */
  readonly reading: SessionContextReading | undefined;
  readonly boundPercent?: number | undefined;
}

/**
 * The ring at the reading's used share with its notch at the bound, named by its hover; before a
 * reply the figure is zero and the lead supplies the bound.
 */
export function ContextRing(props: ContextRingProps): React.JSX.Element {
  const { reading } = props;
  const usedPercent = Math.round(reading?.usage?.usedPercent ?? 0);
  const boundPercent = reading?.compaction.boundPercent ?? props.boundPercent;
  const meter = (
    // Named by its hover, the ring is one image; with no reading its figure is its only text.
    <span className="meridian-context-ring" role={boundPercent === undefined ? undefined : "img"}>
      <span className="meridian-context-ring__figure">{String(usedPercent)}</span>
      <svg className="meridian-context-ring__meter" viewBox="0 0 16 16" aria-hidden="true">
        <circle {...RING_CIRCLE} className="meridian-context-ring__track" />
        <circle
          {...RING_CIRCLE}
          className="meridian-context-ring__fill"
          strokeDasharray={`${String(usedPercent)} ${String(RING_PATH_LENGTH)}`}
        />
        {boundPercent === undefined ? null : (
          <circle
            {...RING_CIRCLE}
            className="meridian-context-ring__notch"
            strokeDasharray={`${String(NOTCH_LENGTH)} ${String(RING_PATH_LENGTH)}`}
            // A dash starts where the circle does; a negative offset moves it on to the bound.
            strokeDashoffset={-boundPercent}
          />
        )}
      </svg>
    </span>
  );
  if (boundPercent === undefined) {
    return meter;
  }
  return (
    <HoverLabel
      text={`Context ${String(usedPercent)}% · compacts at ${String(Math.round(boundPercent))}%`}
      textRole="name"
    >
      {meter}
    </HoverLabel>
  );
}

// The circle's length in the units its dashes are drawn in, so a percent is a dash length.
const RING_PATH_LENGTH = 100;

// The notch's length along the arc, in percent of the ring.
const NOTCH_LENGTH = 1;

// The one circle the track, the fill and the notch are each drawn on.
const RING_CIRCLE = { cx: 8, cy: 8, r: 6, pathLength: RING_PATH_LENGTH } as const;
