import { useCallback, useId, useLayoutEffect, useRef } from "react";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import { useSubjectScopedState } from "./subject-scoped/useSubjectScopedState.js";
import { useDrawOverlayScrollbar } from "./useDrawOverlayScrollbar.js";
import { useOwnerWindow } from "./useOwnerWindow.js";
import { movedRowIndex, WINDOWED_ROW_MOVE_BY_KEY } from "./useWindowedRovingIndex.js";

/** Keep the caret in the field while its cursor follows a keyed option through async results. */
export function useListHighlight<Entry extends { readonly key: string }>(
  scope: string | undefined,
  rows: readonly Entry[],
  choices: readonly Entry[],
  pending?: readonly Entry[],
  // An exact match takes priority over the first choice. Null requires explicit selection.
  preferred?: Entry | null,
): ListHighlight<Entry> {
  const id = useId();
  const container = useRef<HTMLDivElement>(null);
  const scroll = useDrawOverlayScrollbar(container);
  const owner = useOwnerWindow();
  const { value: selected, publish } = useSubjectScopedState<string | undefined>(
    owner,
    scope,
    () => undefined,
  );
  const active = pending?.some((row) => row.key === selected)
    ? undefined
    : (choices.find((row) => row.key === selected) ??
      (preferred === null ? undefined : (preferred ?? choices[0])));
  const rowId = (index: number) => id + "-row-" + String(index);
  const current = active && rowId(rows.indexOf(active));
  const reveal = useCallback(() => {
    const box = container.current;
    const row = current && box?.ownerDocument.getElementById(current);
    if (box && row) revealInColumn(box, row, "row-reveal");
  }, [current]);
  useLayoutEffect(reveal, [reveal, active?.key, rows.length]);

  return {
    id,
    scroll,
    rowId,
    current,
    active,
    highlight: (row) => {
      if (row !== active) publish(row.key);
    },
    move: (key) => {
      const direction = WINDOWED_ROW_MOVE_BY_KEY[key];
      if (!direction || !choices.length) return false;
      const next = movedRowIndex(
        direction,
        active ? choices.indexOf(active) : -1,
        choices.length,
        true,
      );
      const row = choices[next];
      if (row === active) reveal();
      if (row) publish(row.key);
      return true;
    },
  };
}

interface ListHighlight<Entry> {
  readonly id: string;
  readonly scroll: React.RefCallback<HTMLDivElement>;
  readonly rowId: (index: number) => string;
  readonly current: string | undefined;
  readonly active: Entry | undefined;
  readonly highlight: (entry: Entry) => void;
  readonly move: (key: string) => boolean;
}
