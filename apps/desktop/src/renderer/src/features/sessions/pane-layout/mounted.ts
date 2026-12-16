// The pane layouts mounted in every window, and the one a palette act reaches: the newest in the
// window the act runs in.

import type { PaneLayoutActName, PaneLayoutActs } from "./acts.js";

/**
 * The mounted pane layouts, in mount order; the newest is the one a command acts on.
 *
 * Release is by identity rather than position, so a StrictMode double mount or a route change
 * never leaves a gone layout in the list.
 */
export class MountedPaneLayouts {
  readonly #mounted: MountedPaneLayout[] = [];

  /**
   * Registers a layout's acts in the window `ownerDocument` belongs to, and returns the function
   * that releases them.
   */
  public adopt(acts: PaneLayoutActs, ownerDocument: Document): () => void {
    const mounted: MountedPaneLayout = { acts, ownerDocument };
    this.#mounted.push(mounted);
    return () => {
      const position = this.#mounted.lastIndexOf(mounted);
      if (position >= 0) {
        this.#mounted.splice(position, 1);
      }
    };
  }

  /** Resolve in this window only. An act whose layout just closed has nothing to do. */
  public perform(act: PaneLayoutActName, windowDocument: Document | undefined): void {
    const newest = this.#mounted.findLast((each) => each.ownerDocument === windowDocument);
    newest?.acts[act]();
  }
}

/** One mounted layout's acts and the document of the window it is drawn in. */
interface MountedPaneLayout {
  readonly acts: PaneLayoutActs;
  readonly ownerDocument: Document;
}

/** Every window's mounted pane layouts. */
export const mountedPaneLayouts: MountedPaneLayouts = new MountedPaneLayouts();
