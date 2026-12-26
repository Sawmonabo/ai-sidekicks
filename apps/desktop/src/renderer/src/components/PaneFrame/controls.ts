// What a pane may ask its host to do, carried as React context.
//
// Close is the host's act, since the pane layout owns which panes exist.
// `registries/panes/registry.ts`'s `render(context)` takes only a `PaneContext`, shared by every
// feature, so callbacks travel as context provided around each pane body and read by the chrome. A
// pane outside a pane layout reads an absent context and offers no controls, and the seam sits
// below both the pane layout and the chrome, which keeps them from importing each other. It lives
// in `components/` because one feature never imports another. The value is per pane, so a pane need
// not find itself.

import { createContext } from "react";

import type { MoveChoice } from "#renderer/lib/reorder-drag.js";
import { type PaneOpener } from "#renderer/routing/panes/address.js";

/** The acts a host can perform on the pane its chrome frames. */
export interface PaneControls {
  /** Close this pane. Absent where the host cannot close panes. */
  readonly onClose?: () => void;
  readonly window?: { readonly label: string; readonly toggle: () => void };
  /** Opens another pane in this pane's pane layout; absent where the host opens no panes. */
  readonly openPane?: PaneOpener;
  /**
   * A ref callback that makes the pane's head the grip its pane is dragged by: the pane layout's
   * reorder binds to an element, which only the chrome has. Absent where the host does not
   * reorder panes.
   */
  readonly registerDragHandle?: (element: HTMLElement | null) => void;
  /** Moves also available by pressing the header control on a touch screen. */
  readonly moves?: readonly MoveChoice[] | undefined;
  /** Whether this pane holds the whole width, and the toggle; absent where it cannot take it. */
  readonly fullWidth?: PaneFullWidthControl;
  /** A file column the pane layout remembers beside the pane widths. */
  readonly fileColumn?: {
    readonly widthPx: number | undefined;
    readonly setWidth: (widthPx: number | undefined) => void;
  };
  /** The id the pane's own name carries, which names the host's resize edges for this pane. */
  readonly titleId?: string;
}

/** A pane's full-width toggle: whether it holds the width now, and the press that flips it. */
export interface PaneFullWidthControl {
  readonly isHeld: boolean;
  readonly toggle: () => void;
}

/** The seam. `undefined`, not an empty object, means no host is mounted. */
export const PaneControlsContext: React.Context<PaneControls | undefined> = createContext<
  PaneControls | undefined
>(undefined);
