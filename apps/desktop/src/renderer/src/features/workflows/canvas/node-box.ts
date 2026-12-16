// The size of a node's box on a workflow canvas, derived from what the box holds, in canvas units
// at the default text size, so a layout pass can place every node before anything is drawn.
//
// Across, a box holds its kind's row: the kind's words and the item count, each measured as its
// length times the mono face's one advance. The count is set in that face; the words, set in the
// sans face, take less. A node's own name shares that room and gives way where it is longer.
// Down, it holds its name row, its kind row and its state row, or its handles where they need
// more, and one line more for a failure or the instant a wait resumes. A handle's slot is one line
// of the small text a handle's label is set in.

import {
  deriveWorkflowNodeBox,
  layoutWorkflow,
} from "@ai-sidekicks/contracts/workflow/definition/check";
import type {
  WorkflowDraftDocument,
  WorkflowLayout,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { widestCompactCount } from "#renderer/lib/wire/figures.js";
import { workflowKindWidths } from "./kinds.js";
import { measureWireFigureWidth } from "./wire-figure-width.js";

/** The box that holds `content`, with the same size for every node of one kind and count. */
export function deriveNodeBoxSize(
  content: NodeBoxContent,
): ReturnType<typeof deriveWorkflowNodeBox> {
  return deriveWorkflowNodeBox(
    measureWireFigureWidth(content.kindWords),
    measureWireFigureWidth(content.countFigure),
    handleCount(content.handles),
    content.hasExtraLine,
  );
}

/** Rank the graph using the same count, labels and configured handles that size its boxes. */
export function layoutCanvas(
  document: WorkflowDraftDocument,
  kinds: readonly WorkflowNodeKindSpec[],
  handles: Iterable<readonly [string, CanvasHandles | undefined]>,
  countFigure: string = widestCompactCount(),
): WorkflowLayout {
  return layoutWorkflow(
    document,
    measureWireFigureWidth(countFigure),
    workflowKindWidths(kinds),
    Object.fromEntries(Array.from(handles, ([id, ports]) => [id, handleCount(ports)])),
  );
}

/** What one node's box must hold. */
interface NodeBoxContent {
  /** The kind's words as the box draws them on its kind row. */
  readonly kindWords: string;
  /** The widest item count figure the box keeps room for beside its name. */
  readonly countFigure: string;
  /** Either the builder's handle specifications or the run's ordered handle ids. */
  readonly handles: CanvasHandles | undefined;
  /** Whether the box carries one line more: a failure, or the instant a wait resumes. */
  readonly hasExtraLine: boolean;
}

interface CanvasHandles {
  readonly inputs: readonly unknown[];
  readonly outputs: readonly unknown[];
}

function handleCount(handles: CanvasHandles | undefined): number {
  return handles === undefined ? 0 : Math.max(handles.inputs.length, handles.outputs.length);
}
