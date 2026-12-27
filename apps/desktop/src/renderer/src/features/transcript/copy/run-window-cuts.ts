// The rows a long run's window cuts, which a copy reads in place of the edge lines that stand for
// them: a copy over a run takes every row of it in reading order, as a copy of the conversation
// does, never the edge line's count. A selection that reaches an edge line takes the whole stretch
// the line stands for.

import type { RowSelection } from "../viewport/selection/record.js";
import { readRunWindowEdgeKey, type RunWindowEdgeRow } from "../runs/call-window.js";
import { type TranscriptWindowModel } from "../window/transcript-window.js";

/** Whether any of `rowKeys` is the edge line of a run's window in `drawnWindow`. */
export function hasRunWindowEdge(
  rowKeys: readonly string[],
  drawnWindow: TranscriptWindowModel,
): boolean {
  return rowKeys.some(
    (rowKey) => readRunWindowEdgeKey(rowKey, drawnWindow.runGroupByHeaderKey) !== undefined,
  );
}

/**
 * `rowKeys`, drawn from `drawnWindow`, with each edge line of a run's window in place of the drawn
 * rows of its run group the window cut on that side, in reading order. The keys come back as they
 * are when no edge or read disclosure stands for underlying calls.
 */
export function rowKeysWithRunWindowCuts(
  rowKeys: readonly string[],
  drawnWindow: TranscriptWindowModel,
  selection?: RowSelection,
): readonly string[] {
  if (!drawnWindow.reads && !hasRunWindowEdge(rowKeys, drawnWindow)) {
    return rowKeys;
  }
  return rowKeys.flatMap((rowKey) => {
    // An open stretch already has every member below it. A folded one stands for them
    // in reading order, including repetitions of the same file.
    const reads = drawnWindow.reads?.byKey.get(rowKey);
    if (reads) {
      // Preserve the endpoint when the person selected only part of the list of links.
      if (
        selection &&
        [selection.start, selection.end].some(
          (end) => end.at === "row" && end.rowKey === rowKey && end.position !== undefined,
        )
      )
        return [rowKey];
      return reads.openedKeys.length ? [] : reads.members.map(({ row }) => row.id);
    }
    const edgeRow = readRunWindowEdgeKey(rowKey, drawnWindow.runGroupByHeaderKey);
    return edgeRow === undefined ? [rowKey] : cutRowIdsOf(edgeRow, drawnWindow);
  });
}

/**
 * The drawn rows of an edge line's run group the window cut on the line's side: those before the
 * first one `drawnWindow` holds, or after the last.
 */
function cutRowIdsOf(
  { runGroup, edge }: RunWindowEdgeRow,
  drawnWindow: TranscriptWindowModel,
): string[] {
  const drawnRowIds = runGroup.drawnRowPositions.flatMap(
    (position) => runGroup.rowIds[position] ?? [],
  );
  const isCut = (rowId: string): boolean =>
    !drawnWindow.rowsByKey.has(rowId) && !drawnWindow.reads?.hiddenByRowId.has(rowId);
  if (edge === "earlier") {
    const firstHeld = drawnRowIds.findIndex((rowId) => !isCut(rowId));
    return drawnRowIds.slice(0, firstHeld === -1 ? drawnRowIds.length : firstHeld);
  }
  const lastHeld = drawnRowIds.findLastIndex((rowId) => !isCut(rowId));
  return drawnRowIds.slice(lastHeld + 1);
}
