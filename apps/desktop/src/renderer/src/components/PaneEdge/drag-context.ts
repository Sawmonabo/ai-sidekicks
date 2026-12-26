import { createContext } from "react";

/** Drag state for the views under a divider, including drags outside their own layout. */
export interface PaneEdgeDrag {
  readonly isInert: boolean;
  readonly isResizing: boolean;
  readonly onResizingChange: (held: boolean) => void;
}

/** The nearest layout receives each edge's drag and shares its hold with all its readers. */
export const PaneEdgeDragContext: React.Context<PaneEdgeDrag | undefined> = createContext<
  PaneEdgeDrag | undefined
>(undefined);
