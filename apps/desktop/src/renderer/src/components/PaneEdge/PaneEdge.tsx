// A pane's drag edge: a focusable separator that sets one size, a pane's width or the stacked
// terminal's height. Dragged with the pointer it draws the size live and keeps it on release;
// the edge moves the way an arrow points, so the arrow pointing out of the pane grows it by one
// nudge of the text size, five with Shift, and `Home` or a double-click returns it to its default.
// It reports the size it draws and its two limits on every set.
//
// A drag ends however its capture is lost: the loss is heard on the edge's own document, where
// the edge's own loss bubbles and where the loss of an edge taken out of its document is fired,
// and an edge unmounted mid-drag ends its drag as it goes, keeping nothing.

import "./PaneEdge.css";

import { useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";

import { Menu } from "@base-ui/react/menu";
import { MoveMenuPopup } from "../OverlayPopups/MoveMenuPopup.js";
import { CoarsePointerContext } from "../OwnerWindow/context.js";
import { PaneEdgeDragContext } from "./drag-context.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { watchElementsResize, type ElementResizeWatch } from "#renderer/lib/element-resize.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { PANE_EDGE_LARGE_STEP_REM, PANE_EDGE_STEP_REM } from "#renderer/styles/palette.js";

/** The limits of a divider, in CSS px. */
export interface PaneEdgeLimits {
  readonly minimumPx: number;
  readonly maximumPx: number;
}

/** The arrow key that grows the size an edge sets; the opposite arrow shrinks it. */
export type PaneEdgeGrowKey = "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown";

/** What a pane edge sets and how. */
export interface PaneEdgeProps {
  /** The id of the pane's own name, which names the separator, as a window splitter is named. */
  readonly labelledBy: string;
  /** The id of the pane the separator sizes. */
  readonly controls: string;
  readonly growKey: PaneEdgeGrowKey;
  /** The edge watches its pane and the parent. Register any other boxes the limits depend on. */
  readonly measureLimits: (pane: HTMLElement, watch?: ElementResizeWatch) => PaneEdgeLimits;
  /** Draws a size while the edge is dragged, or clears that drawing with `undefined`. */
  readonly onPreview: (sizePx: number | undefined) => void;
  /** Keeps a size, or returns it to its default with `undefined`. */
  readonly onSet: (sizePx: number | undefined) => void;
  /** Which side holds the handle when it sits across the seam from the pane it sizes. */
  readonly place?: "start" | "end";
  /** A local styling change inside the layout, such as the split between two shells. */
  readonly onResizingChange?: (isResizing: boolean) => void;
}

/** One drag edge. Its orientation follows its grow key: a width edge stands, a height edge lies. */
export function PaneEdge(props: PaneEdgeProps): React.JSX.Element {
  const { measureLimits, controls, onPreview, onSet, onResizingChange, growKey } = props;
  const layout = useContext(PaneEdgeDragContext);
  const coarse = useContext(CoarsePointerContext);
  const [showMoves, setShowMoves] = useState(false);
  const canPress = useRef(false);
  const reportDrag = layout?.onResizingChange;
  const edgeRef = useRef<HTMLDivElement>(null);
  const isWidth = growKey === "ArrowLeft" || growKey === "ArrowRight";
  const [reading, setReading] = useState<PaneEdgeReading | undefined>(undefined);
  const [held, setHeld] = useState<"pressed" | "moved">();
  const isHeld = held !== undefined;
  const dragRef = useRef<EdgeDrag | undefined>(undefined);

  // Pair the press with its own layout, even if that layout goes away during capture.
  useLayoutEffect(() => {
    if (!isHeld) return;
    reportDrag?.(true);
    onResizingChange?.(true);
    return () => {
      reportDrag?.(false);
      onResizingChange?.(false);
    };
  }, [isHeld, reportDrag, onResizingChange]);

  // A kept size can be wider than the flex row will give this pane. Read the same
  // border box for the spoken size, the start of a drag and each keyboard step.
  const measure = useCallback(
    (watch?: ElementResizeWatch): PaneEdgeReading | undefined => {
      const pane = edgeRef.current?.ownerDocument.getElementById(controls);
      if (!pane) return undefined;
      watch?.observe(pane);
      if (pane.parentElement) watch?.observe(pane.parentElement);
      const box = pane.getBoundingClientRect();
      const { minimumPx, maximumPx } = measureLimits(pane, watch);
      const limits = { minimumPx, maximumPx: Math.max(minimumPx, maximumPx) };
      return { ...limits, sizePx: clamp(isWidth ? box.width : box.height, limits) };
    },
    [controls, isWidth, measureLimits],
  );

  // A keyboard change or a reset can update the pane before resize delivery.
  // Report that commit before paint, even on consecutive key presses.
  useLayoutEffect(() => {
    if (!reading || isHeld) return;
    const current = measure();
    if (
      current &&
      (current.sizePx !== reading.sizePx ||
        current.minimumPx !== reading.minimumPx ||
        current.maximumPx !== reading.maximumPx)
    )
      setReading(current);
  });

  useEffect(() => {
    const owner = edgeRef.current?.ownerDocument.defaultView;
    if (!owner) return;
    const watch = watchElementsResize(owner, () => setReading(measure()));
    setReading(measure(watch));
    return () => watch.disconnect();
  }, [measure, isHeld]);

  const endDrag = useCallback(
    (isKept: boolean) => {
      if (!isKept) canPress.current = false;
      const drag = dragRef.current;
      if (drag === undefined) {
        return;
      }
      dragRef.current = undefined;
      drag.listeners.abort();
      setHeld(undefined);
      const limits = isKept && drag.sizePx !== drag.start.sizePx ? measure() : undefined;
      onPreview(undefined);
      if (limits) onSet(clamp(drag.sizePx, limits));
    },
    [measure, onPreview, onSet],
  );
  const endDragRef = useLatestRef(endDrag);
  const previewRef = useLatestRef(onPreview);

  // A modal makes the frame inert. Keep the edge mounted for the focus return, but
  // release capture so the pointer cannot carry a preview past the dialog.
  useLayoutEffect(() => {
    const edge = edgeRef.current;
    const drag = dragRef.current;
    if (!layout?.isInert || !drag || !edge) return;
    endDrag(false);
    if (edge.hasPointerCapture(drag.pointerId)) edge.releasePointerCapture(drag.pointerId);
  }, [layout?.isInert, endDrag]);

  // An edge taken away mid-drag, its pane closed under the hand, keeps nothing and leaves the
  // layout resizing nothing.
  useLayoutEffect(
    () => () => {
      const drag = dragRef.current;
      if (drag === undefined) {
        return;
      }
      dragRef.current = undefined;
      drag.listeners.abort();
      previewRef.current(undefined);
    },
    [previewRef],
  );

  const nudge = useCallback(
    (direction: -1 | 1, large = false) => {
      const now = measure();
      const edge = edgeRef.current;
      if (!now || !edge || dragRef.current) return;
      const stepRem = large ? PANE_EDGE_LARGE_STEP_REM : PANE_EDGE_STEP_REM;
      const stepPx = stepRem * rootFontSizePx(edge.ownerDocument);
      const next = clamp(now.sizePx + direction * stepPx, now);
      if (next !== now.sizePx) onSet(next);
    },
    [measure, onSet],
  );

  const onKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLDivElement>) => {
      if (dragRef.current || event.altKey || event.ctrlKey || event.metaKey) return;
      if (coarse && (event.key === "Enter" || event.key === " ")) {
        event.preventDefault();
        setShowMoves(true);
        return;
      }
      if (event.key === "Home" && !event.shiftKey) {
        event.preventDefault();
        onSet(undefined);
        return;
      }
      const direction = growDirection(growKey, event.key);
      if (direction === 0) {
        return;
      }
      event.preventDefault();
      nudge(direction, event.shiftKey);
    },
    [coarse, growKey, nudge, onSet],
  );

  const onPointerDown = useCallback(
    (event: React.PointerEvent<HTMLDivElement>) => {
      if (event.button !== 0 || dragRef.current) {
        return;
      }
      event.preventDefault();
      const edge = event.currentTarget;
      const ownerWindow = edge.ownerDocument.defaultView;
      if (ownerWindow === null) {
        throw new Error("A pane edge was pressed in a document with no window.");
      }
      const start = measure();
      if (!start) return;
      canPress.current = coarse;
      edge.setPointerCapture(event.pointerId);
      const pointerId = event.pointerId;
      const listeners = new ownerWindow.AbortController();
      edge.ownerDocument.addEventListener(
        "lostpointercapture",
        (lost) => {
          if (lost.pointerId === pointerId && (lost.target === edge || !edge.isConnected)) {
            endDragRef.current(false);
          }
        },
        { signal: listeners.signal },
      );
      setReading(start);
      dragRef.current = {
        pointerId,
        startPointer: isWidth ? event.clientX : event.clientY,
        start,
        sizePx: start.sizePx,
        listeners,
      };
      onPreview(start.sizePx);
      setHeld("pressed");
    },
    [coarse, endDragRef, isWidth, measure, onPreview],
  );

  const onPointerMove = useCallback(
    (event: React.PointerEvent<HTMLDivElement>) => {
      const drag = dragRef.current;
      if (drag?.pointerId !== event.pointerId) {
        return;
      }
      const travel = (isWidth ? event.clientX : event.clientY) - drag.startPointer;
      if (canPress.current) {
        if (Math.abs(travel) < rootFontSizePx(event.currentTarget.ownerDocument) / 2) return;
        canPress.current = false;
      }
      // The pointer moving the way the grow key points grows the size.
      const grows = growKey === "ArrowLeft" || growKey === "ArrowUp" ? -travel : travel;
      const limits = measure();
      if (!limits) return;
      drag.sizePx = clamp(drag.start.sizePx + grows, limits);
      setHeld(drag.sizePx === drag.start.sizePx ? "pressed" : "moved");
      setReading({ ...limits, sizePx: drag.sizePx });
      onPreview(drag.sizePx);
    },
    [growKey, isWidth, measure, onPreview],
  );

  return (
    <>
      <div
        ref={edgeRef}
        aria-haspopup={coarse ? "menu" : undefined}
        onClick={
          coarse
            ? () => {
                if (canPress.current && !dragRef.current) setShowMoves(true);
                canPress.current = false;
              }
            : undefined
        }
        className="meridian-pane-edge"
        data-orientation={isWidth ? "vertical" : "horizontal"}
        data-place={
          props.place ?? (growKey === "ArrowLeft" || growKey === "ArrowUp" ? "start" : "end")
        }
        data-held={held}
        role="separator"
        tabIndex={0}
        aria-labelledby={props.labelledBy}
        aria-controls={props.controls}
        aria-orientation={isWidth ? "vertical" : "horizontal"}
        aria-valuenow={reading === undefined ? undefined : Math.round(reading.sizePx)}
        aria-valuemin={reading === undefined ? undefined : Math.round(reading.minimumPx)}
        aria-valuemax={reading === undefined ? undefined : Math.round(reading.maximumPx)}
        onKeyDown={onKeyDown}
        // The ceiling moves with the window, so a person arriving reads the limits as they are now.
        onFocus={() => {
          setReading(measure());
        }}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerCancel={(event) => {
          if (dragRef.current?.pointerId === event.pointerId) endDrag(false);
        }}
        onPointerUp={(event) => {
          if (dragRef.current?.pointerId === event.pointerId) {
            endDrag(true);
          }
        }}
        onDoubleClick={() => {
          onSet(undefined);
        }}
      />
      {coarse && showMoves ? (
        <Menu.Root open onOpenChange={(open) => setShowMoves(open)}>
          <MoveMenuPopup
            anchor={edgeRef}
            side={isWidth ? "right" : "bottom"}
            choices={[
              {
                label: isWidth ? "Narrower" : "Shorter",
                move: reading && reading.sizePx > reading.minimumPx ? () => nudge(-1) : undefined,
              },
              {
                label: isWidth ? "Wider" : "Taller",
                move: reading && reading.sizePx < reading.maximumPx ? () => nudge(1) : undefined,
              },
              { label: "Reset size", move: () => onSet(undefined) },
            ]}
          />
        </Menu.Root>
      ) : null}
    </>
  );
}

/** One pointer drag of an edge, from its press. */
interface EdgeDrag {
  readonly pointerId: number;
  readonly startPointer: number;
  readonly start: PaneEdgeReading;
  sizePx: number;
  /** Aborts the listeners the press bound on the edge's document. */
  readonly listeners: AbortController;
}

/** `1` for the grow key, `-1` for its opposite, `0` for any other key. */
function growDirection(growKey: PaneEdgeGrowKey, key: string): -1 | 0 | 1 {
  if (key === growKey) {
    return 1;
  }
  return key === OPPOSITE_KEY[growKey] ? -1 : 0;
}

const OPPOSITE_KEY: Readonly<Record<PaneEdgeGrowKey, PaneEdgeGrowKey>> = {
  ArrowLeft: "ArrowRight",
  ArrowRight: "ArrowLeft",
  ArrowUp: "ArrowDown",
  ArrowDown: "ArrowUp",
};

interface PaneEdgeReading extends PaneEdgeLimits {
  readonly sizePx: number;
}

function clamp(sizePx: number, limits: PaneEdgeLimits): number {
  return Math.min(Math.max(sizePx, limits.minimumPx), limits.maximumPx);
}
