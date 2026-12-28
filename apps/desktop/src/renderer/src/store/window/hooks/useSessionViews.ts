import { type Context, createContext, useContext } from "react";
import type { MoveChoice } from "#renderer/lib/reorder-drag.js";
import type { ViewRoute } from "../layout/views.js";
import type { RouteMove } from "../store.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";

/** Actions on the view containing this control, or the focused view for window chrome. */
export interface SessionViewActions {
  readonly isFocused: boolean;
  readonly isFrameFolded: boolean;
  readonly route?: ViewRoute;
  readonly routeWriteCount?: number;
  readonly isCommandTarget: boolean;
  readonly canCloseView: boolean;
  readonly moves?: readonly MoveChoice[] | undefined;
  readonly titleGrip: (element: HTMLElement | null) => void;
  readonly isOnScreen: (sessionId: string) => boolean;
  readonly canOpenInNewWindow: (sessionId: string) => boolean;
  readonly openBeside: (
    sessionId: string,
    cursor?: string,
    move?: Pick<RouteMove, "afterCommit">,
  ) => void;
  readonly openInNewWindow: (sessionId: string) => void;
  readonly closeView: () => void;
  readonly setPaneFloor?: (paneFloorRem: number) => void;
  readonly paneWindows?: {
    readonly registerDetach: (action: () => void) => () => void;
    readonly detach: (address: BlockPaneAddress) => boolean;
    /** Every open supersedes saved panes, even an inspector refusal without a destination. */
    readonly raise: (address: BlockPaneAddress | undefined) => boolean;
    readonly isRestoring: (kind: BlockPaneKind) => boolean;
    readonly detachedAddress: (kind: BlockPaneKind) => BlockPaneAddress | undefined;
  };
}

/** A single screen without window management, such as an isolated pane. */
export const SessionViewsContext: Context<SessionViewActions> = createContext<SessionViewActions>({
  isFocused: true,
  isFrameFolded: false,
  isCommandTarget: true,
  canCloseView: false,
  titleGrip: () => undefined,
  isOnScreen: () => false,
  canOpenInNewWindow: () => false,
  openBeside: () => undefined,
  openInNewWindow: () => undefined,
  closeView: () => undefined,
});

/** The view's own actions and focus, independent of the session store. */
export function useSessionViews(): SessionViewActions {
  return useContext(SessionViewsContext);
}
