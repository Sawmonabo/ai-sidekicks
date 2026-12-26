// The pane layouts mounted in every window, and the one a palette act reaches: the newest in the
// window the act runs in.

import { Emitter } from "#renderer/lib/emitter.js";
import type { SessionPaneControls } from "../header/panes.js";
import type { PaneLayoutActName, PaneLayoutActs } from "./acts.js";

/** The session exists before its optional directory controls are ready. */
export interface InspectorTarget {
  readonly sessionId: string;
  readonly request: (origin?: "shortcut") => void;
}

/**
 * The mounted pane layouts, in mount order; the newest is the one a command acts on.
 *
 * Release is by identity rather than position, so a StrictMode double mount or a route change
 * never leaves a gone layout in the list.
 */
export class MountedPaneLayouts {
  readonly #mounted: MountedPaneLayout[] = [];
  readonly #changes = new Emitter<void>("mounted session panes");

  /** Let an open palette refresh when a session's available controls change. */
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  /**
   * Registers a layout's acts in the window `ownerDocument` belongs to, and returns the function
   * that releases them.
   */
  public adopt(
    acts: PaneLayoutActs,
    ownerDocument: Document,
    controls?: SessionPaneControls,
    inspector?: InspectorTarget,
  ): () => void {
    const mounted: MountedPaneLayout = { acts, ownerDocument, controls, inspector };
    this.#mounted.push(mounted);
    this.#changes.emit();
    return () => {
      const position = this.#mounted.lastIndexOf(mounted);
      if (position >= 0) {
        this.#mounted.splice(position, 1);
        this.#changes.emit();
      }
    };
  }

  /** Resolve in this window only. An act whose layout just closed has nothing to do. */
  public perform(act: PaneLayoutActName, windowDocument: Document | undefined): void {
    this.current(windowDocument)?.acts[act]();
  }

  /** The focused session in this window owns both the palette and the header actions. */
  public current(windowDocument: Document | undefined): MountedPaneLayout | undefined {
    return this.#mounted.findLast((each) => each.ownerDocument === windowDocument);
  }
}

/** One mounted layout's acts and the document of the window it is drawn in. */
interface MountedPaneLayout {
  readonly inspector: InspectorTarget | undefined;
  readonly acts: PaneLayoutActs;
  readonly controls: SessionPaneControls | undefined;
  readonly ownerDocument: Document;
}

/** Every window's mounted pane layouts. */
export const mountedPaneLayouts: MountedPaneLayouts = new MountedPaneLayouts();
