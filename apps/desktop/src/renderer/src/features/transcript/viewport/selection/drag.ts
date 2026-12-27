import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { innerBoxTakesScroll } from "#renderer/lib/clipping-ancestors.js";
import type { ScrollController } from "#renderer/lib/scroll/chokepoint.js";
import { SCROLL_GEOMETRY_EPSILON_PX } from "#renderer/lib/scroll/geometry/sample.js";
import type { WindowSide } from "#renderer/lib/scroll/window-side.js";
import type { RowMeasurementTable } from "../row-measurement-table.js";

/** The viewport's existing reading geometry, gesture and history owners. */
export interface SelectionDragOptions {
  readonly clock: Clock;
  readonly scroll: ScrollController;
  readonly measurements: RowMeasurementTable;
  /** The reader acted on the log, toward a side when their input says which. */
  readonly noteReaderInput: (inputAtMs: number, towardSide?: WindowSide) => void;
  /** A pull past an edge where the box stands still, after its input was noted. */
  readonly reviewPullAt: (side: WindowSide) => void;
}

/**
 * While a selection is held near an edge, advance the log under the reader's pointer.
 * Extend only the browser's focus end. The viewport's selection tracker still owns the
 * anchor, including when a long drag passes rows the window has let go.
 */
export class SelectionDrag {
  readonly #options: SelectionDragOptions;
  #box: HTMLElement | undefined;
  #point: DragPoint | undefined;
  #frame: ScheduledHandle | undefined;
  #waitingForRows = false;
  #side: WindowSide | undefined;
  #fraction = 0;

  public constructor(options: SelectionDragOptions) {
    this.#options = options;
  }

  /** A press alone never scrolls the log. */
  public start(box: HTMLElement): void {
    this.#box = box;
  }

  /** Coalesce moves. The browser will have updated its selection before the frame. */
  public move(event: PointerEvent): void {
    if (!this.#box) return;
    this.#point = { x: event.clientX, y: event.clientY, at: event.timeStamp };
    this.#schedule();
  }

  /** When a page arrives, a held drag may have room again. */
  public resumeAtEdge(): void {
    if (this.#waitingForRows) this.#schedule();
  }

  /** Release immediately, even after the drag crossed the document or lost focus. */
  public stop(): void {
    if (this.#frame !== undefined) this.#options.clock.cancel(this.#frame);
    this.#frame = undefined;
    this.#point = undefined;
    this.#box = undefined;
    this.#reset();
  }

  #reset(): void {
    this.#side = undefined;
    this.#fraction = 0;
    this.#waitingForRows = false;
  }

  #schedule(): void {
    if (this.#frame !== undefined) return;
    const { clock } = this.#options;
    const from = clock.now();
    this.#frame = clock.scheduleFrame(() => {
      this.#frame = undefined;
      this.#advance(Math.max(0, clock.now() - from));
    });
  }

  #advance(elapsedMs: number): void {
    const box = this.#box;
    const point = this.#point;
    if (!box || !point) return;
    const doc = box.ownerDocument;
    const selection = doc.getSelection();
    if (!selection || selection.isCollapsed || !box.contains(selection.anchorNode)) {
      this.#reset();
      return;
    }
    const { measurements, scroll } = this.#options;
    const rect = box.getBoundingClientRect();
    const band = Math.min(measurements.tailBandPx, rect.height / 2);
    const side = point.y < rect.top + band ? "head" : "tail";
    const distance = side === "head" ? point.y - rect.top : rect.bottom - point.y;
    if (
      band <= 0 ||
      distance >= band ||
      innerBoxTakesScroll(doc.elementFromPoint(point.x, point.y), box, side)
    ) {
      this.#reset();
      return;
    }
    if (this.#side !== side) {
      this.#waitingForRows = false;
      this.#fraction = 0;
      this.#side = side;
      this.#options.noteReaderInput(point.at, side);
    }
    const current = box.scrollTop;
    const remaining = side === "head" ? current : (scroll.maximumScrollTop() ?? 0) - current;
    if (remaining < SCROLL_GEOMETRY_EPSILON_PX) {
      if (!this.#waitingForRows) {
        this.#waitingForRows = true;
        this.#options.reviewPullAt(side);
      }
      return;
    }
    this.#waitingForRows = false;
    // Quadratic acceleration up to the edge. A late frame moves at most one band, and
    // fractional steps accumulate so even a shallow drag advances on a high-refresh screen.
    const depth = Math.min(1, 1 - distance / band);
    const delta =
      band * depth ** 2 * Math.min(1, (elapsedMs * BANDS_PER_SECOND) / 1000) + this.#fraction;
    const step = Math.floor(delta);
    this.#fraction = delta - step;
    if (step > 0) {
      const moved = scroll.glideTo(
        "selection-edge-scroll",
        current + (side === "head" ? -step : step),
      );
      if (!moved || moved.appliedScrollTop === current) {
        // A native selection scroll may already be waiting for its geometry sample.
        this.#waitingForRows = true;
        return;
      }
      // An end outside the log represents the conversation's own end. Leave that end alone.
      if (box.contains(selection.focusNode)) {
        const caret = doc.caretPositionFromPoint(
          Math.max(rect.left, Math.min(rect.right - 1, point.x)),
          Math.max(rect.top, Math.min(rect.bottom - 1, point.y)),
        );
        if (caret && box.contains(caret.offsetNode))
          selection.extend(caret.offsetNode, caret.offset);
      }
    }
    if (this.#box === box) this.#schedule();
  }
}

interface DragPoint {
  readonly x: number;
  readonly y: number;
  readonly at: number;
}

const BANDS_PER_SECOND = 8;
