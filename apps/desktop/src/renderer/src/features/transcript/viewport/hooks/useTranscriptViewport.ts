// React binding for the transcript viewport: creates the virtualizer and exposes what a view reads.
//
// The virtualizer places the rows without a render and renders the tree only when the rows it draws
// change, so the instance is created here; nearly all of its options are the controller's
// virtualizer options. The two that change with the reading state, the end anchor and the landing
// on appended rows, are set here from the snapshot, so a follower's position is the library's own.

import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { streamCatchUpBetween } from "#renderer/store/session/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { VirtualItem } from "@tanstack/virtual-core";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { useDirectlyPlacedVirtualizer } from "#renderer/hooks/useDirectlyPlacedVirtualizer.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { ReadingPlace } from "./useReadingPlace.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useStopObservingRemovedItems } from "#renderer/hooks/useStopObservingRemovedItems.js";
import { type Clock } from "#renderer/lib/clock.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import type { ReadingAnchorPoint } from "../reading-anchor.js";
import { type RememberedRowHeights } from "#renderer/store/session/remembered-row-heights.js";
import { type ScrollController } from "#renderer/lib/scroll/chokepoint.js";
import { type TranscriptWindowReading } from "#renderer/lib/transcript-window-diagnostics.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { type AnimationFrameScheduler } from "../../animation-frame-scheduler.js";
import { isReplyBodyEvent } from "../../rows/kind.js";
import { type RowHeightKind } from "../../rows/height-kind.js";
import { ViewportController, type ViewportControllerOptions } from "../controller.js";
import { type MessageReadBack } from "../landing.js";
import { type RowParses } from "../row-reach.js";
import { type ViewportSelectionTracker } from "../selection/tracker.js";
import {
  shouldHoldPlaceInsideRow,
  type ViewportConditions,
  type ViewportSnapshot,
} from "../snapshot.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { type JumpToLogEnd } from "../conversation-edge-jump.js";
import { type WindowSide } from "#renderer/lib/scroll/window-side.js";
import { useHoldFollowWhilePaneEdgeDragged } from "./useHoldFollowWhilePaneEdgeDragged.js";
import { useObserveDisplaySettings } from "./useObserveDisplaySettings.js";

