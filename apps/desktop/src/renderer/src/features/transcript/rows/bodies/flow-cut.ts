// Where a box cut at a share of the visible flow stops: the share a call's output and an opened
// summary are cut at, and the height it comes to in a flow of a given height.

/**
 * The share of the visible flow a call's output is drawn to before the rest is one press away: a
 * quarter, the height a running command's tail is drawn at, so a row keeps its height when its
 * command settles.
 */
export const OUTPUT_CUT_FLOW_SHARE = 0.25;

/**
 * The height, in CSS pixels, a box cut to a share of the visible flow stops at in a flow
 * `flowHeightPx` high, before it rounds down to whole lines.
 */
export function flowCutHeightPx(flowHeightPx: number): number {
  return flowHeightPx * OUTPUT_CUT_FLOW_SHARE;
}
