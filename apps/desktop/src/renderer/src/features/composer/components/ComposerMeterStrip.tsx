// The composer toolbar's row: the row of chips at its left, and at its right the cluster that
// never folds, Attach and the context ring drawn from the session's reading the caller hands in,
// so the toolbar over an open session and the composer's resting space draw the same box.

import type {
  SessionCompactionBound,
  SessionContextReading,
} from "@ai-sidekicks/contracts/session/inspector";

import { ComposerChips } from "./ComposerChips.js";
import { ContextRing } from "../context-ring/ContextRing.js";

import "./ComposerToolbar.css";

/** What the meter strip draws. */
export interface ComposerMeterStripProps {
  /** The session's newest context reading, or `undefined` while there is none. */
  readonly contextReading: SessionContextReading | undefined;
  /** The lead's window and range before the first session reading. */
  readonly compaction?: SessionCompactionBound | undefined;
  readonly onBoundChange?: ((percent: number) => void) | undefined;
  /** The row of chips, absent in the resting space. */
  readonly chips?: React.ReactNode;
  /** The Attach control, absent in the resting space. */
  readonly attach?: React.ReactNode;
}

/** The toolbar's row: its chips, Attach, and how full the conversation is. */
export function ComposerMeterStrip(props: ComposerMeterStripProps): React.JSX.Element {
  return (
    <div className="meridian-composer__toolbar">
      <div className="meridian-composer__toolbar-cluster">
        <ComposerChips>{props.chips}</ComposerChips>
        <div className="meridian-composer__meters">
          {props.attach}
          <ContextRing
            reading={props.contextReading}
            compaction={props.compaction}
            onBoundChange={props.onBoundChange}
          />
        </div>
      </div>
    </div>
  );
}