/** What the view gets back: a snapshot, the refs, and the acts it offers. */
export interface TranscriptViewportBinding {
  readonly snapshot: ViewportSnapshot;
  readonly virtualItems: readonly VirtualItem[];
  /** The same band sampled between renders. Its identity tracks indexes and measurements. */
  readonly readDrawnLayout: () => readonly VirtualItem[];
  readonly attachScrollContainer: (element: HTMLElement | null) => void;
  /** The size container the virtualizer writes the total height onto. */
  readonly attachSizer: (element: HTMLElement | null) => void;
  /**
   * The box of the history line above the first row, whose height the list starts below; see
   * `ViewportHistoryLine.attach`. Returns its own detach, as a React ref callback may.
   */
  readonly attachHead: (element: HTMLElement | null) => (() => void) | undefined;
  /** One row's element, handed to the library's own measurement observer. */
  readonly attachRow: (element: HTMLElement | null) => void;
  readonly jumpToTail: () => void;
  /**
   * Scrolls one row of the log into the middle of the view by key, as a find step does: a row the
   * window let go is landed on, the window centering on it, and a row the feed still holds out is
   * landed on once it joins the log. Does nothing for a key neither holds.
   *
   * Keyed because an index goes stale when a pass runs between the caller reading and acting on
   * it. Routed through the virtualizer's `scrollToIndex`, which the controller binds to the
   * scroll chokepoint; the write is a find match's.
   */
  readonly jumpToRow: (rowKey: string) => void;
  readonly middleRowKey: () => string | undefined;
  /**
   * Puts keyboard focus back on the log for a caller that took it (the find field's close).
   * Without it focus falls to `body` and the next Tab restarts from the top of the document.
   * Asked while the viewport is hidden, it lands once the viewport is shown.
   */
  readonly focusScrollContainer: () => void;
  /** Tells the binding whether the viewport is shown, for a focus asked while it was hidden. */
  readonly noteShown: (isShown: boolean) => void;
  /**
   * Keeps one row where it stands on screen through a press that changes heights in or around
   * it, and stops following the tail; see `ViewportController.holdRowInPlace`. Call it before the
   * change the press makes. Stable for the binding's controller.
   */
  readonly holdRowInPlace: (rowKey: string) => void;
  /**
   * Keeps the row nearest the middle of the view where it stands through a change no control was
   * pressed for, holding the nearest row `survives` keeps; see
   * `ViewportController.holdRowNearestMiddle`. Stable for the binding's controller.
   */
  readonly holdRowNearestMiddle: (survives: (rowKey: string) => boolean) => void;
  /**
   * What this window is showing, read when called; stable across renders.
   * A function, not a snapshot member: it is mostly layout, and publishing it through React
   * would re-render on every scrolled pixel.
   */
  readonly readWindowDiagnostics: () => TranscriptWindowReading;
  /**
   * The one writer of this log's scroll offset, for a row body that moves it or reads its
   * geometry; stable for the binding's controller.
   */
  readonly scrollController: ScrollController;
  /**
   * A row's top edge in the scroller's content, in pixels, from the virtualizer's measurements,
   * read when called and reading no element; `undefined` when the window does not hold the row.
   */
  readonly rowStartPx: (rowKey: string) => number | undefined;
  /**
   * A row's bottom edge in the scroller's content, in pixels, at the height it is laid out at,
   * measured or estimated; `undefined` when the window does not hold the row. Read when called.
   */
  readonly rowEndPx: (rowKey: string) => number | undefined;
  /**
   * Whether a window nested in a row holds the reader's place for an item it resized above the
   * fold; see `shouldHoldPlaceInsideRow`. Read when called; stable for the binding's controller.
   */
  readonly holdsPlaceInsideRow: (rowKey: string) => boolean;
  /** The clock the binding was given, which each row's error boundary times its lines on. */
  readonly clock: Clock;
  /**
   * The height a row the feed has not drawn yet would be laid out at, from its kind and body
   * length; see `RowMeasurementTable.estimatedHeightOf`. Stable for the binding's controller.
   */
  readonly estimatedRowHeightPx: (
    rowKey: string,
    kind: RowHeightKind,
    bodyLength: number | undefined,
    row?: ProjectedTranscriptRow | undefined,
  ) => number;
  /** The least height any drawn row is estimated at, read when called; stable likewise. */
  readonly smallestRowHeightPx: () => number;
  /**
   * The width the log's rows are laid out at, in CSS pixels, read when called: as a row last
   * declared it, or before any row is measured, the scroller's own, which every row spans.
   * `undefined` before the scroller is attached. Stable likewise.
   */
  readonly readRowWidthPx: () => number | undefined;
  /** The reader's selection in this log, which the rows and a copy read; stable per controller. */
  readonly selectionTracker: ViewportSelectionTracker;
  /** The keys of the rows the reader's selection runs across, in log order, read when called. */
  readonly selectedRowKeys: () => readonly string[];
}

/**
 * Inputs to `useTranscriptViewport`: the viewport conditions, the clock, and where row heights
 * are remembered and how a row's kind and body length are told. A new clock, record or reader
 * mints a new controller.
 */
