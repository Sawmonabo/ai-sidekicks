/**
 * Computed intraline segmentations held before the oldest is dropped. Rows compute intraline
 * on materialization, so scrolling a long change set would otherwise retain one list per
 * changed line. Several screens of scrollback stay cached; retention follows the cap.
 */
export const DIFF_INTRALINE_CACHE_ENTRY_CAP = 512;
