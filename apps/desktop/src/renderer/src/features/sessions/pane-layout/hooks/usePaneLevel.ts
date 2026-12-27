import { createContext, useCallback, useLayoutEffect, useMemo, useState } from "react";

import type { SessionPaneControls } from "../../header/panes.js";
import type { PaneLayoutState, SessionPane } from "../state.js";
import type { PaneLayoutStore } from "../store.js";

/** The header and the command palette both reveal an already mounted pane on a folded view. */
export const FoldedControlsContext: React.Context<SessionPaneControls | undefined> = createContext<
  SessionPaneControls | undefined
>(undefined);

/** Remember a step back only for the current opening, without saving the folded level. */
export function usePaneLevel(
  layout: PaneLayoutStore,
  state: PaneLayoutState,
  folded: boolean,
  controls: SessionPaneControls | undefined,
): {
  readonly shown: string | undefined;
  readonly back: () => void;
  readonly reveal: (paneId: string) => void;
  readonly foldedControls: SessionPaneControls | undefined;
} {
  const [returned, setReturned] = useState<Pick<PaneLayoutState, "lastOpened" | "focusedPaneId">>();
  const inConversation =
    folded &&
    returned !== undefined &&
    state.lastOpened === returned.lastOpened &&
    state.focusedPaneId === returned.focusedPaneId;
  useLayoutEffect(() => {
    if (returned && !inConversation) setReturned(undefined);
  }, [returned, inConversation]);
  const reveal = useCallback(
    (id: string) => {
      setReturned(undefined);
      const full = layout.snapshot().fullWidthPaneId;
      if (folded && full && full !== id) layout.setFullWidth(undefined);
      layout.focus(id);
    },
    [layout, folded],
  );
  const foldedControls = useMemo(() => {
    if (!folded || !controls) return undefined;
    function revealInstead<T extends SessionPaneControls["preview"]>(
      control: T,
      kind: SessionPane["kind"],
    ): T {
      const open = state.panes.find((pane) => pane.kind === kind);
      return open ? { ...control, reason: undefined, run: () => reveal(open.paneId) } : control;
    }
    return {
      ...controls,
      review: controls.review && revealInstead(controls.review, "diff"),
      preview: revealInstead(controls.preview, "browser"),
      terminal: controls.terminal && revealInstead(controls.terminal, "terminal"),
    };
  }, [folded, controls, state.panes, reveal]);
  return {
    shown:
      folded && !inConversation ? (state.focusedPaneId ?? state.panes.at(-1)?.paneId) : undefined,
    back: () => {
      if (state.fullWidthPaneId !== undefined) layout.setFullWidth(undefined);
      setReturned({ lastOpened: state.lastOpened, focusedPaneId: state.focusedPaneId });
    },
    reveal,
    foldedControls,
  };
}