export interface UseTranscriptViewportOptions extends ViewportConditions {
  /** The live log whose new messages the tail control counts, even off its loaded window. */
  readonly messageStore?: SessionStore;
  /** A row still preparing for this band must join before a reconnect can land. */
  readonly holdsRowJoiningView?: () => boolean;
  /** A child holds its place when the pane turns to a sibling. */
  readonly childValues?: HeldValues | undefined;
  /** The clock every timer in this frame is minted through; fixed for the mount. */
  readonly clock: Clock;
  /**
   * The session's record of its row heights, which outlives this mount, so the rows of a
   * transcript opened again are laid out at the heights they had. One per mount when omitted.
   */
  readonly rememberedRowHeights?: RememberedRowHeights | undefined;
  /** The height kind the feed draws a row key as, which picks an unmeasured row's estimate. */
  readonly heightKindOf?: ((rowKey: string) => RowHeightKind) | undefined;
  /**
   * The UTF-8 byte length of the body the feed draws for a row key, which places an unmeasured
   * row on its kind's line of height on body length.
   */
  readonly bodyLengthOf?: ((rowKey: string) => number | undefined) | undefined;
  readonly settledRowOf?: ViewportControllerOptions["settledRowOf"];
  /**
   * The row a link to a message lands on, or `undefined` for none. Landed once per key, on the
   * first committed render that holds it, and the log takes focus there.
   */
  readonly landingRowKey?: string | undefined;
  readonly messageVisit?: object | undefined;
  /** How reading back toward a linked message the log lacks stands, or `undefined` for none. */
  readonly messageReadBack?: MessageReadBack | undefined;
  /**
   * Asks for the stretch past an edge of the log; see `ViewportControllerOptions`. Read when
   * called, so a new function does not mint a new controller.
   */
  readonly readBeyondLogEdge?: ((side: WindowSide) => boolean) | undefined;
  /**
   * Reads the page at an end of the conversation for a jump there; see `ViewportControllerOptions`.
   * Read when called, so a new function does not mint a new controller.
   */
  readonly jumpToLogEnd?: JumpToLogEnd | undefined;
  /**
   * Whether a listed row draws whole if mounted now, which rows the feed holds out of the list and
   * where they join it, and hearing a row's work land; see `ViewportControllerOptions`. Read when
   * called, so new functions do not mint a new controller.
   */
  readonly isRowPrepared?: ((rowKey: string) => boolean) | undefined;
  readonly isRowHeldOut?: ((rowKey: string) => boolean) | undefined;
  readonly holdsRowAfter?: ((rowKey: string | undefined) => boolean) | undefined;
  readonly subscribeToRowWork?: ((listener: () => void) => Unsubscribe) | undefined;
  /**
   * The feed's parses of its rows: where the rows within the drawn band's reach are handed, and
   * whether a row is parsed; see `ViewportControllerOptions.rowParses`.
   */
  readonly observeRowReach?: RowParses["observeReach"] | undefined;
  readonly isRowParsed?: RowParses["isRowParsed"] | undefined;
  /** Whether the feed is still revealing a row's text; see `ViewportControllerOptions`. */
  readonly isRowRevealing?: ((rowKey: string) => boolean) | undefined;
  /**
   * The feed's frame, whose first phase the scroll's reactive writes and eased glides join, ahead
   * of the reveal's work; without one those writes are refused and every write is placed at once.
   */
  readonly frameScheduler?: AnimationFrameScheduler | undefined;
}

/**
 * Binds a viewport controller and a virtualizer to a React tree.
 *
 * `rows` must be memoized by the caller: the window's pass and the measurement key projection
 * key on its identity. A remount of the same instance (StrictMode) has already run the cleanup
 * and a disposed controller attaches nothing, so the effect creates a fresh controller.
 */
