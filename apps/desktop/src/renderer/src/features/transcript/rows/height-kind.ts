// The kinds of height a row of the transcript's list can take before it is measured, and the
// height each kind starts from. A kind splits the row kinds `kind.ts` names where cards of one
// kind differ in height by more than their text (a tool row by its density, an open one by whether
// its output was opened whole), and adds the rows the feed draws itself: a run group's header, the
// line at an edge of a long run's window, a system message alone, over the last lines a process
// printed or over the summary a press opened, and the line a row the window no longer holds
// draws. Each seed is built from the type and space scales, so it moves with them, and so is the
// height an open call with its output cut is drawn at: no estimate of such a call passes it, and
// none of a call whose output was opened, which was cut before it was opened, falls short.

import {
  BODY_LINE_HEIGHT,
  READING_LINE_HEIGHT,
  TYPE_SCALE_REM,
} from "#renderer/styles/typography.js";
import { SPACE_SCALE_REM, TRANSCRIPT_ROW_GAP_REM, scaleStep } from "#renderer/styles/palette.js";
import { flowCutHeightPx } from "./bodies/flow-cut.js";

/** Every kind of height a transcript list row can take. Closed. */
export const ROW_HEIGHT_KINDS = [
  "user-message",
  "agent-message",
  "thinking",
  "workflow",
  "tool-call-collapsed",
  "tool-call-summary",
  "tool-call-expanded",
  "tool-call-output-opened",
  "system-message",
  "system-message-detail",
  "system-message-last-lines",
  "system-message-summary-opened",
  "run-group-header",
  "run-window-edge",
  "not-loaded",
] as const;

/** One row height kind. Derived from the enumeration, never restated. */
export type RowHeightKind = (typeof ROW_HEIGHT_KINDS)[number];

/** One line of a row's body: `text-sm` at the reading line height. */
const READING_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-sm") * READING_LINE_HEIGHT;

/** Reasoning and tool input or output share the same line height. */
const TOOL_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-12-5") * READING_LINE_HEIGHT;

/** A time figure: `text-xs` at the body line height. */
const FIGURE_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-xs") * BODY_LINE_HEIGHT;

/** The time or actions under a message and the space above and below the row. */
export const MESSAGE_SPACING_REM: number = TRANSCRIPT_ROW_GAP_REM * 1.5 + FIGURE_LINE_REM;

/** One line of a process's printed output: `text-xs` mono at the reading line height. */
const PRINTED_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-xs") * READING_LINE_HEIGHT;

/** A line of output controls and the gap separating it from the output. */
const OUTPUT_CONTROL_REM = PRINTED_LINE_REM + scaleStep(SPACE_SCALE_REM, "space-1");

/** An open call's header, its gap before the output and the Copy action below. */
const OPEN_CALL_SURROUND_REM =
  TOOL_LINE_REM +
  scaleStep(SPACE_SCALE_REM, "space-1") +
  OUTPUT_CONTROL_REM +
  TRANSCRIPT_ROW_GAP_REM;

/** An open call with six lines of output. */
const OPEN_CALL_SEED_REM = OPEN_CALL_SURROUND_REM + 6 * TOOL_LINE_REM;

/**
 * The height each kind is estimated at before any row of it is measured, in rem: what its card
 * lays out at the type and space scales with a typical amount of text. Every row pads half the
 * one row gap above and below, so each seed carries one gap.
 */
export const ROW_HEIGHT_SEED_REM: Readonly<Record<RowHeightKind, number>> = {
  // One line in a padded bubble, six lines of reply or two lines of reasoning.
  "user-message":
    READING_LINE_REM + 2 * scaleStep(SPACE_SCALE_REM, "space-2") + MESSAGE_SPACING_REM,
  "agent-message": 6 * READING_LINE_REM + MESSAGE_SPACING_REM,
  thinking: 2 * TOOL_LINE_REM + MESSAGE_SPACING_REM,
  // A run's facts over its summary, or its current step.
  workflow:
    2 * READING_LINE_REM +
    scaleStep(SPACE_SCALE_REM, "space-2") +
    2 * scaleStep(SPACE_SCALE_REM, "space-3"),
  "tool-call-collapsed": TOOL_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  // A compact heading with one line of status or result below it.
  "tool-call-summary":
    2 * TOOL_LINE_REM + scaleStep(SPACE_SCALE_REM, "space-1") + TRANSCRIPT_ROW_GAP_REM,
  "tool-call-expanded": OPEN_CALL_SEED_REM,
  // The table holds it to no less than its cut, whatever the scales make of this.
  "tool-call-output-opened": OPEN_CALL_SEED_REM,
  // One line naming the act and another for any detail.
  "system-message": READING_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  "system-message-detail": 2 * READING_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  // The act and detail over ten lines a dead process printed; the tail is cut by size, not
  // by lines, so ten is a start the measured height replaces.
  "system-message-last-lines":
    2 * READING_LINE_REM + 10 * PRINTED_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  // The line naming the act over the summary it opened to, padded by `space-2` and a `space-1`
  // apart; the panel is cut at a share of the flow, so six lines is a start the measured height
  // replaces.
  "system-message-summary-opened":
    READING_LINE_REM +
    scaleStep(SPACE_SCALE_REM, "space-1") +
    2 * scaleStep(SPACE_SCALE_REM, "space-2") +
    6 * READING_LINE_REM +
    TRANSCRIPT_ROW_GAP_REM,
  // One line of header, padded by half a gap above and below.
  "run-group-header":
    scaleStep(TYPE_SCALE_REM, "text-12") * BODY_LINE_HEIGHT + TRANSCRIPT_ROW_GAP_REM,
  // One line of figure text, padded by `space-1` above and below.
  "run-window-edge": FIGURE_LINE_REM + 2 * scaleStep(SPACE_SCALE_REM, "space-1"),
  // One line of body text with no row padding around it.
  "not-loaded": scaleStep(TYPE_SCALE_REM, "text-md") * BODY_LINE_HEIGHT,
};

/**
 * The estimate in pixels for a call at the output cut. Include the extra Show all line
 * between the output and its Copy action.
 */
export function cutCallHeightPx(flowHeightPx: number, rootFontSizePx: number): number {
  return (
    flowCutHeightPx(flowHeightPx) + (OPEN_CALL_SURROUND_REM + OUTPUT_CONTROL_REM) * rootFontSizePx
  );
}
