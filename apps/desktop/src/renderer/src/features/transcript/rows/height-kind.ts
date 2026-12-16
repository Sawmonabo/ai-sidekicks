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

/** An author's name in a row's gutter: `text-sm` at the body line height. */
const AUTHOR_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-sm") * BODY_LINE_HEIGHT;

/** A time figure: `text-xs` at the body line height. */
const FIGURE_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-xs") * BODY_LINE_HEIGHT;

/** The gutter of a row that names its author: the author over the time. */
const AUTHORED_GUTTER_REM = AUTHOR_LINE_REM + FIGURE_LINE_REM;

/** One line of a process's printed output: `text-xs` mono at the reading line height. */
const PRINTED_LINE_REM = scaleStep(TYPE_SCALE_REM, "text-xs") * READING_LINE_HEIGHT;

/** An open call's header line over six lines of output. */
const OPEN_CALL_SEED_REM = 7 * READING_LINE_REM + TRANSCRIPT_ROW_GAP_REM;

/**
 * The height each kind is estimated at before any row of it is measured, in rem: what its card
 * lays out at the type and space scales with a typical amount of text. Every row pads half the
 * one row gap above and below, so each seed carries one gap.
 */
export const ROW_HEIGHT_SEED_REM: Readonly<Record<RowHeightKind, number>> = {
  // Two lines of message beside the author and time.
  "user-message": Math.max(AUTHORED_GUTTER_REM, 2 * READING_LINE_REM) + TRANSCRIPT_ROW_GAP_REM,
  // Six lines of reply over the foot that carries its time, half a gap below the body.
  "agent-message":
    6 * READING_LINE_REM + TRANSCRIPT_ROW_GAP_REM / 2 + FIGURE_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  // Two lines of reasoning, a `space-2` apart from its control.
  thinking: 2 * READING_LINE_REM + scaleStep(SPACE_SCALE_REM, "space-2") + TRANSCRIPT_ROW_GAP_REM,
  // A run's facts over its summary, or its current step.
  workflow:
    2 * READING_LINE_REM +
    scaleStep(SPACE_SCALE_REM, "space-2") +
    2 * scaleStep(SPACE_SCALE_REM, "space-3"),
  // One line of tool header, shorter than the gutter beside it.
  "tool-call-collapsed": Math.max(AUTHORED_GUTTER_REM, READING_LINE_REM) + TRANSCRIPT_ROW_GAP_REM,
  "tool-call-expanded": OPEN_CALL_SEED_REM,
  // The table holds it to no less than its cut, whatever the scales make of this.
  "tool-call-output-opened": OPEN_CALL_SEED_REM,
  // One line naming the act, beside the time alone.
  "system-message": Math.max(FIGURE_LINE_REM, READING_LINE_REM) + TRANSCRIPT_ROW_GAP_REM,
  "system-message-detail": Math.max(FIGURE_LINE_REM, 2 * READING_LINE_REM) + TRANSCRIPT_ROW_GAP_REM,
  // The act and detail over ten lines a dead process printed; the tail is cut by size, not
  // by lines, so ten is a start the measured height replaces.
  "system-message-last-lines":
    Math.max(FIGURE_LINE_REM, 2 * READING_LINE_REM) +
    10 * PRINTED_LINE_REM +
    TRANSCRIPT_ROW_GAP_REM,
  // The line naming the act over the summary it opened to, padded by `space-2` and a `space-1`
  // apart; the panel is cut at a share of the flow, so six lines is a start the measured height
  // replaces.
  "system-message-summary-opened":
    Math.max(FIGURE_LINE_REM, READING_LINE_REM) +
    scaleStep(SPACE_SCALE_REM, "space-1") +
    2 * scaleStep(SPACE_SCALE_REM, "space-2") +
    6 * READING_LINE_REM +
    TRANSCRIPT_ROW_GAP_REM,
  // One line of header, padded by half a gap above and below.
  "run-group-header": AUTHOR_LINE_REM + TRANSCRIPT_ROW_GAP_REM,
  // One line of figure text, padded by `space-1` above and below.
  "run-window-edge": FIGURE_LINE_REM + 2 * scaleStep(SPACE_SCALE_REM, "space-1"),
  // One line of body text with no row padding around it.
  "not-loaded": scaleStep(TYPE_SCALE_REM, "text-md") * BODY_LINE_HEIGHT,
};

/**
 * What an open call draws around its output once the output is cut, in rem: the header line, the
 * output box's padding above and below, the one line of its control a `space-1` under the box
 * (`Show all` once settled, `Show full output (<size>)` while the command runs), and the row gap.
 * The box's padding is a command output's, so a plain output's row comes out shorter. Its edge,
 * which no text size scales, is `OUTPUT_BOX_EDGE_PX`.
 */
const CUT_CALL_SURROUND_REM =
  READING_LINE_REM +
  2 * scaleStep(SPACE_SCALE_REM, "space-2") +
  scaleStep(SPACE_SCALE_REM, "space-1") +
  scaleStep(TYPE_SCALE_REM, "text-xs") * READING_LINE_HEIGHT +
  TRANSCRIPT_ROW_GAP_REM;

/**
 * The height an open call is drawn at while its output is cut, in pixels: the cut, a share of the
 * visible flow `flowHeightPx` high, inside what the call draws around it at `rootFontSizePx`. No
 * cut call is drawn taller, and no call whose output was opened whole shorter.
 */
export function cutCallHeightPx(flowHeightPx: number, rootFontSizePx: number): number {
  return (
    flowCutHeightPx(flowHeightPx) + CUT_CALL_SURROUND_REM * rootFontSizePx + 2 * OUTPUT_BOX_EDGE_PX
  );
}

/** The output box's edge above and below its padding, in CSS pixels. */
const OUTPUT_BOX_EDGE_PX = 1;