export function useTranscriptViewport(
  options: UseTranscriptViewportOptions,
  place?: ReadingPlace,
): TranscriptViewportBinding {
  const {
    clock,
    rows,
    isChangingRow,
    landingRowKey,
    messageReadBack,
    rememberedRowHeights,
    heightKindOf,
    bodyLengthOf,
    settledRowOf,
  } = options;
  // The attached element, for the one act that needs the node. A ref because nothing renders
  // from it.
  const scrollContainerRef = useRef<HTMLElement | null>(null);
  const kept = options.childValues?.valueOf(CHILD_PLACE, () => ({ point: undefined }));
  const [saved] = useState(() => kept?.point);
  const restored = useRef<ViewportController | undefined>(undefined);
  const latestOptions = useLatestRef(options);
  const ownerWindow = useOwnerWindow();
  const [controller, setController] = useState<ViewportController>(() =>
    mintViewportController(
      { clock, rememberedRowHeights, heightKindOf, bodyLengthOf, settledRowOf },
      latestOptions,
      ownerWindow,
    ),
  );

  useEffect(() => {
    if (controller.isDisposed) {
      setController(
        mintViewportController(
          { clock, rememberedRowHeights, heightKindOf, bodyLengthOf, settledRowOf },
          latestOptions,
          ownerWindow,
        ),
      );
      return;
    }
    return () => {
      controller.dispose();
    };
  }, [
    controller,
    clock,
    rememberedRowHeights,
    heightKindOf,
    bodyLengthOf,
    settledRowOf,
    latestOptions,
    ownerWindow,
  ]);
  useObserveDisplaySettings(controller);
  useHoldFollowWhilePaneEdgeDragged(controller);
  const { messageStore, childValues } = options;
  // A final frame may carry only the boundary. Request a layout even without a row change.
  const [, requestRecoveryLayout] = useState(0);
  useLayoutEffect(
    () =>
      messageStore?.readable.subscribe((state, before) => {
        if (!before.initialized) return;
        if (controller.anchor.state.mode === "following") {
          const batch = streamCatchUpBetween(before, state);
          if (batch) {
            controller.virtualizerOptions.noteCatchUp(batch.reachedHead);
            if (batch.reachedHead) requestRecoveryLayout((revision) => revision + 1);
          }
          return;
        }
        // The lead sees each envelope once. A child receives its own folded window instead.
        const isChild = childValues !== undefined;
        const arrivals = isChild ? state.transcript : state.lastAdmittedEvents;
        if (arrivals === (isChild ? before.transcript : before.lastAdmittedEvents)) return;
        const after = isChild ? (before.transcript.at(-1)?.sequence ?? -1) : before.cursor;
        let messages = 0;
        for (const event of arrivals) {
          if (event.sequence <= after || (!isChild && event.childRunSummary !== undefined))
            continue;
          if (
            event.kind === USER_MESSAGE_EVENT_TYPE ||
            (isReplyBodyEvent(event.kind) && (event.piece?.rowId ?? event.id) === event.id)
          ) {
            messages += 1;
          }
        }
        controller.anchor.noteAppendedRows(messages);
      }),
    [messageStore, childValues, controller],
  );

  // The window's pass runs in the render that brings its rows, before the snapshot is read, so a
  // new log draws in one commit; a link's landing goes first, so the pass reads from its row.
  // Their notifications and scroll writes wait for the commit. A waiting landing starts hearing
  // row work here, so this relies on the render never being thrown away, which holds while no
  // transition or deferred value reaches the feed: a second render of the same rows and link
  // runs nothing.
  const restoredPoint =
    place?.saved && landingRowKey
      ? {
          rowKey: landingRowKey,
          offsetWithinViewportPx: place.saved.offset,
        }
      : saved;
  const savedRow =
    restoredPoint && rows.some((row) => row.key === restoredPoint.rowKey)
      ? restoredPoint
      : undefined;
  controller.reconcile(
    { rows, isChangingRow },
    {
      landingRowKey: savedRow?.rowKey ?? landingRowKey,
      visit: options.messageVisit,
      readBack: messageReadBack,
      isRestoring: savedRow !== undefined,
    },
  );
  useLayoutEffect(
    () => () => {
      if (kept !== undefined) {
        const { mode, anchorPoint } = controller.anchor.state;
        kept.point = mode === "following" ? undefined : anchorPoint;
      }
    },
    [controller, kept],
  );

  const snapshot = useSyncExternalStore(
    useCallback((onChange: () => void) => controller.subscribe(onChange), [controller]),
    useCallback(() => controller.snapshot(), [controller]),
  );

  const isFollowing = snapshot.reading.mode === "following";
  const virtualizer = useDirectlyPlacedVirtualizer<HTMLElement, HTMLElement>({
    count: snapshot.keyProjection.virtualKeys.length,
    onChange: () => controller.tailFollow.reviewTailReach(),
    // The band drawn beyond the box is measured in pixels by the range extractor, not in rows.
    overscan: 0,
    rangeExtractor: controller.virtualizerOptions.rangeExtractor,
    // Named here rather than left to the library's same-spelled default: a rename in the row
    // primitive would otherwise measure every row as row zero with nothing to notice.
    indexAttribute: WINDOWED_ROW_INDEX_ATTRIBUTE,
    estimateSize: controller.virtualizerOptions.estimateSize,
    getItemKey: controller.virtualizerOptions.getItemKey,
    getScrollElement: controller.virtualizerOptions.getScrollElement,
    scrollToFn: controller.virtualizerOptions.scrollToFn,
    observeElementOffset: controller.virtualizerOptions.observeElementOffset,
    observeElementRect: controller.virtualizerOptions.observeElementRect,
    measureElement: controller.virtualizerOptions.measureElement,
    // The history line sits above the sizer in the box, so the rows start below it.
    scrollMargin: snapshot.headHeightPx,
    // While the reader follows, the library holds the tail as rows measure and lands on each
    // appended row; otherwise the reading anchor holds the position and the library holds none.
    anchorTo: isFollowing ? "end" : "start",
    followOnAppend: isFollowing,
    scrollEndThreshold: controller.virtualizerOptions.scrollEndThreshold,
  });

  // Before the first row is laid out, so the rows are drawn where a land on its way ends and a
  // row's remembered height is held as its size from the first render that lays it out.
  if (!controller.isDisposed) {
    controller.bindVirtualizer(virtualizer);
  }
  useStopObservingRemovedItems(virtualizer);

  // Before paint, so the first write that eases already has a frame to run in. A remount mints
  // both again, and only the live pair is joined.
  const frameScheduler = options.frameScheduler;
  useLayoutEffect(() => {
    if (controller.isDisposed || frameScheduler === undefined || frameScheduler.isDisposed) {
      return;
    }
    controller.scroll.adoptFrameScheduler(frameScheduler);
  }, [controller, frameScheduler]);

  // Re-asks a cut the render's pass could not finish. That pass runs only for new rows or a new
  // say of which of them still change, but the window also stops a cut while a programmatic
  // scroll is mid-write or the rows it wants are held, on screen or under the reader; none of
  // those moves a dependency. The reading mode carries a return to the tail, and `lastPrune`'s
  // identity the rest because the veto is raised and dropped inside one synchronous write. It
  // cannot spin: a residual whose blocker still stands answers `undefined`.
  const readingMode = snapshot.reading.mode;
  const currentPlace = useLatestRef(place);
  useLayoutEffect(() => {
    const save = (): void => {
      const target = currentPlace.current;
      if (!target || controller.isDisposed || !controller.landing.hasSettled) return;
      // Do not replace a kept point with the tail while its history page is still coming.
      if (target.saved && restored.current !== controller) return;
      target.keep(controller.anchor.state);
    };
    const release = pendingSaves.register(save);
    const afterScroll = (event: Event): void => {
      if (event.target === scrollContainerRef.current) save();
    };
    ownerWindow.document.addEventListener("scrollend", afterScroll, true);
    ownerWindow.addEventListener("pagehide", save);
    return () => {
      save();
      release();
      ownerWindow.document.removeEventListener("scrollend", afterScroll, true);
      ownerWindow.removeEventListener("pagehide", save);
    };
  }, [controller, currentPlace, ownerWindow]);
  const lastPrune = snapshot.lastPrune;
  useEffect(() => {
    if (controller.isDisposed) {
      return;
    }
    controller.retryDeferredPrune();
  }, [controller, readingMode, lastPrune]);

  // Performs the writes a pass armed, and a pending landing, once the rows they depend on are laid
  // out. A layout effect declared after the virtualizer's runs after its own height write and
  // before paint, so the offsets are the fresh ones. No dependency array: the height can move on
  // any render, and the call is a boolean read when nothing is armed.
  const drawnRows = snapshot.rows;
  useLayoutEffect(() => {
    if (controller.isDisposed) {
      return;
    }
    controller.commitPendingPositionHold(drawnRows);
    controller.tailFollow.reviewTailReach();
    controller.virtualizerOptions.commitCatchUp(options.holdsRowJoiningView);
    if (
      savedRow !== undefined &&
      restored.current !== controller &&
      controller.landing.hasSettled &&
      controller.rowStartPx(savedRow.rowKey) !== undefined
    ) {
      restored.current = controller;
      controller.anchor.readFrom(savedRow.rowKey, savedRow.offsetWithinViewportPx);
      controller.holdReadingPosition();
    }
  });

  // A press's hold is window state, not React state; the count only re-renders the tree, so the
  // layout effect above performs the hold after a press whose change is the row's own.
  const [, setHeldPressCount] = useState(0);

  const virtualItems = virtualizer.getVirtualItems();

  return {
    snapshot,
    virtualItems,
    readDrawnLayout: virtualizer.getVirtualItems,
    clock,
    attachScrollContainer: useCallback(
      (element: HTMLElement | null) => {
        scrollContainerRef.current = element;
        if (element === null) {
          controller.detach();
          return;
        }
        controller.attach(element);
      },
      [controller],
    ),
    focusScrollContainer: useCallback(() => {
      controller.logFocus.focusLog();
    }, [controller]),
    noteShown: useCallback(
      (isShown: boolean) => {
        controller.logFocus.noteShown(isShown);
        controller.landing.noteShown(isShown);
      },
      [controller],
    ),
    attachSizer: virtualizer.containerRef,
    attachHead: useCallback(
      (element: HTMLElement | null) =>
        element === null ? undefined : controller.historyLine.attach(element),
      [controller],
    ),
    attachRow: virtualizer.measureElement,
    jumpToTail: useCallback(() => {
      controller.jumpToTail();
    }, [controller]),
    scrollController: controller.scroll,
    rowStartPx: useCallback((rowKey: string) => controller.rowStartPx(rowKey), [controller]),
    rowEndPx: useCallback(
      (rowKey: string) => {
        const rowStartPx = controller.rowStartPx(rowKey);
        return rowStartPx === undefined
          ? undefined
          : rowStartPx + controller.measurements.heightOf(rowKey);
      },
      [controller],
    ),
    holdsPlaceInsideRow: useCallback(
      (rowKey: string) => {
        const rowStartPx = controller.rowStartPx(rowKey);
        return (
          rowStartPx !== undefined &&
          shouldHoldPlaceInsideRow(
            controller.anchor.state.mode,
            rowStartPx + controller.measurements.heightOf(rowKey),
            controller.scroll.geometry?.scrollTop ?? 0,
          )
        );
      },
      [controller],
    ),
    selectionTracker: controller.selection,
    selectedRowKeys: useCallback(() => controller.selectedRowKeys(), [controller]),
    estimatedRowHeightPx: useCallback(
      (
        rowKey: string,
        kind: RowHeightKind,
        bodyLength: number | undefined,
        row?: ProjectedTranscriptRow,
      ) => controller.measurements.estimatedHeightOf(rowKey, kind, bodyLength, row),
      [controller],
    ),
    smallestRowHeightPx: useCallback(
      () => controller.measurements.smallestEstimatePx,
      [controller],
    ),
    readRowWidthPx: useCallback(
      () =>
        controller.measurements.rowWidthPx ??
        scrollContainerRef.current?.getBoundingClientRect().width,
      [controller],
    ),
    holdRowInPlace: useCallback(
      (rowKey: string) => {
        controller.holdRowInPlace(rowKey);
        setHeldPressCount((current) => current + 1);
      },
      [controller],
    ),
    middleRowKey: useCallback(() => controller.middleRowKey(), [controller]),
    holdRowNearestMiddle: useCallback(
      (survives: (rowKey: string) => boolean) => {
        controller.holdRowNearestMiddle(survives);
        setHeldPressCount((current) => current + 1);
      },
      [controller],
    ),
    // Stable for the controller, reading the snapshot live: a reader minted per snapshot would hold
    // this render's scope, and the feed's scope holding it would keep every window it derived.
    readWindowDiagnostics: useCallback((): TranscriptWindowReading => {
      // `getVirtualItems()` first: it recomputes the range, so `virtualizer.range` read before
      // it would be stale.
      const virtualItems = virtualizer.getVirtualItems();
      const range = virtualizer.range;
      const firstDrawn = virtualItems[0];
      const lastDrawn = virtualItems[virtualItems.length - 1];
      const firstVisible =
        range === null ? undefined : virtualizer.measurementsCache[range.startIndex];
      const lastVisible =
        range === null ? undefined : virtualizer.measurementsCache[range.endIndex];
      // The element, not the chokepoint's last sample: the sample is what the library was told,
      // so it would agree with the window even when both describe a collapsed box.
      const scrollContainer = scrollContainerRef.current;
      return {
        virtualItemCount: virtualItems.length,
        // Counted under the scroll container, not the sizer, so a row placed outside the sizer
        // still counts.
        mountedRowCount:
          scrollContainer?.querySelectorAll(`[${WINDOWED_ROW_INDEX_ATTRIBUTE}]`).length ?? 0,
        totalRowCount: virtualizer.options.count,
        indexableRowCount: controller.snapshot().rows.length,
        visibleRowCount: range === null ? 0 : range.endIndex - range.startIndex + 1,
        // Each band without its outermost row: the space between that row and the box's rows.
        drawnBandPx: Math.max(
          firstDrawn === undefined || firstVisible === undefined
            ? 0
            : Math.max(0, firstVisible.start - firstDrawn.end),
          lastDrawn === undefined || lastVisible === undefined
            ? 0
            : Math.max(0, lastDrawn.start - lastVisible.end),
        ),
        totalContentHeightPx: virtualizer.options.scrollMargin + virtualizer.getTotalSize(),
        viewportClientHeightPx: scrollContainer?.clientHeight ?? 0,
        viewportScrollHeightPx: scrollContainer?.scrollHeight ?? 0,
        rangedAgainstClientHeightPx: controller.scroll.geometry?.viewportHeight ?? 0,
      };
    }, [controller, virtualizer]),
    jumpToRow: useCallback(
      (rowKey: string) => {
        // A row the feed still holds out is landed on once it joins the log.
        if (
          controller.rowWindow.logHoldsRow(rowKey) ||
          latestOptions.current.isRowHeldOut?.(rowKey) === true
        ) {
          controller.landing.landOnRow(rowKey, "find-match");
        }
      },
      [controller, latestOptions],
    ),
  };
}

