// Each pane kind's width rule: the width it opens at, the narrowest its own content reads at, and
// whether its own edge resizes it. Root-relative, so every figure follows the text size.

import type { PaneWindowSize } from "#shared/window/size.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import {
  AGENTS_PANE_WIDTH_REM,
  CONVERSATION_FLOOR_REM,
  INSPECTOR_WIDTH_REM,
  PREVIEW_PANE_WIDTH_REM,
  REVIEW_PANE_WIDTH_REM,
  TERMINAL_PANE_FLOOR_REM,
  TERMINAL_PANE_WIDTH_REM,
} from "#renderer/styles/palette.js";

/** One pane kind's width rule, in rem. */
export interface PaneWidthRule {
  /** The width the pane opens at and an edge's reset returns it to. */
  readonly widthRem: number;
  /** The narrowest the pane is drawn at; the row scrolls sideways before it goes under. */
  readonly floorRem: number;
  /** Whether the pane carries its own edge and the full-width toggle. */
  readonly isResizable: boolean;
}

const REVIEW_WIDTH_RULE: PaneWidthRule = {
  widthRem: REVIEW_PANE_WIDTH_REM,
  floorRem: CONVERSATION_FLOOR_REM,
  isResizable: true,
};

/**
 * Every block pane kind's width rule. The inspector and the agents pane are as wide as their
 * widest row reads and are not resizable, so their width is their floor. Review and Preview keep
 * the conversation's own floor, the narrowest one half of a diff or one column of a page still
 * reads at, 420 px at the default text size. The workflow builder reads a diff-wide canvas, so it
 * takes Review's rule.
 */
export const PANE_WIDTH_RULE_BY_KIND: Readonly<Record<BlockPaneKind, PaneWidthRule>> = {
  inspector: { widthRem: INSPECTOR_WIDTH_REM, floorRem: INSPECTOR_WIDTH_REM, isResizable: false },
  diff: REVIEW_WIDTH_RULE,
  file: REVIEW_WIDTH_RULE,
  browser: {
    widthRem: PREVIEW_PANE_WIDTH_REM,
    floorRem: CONVERSATION_FLOOR_REM,
    isResizable: true,
  },
  terminal: {
    widthRem: TERMINAL_PANE_WIDTH_REM,
    floorRem: TERMINAL_PANE_FLOOR_REM,
    isResizable: true,
  },
  agents: { widthRem: AGENTS_PANE_WIDTH_REM, floorRem: AGENTS_PANE_WIDTH_REM, isResizable: false },
};

/** One pane's default and minimum width in device-independent pixels at the current text size. */
export function paneWindowSizePx(kind: BlockPaneKind, rootPx: number): PaneWindowSize {
  const rule = PANE_WIDTH_RULE_BY_KIND[kind];
  return { width: rule.widthRem * rootPx, minimumWidth: rule.floorRem * rootPx };
}

/** The pane sizes main needs before opening a new or restored window. */
export function paneWindowSizesPx(rootPx: number): Readonly<Record<BlockPaneKind, PaneWindowSize>> {
  return {
    inspector: paneWindowSizePx("inspector", rootPx),
    diff: paneWindowSizePx("diff", rootPx),
    file: paneWindowSizePx("file", rootPx),
    browser: paneWindowSizePx("browser", rootPx),
    terminal: paneWindowSizePx("terminal", rootPx),
    agents: paneWindowSizePx("agents", rootPx),
  };
}
