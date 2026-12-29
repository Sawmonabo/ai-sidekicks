// A text continuation gives only the growing row a fresh viewport renderer. Structural changes
// can still reach every mounted row, so this memo keeps each unchanged card in place.

import { memo } from "react";

import { type TranscriptRowBody, type TranscriptRowProps } from "../../rows/renderer.js";

/** What one row hands the row renderer. */
export interface TranscriptFeedRowProps extends TranscriptRowProps {
  /** The registered row renderer's body. STABLE across renders, or this memo moves with it. */
  readonly renderTranscriptRow: TranscriptRowBody;
}

/**
 * Draw one row through the row renderer. It adds no box of its own: the row box, error boundary
 * and ARIA position are the viewport's. Every prop is identity-stable when nothing moved: `row`
 * is held by the window's retention table.
 *
 * An arrow with a declared return type rather than a function expression inside `memo(...)`,
 * so this module resolves as the one component it declares.
 */
export const TranscriptFeedRow: React.NamedExoticComponent<TranscriptFeedRowProps> = memo(
  (props: TranscriptFeedRowProps): React.ReactNode =>
    props.renderTranscriptRow({
      row: props.row,
      isChanging: props.isChanging,
      isSuperseded: props.isSuperseded,
      density: props.density,
      isOutputOpened: props.isOutputOpened,
      replyRowIds: props.replyRowIds,
    }),
);
TranscriptFeedRow.displayName = "TranscriptFeedRow";