/**
 * A controller over the hook's inputs, asking for history and for a row's preparation through
 * the latest committed inputs, so new functions reach the controller without minting another. It
 * is told the display `ownerWindow` draws on before the render's pass lays out any row.
 */
function mintViewportController(
  options: Omit<
    ViewportControllerOptions,
    | "readBeyondLogEdge"
    | "jumpToLogEnd"
    | "isRowPrepared"
    | "isRowHeldOut"
    | "holdsRowAfter"
    | "subscribeToRowWork"
    | "rowParses"
    | "isRowRevealing"
  >,
  latestOptions: React.RefObject<UseTranscriptViewportOptions>,
  ownerWindow: Window,
): ViewportController {
  const controller = new ViewportController({
    ...options,
    readBeyondLogEdge: (side) => latestOptions.current.readBeyondLogEdge?.(side) ?? false,
    jumpToLogEnd: (side, beforePageLands) =>
      latestOptions.current.jumpToLogEnd?.(side, beforePageLands) ?? false,
    isRowPrepared: (rowKey) => latestOptions.current.isRowPrepared?.(rowKey) ?? true,
    isRowHeldOut: (rowKey) => latestOptions.current.isRowHeldOut?.(rowKey) ?? false,
    holdsRowAfter: (rowKey) => latestOptions.current.holdsRowAfter?.(rowKey) ?? false,
    subscribeToRowWork: (listener) =>
      latestOptions.current.subscribeToRowWork?.(listener) ?? NO_UNSUBSCRIBE,
    rowParses: {
      observeReach: (rowKeys, viewRowKeys) => {
        latestOptions.current.observeRowReach?.(rowKeys, viewRowKeys);
      },
      isRowParsed: (rowKey) => latestOptions.current.isRowParsed?.(rowKey) ?? true,
    },
    isRowRevealing: (rowKey) => latestOptions.current.isRowRevealing?.(rowKey) ?? false,
  });
  // The display a new controller's first pass lays rows out on; `useObserveDisplaySettings`
  // tells it each later change.
  controller.observeDisplaySettings(
    ownerWindow.devicePixelRatio,
    rootFontSizePx(ownerWindow.document),
  );
  return controller;
}

/** What a waiting landing stops hearing when the feed told it of no work. */
const NO_UNSUBSCRIBE: Unsubscribe = () => undefined;

const CHILD_PLACE = new HeldValueKey<{ point: ReadingAnchorPoint | undefined }>();
